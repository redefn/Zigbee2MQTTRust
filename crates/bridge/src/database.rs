//! Zigbee2MQTT's `database.db`: one JSON object per line, written by
//! zigbee-herdsman. Reading it lets z2m-rs take over a network without
//! re-pairing; writing it the way herdsman does keeps the file usable by
//! Zigbee2MQTT again.
//!
//! Fields z2m-rs uses are typed and declared in herdsman's order
//! (`Device.toDatabaseEntry`, `Endpoint.toDatabaseRecord`); everything else,
//! such as cached attributes and `meta`, is kept as it was read. Records that
//! are not devices (groups) are kept untouched. A file read and saved without
//! changes comes out byte for byte the same.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use znp::mt::Eui64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceType {
    Coordinator,
    Router,
    EndDevice,
    Unknown,
    GreenPower,
}

const DEVICE_TYPES: [&str; 5] = [
    "Coordinator",
    "Router",
    "EndDevice",
    "Unknown",
    "GreenPower",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: u64,
    #[serde(rename = "type")]
    pub device_type: DeviceType,
    #[serde(with = "ieee")]
    pub ieee_addr: Eui64,
    pub nwk_addr: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manuf_id: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manuf_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default)]
    pub ep_list: Vec<u8>,
    /// Keyed by endpoint id. JavaScript orders integer keys numerically, as a BTreeMap does.
    #[serde(default)]
    pub endpoints: BTreeMap<u8, Endpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sw_build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zcl_version: Option<u32>,
    #[serde(default)]
    pub interview_completed: bool,
    /// `SUCCESSFUL`, `FAILED`, `IN_PROGRESS` or `PENDING`; absent in files from older herdsman versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interview_state: Option<String>,
    #[serde(default)]
    pub meta: Map<String, Value>,
    /// Milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    /// Fields after `lastSeen` (send-when policy, check-in interval, Green Power key)
    /// and any added by newer herdsman versions.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prof_id: Option<u16>,
    pub ep_id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_id: Option<u16>,
    #[serde(default)]
    pub in_cluster_list: Vec<u16>,
    #[serde(default)]
    pub out_cluster_list: Vec<u16>,
    /// Attribute cache by cluster name, kept as read.
    #[serde(default)]
    pub clusters: Map<String, Value>,
    #[serde(default)]
    pub binds: Vec<Value>,
    #[serde(default)]
    pub configured_reportings: Vec<Value>,
    #[serde(default)]
    pub meta: Map<String, Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
enum Record {
    Device(Box<Device>),
    /// Groups and anything else that is not a device, kept as read.
    Other(Map<String, Value>),
}

/// What [`Database::set_nwk_addr`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NwkUpdate {
    UnknownDevice,
    Unchanged,
    Changed { old: u16 },
}

#[derive(Debug)]
pub struct Database {
    path: PathBuf,
    records: Vec<Record>,
    changed: bool,
}

