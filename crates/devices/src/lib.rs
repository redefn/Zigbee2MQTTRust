//! Device definitions: which features a device has, how its reports become
//! state fields, and which ZCL requests a state change needs.
//!
//! Device knowledge (attribute ids, Tuya commands and scales, configure steps)
//! comes from zigbee-herdsman-converters (MIT); the state model is z2m-rs's
//! own. A multi-endpoint device names its channels (`l1`, `l2`) and every
//! field carries the channel: `{"state_l1":"ON","brightness_l1":128}`.
//! Brightness is 0–254 in both directions.
//!
//! The crate does no I/O: the bridge sends the planned requests and keeps the state.

mod definitions;
mod features;

use serde_json::{Map, Value as Json};
use zcl::types::Value;

pub use features::Feature;

/// State of one device: `{"state_l1":"ON","brightness_l1":128}`.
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
    /// Channel names of a multi-endpoint device, e.g. `l1` → endpoint 1.
    /// Empty for single-endpoint devices, whose fields have no suffix.
    pub endpoints: &'static [(&'static str, u8)],
    /// Each feature with the endpoints that have it ([`ALL_ENDPOINTS`] for every one).
    pub features: &'static [(Feature, &'static [u8])],
    /// Run once after a successful interview.
    pub configure: &'static [Configure],
    /// Stored as `meta.configured` once `configure` succeeded. Zigbee2MQTT
    /// stores a hash of its own configure function there and runs configure
    /// again when the value differs, which is harmless: the steps are idempotent.
    pub configure_key: i64,
}

/// A feature on every endpoint of the device.
pub const ALL_ENDPOINTS: &[u8] = &[];

/// One step of a definition's configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Configure {
    /// Read Basic attributes from the first endpoint ([`TUYA_MAGIC_PACKET`]):
    /// Tuya devices only start reporting after it.
    TuyaMagicPacket,
    /// Bind these clusters of `endpoint` to the coordinator's endpoint 1.
    Bind {
        endpoint: u8,
        clusters: &'static [u16],
    },
    /// Report On/Off on every change and at least hourly.
    ReportOnOff { endpoint: u8 },
}

/// Basic attributes of the Tuya "magic packet": manufacturerName, zclVersion,
/// appVersion, modelId, powerSource and 0xFFFE.
pub const TUYA_MAGIC_PACKET: [u16; 6] = [0x0004, 0x0000, 0x0001, 0x0005, 0x0007, 0xFFFE];

/// The definition for a device, by its Basic cluster attributes.
pub fn find(model_id: &str, manufacturer: &str) -> Option<&'static Definition> {
    definitions::ALL.iter().copied().find(|d| {
        d.fingerprints
            .iter()
            .any(|f| f.model_id == model_id && f.manufacturers.contains(&manufacturer))
    })
}

/// A ZCL request to one endpoint.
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
    /// Read Attributes; the answer goes through [`Definition::from_zigbee`].
    Read { cluster: u16, attributes: Vec<u16> },
    /// Configure Reporting; the response is checked.
    ConfigureReporting {
        cluster: u16,
        configs: Vec<zcl::global::ReportingConfig>,
    },
}

