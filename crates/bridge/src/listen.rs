//! `--listen`, the bridge's long-running mode: answers the Default Responses
//! devices ask for, drops their retransmissions, keeps device state from
//! reports, interviews devices that join, and with MQTT configured publishes
//! state and serves set, get and bridge requests (see [`crate::mqtt`]).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::bail;
use serde_json::{json, Value as Json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use znp::af::{Address, Af, DataRequest, IncomingMsg};
use znp::zdo::Indication;

use devices::{Definition, State};
use zcl::global::GlobalCommand;
use znp::mt::Eui64;

use crate::availability::{self, Availability, Kind};
use crate::config::Config;
use crate::control;
use crate::database::{Database, Device, NwkUpdate};
use crate::interview::Interviewer;
use crate::mqtt::{Publisher, Request};
use crate::network_map::{self, NetworkMap};
use crate::state::{show, StateStore, SAVE_INTERVAL};
use crate::zcl_request::ZclClient;
use znp::{Client, Frame, FrameType};

/// A frame with the same source, cluster and ZCL sequence number within this
/// window is a retransmission. Tuya devices repeat every 200 ms for about a second.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(3);

/// State changes are published at most this often per device: a held wall
/// button reports every ~400 ms, a dimming slider may send faster.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

/// With a database, announced address changes of known devices are saved to
/// it, and devices that join and are not in it yet are interviewed and added.
/// `coordinator` is the adapter's IEEE address, the target of binds. Device
/// state goes into `store`, saved periodically and when stopping (Ctrl-C or
/// SIGTERM, as systemd stops a service).
pub async fn listen(
    client: &Client,
    mut db: Option<Database>,
    coordinator: Eui64,
    mut store: StateStore,
    config: &Config,
) -> anyhow::Result<()> {
    tracing::info!(state = ?store.path(), "listening for device frames, Ctrl-C to stop");
    for device in db.iter().flat_map(|db| db.devices()) {
        if let Some(state) = store.get(device.ieee_addr) {
            tracing::info!(ieee = %device.ieee_addr, state = %show(state), "last known state");
        }
    }
    let (requests_tx, requests) = mpsc::channel(64);
    let mqtt = match &config.mqtt {
        Some(mqtt) => Some(crate::mqtt::start(mqtt, requests_tx.clone())?),
        None => None,
    };
    let web = match &config.web {
        Some(web) => {
            let shared = crate::web::Shared::new(requests_tx.clone());
            crate::web::serve(web.listen, shared.clone()).await?;
            Some(shared)
        }
        None => None,
    };
    drop(requests_tx);
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let mut bridge = Bridge {
        client: client.clone(),
        af: Af::new(client.clone()),
        zcl: ZclClient::new(client.clone()),
        interviewer: Interviewer::new(client, coordinator),
        zdo: znp::zdo::Zdo::new(client.clone()),
        coordinator,
        mapping: false,
        db: &mut db,
        store: &mut store,
        config,
        seen: Duplicates::default(),
        interviewing: HashSet::new(),
        configuring: HashSet::new(),
        mqtt,
        web,
        availability: Availability::new(&config.availability),
        dirty: HashSet::new(),
        done: done_tx,
        permit_join: None,
    };
    bridge.track_devices();
    bridge.web_devices();
    let result = bridge.run(done_rx, requests).await;
    bridge.stop().await;
    result
}

/// What a background task reports back to the loop.
enum Done {
    Interview(Eui64, anyhow::Result<Box<Device>>),
    /// A known device configured again: the record with what configure did.
    Configure(Eui64, anyhow::Result<Box<Device>>),
    /// Fields read or set; `errors` go to `<device>/error` when the request came over MQTT.
    Fields {
        ieee: Eui64,
        fields: State,
        errors: Vec<String>,
        reply: bool,
    },
    /// Whether a router answered an availability check.
    Check {
        ieee: Eui64,
        answered: bool,
    },
    NetworkMap(NetworkMap),
}

struct Bridge<'a> {
    client: Client,
    af: Af,
    zcl: ZclClient,
    interviewer: Interviewer,
    db: &'a mut Option<Database>,
    store: &'a mut StateStore,
    config: &'a Config,
    seen: Duplicates,
    interviewing: HashSet<Eui64>,
    /// Devices whose configure runs in the background.
    configuring: HashSet<Eui64>,
    mqtt: Option<Publisher>,
    web: Option<std::sync::Arc<crate::web::Shared>>,
    availability: Availability,
    /// Devices whose state changed since it was last published.
    dirty: HashSet<Eui64>,
    done: mpsc::UnboundedSender<Done>,
    /// Closes joining opened over MQTT when its time is up.
    permit_join: Option<JoinHandle<()>>,
    zdo: znp::zdo::Zdo,
    coordinator: Eui64,
    /// A network map scan is running.
    mapping: bool,
}