impl Database {
    /// Reads `path`; a missing file is an empty database.
    pub fn load(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let records = parse(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Self {
            path,
            records,
            changed: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every device, the coordinator included, in file order.
    pub fn devices(&self) -> impl Iterator<Item = &Device> {
        self.records.iter().filter_map(|record| match record {
            Record::Device(device) => Some(device.as_ref()),
            Record::Other(_) => None,
        })
    }

    pub fn device(&self, ieee: Eui64) -> Option<&Device> {
        self.devices().find(|d| d.ieee_addr == ieee)
    }

    pub fn device_by_nwk(&self, nwk_addr: u16) -> Option<&Device> {
        self.devices().find(|d| d.nwk_addr == nwk_addr)
    }

    /// Records a device's new network address, as announced after a rejoin.
    pub fn set_nwk_addr(&mut self, ieee: Eui64, nwk_addr: u16) -> NwkUpdate {
        let device = self.records.iter_mut().find_map(|record| match record {
            Record::Device(device) if device.ieee_addr == ieee => Some(device),
            _ => None,
        });
        let Some(device) = device else {
            return NwkUpdate::UnknownDevice;
        };
        if device.nwk_addr == nwk_addr {
            return NwkUpdate::Unchanged;
        }
        let old = std::mem::replace(&mut device.nwk_addr, nwk_addr);
        self.changed = true;
        NwkUpdate::Changed { old }
    }

    /// Stores an interviewed device: replaces the record with the same IEEE
    /// address, keeping its id, or appends it with the next free id.
    /// Returns the id.
    pub fn upsert(&mut self, mut device: Device) -> u64 {
        let existing = self.records.iter_mut().find_map(|record| match record {
            Record::Device(d) if d.ieee_addr == device.ieee_addr => Some(d),
            _ => None,
        });
        self.changed = true;
        if let Some(existing) = existing {
            device.id = existing.id;
            **existing = device;
            return existing.id;
        }
        // Groups share the id sequence with devices.
        let max = self
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Device(d) => Some(d.id),
                Record::Other(o) => o.get("id").and_then(Value::as_u64),
            })
            .max();
        device.id = max.map_or(1, |m| m + 1);
        let id = device.id;
        self.records.push(Record::Device(Box::new(device)));
        id
    }

    /// Writes the file if anything changed since it was read or last saved:
    /// to `<path>.tmp` first, then renamed over it, so a crash or power loss
    /// leaves either the old or the new file, never half of one.
    /// Takes what configure recorded (binds and reporting of each endpoint,
    /// `meta.configured`) from `configured`, a copy of a stored record, and
    /// keeps the rest of the stored one: its address may have changed while
    /// configure ran. Returns false when the device is no longer stored.
    pub fn set_configured(&mut self, configured: &Device) -> bool {
        let Some(stored) = self.records.iter_mut().find_map(|record| match record {
            Record::Device(d) if d.ieee_addr == configured.ieee_addr => Some(d),
            _ => None,
        }) else {
            return false;
        };
        for (id, endpoint) in &configured.endpoints {
            if let Some(target) = stored.endpoints.get_mut(id) {
                target.binds.clone_from(&endpoint.binds);
                target
                    .configured_reportings
                    .clone_from(&endpoint.configured_reportings);
            }
        }
        if let Some(key) = configured.meta.get("configured") {
            stored.meta.insert("configured".into(), key.clone());
        }
        self.changed = true;
        true
    }

    pub fn save_if_changed(&mut self) -> anyhow::Result<bool> {
        if !self.changed {
            return Ok(false);
        }
        let text = serialize(&self.records)?;
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut file =
            fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        self.changed = false;
        Ok(true)
    }
}

fn parse(text: &str) -> anyhow::Result<Vec<Record>> {
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let line_no = index + 1;
        let object: Map<String, Value> =
            serde_json::from_str(line).with_context(|| format!("line {line_no}"))?;
        let is_device = matches!(
            object.get("type").and_then(Value::as_str),
            Some(t) if DEVICE_TYPES.contains(&t)
        );
        records.push(if is_device {
            let device = serde_json::from_value(Value::Object(object))
                .with_context(|| format!("device on line {line_no}"))?;
            Record::Device(Box::new(device))
        } else {
            Record::Other(object)
        });
    }
    let mut ieee = std::collections::HashSet::new();
    for device in records.iter().filter_map(|r| match r {
        Record::Device(d) => Some(d),
        Record::Other(_) => None,
    }) {
        if !ieee.insert(device.ieee_addr) {
            bail!("device {} appears twice", device.ieee_addr);
        }
    }
    Ok(records)
}

