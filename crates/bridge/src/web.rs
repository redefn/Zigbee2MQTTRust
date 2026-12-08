//! Web interface (`[web]` in the configuration): server-rendered HTML with
//! htmx, live updates over Server-Sent Events.
//!
//! The bridge loop owns the state; it hands this module a [`DeviceView`] per
//! device and calls [`Shared::set_state`] after changes. Pages send commands
//! back as the same [`Request`]s MQTT produces, so both behave alike. Every
//! change is pushed to open pages as HTML fragments whose top-level elements
//! replace the elements with the same id (`static/app.js`).

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use askama::Template;
use axum::extract::{Form, Path, State as Ax};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use devices::{Definition, State};
use serde_json::{json, Value as Json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use znp::mt::Eui64;

use crate::mqtt::Request;

/// How long the "add device" button opens joining.
const PERMIT_JOIN_SECONDS: u64 = 120;
/// Room for devices without one in the configuration.
const NO_ROOM: &str = "Bez pomieszczenia";

/// What the page shows of one device.
#[derive(Debug, Clone)]
pub struct DeviceView {
    pub ieee: Eui64,
    pub name: String,
    pub room: Option<String>,
    pub def: Option<&'static Definition>,
    pub model_id: Option<String>,
    /// Channel labels from the configuration.
    pub labels: BTreeMap<String, String>,
    pub state: State,
    pub available: Option<bool>,
    pub last_seen: Option<tokio::time::Instant>,
}

#[derive(Debug, Clone)]
enum Change {
    Device(Eui64),
    Error(String),
    /// A network map scan started or finished.
    Network,
    /// The device list changed: pages load again.
    Reload,
}

pub struct Shared {
    devices: RwLock<Vec<DeviceView>>,
    network: RwLock<network::Network>,
    changes: broadcast::Sender<Change>,
    requests: mpsc::Sender<Request>,
}

impl Shared {
    pub fn new(requests: mpsc::Sender<Request>) -> Arc<Self> {
        Arc::new(Self {
            devices: RwLock::new(vec![]),
            network: Default::default(),
            changes: broadcast::channel(64).0,
            requests,
        })
    }

    pub fn set_devices(&self, devices: Vec<DeviceView>) {
        *self.devices.write().unwrap() = devices;
        let _ = self.changes.send(Change::Reload);
    }

    pub fn set_state(&self, ieee: Eui64, state: &State) {
        let mut devices = self.devices.write().unwrap();
        if let Some(d) = devices.iter_mut().find(|d| d.ieee == ieee) {
            d.state = state.clone();
            let _ = self.changes.send(Change::Device(ieee));
        }
    }

    pub fn set_available(&self, ieee: Eui64, online: bool) {
        let mut devices = self.devices.write().unwrap();
        if let Some(d) = devices.iter_mut().find(|d| d.ieee == ieee) {
            d.available = Some(online);
            let _ = self.changes.send(Change::Device(ieee));
        }
    }

    /// Records a frame from the device; shown when the page is next drawn.
    pub fn seen(&self, ieee: Eui64, at: tokio::time::Instant) {
        let mut devices = self.devices.write().unwrap();
        if let Some(d) = devices.iter_mut().find(|d| d.ieee == ieee) {
            d.last_seen = Some(at);
        }
    }

    pub fn set_scanning(&self) {
        self.network.write().unwrap().scanning = true;
        let _ = self.changes.send(Change::Network);
    }

    /// The last scan's result, kept in memory only.
    pub fn set_network_map(&self, map: crate::network_map::NetworkMap) {
        *self.network.write().unwrap() = network::Network {
            map: Some((map, tokio::time::Instant::now())),
            scanning: false,
        };
        let _ = self.changes.send(Change::Network);
    }

    pub fn error(&self, text: String) {
        let _ = self.changes.send(Change::Error(text));
    }
}

/// Binds `listen` and serves in the background.
pub async fn serve(listen: SocketAddr, shared: Arc<Shared>) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("web interface: binding {listen}"))?;
    tracing::info!(%listen, "web interface listening");
    let app = Router::new()
        .route("/", get(home))
        .route("/sheet/{ieee}/{channel}", get(sheet))
        .route("/set/{ieee}", post(set))
        .route("/room-off", post(room_off))
        .route("/permit-join", post(permit_join))
        .route("/network", get(network_page))
        .route("/network/scan", post(network_scan))
        .route("/events", get(events))
        .route("/static/{file}", get(asset))
        .with_state(shared);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(%err, "web interface stopped");
        }
    });
    Ok(())
}

// ---- views -----------------------------------------------------------------

/// A channel of a device: `l1` on multi-channel devices, `main` otherwise.
struct Channel {
    key: &'static str,
    suffix: String,
    label: String,
}

