//! The configuration file (`--config`, TOML). Command-line flags override it.
//!
//! ```toml
//! coordinator = "tcp://slzb-06.local:6638"
//! database = "/var/lib/z2m-rs/database.db"
//!
//! [mqtt]
//! server = "mqtt://localhost:1883"
//! user = "z2m-rs"
//! password = "secret"
//! base_topic = "z2m-rs"
//!
//! [web]
//! listen = "0.0.0.0:8080"
//!
//! [devices."0xa4c1380123456789"]
//! name = "Living room dimmer"
//! room = "Living room"
//! channels = { l1 = "Ceiling", l2 = "Wall lamp" }
//! ```
//!
//! Unknown keys are refused, so a typo does not silently fall back to a default.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::Deserialize;
use znp::mt::Eui64;

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `tcp://host:port` or a serial device path.
    pub coordinator: Option<String>,
    /// Zigbee2MQTT's `database.db`, read and written in its format.
    pub database: Option<PathBuf>,
    /// Device state kept across restarts; defaults to `state.json` next to the database.
    pub state: Option<PathBuf>,
    pub mqtt: Option<Mqtt>,
    pub web: Option<Web>,
    #[serde(default)]
    pub availability: Availability,
    /// Per device, keyed by IEEE address (`0x` and 16 hex digits).
    #[serde(default)]
    pub devices: BTreeMap<String, DeviceConfig>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Mqtt {
    /// `mqtt://host[:port]`; port 1883 when left out.
    pub server: String,
    pub user: Option<String>,
    pub password: Option<String>,
    #[serde(default = "default_base_topic")]
    pub base_topic: String,
    #[serde(default = "default_client_id")]
    pub client_id: String,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Web {
    pub listen: SocketAddr,
}

/// When devices count as unreachable.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Availability {
    /// Minutes of silence before a router is asked whether it is there.
    pub active_timeout: u64,
    /// Hours of silence before an end device counts as gone.
    pub passive_timeout: u64,
}

impl Default for Availability {
    fn default() -> Self {
        Self {
            active_timeout: 10,
            passive_timeout: 25,
        }
    }
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    /// Used in MQTT topics and the web interface; the IEEE address when unset.
    pub name: Option<String>,
    /// Groups the device in the web interface.
    pub room: Option<String>,
    /// Labels for the channels of a multi-channel device in the web interface.
    #[serde(default)]
    pub channels: BTreeMap<String, String>,
}

fn default_base_topic() -> String {
    "z2m-rs".into()
}

fn default_client_id() -> String {
    "z2m-rs".into()
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let config: Config = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        let mut names = BTreeMap::new();
        for (ieee, device) in &self.devices {
            ieee.parse::<Eui64>()
                .map_err(|err| anyhow::anyhow!("devices.\"{ieee}\": {err}"))?;
            let Some(name) = &device.name else { continue };
            if name.is_empty() || name.contains(['/', '#', '+']) || name.trim() != name {
                bail!(
                    "devices.\"{ieee}\".name {name:?}: must be non-empty, without surrounding \
                     spaces and without '/', '#' or '+' (it is used in MQTT topics)"
                );
            }
            if let Some(other) = names.insert(name.clone(), ieee) {
                bail!("devices \"{other}\" and \"{ieee}\" share the name {name:?}");
            }
        }
        if let Some(mqtt) = &self.mqtt {
            mqtt_address(&mqtt.server)?;
            if mqtt.base_topic.is_empty() || mqtt.base_topic.contains(['#', '+']) {
                bail!(
                    "mqtt.base_topic {:?} is not a valid topic prefix",
                    mqtt.base_topic
                );
            }
        }
        Ok(())
    }

    pub fn device(&self, ieee: Eui64) -> Option<&DeviceConfig> {
        self.devices
            .iter()
            .find(|(key, _)| key.parse::<Eui64>().ok() == Some(ieee))
            .map(|(_, d)| d)
    }

    /// The configured name of a device, if any.
    pub fn device_name(&self, ieee: Eui64) -> Option<&str> {
        self.device(ieee).and_then(|d| d.name.as_deref())
    }

    /// Where device state is kept: `state`, or `state.json` next to the database.
    pub fn state_path(&self) -> Option<PathBuf> {
        self.state.clone().or_else(|| {
            let db = self.database.as_ref()?;
            Some(db.with_file_name("state.json"))
        })
    }
}