/// Lines joined by `\n` with no trailing newline, as herdsman writes them.
fn serialize(records: &[Record]) -> anyhow::Result<String> {
    let lines = records
        .iter()
        .map(|record| match record {
            Record::Device(device) => serde_json::to_string(device),
            Record::Other(object) => serde_json::to_string(object),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lines.join("\n"))
}

/// IEEE addresses as Zigbee2MQTT writes them: `"0x00124b0012345678"`.
mod ieee {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use znp::mt::Eui64;

    pub fn serialize<S: Serializer>(ieee: &Eui64, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(ieee)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Eui64, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In herdsman's format, with made-up addresses: a coordinator, a Tuya dimmer
    /// with herdsman's attribute cache, binds and reporting, and a group.
    const FIXTURE: &str = include_str!("../testdata/database.db");

    const DIMMER: &str = "0xa4c1380123456789";

    fn load_fixture() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database.db");
        fs::write(&path, FIXTURE).unwrap();
        let db = Database::load(&path).unwrap();
        (dir, db)
    }

    #[test]
    fn reads_devices() {
        let (_dir, db) = load_fixture();
        let types: Vec<_> = db.devices().map(|d| d.device_type).collect();
        assert_eq!(types, [DeviceType::Coordinator, DeviceType::Router]);
        let dimmer = db.device(DIMMER.parse().unwrap()).unwrap();
        assert_eq!(dimmer.nwk_addr, 0x1a2b);
        assert_eq!(dimmer.model_id.as_deref(), Some("TS110E"));
        assert_eq!(dimmer.manuf_name.as_deref(), Some("_TZ3210_pagajpog"));
        assert_eq!(dimmer.manuf_id, Some(0x1141));
        assert_eq!(dimmer.ep_list, [1, 2, 242]);
        assert_eq!(dimmer.endpoints[&1].in_cluster_list[..4], [5, 4, 6, 8]);
        assert_eq!(dimmer.endpoints[&242].prof_id, Some(0xa1e0));
        assert!(dimmer.interview_completed);
        assert_eq!(
            db.device_by_nwk(0).unwrap().device_type,
            DeviceType::Coordinator
        );
    }

    #[test]
    fn unchanged_file_is_written_back_byte_for_byte() {
        let records = parse(FIXTURE).unwrap();
        assert_eq!(serialize(&records).unwrap(), FIXTURE);
    }

    #[test]
    fn saves_only_after_a_change() {
        let (dir, mut db) = load_fixture();
        let ieee = DIMMER.parse().unwrap();
        assert!(!db.save_if_changed().unwrap());
        assert_eq!(db.set_nwk_addr(ieee, 0x1a2b), NwkUpdate::Unchanged);
        assert!(!db.save_if_changed().unwrap());
        assert_eq!(
            db.set_nwk_addr("0x0000000000000001".parse().unwrap(), 0x1234),
            NwkUpdate::UnknownDevice
        );

        assert_eq!(
            db.set_nwk_addr(ieee, 0x1234),
            NwkUpdate::Changed { old: 0x1a2b }
        );
        assert!(db.save_if_changed().unwrap());
        assert!(!db.save_if_changed().unwrap());
        assert!(!dir.path().join("database.db.tmp").exists());

        let saved = fs::read_to_string(db.path()).unwrap();
        assert_eq!(
            saved,
            FIXTURE.replace("\"nwkAddr\":6699", "\"nwkAddr\":4660")
        );
        let reloaded = Database::load(db.path()).unwrap();
        assert_eq!(reloaded.device(ieee).unwrap().nwk_addr, 0x1234);
    }

    #[test]
    fn upsert_appends_with_next_id_or_replaces_keeping_id() {
        let (_dir, mut db) = load_fixture();
        let mut new = db.device(DIMMER.parse().unwrap()).unwrap().clone();
        new.ieee_addr = "0xa4c1380000000001".parse().unwrap();
        new.nwk_addr = 0x3c4d;
        // The group holds id 3.
        assert_eq!(db.upsert(new.clone()), 4);
        assert_eq!(db.device(new.ieee_addr).unwrap().id, 4);

        let mut changed = db.device(DIMMER.parse().unwrap()).unwrap().clone();
        changed.id = 99;
        changed.model_id = Some("other".into());
        assert_eq!(db.upsert(changed), 2);
        let stored = db.device(DIMMER.parse().unwrap()).unwrap();
        assert_eq!((stored.id, stored.model_id.as_deref()), (2, Some("other")));
        assert_eq!(db.devices().count(), 3);
        assert!(db.save_if_changed().unwrap());

        let mut empty = Database::load(_dir.path().join("empty.db")).unwrap();
        assert_eq!(empty.upsert(new), 1);
    }

    #[test]
    fn set_configured_takes_binds_reporting_and_key_only() {
        let (_dir, mut db) = load_fixture();
        let ieee = DIMMER.parse().unwrap();
        let mut configured = db.device(ieee).unwrap().clone();
        let bind = serde_json::json!({"cluster": 8, "type": "endpoint"});
        configured
            .endpoints
            .get_mut(&2)
            .unwrap()
            .binds
            .push(bind.clone());
        configured.meta.insert("configured".into(), 1.into());
        configured.nwk_addr = 0x9999;
        configured.model_id = Some("other".into());
        // The device announced a new address meanwhile.
        db.set_nwk_addr(ieee, 0x1234);

        assert!(db.set_configured(&configured));
        let stored = db.device(ieee).unwrap();
        assert_eq!(stored.endpoints[&2].binds, [bind]);
        assert_eq!(stored.meta["configured"], 1);
        assert_eq!(stored.nwk_addr, 0x1234);
        assert_eq!(stored.model_id.as_deref(), Some("TS110E"));
        assert!(db.save_if_changed().unwrap());

        configured.ieee_addr = "0x0000000000000001".parse().unwrap();
        assert!(!db.set_configured(&configured));
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::load(dir.path().join("database.db")).unwrap();
        assert_eq!(db.devices().count(), 0);
    }

    #[test]
    fn rejects_broken_files() {
        assert!(parse("{\"id\":1,\"type\":\"Router\"}").is_err());
        assert!(parse("not json").is_err());
        let line = FIXTURE.lines().nth(1).unwrap();
        let err = parse(&format!("{line}\n{line}")).unwrap_err();
        assert!(err.to_string().contains("appears twice"), "{err}");
    }

    /// Checks a real file: `Z2M_DATABASE=~/z2m-backup/data/database.db cargo test -p bridge -- --ignored`.
    #[test]
    #[ignore]
    fn real_file_round_trips() {
        let path = std::env::var("Z2M_DATABASE").expect("set Z2M_DATABASE");
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(serialize(&parse(&text).unwrap()).unwrap(), text);
    }
}