fn channels(d: &DeviceView) -> Vec<Channel> {
    let multi = d.def.is_some_and(|def| !def.endpoints.is_empty());
    if !multi {
        return vec![Channel {
            key: "main",
            suffix: String::new(),
            label: d.name.clone(),
        }];
    }
    d.def
        .unwrap()
        .endpoints
        .iter()
        .map(|(name, _)| Channel {
            key: name,
            suffix: format!("_{name}"),
            label: d
                .labels
                .get(*name)
                .cloned()
                .unwrap_or_else(|| format!("{} · {name}", d.name)),
        })
        .collect()
}

fn has_field(d: &DeviceView, field: &str) -> bool {
    d.def
        .is_some_and(|def| def.fields().iter().any(|(f, _)| f == field))
}

fn on_off(d: &DeviceView, field: &str) -> Option<bool> {
    match d.state.get(field).and_then(Json::as_str) {
        Some("ON") => Some(true),
        Some("OFF") => Some(false),
        _ => None,
    }
}

fn percent(brightness: u64) -> u64 {
    (brightness.min(254) * 100 + 127) / 254
}

#[derive(Template)]
#[template(path = "tile.html")]
struct Tile {
    id: String,
    ieee: String,
    channel: &'static str,
    label: String,
    toggle_field: Option<String>,
    on: Option<bool>,
    big: String,
    state_text: String,
    offline: bool,
}

fn tiles(d: &DeviceView) -> Vec<Tile> {
    channels(d)
        .into_iter()
        .map(|ch| {
            let state_field = format!("state{}", ch.suffix);
            let toggle_field = has_field(d, &state_field).then_some(state_field.clone());
            let on = on_off(d, &state_field);
            let pct = d
                .state
                .get(&format!("brightness{}", ch.suffix))
                .and_then(Json::as_u64)
                .map(percent);
            let offline = d.available == Some(false);
            let (big, state_text) = match (d.def, on, pct) {
                _ if offline => (String::new(), "Niedostępne".into()),
                (None, _, _) => (
                    String::new(),
                    format!("Nieobsługiwane · {}", d.model_id.as_deref().unwrap_or("?")),
                ),
                (_, Some(true), Some(p)) => (format!("{p}%"), format!("Włączone · {p}%")),
                (_, Some(true), None) => (String::new(), "Włączone".into()),
                (_, Some(false), _) => (String::new(), "Wyłączone".into()),
                (_, None, _) => (String::new(), "Brak danych".into()),
            };
            Tile {
                id: format!("tile-{}-{}", d.ieee, ch.key),
                ieee: d.ieee.to_string(),
                channel: ch.key,
                label: ch.label,
                toggle_field,
                on,
                big,
                state_text,
                offline,
            }
        })
        .collect()
}

struct Setting {
    field: String,
    label: &'static str,
    value: String,
    /// (value, label); empty for a number input.
    options: Vec<(String, String)>,
}

#[derive(Template)]
#[template(path = "sheet_body.html")]
struct SheetBody {
    id: String,
    ieee: String,
    label: String,
    state_field: Option<String>,
    on: Option<bool>,
    brightness_field: Option<String>,
    brightness: u64,
    pct: u64,
    presets: Vec<(u64, u64)>,
    settings: Vec<Setting>,
    linkquality: Option<u64>,
}

