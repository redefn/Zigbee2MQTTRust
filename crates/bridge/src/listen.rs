//! `--listen`: logs decoded device frames, answers the Default Responses
//! devices ask for, drops their retransmissions, and with a database
//! interviews devices that join.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::bail;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::Instant;
use znp::af::{Address, Af, DataRequest, IncomingMsg};
use znp::zdo::Indication;

use devices::{Definition, State};
use serde_json::Value as Json;
use zcl::global::GlobalCommand;
use znp::mt::Eui64;

use crate::control;
use crate::database::{Database, Device, NwkUpdate};
use crate::interview::Interviewer;
use znp::{Client, FrameType};

/// A frame with the same source, cluster and ZCL sequence number within this
/// window is a retransmission. Tuya devices repeat every 200 ms for about a second.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(3);

/// With a database, announced address changes of known devices are saved to
/// it, and devices that join and are not in it yet are interviewed and added.
/// `coordinator` is the adapter's IEEE address, the target of binds.
pub async fn listen(
    client: &Client,
    mut db: Option<Database>,
    coordinator: Eui64,
) -> anyhow::Result<()> {
    tracing::info!("listening for device frames, Ctrl-C to stop");
    let af = Af::new(client.clone());
    let interviewer = Interviewer::new(client, coordinator);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(Eui64, anyhow::Result<Device>)>();
    let mut interviewing = HashSet::new();
    let mut seen = Duplicates::default();
    let mut states = HashMap::new();
    let mut events = client.subscribe();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        let frame = tokio::select! {
            result = &mut ctrl_c => {
                result?;
                tracing::info!("stopping");
                return Ok(());
            }
            Some((ieee, result)) = done_rx.recv() => {
                interviewing.remove(&ieee);
                match (result, db.as_mut()) {
                    (Ok(device), Some(db)) => {
                        let id = db.upsert(device);
                        db.save_if_changed()?;
                        tracing::info!(%ieee, id, "device added to the database");
                    }
                    (Ok(_), None) => {}
                    (Err(err), _) => tracing::warn!(
                        %ieee,
                        "interview failed: {err:#}; it is retried when the device announces itself again"
                    ),
                }
                continue;
            }
            frame = events.recv() => match frame {
                Ok(frame) => frame,
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "frames dropped, the log could not keep up");
                    continue;
                }
                Err(RecvError::Closed) => bail!("connection to the coordinator closed"),
            },
        };
        match Indication::parse(&frame) {
            Some(Ok(indication)) => {
                if let (Some(db), Indication::DeviceAnnounce { nwk_addr, ieee, .. }) =
                    (db.as_mut(), &indication)
                {
                    track_address(db, *ieee, *nwk_addr)?;
                }
                if let (
                    Some(db),
                    Indication::DeviceAnnounce { nwk_addr, ieee, .. }
                    | Indication::TrustCenterDevice { nwk_addr, ieee, .. },
                ) = (db.as_ref(), &indication)
                {
                    let known = db.device(*ieee).is_some_and(|d| d.interview_completed);
                    if !known && interviewing.insert(*ieee) {
                        tracing::info!(%ieee, "new device, interviewing");
                        let (interviewer, done, nwk_addr, ieee) =
                            (interviewer.clone(), done_tx.clone(), *nwk_addr, *ieee);
                        tokio::spawn(async move {
                            let _ = done.send((ieee, interviewer.join(nwk_addr, ieee).await));
                        });
                    }
                }
                log_indication(indication);
                continue;
            }
            Some(Err(err)) => {
                tracing::warn!(%err, "unparseable ZDO indication");
                continue;
            }
            None => {}
        }
        match IncomingMsg::parse(&frame) {
            Some(Ok(msg)) => handle(&af, &mut seen, &mut states, db.as_ref(), msg),
            Some(Err(err)) => tracing::warn!(%err, "unparseable AF frame"),
            None if frame.frame_type == FrameType::Areq => tracing::debug!(
                subsystem = ?frame.subsystem,
                command = format!("0x{:02x}", frame.command),
                data = hex(&frame.data),
                "coordinator event"
            ),
            None => {}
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

fn handle(
    af: &Af,
    seen: &mut Duplicates,
    states: &mut HashMap<Eui64, State>,
    db: Option<&Database>,
    msg: IncomingMsg,
) {
    let (mut src, known) = match msg.src {
        Address::Short(addr) => (
            format!("0x{addr:04x}"),
            db.and_then(|db| db.device_by_nwk(addr)),
        ),
        Address::Ieee(ieee) => (ieee.to_string(), db.and_then(|db| db.device(ieee))),
    };
    if let Some(model) = known.and_then(|d| d.model_id.as_deref()) {
        src = format!("{src} ({model})");
    }
    let zcl = match zcl::Frame::parse(&msg.data) {
        Ok(zcl) => zcl,
        Err(err) => {
            tracing::warn!(src, cluster = format!("0x{:04x}", msg.cluster), data = hex(&msg.data), %err, "not a ZCL frame");
            return;
        }
    };

    // Answer every copy: a retransmission means our earlier answer was lost.
    if let (Some(reply), Address::Short(dst_addr)) = (zcl.default_response(), msg.src) {
        let req = DataRequest {
            dst_addr,
            dst_endpoint: msg.src_endpoint,
            src_endpoint: msg.dst_endpoint,
            cluster: msg.cluster,
            data: reply.encode(),
        };
        let af = af.clone();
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
        return;
    };
    if seen.is_duplicate(addr, msg.cluster, zcl.header.seq, Instant::now()) {
        tracing::debug!(src, seq = zcl.header.seq, "retransmission dropped");
        return;
    }
    match zcl.global_command() {
        Some(Ok(command)) => {
            let converted = known.and_then(|device| {
                let def = control::definition(device)?;
                let fields = convert(def, msg.src_endpoint, msg.cluster, &command)?;
                Some((device, def, fields))
            });
            if let Some((device, def, fields)) = converted {
                tracing::debug!(
                    src,
                    endpoint = msg.src_endpoint,
                    ?command,
                    "frame from device"
                );
                // The whole state is logged with the frame's link quality.
                let state = states.entry(device.ieee_addr).or_default();
                state.extend(fields.clone());
                state.insert("linkquality".into(), msg.link_quality.into());
                tracing::info!(
                    ieee = %device.ieee_addr,
                    model = def.model,
                    changed = %Json::Object(fields),
                    state = %Json::Object(state.clone()),
                    "device state"
                );
                return;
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
