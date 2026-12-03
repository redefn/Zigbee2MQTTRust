//! Device features. Each owns some state fields: it turns attribute reports
//! into them, and set and get messages for them into ZCL requests. Attribute
//! ids, commands and scales follow zigbee-herdsman-converters' Tuya TS110E
//! converters; the field semantics are z2m-rs's own.

use serde_json::{json, Value as Json};
use zcl::clusters::{level_control, on_off};
use zcl::types::Value;

use crate::{brightness, brightness_to_level, level_to_brightness, Plan, Request, State};

/// Tuya switch type attribute on Level Control.
const TUYA_SWITCH_TYPE: u16 = 0xFC02;
/// Tuya power-on behaviour attribute on On/Off.
const TUYA_POWER_ON: u16 = on_off::attr::TUYA_POWER_ON_STATE;
/// Transition sent with Tuya's move-to-level command, as upstream sends it.
const TUYA_TRANSITION: u16 = 100;

const SWITCH_TYPES: [(&str, u8); 3] = [("momentary", 0), ("toggle", 1), ("state", 2)];
const POWER_ON: [(&str, u8); 3] = [("off", 0), ("on", 1), ("previous", 2)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// `state` (ON/OFF, TOGGLE to set) on On/Off, `brightness` (0–254) on
    /// Tuya's Level Control level attribute 0xF000 (0–1000) and command 0xF0.
    TuyaDimmer,
    /// `min_brightness`, `max_brightness` (0–254): Tuya attributes 0xFC03/0xFC04.
    TuyaBrightnessLimits,
    /// `switch_type`: momentary, toggle or state (wall switch wiring).
    TuyaSwitchType,
    /// `power_on_behavior`: off, on or previous after a power cut.
    TuyaPowerOnBehavior,
}

fn attr(attributes: &[(u16, Value)], id: u16) -> Option<i64> {
    attributes
        .iter()
        .find(|(a, _)| *a == id)
        .and_then(|(_, v)| v.as_i64())
}

fn level(attributes: &[(u16, Value)], id: u16) -> Option<Json> {
    let v = attr(attributes, id)?;
    Some(json!(level_to_brightness(u16::try_from(v).ok()?)))
}