impl Bridge<'_> {
    async fn run(
        &mut self,
        mut done: mpsc::UnboundedReceiver<Done>,
        mut requests: mpsc::Receiver<Request>,
    ) -> anyhow::Result<()> {
        let mut events = self.client.subscribe();
        self.refresh_all();
        self.configure_stale();
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut save = tokio::time::interval(SAVE_INTERVAL);
        save.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The start-up reads already show which devices answer.
        let mut check =
            tokio::time::interval_at(Instant::now() + availability::TICK, availability::TICK);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut publish = tokio::time::interval(PUBLISH_INTERVAL);
        publish.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                result = &mut ctrl_c => {
                    result?;
                    tracing::info!("stopping");
                    return Ok(());
                }
                _ = terminate.recv() => {
                    tracing::info!("terminated, stopping");
                    return Ok(());
                }
                _ = save.tick() => {
                    if let Err(err) = self.store.save_if_changed() {
                        tracing::error!("device state not saved: {err:#}");
                    }
                }
                _ = publish.tick() => self.publish_dirty().await,
                _ = check.tick() => self.check_availability().await,
                Some(done) = done.recv() => self.on_done(done).await?,
                Some(request) = requests.recv() => self.on_request(request).await,
                frame = events.recv() => match frame {
                    Ok(frame) => self.on_frame(frame).await?,
                    Err(RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "frames dropped, the log could not keep up");
                    }
                    Err(RecvError::Closed) => bail!("connection to the coordinator closed"),
                },
            }
        }
    }

    /// Saves state, closes joining opened over MQTT, marks the bridge offline.
    async fn stop(&mut self) {
        // Keep what was learnt even when the coordinator connection failed.
        match self.store.save_if_changed() {
            Ok(true) => tracing::info!("device state saved"),
            Ok(false) => {}
            Err(err) => tracing::error!("device state not saved: {err:#}"),
        }
        if let Some(closer) = self.permit_join.take() {
            if !closer.is_finished() {
                closer.abort();
                if let Err(err) = crate::permit_join::close(&self.client).await {
                    tracing::warn!("{err:#}");
                }
            }
        }
        if let Some(mqtt) = self.mqtt.clone() {
            self.publish_dirty().await;
            mqtt.stop().await;
        }
    }

    /// After a restart or a power cut the kept state may be stale: read it again.
    fn refresh_all(&self) {
        let Some(db) = self.db.as_ref() else { return };
        let devices: Vec<_> = db
            .devices()
            .filter_map(|d| Some((d.clone(), control::definition(d)?)))
            .collect();
        let (zcl, done) = (self.zcl.clone(), self.done.clone());
        tokio::spawn(async move {
            for (device, def) in devices {
                let fields = control::read_all(&zcl, &device, def).await;
                let _ = done.send(Done::Fields {
                    ieee: device.ieee_addr,
                    fields,
                    errors: vec![],
                    reply: false,
                });
            }
        });
    }

    /// Configures the known devices whose `meta.configured` is not their
    /// definition's key (see [`crate::interview::needs_configure`]).
    fn configure_stale(&mut self) {
        let Some(db) = self.db.as_ref() else { return };
        let stale: Vec<Eui64> = db
            .devices()
            .filter(|d| crate::interview::needs_configure(d).is_some())
            .map(|d| d.ieee_addr)
            .collect();
        for ieee in stale {
            self.configure(ieee);
        }
    }

    /// Configures a known device in the background if it needs it and is not
    /// being configured or interviewed already. A failure is not retried
    /// until the device announces itself again or z2m-rs restarts.
    fn configure(&mut self, ieee: Eui64) {
        let Some(device) = self.db.as_ref().and_then(|db| db.device(ieee)).cloned() else {
            return;
        };
        let Some(def) = crate::interview::needs_configure(&device) else {
            return;
        };
        if self.interviewing.contains(&ieee) || !self.configuring.insert(ieee) {
            return;
        }
        tracing::info!(
            %ieee,
            name = self.topic(ieee),
            stored = ?device.meta.get("configured"),
            key = def.configure_key,
            "configuring"
        );
        let (interviewer, done) = (self.interviewer.clone(), self.done.clone());
        tokio::spawn(async move {
            let mut device = device;
            let result = interviewer
                .configure(&mut device, def)
                .await
                .map(|()| Box::new(device));
            let _ = done.send(Done::Configure(ieee, result));
        });
    }

    /// The device's topic below the base topic: its name, or its IEEE address.
    fn topic(&self, ieee: Eui64) -> String {
        self.config
            .device_name(ieee)
            .map_or_else(|| ieee.to_string(), str::to_string)
    }

    fn update(&mut self, ieee: Eui64, fields: &State) -> &State {
        self.dirty.insert(ieee);
        self.store.update(ieee, fields)
    }

    async fn publish_dirty(&mut self) {
        for ieee in std::mem::take(&mut self.dirty) {
            let Some(state) = self.store.get(ieee) else {
                continue;
            };
            if let Some(web) = &self.web {
                web.set_state(ieee, state);
            }
            if let Some(mqtt) = &self.mqtt {
                mqtt.publish_json(&self.topic(ieee), &Json::Object(state.clone()), true)
                    .await;
            }
        }
    }

    /// Hands the web interface the device list, after start and after a change.
    fn web_devices(&self) {
        let Some(web) = &self.web else { return };
        let views = self
            .db
            .iter()
            .flat_map(|db| db.devices())
            .filter(|d| d.device_type != crate::database::DeviceType::Coordinator)
            .map(|d| {
                let config = self.config.device(d.ieee_addr);
                crate::web::DeviceView {
                    ieee: d.ieee_addr,
                    name: self.topic(d.ieee_addr),
                    room: config.and_then(|c| c.room.clone()),
                    def: control::definition(d),
                    model_id: d.model_id.clone(),
                    labels: config.map(|c| c.channels.clone()).unwrap_or_default(),
                    state: self.store.get(d.ieee_addr).cloned().unwrap_or_default(),
                    available: self.availability.online(d.ieee_addr),
                    last_seen: self.availability.last_seen(d.ieee_addr),
                }
            })
            .collect();
        web.set_devices(views);
    }

    async fn publish_devices(&self) {
        let Some(mqtt) = &self.mqtt else { return };
        let devices: Vec<Json> = self
            .db
            .iter()
            .flat_map(|db| db.devices())
            .filter(|d| d.device_type != crate::database::DeviceType::Coordinator)
            .map(|d| {
                let def = control::definition(d);
                json!({
                    "ieee_address": d.ieee_addr.to_string(),
                    "name": self.topic(d.ieee_addr),
                    "network_address": d.nwk_addr,
                    "type": d.device_type,
                    "model_id": d.model_id,
                    "manufacturer": d.manuf_name,
                    "interview_completed": d.interview_completed,
                    "supported": def.is_some(),
                    "model": def.map(|def| def.model),
                    "vendor": def.map(|def| def.vendor),
                    "description": def.map(|def| def.description),
                    "fields": def.map(|def| {
                        def.fields().into_iter().map(|(f, _)| f).collect::<Vec<_>>()
                    }),
                })
            })
            .collect();
        mqtt.publish_json("bridge/devices", &Json::Array(devices), true)
            .await;
    }

    async fn event(&self, kind: &str, data: Json) {
        if let Some(mqtt) = &self.mqtt {
            mqtt.publish_json("bridge/event", &json!({"type": kind, "data": data}), false)
                .await;
        }
    }

    async fn on_done(&mut self, done: Done) -> anyhow::Result<()> {
        match done {
            Done::Fields {
                ieee,
                fields,
                errors,
                reply,
            } => {
                if !fields.is_empty() {
                    let state = self.update(ieee, &fields);
                    tracing::debug!(%ieee, state = %show(state), "device state updated");
                }
                if reply && !errors.is_empty() {
                    if let Some(web) = &self.web {
                        web.error(format!("{}: {}", self.topic(ieee), errors.join("; ")));
                    }
                    if let Some(mqtt) = &self.mqtt {
                        let topic = format!("{}/error", self.topic(ieee));
                        mqtt.publish_json(&topic, &json!({"errors": errors}), false)
                            .await;
                    }
                }
            }
            Done::NetworkMap(map) => {
                self.mapping = false;
                tracing::info!(
                    devices = map.nodes.len(),
                    links = map.links.len(),
                    took = ?map.took,
                    "network map scanned"
                );
                if let Some(mqtt) = &self.mqtt {
                    mqtt.response("networkmap", Ok(map.to_json())).await;
                }
                if let Some(web) = &self.web {
                    web.set_network_map(map);
                }
            }
            Done::Check { ieee, answered } => {
                tracing::debug!(%ieee, answered, "availability check");
                if let Some(online) = self.availability.checked(ieee, answered, Instant::now()) {
                    self.announce(ieee, online).await;
                }
            }
            Done::Configure(ieee, result) => {
                self.configuring.remove(&ieee);
                match (result, self.db.as_mut()) {
                    (Ok(device), Some(db)) => {
                        if db.set_configured(&device) {
                            db.save_if_changed()?;
                        }
                    }
                    (Ok(_), None) => {}
                    (Err(err), _) => tracing::warn!(
                        %ieee,
                        name = self.topic(ieee),
                        "configure failed: {err:#}; it is retried when the device announces itself again"
                    ),
                }
            }
            Done::Interview(ieee, result) => {
                self.interviewing.remove(&ieee);
                let topic = self.topic(ieee);
                let data = |status: &str| json!({"ieee_address": ieee.to_string(), "name": topic, "status": status});
                match (result, self.db.as_mut()) {
                    (Ok(device), Some(db)) => {
                        let supported = control::definition(&device).is_some();
                        let id = db.upsert(*device);
                        db.save_if_changed()?;
                        tracing::info!(%ieee, id, supported, "device added to the database");
                        let mut data = data("successful");
                        data["supported"] = supported.into();
                        self.event("device_interview", data).await;
                        self.publish_devices().await;
                        self.track_devices();
                        self.web_devices();
                    }
                    (Ok(_), None) => {}
                    (Err(err), _) => {
                        tracing::warn!(
                            %ieee,
                            "interview failed: {err:#}; it is retried when the device announces itself again"
                        );
                        self.event("device_interview", data("failed")).await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn on_request(&mut self, request: Request) {
        match request {
            Request::Connected => {
                self.publish_devices().await;
                let known: Vec<(Eui64, bool)> = self
                    .db
                    .iter()
                    .flat_map(|db| db.devices())
                    .filter_map(|d| Some((d.ieee_addr, self.availability.online(d.ieee_addr)?)))
                    .collect();
                for (ieee, online) in known {
                    self.publish_availability(ieee, online).await;
                }
                self.dirty.extend(
                    self.db
                        .iter()
                        .flat_map(|db| db.devices())
                        .map(|d| d.ieee_addr)
                        .filter(|ieee| self.store.get(*ieee).is_some()),
                );
            }
            Request::Set { device, payload } => self.device_request(&device, &payload, true).await,
            Request::Get { device, payload } => self.device_request(&device, &payload, false).await,
            Request::Bridge { name, payload } => self.bridge_request(&name, &payload).await,
        }
    }

    /// `<device>/set` and `<device>/get`: runs in the background; the result
    /// comes back as [`Done::Fields`].
    async fn device_request(&mut self, topic: &str, payload: &[u8], set: bool) {
        let found = self.db.as_ref().and_then(|db| {
            db.devices()
                .find(|d| self.topic(d.ieee_addr) == topic || d.ieee_addr.to_string() == topic)
                .cloned()
        });
        let message = std::str::from_utf8(payload)
            .map_err(|_| anyhow::anyhow!("payload is not UTF-8"))
            .and_then(control::parse_message);
        let (device, def, message) = match (found, message) {
            (None, _) => {
                tracing::warn!(topic, "request for an unknown device");
                return;
            }
            (Some(device), Ok(message)) => match control::definition(&device) {
                Some(def) => (device, def, message),
                None => {
                    self.reply_error(topic, "device is not supported").await;
                    return;
                }
            },
            (Some(_), Err(err)) => {
                self.reply_error(topic, &format!("{err:#}")).await;
                return;
            }
        };
        tracing::info!(topic, set, message = %show(&message), "device request");
        let current = self
            .store
            .get(device.ieee_addr)
            .cloned()
            .unwrap_or_default();
        let (zcl, done) = (self.zcl.clone(), self.done.clone());
        tokio::spawn(async move {
            let (fields, errors) = if set {
                control::apply_set(&zcl, &device, def, &message, &current).await
            } else {
                control::apply_get(&zcl, &device, def, &message).await
            };
            let _ = done.send(Done::Fields {
                ieee: device.ieee_addr,
                fields,
                errors,
                reply: true,
            });
        });
    }

    async fn reply_error(&self, topic: &str, error: &str) {
        tracing::warn!(topic, error, "device request refused");
        if let Some(web) = &self.web {
            web.error(format!("{topic}: {error}"));
        }
        if let Some(mqtt) = &self.mqtt {
            mqtt.publish_json(
                &format!("{topic}/error"),
                &json!({"errors": [error]}),
                false,
            )
            .await;
        }
    }

    async fn bridge_request(&mut self, name: &str, payload: &[u8]) {
        let result = match name {
            // Answered when the scan is done, see `Done::NetworkMap`.
            "networkmap" => match self.network_map() {
                Ok(()) => return,
                Err(err) => Err(err),
            },
            "permit_join" => self.permit_join(payload).await,
            "devices" => {
                self.publish_devices().await;
                Ok(Json::Null)
            }
            other => Err(format!("unknown request '{other}'")),
        };
        if let Some(mqtt) = &self.mqtt {
            mqtt.response(name, result).await;
        }
    }

    /// Starts a network map scan in the background, one at a time.
    fn network_map(&mut self) -> Result<(), String> {
        if self.mapping {
            return Err("a network map scan is already running".into());
        }
        self.mapping = true;
        if let Some(web) = &self.web {
            web.set_scanning();
        }
        let known: Vec<network_map::Known> = self
            .db
            .iter()
            .flat_map(|db| db.devices())
            .filter(|d| d.device_type != crate::database::DeviceType::Coordinator)
            .map(|d| network_map::Known {
                ieee: d.ieee_addr,
                nwk_addr: d.nwk_addr,
                name: self.topic(d.ieee_addr),
                model: control::definition(d)
                    .map(|def| def.model.to_string())
                    .or_else(|| d.model_id.clone()),
            })
            .collect();
        tracing::info!("scanning the network map");
        let (zdo, coordinator, done) = (self.zdo.clone(), self.coordinator, self.done.clone());
        tokio::spawn(async move {
            let map = network_map::scan(&zdo, coordinator, &known).await;
            let _ = done.send(Done::NetworkMap(map));
        });
        Ok(())
    }

    /// `{"time": 60}` (1–254 s) opens joining, `{"time": 0}` closes it.
    async fn permit_join(&mut self, payload: &[u8]) -> Result<Json, String> {
        let time = serde_json::from_slice::<Json>(payload)
            .ok()
            .and_then(|v| v.get("time").and_then(Json::as_u64))
            .filter(|t| *t <= 254)
            .ok_or("expected {\"time\": 0-254}")?;
        if let Some(closer) = self.permit_join.take() {
            closer.abort();
        }
        if time == 0 {
            crate::permit_join::close(&self.client)
                .await
                .map_err(|e| format!("{e:#}"))?;
        } else {
            crate::permit_join::open(&self.client, time as u8)
                .await
                .map_err(|e| format!("{e:#}"))?;
            let client = self.client.clone();
            self.permit_join = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(time)).await;
                if let Err(err) = crate::permit_join::close(&client).await {
                    tracing::warn!("{err:#}");
                }
            }));
        }
        Ok(json!({"time": time}))
    }

    async fn on_frame(&mut self, frame: Frame) -> anyhow::Result<()> {
        match Indication::parse(&frame) {
            Some(Ok(indication)) => return self.on_indication(indication).await,
            Some(Err(err)) => {
                tracing::warn!(%err, "unparseable ZDO indication");
                return Ok(());
            }
            None => {}
        }
        match IncomingMsg::parse(&frame) {
            Some(Ok(msg)) => {
                if let Some(ieee) = self.on_message(msg) {
                    let now = Instant::now();
                    if let Some(web) = &self.web {
                        web.seen(ieee, now);
                    }
                    if self.availability.seen(ieee, now) {
                        self.announce(ieee, true).await;
                    }
                }
            }
            Some(Err(err)) => tracing::warn!(%err, "unparseable AF frame"),
            None if frame.frame_type == FrameType::Areq => tracing::debug!(
                subsystem = ?frame.subsystem,
                command = format!("0x{:02x}", frame.command),
                data = hex(&frame.data),
                "coordinator event"
            ),
            None => {}
        }
        Ok(())
    }

    async fn on_indication(&mut self, indication: Indication) -> anyhow::Result<()> {
        if let (Some(db), Indication::DeviceAnnounce { nwk_addr, ieee, .. }) =
            (self.db.as_mut(), &indication)
        {
            track_address(db, *ieee, *nwk_addr)?;
        }
        match &indication {
            Indication::DeviceAnnounce { nwk_addr, ieee, .. }
            | Indication::TrustCenterDevice { nwk_addr, ieee, .. } => {
                let known = self
                    .db
                    .as_ref()
                    .map(|db| db.device(*ieee).is_some_and(|d| d.interview_completed));
                // Without a database there is nowhere to keep the result.
                if known == Some(true) {
                    self.configure(*ieee);
                } else if known == Some(false) && self.interviewing.insert(*ieee) {
                    tracing::info!(%ieee, "new device, interviewing");
                    let data = json!({"ieee_address": ieee.to_string()});
                    self.event("device_joined", data).await;
                    let (interviewer, done, nwk_addr, ieee) = (
                        self.interviewer.clone(),
                        self.done.clone(),
                        *nwk_addr,
                        *ieee,
                    );
                    tokio::spawn(async move {
                        let result = interviewer.join(nwk_addr, ieee).await.map(Box::new);
                        let _ = done.send(Done::Interview(ieee, result));
                    });
                }
            }
            Indication::Leave { ieee, rejoin, .. } => {
                let data = json!({"ieee_address": ieee.to_string(), "name": self.topic(*ieee), "rejoin": rejoin});
                self.event("device_leave", data).await;
            }
            _ => {}
        }
        log_indication(indication);
        Ok(())
    }

    /// Handles a frame; returns the known device it came from.
    fn on_message(&mut self, msg: IncomingMsg) -> Option<Eui64> {
        let known = match msg.src {
            Address::Short(addr) => self.db.as_ref().and_then(|db| db.device_by_nwk(addr)),
            Address::Ieee(ieee) => self.db.as_ref().and_then(|db| db.device(ieee)),
        }
        .cloned();
        let mut src = match msg.src {
            Address::Short(addr) => format!("0x{addr:04x}"),
            Address::Ieee(ieee) => ieee.to_string(),
        };
        if let Some(model) = known.as_ref().and_then(|d| d.model_id.as_deref()) {
            src = format!("{src} ({model})");
        }
        let zcl = match zcl::Frame::parse(&msg.data) {
            Ok(zcl) => zcl,
            Err(err) => {
                tracing::warn!(src, cluster = format!("0x{:04x}", msg.cluster), data = hex(&msg.data), %err, "not a ZCL frame");
                return known.map(|d| d.ieee_addr);
            }
        };
        let from = known.as_ref().map(|d| d.ieee_addr);

        // Answer every copy: a retransmission means our earlier answer was lost.
        if let (Some(reply), Address::Short(dst_addr)) = (zcl.default_response(), msg.src) {
            let req = DataRequest {
                dst_addr,
                dst_endpoint: msg.src_endpoint,
                src_endpoint: msg.dst_endpoint,
                cluster: msg.cluster,
                data: reply.encode(),
            };
            let af = self.af.clone();
            tokio::spawn(async move {
                if let Err(err) = af.send(&req).await {
                    tracing::warn!(dst = format!("0x{dst_addr:04x}"), %err, "default response not delivered");
                }
            });
        }

        let Address::Short(addr) = msg.src else {
            tracing::info!(
                src,
                cluster = format!("0x{:04x}", msg.cluster),
                data = hex(&msg.data),
                "frame from device"
            );
            return from;
        };
        if self
            .seen
            .is_duplicate(addr, msg.cluster, zcl.header.seq, Instant::now())
        {
            tracing::debug!(src, seq = zcl.header.seq, "retransmission dropped");
            return from;
        }
        match zcl.global_command() {
            Some(Ok(command)) => {
                let converted = known.as_ref().and_then(|device| {
                    let def = control::definition(device)?;
                    let fields = convert(def, msg.src_endpoint, msg.cluster, &command)?;
                    Some((device.ieee_addr, def, fields))
                });
                if let Some((ieee, def, fields)) = converted {
                    tracing::debug!(
                        src,
                        endpoint = msg.src_endpoint,
                        ?command,
                        "frame from device"
                    );
                    let mut update = fields.clone();
                    update.insert("linkquality".into(), msg.link_quality.into());
                    let name = self.config.device_name(ieee).unwrap_or("-");
                    let state = show(self.update(ieee, &update));
                    tracing::info!(
                        %ieee,
                        name,
                        model = def.model,
                        changed = %show(&fields),
                        state = %state,
                        "device state"
                    );
                    return from;
                }
                tracing::info!(
                    src,
                    endpoint = msg.src_endpoint,
                    cluster = format!("0x{:04x}", msg.cluster),
                    lqi = msg.link_quality,
                    ?command,
                    "frame from device"
                )
            }
            Some(Err(err)) => {
                tracing::warn!(src, data = hex(&msg.data), %err, "undecodable global command")
            }
            None => tracing::info!(
                src,
                endpoint = msg.src_endpoint,
                cluster = format!("0x{:04x}", msg.cluster),
                lqi = msg.link_quality,
                command = format!("0x{:02x}", zcl.header.command),
                payload = hex(&zcl.payload),
                "cluster command from device"
            ),
        }
        from
    }

    /// Starts tracking devices from the database: routers are checked,
    /// end devices time out.
    fn track_devices(&mut self) {
        for d in self.db.iter().flat_map(|db| db.devices()) {
            let kind = match d.device_type {
                crate::database::DeviceType::Coordinator => continue,
                crate::database::DeviceType::Router => Kind::Active,
                _ => Kind::Passive,
            };
            self.availability.track(d.ieee_addr, kind);
        }
    }

    async fn check_availability(&mut self) {
        let now = Instant::now();
        for ieee in self.availability.expire(now) {
            self.announce(ieee, false).await;
        }
        for ieee in self.availability.due(now) {
            let Some(device) = self.db.as_ref().and_then(|db| db.device(ieee)).cloned() else {
                continue;
            };
            let (zcl, done) = (self.zcl.clone(), self.done.clone());
            tokio::spawn(async move {
                let endpoint = control::default_endpoint(&device);
                let request = devices::Request::Read {
                    cluster: 0x0000,
                    attributes: vec![0x0000],
                };
                // Two tries: a single lost frame should not mark a router offline.
                let mut answered = false;
                for _ in 0..2 {
                    if zcl
                        .execute(device.nwk_addr, endpoint, &request)
                        .await
                        .is_ok()
                    {
                        answered = true;
                        break;
                    }
                }
                let _ = done.send(Done::Check { ieee, answered });
            });
        }
    }

    async fn announce(&self, ieee: Eui64, online: bool) {
        let name = self.topic(ieee);
        if online {
            tracing::info!(%ieee, name, "device online");
        } else {
            tracing::warn!(%ieee, name, "device offline");
        }
        if let Some(web) = &self.web {
            web.set_available(ieee, online);
        }
        self.publish_availability(ieee, online).await;
    }

    async fn publish_availability(&self, ieee: Eui64, online: bool) {
        if let Some(mqtt) = &self.mqtt {
            let state = if online { "online" } else { "offline" };
            let topic = format!("{}/availability", self.topic(ieee));
            mqtt.publish_json(&topic, &json!({"state": state}), true)
                .await;
        }
    }
}

