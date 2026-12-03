//! Converters, each a port of the zigbee-herdsman-converters one it is named
//! after (`fz.*`/`tz.*` in `src/converters`, `tuya.fz.*`/`tuya.tz.*` in
//! `src/lib/tuya.ts`). Quirks are kept, since Zigbee2MQTT users see them:
//! TS110E reports brightness on a 0–255 scale but is set on 0–254, and its
//! `min_brightness`/`max_brightness` reports carry no endpoint name.
//!
//! One deliberate difference, found on a `_TZ3210_pagajpog`: it accepts
//! `moveToLevelTuya` on a channel that is off but ignores it, so setting a
//! brightness on an off channel sends On first (see `ts110e_onoff_brightness`).

use serde_json::{json, Value as Json};
use zcl::clusters::{level_control, on_off};
use zcl::types::Value;

use crate::{js_number, map_number_range, to_number, Definition, Meta, Plan, Request, State};

/// Tuya's switch type and light type attribute on Level Control (0xFC02).
const TUYA_SWITCH_TYPE: u16 = 0xFC02;
/// Tuya's power-on behaviour attribute on On/Off (`moesStartUpOnOff`).
const TUYA_POWER_ON: u16 = on_off::attr::TUYA_POWER_ON_STATE;
/// On/Off `onWithTimedOff`.
const ON_WITH_TIMED_OFF: u8 = 0x42;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fz {
    /// `fz.on_off`.
    OnOff,
    /// `tuya.fz.TS110E`.
    Ts110e,
    /// `tuya.fz.TS110E_switch_type`.
    Ts110eSwitchType,
    /// `tuya.fz.power_on_behavior_1`.
    PowerOnBehavior1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tz {
    /// `tuya.tz.TS110E_onoff_brightness`, which falls back to `tz.on_off`.
    Ts110eOnOffBrightness,
    /// `tuya.tz.TS110E_options`.
    Ts110eOptions,
    /// `tuya.tz.power_on_behavior_1`.
    PowerOnBehavior1,
}

fn attr(attributes: &[(u16, Value)], id: u16) -> Option<f64> {
    attributes
        .iter()
        .find(|(a, _)| *a == id)
        .and_then(|(_, v)| v.as_i64())
        .map(|v| v as f64)
}

impl Fz {
    pub(crate) fn convert(
        self,
        def: &Definition,
        endpoint: u8,
        cluster: u16,
        attributes: &[(u16, Value)],
    ) -> State {
        let mut out = State::new();
        match self {
            Fz::OnOff if cluster == on_off::ID => {
                if let Some(v) = attr(attributes, on_off::attr::ON_OFF) {
                    let state = if v == 1.0 { "ON" } else { "OFF" };
                    out.insert(def.postfix("state", endpoint), json!(state));
                }
            }
            Fz::Ts110e if cluster == level_control::ID => {
                if let Some(v) = attr(attributes, level_control::attr::TUYA_MIN_LEVEL) {
                    out.insert(
                        "min_brightness".into(),
                        js_number(map_number_range(v, 0.0, 1000.0, 1.0, 255.0)),
                    );
                }
                if let Some(v) = attr(attributes, level_control::attr::TUYA_MAX_LEVEL) {
                    out.insert(
                        "max_brightness".into(),
                        js_number(map_number_range(v, 0.0, 1000.0, 1.0, 255.0)),
                    );
                }
                if let Some(v) = attr(attributes, level_control::attr::TUYA_LEVEL) {
                    out.insert(
                        def.postfix("brightness", endpoint),
                        js_number(map_number_range(v, 0.0, 1000.0, 0.0, 255.0)),
                    );
                }
            }
            Fz::Ts110eSwitchType if cluster == level_control::ID => {
                let name = attr(attributes, TUYA_SWITCH_TYPE).and_then(|v| match v as i64 {
                    0 => Some("momentary"),
                    1 => Some("toggle"),
                    2 => Some("state"),
                    _ => None,
                });
                if let Some(name) = name {
                    out.insert(def.postfix("switch_type", endpoint), json!(name));
                }
            }
            Fz::PowerOnBehavior1 if cluster == on_off::ID => {
                let name = attr(attributes, TUYA_POWER_ON).and_then(|v| match v as i64 {
                    0 => Some("off"),
                    1 => Some("on"),
                    2 => Some("previous"),
                    _ => None,
                });
                if let Some(name) = name {
                    out.insert(def.postfix("power_on_behavior", endpoint), json!(name));
                }
            }
            _ => {}
        }
        out
    }
}

impl Tz {
    pub fn keys(self) -> &'static [&'static str] {
        match self {
            Tz::Ts110eOnOffBrightness => &["state", "brightness"],
            Tz::Ts110eOptions => &[
                "min_brightness",
                "max_brightness",
                "light_type",
                "switch_type",
            ],
            Tz::PowerOnBehavior1 => &["power_on_behavior", "power_outage_memory"],
        }
    }

    pub(crate) fn convert_set(self, key: &str, value: &Json, meta: &Meta) -> Result<Plan, String> {
        match self {
            Tz::Ts110eOnOffBrightness => ts110e_onoff_brightness(key, meta),
            Tz::Ts110eOptions => ts110e_options(key, value),
            Tz::PowerOnBehavior1 => {
                let lookup: &[(&str, u8)] = if key == "power_on_behavior" {
                    &[("off", 0), ("on", 1), ("previous", 2)]
                } else {
                    &[("off", 0), ("on", 1), ("restore", 2)]
                };
                let v = get_from_lookup(value, lookup)?;
                Ok(Plan {
                    requests: vec![Request::Write {
                        cluster: on_off::ID,
                        attributes: vec![(TUYA_POWER_ON, Value::Enum8(v))],
                    }],
                    state: State::from_iter([(key.to_string(), value.clone())]),
                })
            }
        }
    }

    pub(crate) fn convert_get(self, key: &str, _meta: &Meta) -> Result<Plan, String> {
        let read = |cluster, attribute| Plan {
            requests: vec![Request::Read {
                cluster,
                attributes: vec![attribute],
            }],
            state: State::new(),
        };
        Ok(match (self, key) {
            (Tz::Ts110eOnOffBrightness, "state") => read(on_off::ID, on_off::attr::ON_OFF),
            (Tz::Ts110eOnOffBrightness, "brightness") => {
                read(level_control::ID, level_control::attr::TUYA_LEVEL)
            }
            (Tz::Ts110eOptions, "min_brightness") => {
                read(level_control::ID, level_control::attr::TUYA_MIN_LEVEL)
            }
            (Tz::Ts110eOptions, "max_brightness") => {
                read(level_control::ID, level_control::attr::TUYA_MAX_LEVEL)
            }
            (Tz::Ts110eOptions, _) => read(level_control::ID, TUYA_SWITCH_TYPE),
            (Tz::PowerOnBehavior1, _) => read(on_off::ID, TUYA_POWER_ON),
            (Tz::Ts110eOnOffBrightness, _) => Plan::default(),
        })
    }
}