fn name_of(table: &[(&'static str, u8)], value: i64) -> Option<&'static str> {
    table
        .iter()
        .find(|(_, v)| i64::from(*v) == value)
        .map(|(n, _)| *n)
}

fn value_of(table: &[(&str, u8)], value: &Json, field: &str) -> Result<u8, String> {
    let names = || table.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ");
    let text = value
        .as_str()
        .ok_or_else(|| format!("{field} must be one of {}, got {value}", names()))?;
    table
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(text))
        .map(|(_, v)| *v)
        .ok_or_else(|| format!("{field} must be one of {}, got {value}", names()))
}

fn command(cluster: u16, command: u8, payload: Vec<u8>) -> Request {
    Request::Command {
        cluster,
        command,
        payload,
    }
}

fn read(cluster: u16, attribute: u16) -> Request {
    Request::Read {
        cluster,
        attributes: vec![attribute],
    }
}

fn write(cluster: u16, attribute: u16, value: Value) -> Request {
    Request::Write {
        cluster,
        attributes: vec![(attribute, value)],
    }
}

impl Feature {
    pub fn fields(self) -> &'static [&'static str] {
        match self {
            Feature::TuyaDimmer => &["state", "brightness"],
            Feature::TuyaBrightnessLimits => &["min_brightness", "max_brightness"],
            Feature::TuyaSwitchType => &["switch_type"],
            Feature::TuyaPowerOnBehavior => &["power_on_behavior"],
        }
    }

    /// Fields, without channel suffix, from a report or read response.
    pub(crate) fn decode(
        self,
        cluster: u16,
        attributes: &[(u16, Value)],
    ) -> Vec<(&'static str, Json)> {
        let mut out = Vec::new();
        match (self, cluster) {
            (Feature::TuyaDimmer, on_off::ID) => {
                if let Some(v) = attr(attributes, on_off::attr::ON_OFF) {
                    out.push(("state", json!(if v == 1 { "ON" } else { "OFF" })));
                }
            }
            (Feature::TuyaDimmer, level_control::ID) => {
                out.extend(
                    level(attributes, level_control::attr::TUYA_LEVEL).map(|v| ("brightness", v)),
                );
            }
            (Feature::TuyaBrightnessLimits, level_control::ID) => {
                out.extend(
                    level(attributes, level_control::attr::TUYA_MIN_LEVEL)
                        .map(|v| ("min_brightness", v)),
                );
                out.extend(
                    level(attributes, level_control::attr::TUYA_MAX_LEVEL)
                        .map(|v| ("max_brightness", v)),
                );
            }
            (Feature::TuyaSwitchType, level_control::ID) => {
                let name =
                    attr(attributes, TUYA_SWITCH_TYPE).and_then(|v| name_of(&SWITCH_TYPES, v));
                out.extend(name.map(|n| ("switch_type", json!(n))));
            }
            (Feature::TuyaPowerOnBehavior, on_off::ID) => {
                let name = attr(attributes, TUYA_POWER_ON).and_then(|v| name_of(&POWER_ON, v));
                out.extend(name.map(|n| ("power_on_behavior", json!(n))));
            }
            _ => {}
        }
        out
    }

    /// Requests and resulting state for this feature's `fields` (no channel
    /// suffix), given the channel's `current` state.
    pub(crate) fn set(self, fields: &State, current: &State) -> Result<Plan, String> {
        match self {
            Feature::TuyaDimmer => dimmer_set(fields, current),
            Feature::TuyaBrightnessLimits => {
                let mut plan = Plan::default();
                for (field, value) in fields {
                    let attribute = if field == "min_brightness" {
                        level_control::attr::TUYA_MIN_LEVEL
                    } else {
                        level_control::attr::TUYA_MAX_LEVEL
                    };
                    let b = brightness(value, field)?;
                    plan.requests.push(write(
                        level_control::ID,
                        attribute,
                        Value::Uint16(brightness_to_level(b)),
                    ));
                    plan.state.insert(field.clone(), json!(b));
                }
                Ok(plan)
            }
            Feature::TuyaSwitchType => {
                let value = &fields["switch_type"];
                let v = value_of(&SWITCH_TYPES, value, "switch_type")?;
                Ok(Plan {
                    requests: vec![write(level_control::ID, TUYA_SWITCH_TYPE, Value::Uint8(v))],
                    state: State::from_iter([(
                        "switch_type".into(),
                        json!(SWITCH_TYPES[v as usize].0),
                    )]),
                })
            }
            Feature::TuyaPowerOnBehavior => {
                let value = &fields["power_on_behavior"];
                let v = value_of(&POWER_ON, value, "power_on_behavior")?;
                Ok(Plan {
                    requests: vec![write(on_off::ID, TUYA_POWER_ON, Value::Enum8(v))],
                    state: State::from_iter([(
                        "power_on_behavior".into(),
                        json!(POWER_ON[v as usize].0),
                    )]),
                })
            }
        }
    }

    /// Requests that read `field`.
    pub(crate) fn get(self, field: &str) -> Vec<Request> {
        vec![match (self, field) {
            (Feature::TuyaDimmer, "state") => read(on_off::ID, on_off::attr::ON_OFF),
            (Feature::TuyaDimmer, _) => read(level_control::ID, level_control::attr::TUYA_LEVEL),
            (Feature::TuyaBrightnessLimits, "min_brightness") => {
                read(level_control::ID, level_control::attr::TUYA_MIN_LEVEL)
            }
            (Feature::TuyaBrightnessLimits, _) => {
                read(level_control::ID, level_control::attr::TUYA_MAX_LEVEL)
            }
            (Feature::TuyaSwitchType, _) => read(level_control::ID, TUYA_SWITCH_TYPE),
            (Feature::TuyaPowerOnBehavior, _) => read(on_off::ID, TUYA_POWER_ON),
        }]
    }
}

/// `state` and `brightness` of a Tuya dimmer channel.
///
/// - `state: OFF`, or `brightness: 0`, turns the channel off.
/// - A brightness turns the channel on at that level. The device ignores the
///   level command on a channel that is off (checked on a `_TZ3210_pagajpog`),
///   so On goes first unless the channel is known to be on.
/// - `state: ON` alone turns it on at its last level; TOGGLE flips it.
fn dimmer_set(fields: &State, current: &State) -> Result<Plan, String> {
    let state = match fields.get("state") {
        None => None,
        Some(Json::String(s)) if ["ON", "OFF", "TOGGLE"].contains(&s.to_uppercase().as_str()) => {
            Some(s.to_uppercase())
        }
        Some(other) => return Err(format!("state must be ON, OFF or TOGGLE, got {other}")),
    };
    let level = fields
        .get("brightness")
        .map(|v| brightness(v, "brightness"))
        .transpose()?;
    let is_on = current.get("state") == Some(&json!("ON"));
    let on = || command(on_off::ID, on_off::cmd::ON, vec![]);
    let off = || {
        Ok(Plan {
            requests: vec![command(on_off::ID, on_off::cmd::OFF, vec![])],
            state: State::from_iter([("state".into(), json!("OFF"))]),
        })
    };
    match (state.as_deref(), level) {
        (Some("OFF"), _) | (_, Some(0)) => off(),
        (Some("TOGGLE"), Some(_)) => Err("TOGGLE cannot be combined with brightness".into()),
        (Some("TOGGLE"), None) => {
            let flipped = match current.get("state").and_then(Json::as_str) {
                Some("ON") => Some("OFF"),
                Some("OFF") => Some("ON"),
                _ => None,
            };
            Ok(Plan {
                requests: vec![command(on_off::ID, on_off::cmd::TOGGLE, vec![])],
                state: flipped
                    .map(|s| State::from_iter([("state".into(), json!(s))]))
                    .unwrap_or_default(),
            })
        }
        (_, Some(b)) => {
            let mut requests = Vec::new();
            if !is_on {
                requests.push(on());
            }
            requests.push(command(
                level_control::ID,
                level_control::cmd::MOVE_TO_LEVEL_TUYA,
                level_control::move_to_level_tuya(brightness_to_level(b), TUYA_TRANSITION),
            ));
            Ok(Plan {
                requests,
                state: State::from_iter([
                    ("state".into(), json!("ON")),
                    ("brightness".into(), json!(b)),
                ]),
            })
        }
        (_, None) => Ok(Plan {
            requests: vec![on()],
            state: State::from_iter([("state".into(), json!("ON"))]),
        }),
    }
}