/// What one feature does on one endpoint for a set or get message.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// The message keys this step handles, as sent.
    pub keys: Vec<String>,
    pub endpoint: u8,
    pub result: Result<Plan, String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub requests: Vec<Request>,
    /// State once the requests succeeded, channel suffix applied.
    pub state: State,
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

    /// State fields from an attribute report or read response. On a
    /// multi-endpoint device, endpoints without a channel name are ignored.
    pub fn from_zigbee(&self, endpoint: u8, cluster: u16, attributes: &[(u16, Value)]) -> State {
        let Some(suffix) = self.suffix(endpoint) else {
            return State::new();
        };
        self.features_on(endpoint)
            .flat_map(|f| f.decode(cluster, attributes))
            .map(|(field, value)| (format!("{field}{suffix}"), value))
            .collect()
    }

    /// `_l1` for a named channel, empty for single-endpoint devices, `None`
    /// for an endpoint that is not a channel of a multi-endpoint device.
    fn suffix(&self, endpoint: u8) -> Option<String> {
        if self.endpoints.is_empty() {
            return Some(String::new());
        }
        self.endpoint_name(endpoint).map(|name| format!("_{name}"))
    }

    /// Plans a set message. Keys without a channel suffix go to `default_endpoint`
    /// (the device's first endpoint). `state` is the device's current state.
    pub fn plan_set(&self, message: &State, state: &State, default_endpoint: u8) -> Vec<Step> {
        self.plan(message, state, default_endpoint, true)
    }

    /// Plans a get message: the attributes behind each key are read.
    pub fn plan_get(&self, message: &State, default_endpoint: u8) -> Vec<Step> {
        self.plan(message, &State::new(), default_endpoint, false)
    }

    fn plan(&self, message: &State, state: &State, default_endpoint: u8, set: bool) -> Vec<Step> {
        // One step per (endpoint, feature), in the order the message first names them.
        let mut groups: Vec<(u8, Feature, Vec<String>, State)> = Vec::new();
        let mut steps = Vec::new();
        for (key, value) in message {
            let (field, endpoint) = self.split(key, default_endpoint);
            let feature = self
                .features_on(endpoint)
                .find(|f| f.fields().contains(&field));
            let Some(feature) = feature else {
                let place = match self.endpoint_name(endpoint) {
                    Some(name) => format!(" on {name}"),
                    None => String::new(),
                };
                steps.push(Step {
                    keys: vec![key.clone()],
                    endpoint,
                    result: Err(format!("{} has no field '{field}'{place}", self.model)),
                });
                continue;
            };
            let group = groups
                .iter_mut()
                .find(|(e, f, _, _)| *e == endpoint && *f == feature);
            match group {
                Some((_, _, keys, fields)) => {
                    keys.push(key.clone());
                    fields.insert(field.to_string(), value.clone());
                }
                None => groups.push((
                    endpoint,
                    feature,
                    vec![key.clone()],
                    State::from_iter([(field.to_string(), value.clone())]),
                )),
            }
        }
        for (endpoint, feature, keys, fields) in groups {
            let suffix = self.suffix(endpoint).unwrap_or_default();
            let result = if set {
                let current = channel_state(state, &suffix);
                feature.set(&fields, &current).map(|mut plan| {
                    plan.state = plan
                        .state
                        .into_iter()
                        .map(|(k, v)| (format!("{k}{suffix}"), v))
                        .collect();
                    plan
                })
            } else {
                Ok(Plan {
                    requests: fields.keys().flat_map(|field| feature.get(field)).collect(),
                    state: State::new(),
                })
            };
            steps.push(Step {
                keys,
                endpoint,
                result,
            });
        }
        steps
    }

    /// The features `endpoint` has.
    pub fn features_on(&self, endpoint: u8) -> impl Iterator<Item = Feature> + '_ {
        self.features
            .iter()
            .filter(move |(_, eps)| eps.is_empty() || eps.contains(&endpoint))
            .map(|(f, _)| *f)
    }

    /// Every state field with its endpoint, e.g. (`state_l1`, 1).
    pub fn fields(&self) -> Vec<(String, u8)> {
        let channels: Vec<(String, u8)> = if self.endpoints.is_empty() {
            vec![(String::new(), 1)]
        } else {
            self.endpoints
                .iter()
                .map(|(name, id)| (format!("_{name}"), *id))
                .collect()
        };
        channels
            .iter()
            .flat_map(|(suffix, id)| {
                self.features_on(*id)
                    .flat_map(|f| f.fields())
                    .map(move |field| (format!("{field}{suffix}"), *id))
            })
            .collect()
    }

    /// `brightness_l2` → (`brightness`, 2); `brightness` → (`brightness`, default).
    fn split<'k>(&self, key: &'k str, default_endpoint: u8) -> (&'k str, u8) {
        key.rsplit_once('_')
            .and_then(|(field, name)| Some((field, self.endpoint_id(name)?)))
            .unwrap_or((key, default_endpoint))
    }
}

/// The fields of one channel without their suffix.
fn channel_state(state: &State, suffix: &str) -> State {
    state
        .iter()
        .filter_map(|(k, v)| Some((k.strip_suffix(suffix)?.to_string(), v.clone())))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// Maps a Tuya level (0–1000) to brightness (0–254), rounding half up.
pub(crate) fn level_to_brightness(level: u16) -> u8 {
    ((u32::from(level.min(1000)) * 254 + 500) / 1000) as u8
}

/// Maps brightness (0–254) to a Tuya level (0–1000), rounding half up.
pub(crate) fn brightness_to_level(brightness: u8) -> u16 {
    ((u32::from(brightness.min(254)) * 1000 + 127) / 254) as u16
}

/// A brightness field: a JSON integer 0–254.
pub(crate) fn brightness(value: &Json, field: &str) -> Result<u8, String> {
    value
        .as_u64()
        .and_then(|v| u8::try_from(v).ok())
        .filter(|v| *v <= 254)
        .ok_or_else(|| format!("{field} must be an integer 0–254, got {value}"))
}

#[cfg(test)]
mod tests;
