//! Scene pages: the list, the editor (saved on every change) and the scene
//! buttons on the home page.
//!
//! The editor is one form. Each channel of each device has a row: whether the
//! scene touches it (`inc:<ieee>:<channel>`), on or off (`on:...`) and the
//! brightness (`bri:...`, 1–254). Hidden controls are left to CSS, so the
//! page needs no script of its own.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use devices::State;
use serde_json::{json, Value as Json};

use super::{channels, has_field, percent, DeviceView, NO_ROOM};
use crate::scenes::Scene;

/// Brightness of a channel newly added to a scene, about 70 %.
const DEFAULT_BRIGHTNESS: u64 = 178;

pub struct SceneRow {
    pub key: String,
    pub label: String,
    pub kind: &'static str,
    pub included: bool,
    pub on: bool,
    pub has_level: bool,
    pub brightness: u64,
    pub pct: u64,
}

pub struct SceneGroup {
    pub room: String,
    pub rows: Vec<SceneRow>,
}

pub struct Message {
    pub topic: String,
    pub payload: String,
}

/// What the scene sends; replaced live as the form is saved.
#[derive(Template)]
#[template(path = "scene_summary.html")]
pub struct SceneSummary {
    pub id: u32,
    pub count_text: String,
    pub messages: Vec<Message>,
}

#[derive(Template)]
#[template(path = "scene_editor.html")]
pub struct SceneEditor {
    pub id: u32,
    pub name: String,
    pub groups: Vec<SceneGroup>,
    pub summary: SceneSummary,
}

pub struct ListItem {
    pub id: u32,
    pub name: String,
    pub summary: String,
    pub current: bool,
}

#[derive(Template)]
#[template(path = "scene_list.html")]
pub struct SceneList {
    pub items: Vec<ListItem>,
}

#[derive(Template)]
#[template(path = "scene_chips.html")]
pub struct SceneChips {
    pub scenes: Vec<(u32, String)>,
}

#[derive(Template)]
#[template(path = "scenes.html")]
pub struct ScenesPage {
    pub active: &'static str,
    pub list: SceneList,
    pub editor: Option<SceneEditor>,
}

/// "1 urządzenie", "3 urządzenia", "5 urządzeń".
pub fn devices_text(n: usize) -> String {
    let word = match n {
        1 => "urządzenie",
        n if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) => "urządzenia",
        _ => "urządzeń",
    };
    format!("{n} {word}")
}

pub fn list(scenes: &[Scene], current: Option<u32>) -> SceneList {
    SceneList {
        items: scenes
            .iter()
            .map(|s| ListItem {
                id: s.id,
                name: s.name.clone(),
                summary: match s.devices.len() {
                    0 => "Pusta".into(),
                    n => devices_text(n),
                },
                current: Some(s.id) == current,
            })
            .collect(),
    }
}

pub fn chips(scenes: &[Scene]) -> SceneChips {
    SceneChips {
        scenes: scenes.iter().map(|s| (s.id, s.name.clone())).collect(),
    }
}

pub fn summary(scene: &Scene, devices: &[DeviceView]) -> SceneSummary {
    let n = scene.devices.len();
    let messages = scene
        .devices
        .iter()
        .map(|(ieee, fields)| Message {
            topic: format!(
                "{}/set",
                devices
                    .iter()
                    .find(|d| d.ieee.to_string() == *ieee)
                    .map_or(ieee.as_str(), |d| d.name.as_str())
            ),
            payload: Json::Object(fields.clone()).to_string(),
        })
        .collect();
    SceneSummary {
        id: scene.id,
        count_text: format!("W scenie: {}", devices_text(n)),
        messages,
    }
}

fn row_key(d: &DeviceView, channel: &str) -> String {
    format!("{}:{channel}", d.ieee)
}

pub fn editor(scene: &Scene, devices: &[DeviceView]) -> SceneEditor {
    let mut rooms: BTreeMap<String, Vec<SceneRow>> = BTreeMap::new();
    for d in devices.iter().filter(|d| d.def.is_some()) {
        let fields = scene.devices.get(&d.ieee.to_string());
        for ch in channels(d) {
            let state_field = format!("state{}", ch.suffix);
            if !has_field(d, &state_field) {
                continue;
            }
            let brightness_field = format!("brightness{}", ch.suffix);
            let has_level = has_field(d, &brightness_field);
            let state = fields
                .and_then(|f| f.get(&state_field))
                .and_then(Json::as_str);
            let brightness = fields
                .and_then(|f| f.get(&brightness_field))
                .and_then(Json::as_u64)
                .unwrap_or(DEFAULT_BRIGHTNESS)
                .clamp(1, 254);
            rooms
                .entry(d.room.clone().unwrap_or_else(|| NO_ROOM.into()))
                .or_default()
                .push(SceneRow {
                    key: row_key(d, ch.key),
                    label: ch.label,
                    kind: if has_level {
                        "Ściemniacz"
                    } else {
                        "Włącznik"
                    },
                    included: state.is_some(),
                    on: state != Some("OFF"),
                    has_level,
                    brightness,
                    pct: percent(brightness),
                });
        }
    }
    let mut groups: Vec<SceneGroup> = rooms
        .into_iter()
        .map(|(room, rows)| SceneGroup { room, rows })
        .collect();
    groups.sort_by_key(|g| g.room == NO_ROOM);
    SceneEditor {
        id: scene.id,
        name: scene.name.clone(),
        groups,
        summary: summary(scene, devices),
    }
}

/// The scene the editor's form describes. Devices the page does not show
/// (removed from the database, say) keep what the scene had for them.
pub fn from_form(old: &Scene, form: &HashMap<String, String>, devices: &[DeviceView]) -> Scene {
    let mut scene = Scene {
        id: old.id,
        name: form
            .get("name")
            .cloned()
            .unwrap_or_else(|| old.name.clone()),
        devices: old.devices.clone(),
    };
    for d in devices.iter().filter(|d| d.def.is_some()) {
        let mut fields = State::new();
        for ch in channels(d) {
            let state_field = format!("state{}", ch.suffix);
            let key = row_key(d, ch.key);
            if !has_field(d, &state_field) || !form.contains_key(&format!("inc:{key}")) {
                continue;
            }
            let on = form.contains_key(&format!("on:{key}"));
            fields.insert(state_field, json!(if on { "ON" } else { "OFF" }));
            let brightness_field = format!("brightness{}", ch.suffix);
            if on && has_field(d, &brightness_field) {
                let brightness = form
                    .get(&format!("bri:{key}"))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(DEFAULT_BRIGHTNESS)
                    .clamp(1, 254);
                fields.insert(brightness_field, json!(brightness));
            }
        }
        let ieee = d.ieee.to_string();
        if fields.is_empty() {
            scene.devices.remove(&ieee);
        } else {
            scene.devices.insert(ieee, fields);
        }
    }
    scene
}
