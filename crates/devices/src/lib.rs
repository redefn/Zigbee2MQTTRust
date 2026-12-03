//! Device definitions and their converters, ported from
//! zigbee-herdsman-converters (MIT) so that state and commands match
//! Zigbee2MQTT field for field.
//!
//! The crate does no I/O. `from_zigbee` turns attribute reports and read
//! responses into state fields; [`Definition::plan_set`] and
//! [`Definition::plan_get`] turn a `/set` or `/get` message into the ZCL
//! requests to send, the same way Zigbee2MQTT's `publish.ts` picks converters
//! and endpoints. The bridge sends the requests and applies the state.

mod converters;
mod definitions;

use serde_json::{Map, Value as Json};
use zcl::types::Value;

pub use converters::{Fz, Tz};

/// Published state of one device: `{"state_l1":"ON","brightness_l1":128}`.
pub type State = Map<String, Json>;

/// A device matches when both its Basic `modelId` and `manufacturerName` do.
#[derive(Debug, Clone, Copy)]
pub struct Fingerprint {
    pub model_id: &'static str,
    pub manufacturers: &'static [&'static str],
}

#[derive(Debug)]
pub struct Definition {
    pub model: &'static str,
    pub vendor: &'static str,
    pub description: &'static str,
    pub fingerprints: &'static [Fingerprint],
    /// Endpoint names of a multi-endpoint device, e.g. `l1` → 1.
    pub endpoints: &'static [(&'static str, u8)],
    /// State fields carry the endpoint name: `state_l1`.
    pub multi_endpoint: bool,
    pub from_zigbee: &'static [Fz],
    pub to_zigbee: &'static [Tz],
}

/// The definition for a device, by its Basic cluster attributes.
pub fn find(model_id: &str, manufacturer: &str) -> Option<&'static Definition> {
    definitions::ALL.iter().copied().find(|d| {
        d.fingerprints
            .iter()
            .any(|f| f.model_id == model_id && f.manufacturers.contains(&manufacturer))
    })
}

/// A ZCL request a converter wants sent to one endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Cluster-specific command, default response requested.
    Command {
        cluster: u16,
        command: u8,
        payload: Vec<u8>,
    },
    /// Write Attributes; the response is checked.
    Write {
        cluster: u16,
        attributes: Vec<(u16, Value)>,
    },
    /// Read Attributes; the response goes through `from_zigbee`.
    Read { cluster: u16, attributes: Vec<u16> },
}

/// What one converter does for one key of a `/set` or `/get` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// The key as sent, e.g. `brightness_l1`.
    pub key: String,
    pub endpoint: u8,
    pub result: Result<Plan, String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub requests: Vec<Request>,
    /// Optimistic state to publish once the requests succeeded, endpoint name applied.
    pub state: State,
}

/// The converter's view of one key, as Zigbee2MQTT's `Tz.Meta` gives it.
pub(crate) struct Meta<'a> {
    /// The message with this key's endpoint name stripped from matching keys.
    pub message: &'a State,
    pub state: &'a State,
    pub endpoint: u8,
    pub endpoint_name: Option<&'a str>,
}

impl Definition {
    pub fn endpoint_name(&self, endpoint: u8) -> Option<&'static str> {
        self.endpoints
            .iter()
            .find(|(_, id)| *id == endpoint)
            .map(|(name, _)| *name)
    }

    pub fn endpoint_id(&self, name: &str) -> Option<u8> {
        self.endpoints
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, id)| *id)
    }

    /// State fields from an attribute report or read response.
    pub fn from_zigbee(&self, endpoint: u8, cluster: u16, attributes: &[(u16, Value)]) -> State {
        let mut state = State::new();
        for fz in self.from_zigbee {
            state.extend(fz.convert(self, endpoint, cluster, attributes));
        }
        state
    }

    /// `utils.postfixWithEndpointName`.
    pub(crate) fn postfix(&self, property: &str, endpoint: u8) -> String {
        match (self.multi_endpoint, self.endpoint_name(endpoint)) {
            (true, Some(name)) => format!("{property}_{name}"),
            _ => property.to_string(),
        }
    }

    /// Plans a `/set` message. `default_endpoint` is the device's first
    /// endpoint, used for keys without an endpoint name.
    pub fn plan_set(&self, message: &State, state: &State, default_endpoint: u8) -> Vec<Step> {
        self.plan(message, state, default_endpoint, true)
    }

    /// Plans a `/get` message: every key reads the attributes behind it.
    pub fn plan_get(&self, message: &State, state: &State, default_endpoint: u8) -> Vec<Step> {
        self.plan(message, state, default_endpoint, false)
    }

    fn plan(&self, message: &State, state: &State, default_endpoint: u8, set: bool) -> Vec<Step> {
        let mut used: Vec<(u8, Tz)> = Vec::new();
        let mut steps = Vec::new();
        for (raw_key, value) in order_entries(message) {
            let (key, endpoint_name, endpoint) = match self.split_endpoint(raw_key) {
                Some((key, name, id)) => (key, Some(name), id),
                None => (raw_key, None, default_endpoint),
            };
            let Some(tz) = self
                .to_zigbee
                .iter()
                .copied()
                .find(|tz| tz.keys().contains(&key))
            else {
                steps.push(Step {
                    key: raw_key.to_string(),
                    endpoint,
                    result: Err(format!("No converter available for '{key}' ({value})")),
                });
                continue;
            };
            // A set converter handles every key it knows at once (state and brightness).
            if set && used.contains(&(endpoint, tz)) {
                continue;
            }
            let stripped = strip_endpoint(message, endpoint_name);
            let meta = Meta {
                message: &stripped,
                state,
                endpoint,
                endpoint_name,
            };
            let result = if set {
                tz.convert_set(key, value, &meta).map(|mut plan| {
                    if let Some(name) = endpoint_name {
                        plan.state = plan
                            .state
                            .into_iter()
                            .map(|(k, v)| (format!("{k}_{name}"), v))
                            .collect();
                    }
                    plan
                })
            } else {
                tz.convert_get(key, &meta)
            };
            steps.push(Step {
                key: raw_key.to_string(),
                endpoint,
                result,
            });
            used.push((endpoint, tz));
        }
        steps
    }

    /// `brightness_l1` → (`brightness`, `l1`, 1) for a known endpoint name.
    fn split_endpoint<'k>(&self, key: &'k str) -> Option<(&'k str, &'static str, u8)> {
        // Zigbee2MQTT's regex `^(.*?)_(l1|l2)$`.
        self.endpoints.iter().find_map(|(name, id)| {
            let base = key.strip_suffix(name)?.strip_suffix('_')?;
            Some((base, *name, *id))
        })
    }
}