/// `tuya.tz.TS110E_onoff_brightness`.
fn ts110e_onoff_brightness(key: &str, meta: &Meta) -> Result<Plan, String> {
    let message = meta.message;
    let state = meta.state;
    let msg_state = message.get("state").filter(|v| !v.is_null());
    let msg_brightness = message.get("brightness").filter(|v| !v.is_null());
    if msg_state == Some(&json!("OFF")) || (msg_state.is_some() && msg_brightness.is_none()) {
        return on_off_set(key, meta);
    }
    let Some(brightness_value) = msg_brightness else {
        return Ok(Plan::default());
    };
    // Per-endpoint keys once the state has any; `entity.ID` is the endpoint id.
    let brightness_key = if state.keys().any(|k| k.starts_with("brightness_l")) {
        format!("brightness_l{}", meta.endpoint)
    } else {
        "brightness".to_string()
    };
    let state_key = if state.keys().any(|k| k.starts_with("state_l")) {
        format!("state_l{}", meta.endpoint)
    } else {
        "state".to_string()
    };
    let brightness = to_number(Some(brightness_value), "brightness")?;
    // Throws when the current brightness is unknown, as upstream does.
    let current = to_number(state.get(&brightness_key), "brightness")?;
    let unchanged = (map_number_range(brightness, 0.0, 254.0, 0.0, 254.0) - current).abs() <= 1.0;
    let turn_on = Request::Command {
        cluster: on_off::ID,
        command: on_off::cmd::ON,
        payload: vec![],
    };
    let off = state.get(&state_key) == Some(&json!("OFF"));
    let requests = if off && unchanged {
        // moveToLevelTuya to the current level does not turn the light on.
        vec![turn_on]
    } else {
        let level = map_number_range(brightness, 0.0, 254.0, 0.0, 1000.0);
        let level = u16::try_from(level as i64)
            .map_err(|_| format!("brightness {brightness} out of range"))?;
        let move_to_level = Request::Command {
            cluster: level_control::ID,
            command: level_control::cmd::MOVE_TO_LEVEL_TUYA,
            payload: level_control::move_to_level_tuya(level, 100),
        };
        // Upstream sends moveToLevelTuya alone. A `_TZ3210_pagajpog` channel that
        // is off acknowledges it and stays off at its old level, so turn it on
        // first, as upstream's `TS110E_light_onoff_brightness` does for other
        // TS110E variants (zigbee2mqtt issue 15902).
        if off {
            vec![turn_on, move_to_level]
        } else {
            vec![move_to_level]
        }
    };
    Ok(Plan {
        requests,
        state: State::from_iter([
            ("state".into(), json!("ON")),
            ("brightness".into(), js_number(brightness)),
        ]),
    })
}