/// Devices get a new network address when they rejoin; frames from them only
/// carry the new one, so it must be saved before they can be recognised.
fn track_address(db: &mut Database, ieee: znp::mt::Eui64, nwk_addr: u16) -> anyhow::Result<()> {
    match db.set_nwk_addr(ieee, nwk_addr) {
        NwkUpdate::UnknownDevice => {
            tracing::info!(%ieee, "announced device is not in the database")
        }
        NwkUpdate::Unchanged => {}
        NwkUpdate::Changed { old } => {
            db.save_if_changed()?;
            tracing::info!(
                %ieee,
                old = format!("0x{old:04x}"),
                new = format!("0x{nwk_addr:04x}"),
                "network address changed, database saved"
            );
        }
    }
    Ok(())
}

pub fn log_indication(indication: Indication) {
    match indication {
        Indication::DeviceAnnounce {
            nwk_addr,
            ieee,
            capabilities,
        } => tracing::info!(
            nwk_addr = format!("0x{nwk_addr:04x}"),
            %ieee,
            router = capabilities.is_router(),
            mains_powered = capabilities.mains_powered(),
            "device announced"
        ),
        Indication::TrustCenterDevice {
            nwk_addr,
            ieee,
            parent,
        } => tracing::info!(
            nwk_addr = format!("0x{nwk_addr:04x}"),
            %ieee,
            parent = format!("0x{parent:04x}"),
            "device joining"
        ),
        Indication::Leave {
            nwk_addr,
            ieee,
            rejoin,
            ..
        } => tracing::info!(
            nwk_addr = format!("0x{nwk_addr:04x}"),
            %ieee,
            rejoin,
            "device left"
        ),
        Indication::PermitJoin { duration: 0 } => tracing::info!("joining closed"),
        Indication::PermitJoin { duration } => {
            tracing::info!(seconds = duration, "joining open")
        }
        Indication::SourceRoute { dst_addr, relays } => {
            tracing::debug!(dst = format!("0x{dst_addr:04x}"), ?relays, "source route")
        }
    }
}