/// Zigbee2MQTT sends `state` and brightness keys first unless the message
/// turns the device off, then last (`publish.ts`). Its sort comparator looks
/// at one element only; this is the stable ordering it intends.
fn order_entries(message: &State) -> Vec<(&str, &Json)> {
    const LIGHT_KEYS: [&str; 3] = ["state", "brightness", "brightness_percent"];
    let off = message
        .get("state")
        .and_then(Json::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("off"));
    let (light, rest): (Vec<_>, Vec<_>) = message
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .partition(|(k, _)| LIGHT_KEYS.contains(k));
    if off {
        rest.into_iter().chain(light).collect()
    } else {
        light.into_iter().chain(rest).collect()
    }
}

/// The message as a converter sees it: keys ending with the endpoint name lose it.
fn strip_endpoint(message: &State, endpoint_name: Option<&str>) -> State {
    let Some(name) = endpoint_name else {
        return message.clone();
    };
    let mut out = State::new();
    for (key, value) in message {
        // Zigbee2MQTT tests `key.endsWith(endpointName)` and drops the name plus one character.
        match key.strip_suffix(name).filter(|base| !base.is_empty()) {
            Some(base) => {
                out.insert(base[..base.len() - 1].to_string(), value.clone());
            }
            None => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

/// `utils.mapNumberRange` with precision 0: JavaScript's `Math.round`.
pub(crate) fn map_number_range(
    value: f64,
    from_low: f64,
    from_high: f64,
    to_low: f64,
    to_high: f64,
) -> f64 {
    let mapped = to_low + ((value - from_low) * (to_high - to_low)) / (from_high - from_low);
    (mapped + 0.5).floor()
}

/// `utils.toNumber`: numbers, and strings that start with one (`parseFloat`).
pub(crate) fn to_number(value: Option<&Json>, property: &str) -> Result<f64, String> {
    let parsed = match value {
        Some(Json::Number(n)) => n.as_f64(),
        Some(Json::String(s)) => parse_float_prefix(s),
        _ => None,
    };
    parsed.ok_or_else(|| {
        let shown = match value {
            None => "undefined (undefined)".to_string(),
            Some(v) => format!("{} ({v})", js_type(v)),
        };
        format!("'{property}' is not a number, got {shown}")
    })
}

fn js_type(value: &Json) -> &'static str {
    match value {
        Json::Null | Json::Array(_) | Json::Object(_) => "object",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
    }
}

/// The longest leading part of `s` that parses as a float, as `parseFloat` reads it.
fn parse_float_prefix(s: &str) -> Option<f64> {
    let s = s.trim_start();
    (1..=s.len())
        .rev()
        .filter(|&end| s.is_char_boundary(end))
        .find_map(|end| {
            let head = &s[..end];
            // Rust also accepts "inf", "nan" and a trailing "e"; parseFloat reads digits only.
            let digits_only = head
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'));
            digits_only.then(|| head.parse::<f64>().ok()).flatten()
        })
}

/// Integer JSON number when the value is whole, as JavaScript prints it.
pub(crate) fn js_number(value: f64) -> Json {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        Json::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Json::Null, Json::Number)
    }
}

#[cfg(test)]
mod tests;