fn sheet_body(d: &DeviceView, ch: &Channel) -> SheetBody {
    let field = |name: &str| {
        let f = format!("{name}{}", ch.suffix);
        has_field(d, &f).then_some(f)
    };
    let value = |f: &str| match d.state.get(f) {
        Some(Json::String(s)) => s.clone(),
        Some(Json::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let state_field = field("state");
    let brightness_field = field("brightness");
    let brightness = brightness_field
        .as_ref()
        .and_then(|f| d.state.get(f))
        .and_then(Json::as_u64)
        .unwrap_or(254);
    let mut settings = Vec::new();
    for (name, label) in [
        ("min_brightness", "Minimalna jasność"),
        ("max_brightness", "Maksymalna jasność"),
    ] {
        if let Some(f) = field(name) {
            settings.push(Setting {
                value: value(&f),
                field: f,
                label,
                options: vec![],
            });
        }
    }
    if let Some(f) = field("power_on_behavior") {
        settings.push(Setting {
            value: value(&f),
            field: f,
            label: "Po zaniku zasilania",
            options: [
                ("off", "Wyłączone"),
                ("on", "Włączone"),
                ("previous", "Jak przed zanikiem"),
            ]
            .map(|(v, l)| (v.to_string(), l.to_string()))
            .to_vec(),
        });
    }
    SheetBody {
        id: format!("sheet-{}-{}", d.ieee, ch.key),
        ieee: d.ieee.to_string(),
        label: ch.label.clone(),
        on: state_field.as_deref().and_then(|f| on_off(d, f)),
        state_field,
        brightness_field,
        brightness,
        pct: percent(brightness),
        presets: [25, 50, 75, 100]
            .map(|p| (p, (p * 254 + 50) / 100))
            .to_vec(),
        settings,
        linkquality: d.state.get("linkquality").and_then(Json::as_u64),
    }
}

#[derive(Template)]
#[template(path = "sheet.html")]
struct Sheet {
    body: SheetBody,
    subtitle: String,
    device_name: String,
    model: String,
    ieee: String,
    availability: String,
}

#[derive(Template)]
#[template(path = "summary.html")]
struct Summary {
    text: String,
}

/// "1 światło włączone", "3 światła włączone", "5 świateł włączonych".
fn summary(devices: &[DeviceView]) -> Summary {
    let tiles: Vec<Tile> = devices.iter().flat_map(tiles).collect();
    let lights = tiles.iter().filter(|t| t.toggle_field.is_some()).count();
    let on = tiles.iter().filter(|t| t.on == Some(true)).count();
    let text = match (lights, on) {
        (0, _) => format!("{} urządzeń", devices.len()),
        (_, 0) => "Wszystkie światła wyłączone".into(),
        (_, 1) => "1 światło włączone".into(),
        (_, n) if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) => {
            format!("{n} światła włączone")
        }
        (_, n) => format!("{n} świateł włączonych"),
    };
    Summary { text }
}

struct Section {
    name: String,
    any_on: bool,
    tiles: Vec<Tile>,
}

#[derive(Template)]
#[template(path = "home.html")]
struct Home {
    title: &'static str,
    summary: Summary,
    sections: Vec<Section>,
}

#[derive(Template)]
#[template(path = "permit_join.html")]
struct PermitJoin {
    minutes: u64,
}

#[derive(Template)]
#[template(path = "toast.html")]
struct Toast {
    text: String,
}

// ---- handlers --------------------------------------------------------------

fn render(t: &impl Template) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(%err, "template");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn home(Ax(shared): Ax<Arc<Shared>>) -> Response {
    let devices = shared.devices.read().unwrap().clone();
    let mut rooms: BTreeMap<String, Vec<Tile>> = BTreeMap::new();
    for d in &devices {
        let room = d.room.clone().unwrap_or_else(|| NO_ROOM.into());
        rooms.entry(room).or_default().extend(tiles(d));
    }
    let mut sections: Vec<Section> = rooms
        .into_iter()
        .map(|(name, tiles)| Section {
            any_on: tiles.iter().any(|t| t.on == Some(true)),
            name,
            tiles,
        })
        .collect();
    // Devices without a room go last.
    sections.sort_by_key(|s| s.name == NO_ROOM);
    render(&Home {
        title: "Mój dom",
        summary: summary(&devices),
        sections,
    })
}

async fn sheet(
    Ax(shared): Ax<Arc<Shared>>,
    Path((ieee, channel)): Path<(String, String)>,
) -> Response {
    let devices = shared.devices.read().unwrap();
    let Some(d) = devices.iter().find(|d| d.ieee.to_string() == ieee) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(ch) = channels(d).into_iter().find(|c| c.key == channel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let model = match d.def {
        Some(def) => format!("{} {} ({})", def.vendor, def.description, def.model),
        None => d.model_id.clone().unwrap_or_else(|| "nieznany".into()),
    };
    render(&Sheet {
        body: sheet_body(d, &ch),
        subtitle: d.room.clone().unwrap_or_else(|| NO_ROOM.into()),
        device_name: d.name.clone(),
        availability: availability_text(d),
        model,
        ieee: d.ieee.to_string(),
    })
}

/// "Dostępne · teraz", "Niedostępne · 12 min temu", "Nieznana".
fn availability_text(d: &DeviceView) -> String {
    let state = match d.available {
        Some(true) => "Dostępne",
        Some(false) => "Niedostępne",
        None => "Nieznana",
    };
    match d.last_seen {
        Some(at) => format!("{state} · {}", crate::availability::ago(at.elapsed())),
        None => state.into(),
    }
}

/// Form values become JSON: integers as numbers, the rest as strings.
fn message(form: HashMap<String, String>) -> Json {
    let fields: serde_json::Map<String, Json> = form
        .into_iter()
        .map(|(k, v)| {
            let value = v.parse::<i64>().map(Json::from).unwrap_or(Json::String(v));
            (k, value)
        })
        .collect();
    Json::Object(fields)
}

async fn send(shared: &Shared, request: Request) -> StatusCode {
    match shared.requests.send(request).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn set(
    Ax(shared): Ax<Arc<Shared>>,
    Path(ieee): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> StatusCode {
    let payload = message(form).to_string().into_bytes();
    send(
        &shared,
        Request::Set {
            device: ieee,
            payload,
        },
    )
    .await
}

/// Turns off every channel that is on in a room.
async fn room_off(
    Ax(shared): Ax<Arc<Shared>>,
    Form(form): Form<HashMap<String, String>>,
) -> StatusCode {
    let room = form.get("room").map(String::as_str).unwrap_or_default();
    let requests: Vec<Request> = {
        let devices = shared.devices.read().unwrap();
        devices
            .iter()
            .filter(|d| d.room.as_deref().unwrap_or(NO_ROOM) == room)
            .filter_map(|d| {
                let off: serde_json::Map<String, Json> = channels(d)
                    .iter()
                    .map(|ch| format!("state{}", ch.suffix))
                    .filter(|f| on_off(d, f) == Some(true))
                    .map(|f| (f, json!("OFF")))
                    .collect();
                (!off.is_empty()).then(|| Request::Set {
                    device: d.ieee.to_string(),
                    payload: Json::Object(off).to_string().into_bytes(),
                })
            })
            .collect()
    };
    for request in requests {
        if send(&shared, request).await != StatusCode::NO_CONTENT {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
    }
    StatusCode::NO_CONTENT
}

async fn permit_join(Ax(shared): Ax<Arc<Shared>>) -> Response {
    let payload = json!({"time": PERMIT_JOIN_SECONDS})
        .to_string()
        .into_bytes();
    let request = Request::Bridge {
        name: "permit_join".into(),
        payload,
    };
    match send(&shared, request).await {
        StatusCode::NO_CONTENT => render(&PermitJoin {
            minutes: PERMIT_JOIN_SECONDS / 60,
        }),
        status => status.into_response(),
    }
}

async fn network_page(Ax(shared): Ax<Arc<Shared>>) -> Response {
    let body = network::body(&shared.network.read().unwrap());
    render(&network::NetworkPage { body })
}

/// The result reaches open pages over Server-Sent Events.
async fn network_scan(Ax(shared): Ax<Arc<Shared>>) -> StatusCode {
    let request = Request::Bridge {
        name: "networkmap".into(),
        payload: b"{}".to_vec(),
    };
    send(&shared, request).await
}

/// The fragments that change with a device's state: its tiles, its open
/// sheets and the summary.
fn device_fragments(shared: &Shared, ieee: Eui64) -> Option<String> {
    let devices = shared.devices.read().unwrap();
    let d = devices.iter().find(|d| d.ieee == ieee)?;
    let mut html = summary(&devices).render().ok()?;
    for tile in tiles(d) {
        html.push_str(&tile.render().ok()?);
    }
    for ch in channels(d) {
        html.push_str(&sheet_body(d, &ch).render().ok()?);
    }
    Some(html)
}

async fn events(Ax(shared): Ax<Arc<Shared>>) -> impl IntoResponse {
    let rx = shared.changes.subscribe();
    let stream = futures::stream::unfold((rx, shared), |(mut rx, shared)| async move {
        loop {
            let event = match rx.recv().await {
                Ok(Change::Device(ieee)) => match device_fragments(&shared, ieee) {
                    Some(html) => Event::default().event("update").data(html),
                    None => continue,
                },
                Ok(Change::Network) => {
                    let body = network::body(&shared.network.read().unwrap());
                    match body.render() {
                        Ok(html) => Event::default().event("update").data(html),
                        Err(_) => continue,
                    }
                }
                Ok(Change::Error(text)) => {
                    let html = Toast { text }.render().unwrap_or_default();
                    Event::default().event("update").data(html)
                }
                // Missed changes: the page starts over.
                Ok(Change::Reload) | Err(RecvError::Lagged(_)) => {
                    Event::default().event("reload").data("")
                }
                Err(RecvError::Closed) => return None,
            };
            return Some((Ok::<_, Infallible>(event), (rx, shared)));
        }
    });
    // Reverse proxies (nginx and others) would otherwise hold events back.
    (
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    )
}

async fn asset(Path(file): Path<String>) -> Response {
    let (body, kind): (&'static str, &str) = match file.as_str() {
        "htmx.min.js" => (include_str!("../static/htmx.min.js"), "text/javascript"),
        "app.js" => (include_str!("../static/app.js"), "text/javascript"),
        "app.css" => (include_str!("../static/app.css"), "text/css"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

mod network;
#[cfg(test)]
mod tests;