/// State fields from a report or read response, if the definition makes any.
fn convert(def: &Definition, endpoint: u8, cluster: u16, command: &GlobalCommand) -> Option<State> {
    let attributes: Vec<(u16, zcl::types::Value)> = match command {
        GlobalCommand::ReportAttributes(attributes) => attributes.clone(),
        GlobalCommand::ReadAttributesResponse(records) => records
            .iter()
            .filter_map(|r| r.result.clone().ok().map(|v| (r.attribute, v)))
            .collect(),
        _ => return None,
    };
    let fields = def.from_zigbee(endpoint, cluster, &attributes);
    (!fields.is_empty()).then_some(fields)
}

/// Remembers recent (source, cluster, sequence) triples.
#[derive(Default)]
struct Duplicates {
    recent: HashMap<(u16, u16, u8), Instant>,
}

impl Duplicates {
    fn is_duplicate(&mut self, addr: u16, cluster: u16, seq: u8, now: Instant) -> bool {
        self.recent
            .retain(|_, at| now.duration_since(*at) < DUPLICATE_WINDOW);
        self.recent.insert((addr, cluster, seq), now).is_some()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_retransmissions_within_window() {
        let mut seen = Duplicates::default();
        let t0 = Instant::now();
        assert!(!seen.is_duplicate(0x1a2b, 0x0006, 0x0b, t0));
        assert!(seen.is_duplicate(0x1a2b, 0x0006, 0x0b, t0 + Duration::from_millis(800)));
        // Another endpoint's report on another cluster with its own sequence.
        assert!(!seen.is_duplicate(0x1a2b, 0x0008, 0x0b, t0));
        assert!(!seen.is_duplicate(0x1a2b, 0x0006, 0x0c, t0));
        // The sequence number wraps around eventually.
        assert!(!seen.is_duplicate(0x1a2b, 0x0006, 0x0b, t0 + Duration::from_secs(10)));
    }
}