/// `tz.on_off`.
fn on_off_set(_key: &str, meta: &Meta) -> Result<Plan, String> {
    let message = meta.message;
    let state = match message.get("state") {
        Some(Json::String(s)) => s.to_lowercase(),
        other => {
            let shown = other.map_or("null".to_string(), |v| v.to_string());
            return Err(format!(
                "'{shown}' not allowed, choose between: toggle,off,on"
            ));
        }
    };
    if !matches!(state.as_str(), "toggle" | "off" | "on") {
        return Err(format!(
            "'{state}' not allowed, choose between: toggle,off,on"
        ));
    }
    let on_time = message.get("on_time").filter(|v| !v.is_null());
    let off_wait_time = message.get("off_wait_time").filter(|v| !v.is_null());
    if state == "on" && (on_time.is_some() || off_wait_time.is_some()) {
        let tenths = |v: Option<&Json>, name: &str| -> Result<u16, String> {
            let seconds = match v {
                None => 0.0,
                Some(v) => v
                    .as_f64()
                    .ok_or_else(|| format!("The {name} value must be a number!"))?,
            };
            let t = (seconds * 10.0 + 0.5).floor();
            if (0.0..=65534.0).contains(&t) {
                Ok(t as u16)
            } else {
                Err(format!(
                    "The {name} value must be between 0 and 6553.4, got '{seconds}'"
                ))
            }
        };
        let mut payload = vec![0];
        payload.extend_from_slice(&tenths(on_time, "on_time")?.to_le_bytes());
        payload.extend_from_slice(&tenths(off_wait_time, "off_wait_time")?.to_le_bytes());
        return Ok(Plan {
            requests: vec![Request::Command {
                cluster: on_off::ID,
                command: ON_WITH_TIMED_OFF,
                payload,
            }],
            state: State::new(),
        });
    }
    let command = match state.as_str() {
        "off" => on_off::cmd::OFF,
        "on" => on_off::cmd::ON,
        _ => on_off::cmd::TOGGLE,
    };
    let new_state = if state == "toggle" {
        let key = match meta.endpoint_name {
            Some(name) => format!("state_{name}"),
            None => "state".to_string(),
        };
        match meta.state.get(&key).and_then(Json::as_str) {
            Some(current) => {
                let flipped = if current == "OFF" { "ON" } else { "OFF" };
                State::from_iter([("state".into(), json!(flipped))])
            }
            None => State::new(),
        }
    } else {
        State::from_iter([("state".into(), json!(state.to_uppercase()))])
    };
    Ok(Plan {
        requests: vec![Request::Command {
            cluster: on_off::ID,
            command,
            payload: vec![],
        }],
        state: new_state,
    })
}

/// `tuya.tz.TS110E_options`.
fn ts110e_options(key: &str, value: &Json) -> Result<Plan, String> {
    let attribute = match key {
        "min_brightness" | "max_brightness" => {
            let id = if key == "min_brightness" {
                level_control::attr::TUYA_MIN_LEVEL
            } else {
                level_control::attr::TUYA_MAX_LEVEL
            };
            let level = map_number_range(to_number(Some(value), key)?, 1.0, 255.0, 0.0, 1000.0);
            let level =
                u16::try_from(level as i64).map_err(|_| format!("{key} {value} out of range"))?;
            (id, Value::Uint16(level))
        }
        _ => {
            let Json::String(name) = value else {
                return Err(format!(
                    "'light_type/switch_type' is not a string, got {value}"
                ));
            };
            let lookup: &[(&str, u8)] = if key == "light_type" {
                &[("led", 0), ("incandescent", 1), ("halogen", 2)]
            } else {
                &[("momentary", 0), ("toggle", 1), ("state", 2)]
            };
            let v = lookup
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| *v)
                .ok_or_else(|| format!("{key} '{name}' unknown"))?;
            (TUYA_SWITCH_TYPE, Value::Uint8(v))
        }
    };
    Ok(Plan {
        requests: vec![Request::Write {
            cluster: level_control::ID,
            attributes: vec![attribute],
        }],
        state: State::from_iter([(key.to_string(), value.clone())]),
    })
}

/// `utils.getFromLookup` for string keys: exact, lower and upper case.
fn get_from_lookup(value: &Json, lookup: &[(&str, u8)]) -> Result<u8, String> {
    let find = |k: &str| lookup.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
    let found = match value {
        Json::String(s) => find(s)
            .or_else(|| find(&s.to_lowercase()))
            .or_else(|| find(&s.to_uppercase())),
        Json::Number(_) => None,
        other => return Err(format!("Expected string or number, got: {other}")),
    };
    found.ok_or_else(|| {
        let keys: Vec<_> = lookup.iter().map(|(n, _)| *n).collect();
        format!(
            "Key '{}' not found in: [{}]",
            value.as_str().unwrap_or(&value.to_string()),
            keys.join(", ")
        )
    })
}