/// Host and port of `mqtt://host[:port]`.
pub fn mqtt_address(server: &str) -> anyhow::Result<(String, u16)> {
    let rest = server
        .strip_prefix("mqtt://")
        .with_context(|| format!("mqtt.server {server:?} must start with mqtt://"))?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (
            host,
            port.parse()
                .with_context(|| format!("mqtt.server {server:?}: bad port"))?,
        ),
        None => (rest, 1883),
    };
    if host.is_empty() || host.contains('/') {
        bail!("mqtt.server {server:?}: expected mqtt://host[:port]");
    }
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
coordinator = "tcp://slzb-06.local:6638"
database = "/var/lib/z2m-rs/database.db"

[mqtt]
server = "mqtt://localhost"
user = "z2m-rs"
password = "secret"

[web]
listen = "0.0.0.0:8080"

[devices."0xa4c1380123456789"]
name = "Living room dimmer"
room = "Living room"
channels = { l1 = "Ceiling", l2 = "Wall lamp" }
"#;

    #[test]
    fn reads_a_full_file() {
        let config = Config::parse(FULL).unwrap();
        assert_eq!(
            config.coordinator.as_deref(),
            Some("tcp://slzb-06.local:6638")
        );
        let mqtt = config.mqtt.as_ref().unwrap();
        assert_eq!(
            (mqtt.base_topic.as_str(), mqtt.client_id.as_str()),
            ("z2m-rs", "z2m-rs")
        );
        assert_eq!(
            mqtt_address(&mqtt.server).unwrap(),
            ("localhost".into(), 1883)
        );
        assert_eq!(config.web.as_ref().unwrap().listen.port(), 8080);
        assert_eq!(
            config.device_name("0xa4c1380123456789".parse().unwrap()),
            Some("Living room dimmer")
        );
        assert_eq!(
            config.device_name("0xa4c1380000000001".parse().unwrap()),
            None
        );
        let dimmer = config
            .device("0xa4c1380123456789".parse().unwrap())
            .unwrap();
        assert_eq!(dimmer.room.as_deref(), Some("Living room"));
        assert_eq!(dimmer.channels["l2"], "Wall lamp");
        assert_eq!(
            config.state_path(),
            Some(PathBuf::from("/var/lib/z2m-rs/state.json"))
        );
    }

    #[test]
    fn everything_is_optional() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert_eq!(Config::default().state_path(), None);
    }

    #[test]
    fn refuses_mistakes() {
        for (text, expected) in [
            ("coordinatr = \"x\"", "unknown field"),
            ("[mqtt]\nserver = \"localhost\"", "must start with mqtt://"),
            ("[mqtt]\nserver = \"mqtt://h:99999\"", "bad port"),
            ("[web]\nlisten = \"8080\"", "invalid socket address"),
            ("[devices.\"0x1234\"]\nname = \"a\"", "devices.\"0x1234\""),
            ("[devices.\"0xa4c1380123456789\"]\nname = \"a/b\"", "MQTT topics"),
            (
                "[devices.\"0xa4c1380123456789\"]\nname = \"a\"\n[devices.\"0xa4c1380000000001\"]\nname = \"a\"",
                "share the name",
            ),
        ] {
            let err = format!("{:#}", Config::parse(text).unwrap_err());
            assert!(err.contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn parses_mqtt_addresses() {
        assert_eq!(
            mqtt_address("mqtt://10.0.0.2:1884").unwrap(),
            ("10.0.0.2".into(), 1884)
        );
        assert!(mqtt_address("mqtt://").is_err());
        assert!(mqtt_address("mqtts://host").is_err());
    }
}
