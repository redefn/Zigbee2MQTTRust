//! `coordinator_backup.json` in the `zigpy/open-coordinator-backup` format
//! that Zigbee2MQTT writes, so a backup taken by z2m-rs restores with either.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{json, Value};
use znp::backup::{Backup, BackupDevice};

use crate::database::Database;

const FORMAT: &str = "zigpy/open-coordinator-backup";

/// Reads the backup from the adapter and writes it to `path`. Devices with a
/// link key that an older backup at `path` has, the database still knows and
/// the adapter has lost are kept, as zigbee-herdsman does to work around a
/// Z-Stack bug that drops them from its tables.
pub async fn run(client: &znp::Client, path: &Path, db: Option<&Database>) -> anyhow::Result<()> {
    let backup = znp::backup::read(client)
        .await
        .context("reading the backup from the adapter")?;
    let mut doc = to_json(&backup, &now_rfc3339());
    if let (Some(db), Ok(old)) = (db, fs::read_to_string(path)) {
        let known: HashSet<String> = db
            .devices()
            .map(|d| d.ieee_addr.to_string().trim_start_matches("0x").to_owned())
            .collect();
        let kept = keep_lost_devices(&mut doc, &old, &known);
        if kept > 0 {
            tracing::warn!(
                kept,
                "devices missing from the adapter kept from the previous backup"
            );
        }
    }
    write_private(path, &serde_json::to_string_pretty(&doc)?)?;
    tracing::info!(
        path = %path.display(),
        pan_id = format!("0x{:04x}", backup.pan_id),
        channel = backup.channel,
        devices = doc["devices"].as_array().map_or(0, Vec::len),
        "coordinator backup written; it holds the network key, keep it private"
    );
    Ok(())
}

pub fn to_json(backup: &Backup, date: &str) -> Value {
    json!({
        "metadata": {
            "format": FORMAT,
            "version": 1,
            "source": concat!("z2m-rs@", env!("CARGO_PKG_VERSION")),
            "internal": {
                "date": date,
                "znpVersion": znp::backup::PRODUCT_ZSTACK_3X0,
            },
        },
        "stack_specific": {
            "zstack": backup.tclk_seed.map(|seed| json!({ "tclk_seed": hex(&seed) })).unwrap_or(json!({})),
        },
        "coordinator_ieee": hex(&backup.coordinator_ieee),
        "pan_id": format!("{:x}", backup.pan_id),
        "extended_pan_id": hex(&backup.extended_pan_id),
        "nwk_update_id": backup.nwk_update_id,
        "security_level": backup.security_level,
        "channel": backup.channel,
        "channel_mask": backup.channel_mask,
        "network_key": {
            "key": hex(&backup.network_key),
            "sequence_number": backup.network_key_sequence,
            "frame_counter": backup.network_key_frame_counter,
        },
        "devices": backup.devices.iter().map(device_json).collect::<Vec<_>>(),
    })
}

fn device_json(device: &BackupDevice) -> Value {
    let mut out = json!({
        "nwk_address": device.nwk_address.map(|a| format!("{a:x}")),
        "ieee_address": hex(&device.ieee),
        "is_child": device.is_child,
    });
    if let Some(key) = &device.link_key {
        out["link_key"] = json!({
            "key": hex(&key.key),
            "rx_counter": key.rx_counter,
            "tx_counter": key.tx_counter,
        });
    }
    out
}

/// Appends devices of `old` that have a link key, are in `known` and are
/// missing from `doc`. Returns how many were kept. An old backup of another
/// network (say, before `--form-network`) contributes nothing.
fn keep_lost_devices(doc: &mut Value, old: &str, known: &HashSet<String>) -> usize {
    let Ok(old) = serde_json::from_str::<Value>(old) else {
        return 0;
    };
    if old["metadata"]["format"] != FORMAT || old["extended_pan_id"] != doc["extended_pan_id"] {
        return 0;
    }
    let devices = doc["devices"].as_array_mut().expect("devices is an array");
    let present: HashSet<String> = devices
        .iter()
        .filter_map(|d| d["ieee_address"].as_str().map(str::to_owned))
        .collect();
    let lost: Vec<Value> = old["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d.get("link_key").is_some_and(|k| !k.is_null()))
        .filter(|d| {
            d["ieee_address"]
                .as_str()
                .is_some_and(|ieee| known.contains(ieee) && !present.contains(ieee))
        })
        .cloned()
        .collect();
    let kept = lost.len();
    devices.extend(lost);
    kept
}

/// Writes through a temporary file, readable by the owner only: the backup holds the network key.
fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `2026-12-04T15:40:05.000Z`, like JavaScript's `toISOString`.
fn now_rfc3339() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339(since.as_secs(), since.subsec_millis())
}

fn rfc3339(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use znp::backup::LinkKey;

    fn sample() -> Backup {
        Backup {
            coordinator_ieee: [0x00, 0x12, 0x4b, 0x00, 0x09, 0xd6, 0x9f, 0x77],
            pan_id: 0x71c0,
            extended_pan_id: [0xdd; 8],
            channel: 11,
            channel_mask: vec![11],
            nwk_update_id: 0,
            security_level: 5,
            network_key: [0x01; 16],
            network_key_sequence: 0,
            network_key_frame_counter: 16754,
            network_key_distribute: false,
            tclk_seed: Some([0xab; 16]),
            devices: vec![BackupDevice {
                nwk_address: Some(0x0a1b),
                ieee: [0xa4, 0xc1, 0x38, 0x00, 0x00, 0x00, 0x00, 0x01],
                is_child: false,
                link_key: Some(LinkKey {
                    key: [0x02; 16],
                    rx_counter: 3,
                    tx_counter: 4,
                }),
            }],
        }
    }

    #[test]
    fn writes_zigbee2mqtt_field_formats() {
        let doc = to_json(&sample(), "2026-12-04T15:40:05.000Z");
        assert_eq!(doc["metadata"]["format"], FORMAT);
        assert_eq!(doc["pan_id"], "71c0");
        assert_eq!(doc["coordinator_ieee"], "00124b0009d69f77");
        assert_eq!(doc["channel_mask"], json!([11]));
        assert_eq!(doc["network_key"]["frame_counter"], 16754);
        assert_eq!(
            doc["stack_specific"]["zstack"]["tclk_seed"],
            "ab".repeat(16)
        );
        let device = &doc["devices"][0];
        assert_eq!(device["nwk_address"], "a1b");
        assert_eq!(device["ieee_address"], "a4c1380000000001");
        assert_eq!(device["link_key"]["tx_counter"], 4);
    }

    #[test]
    fn keeps_lost_devices_known_to_the_database() {
        let mut doc = to_json(&sample(), "x");
        doc["devices"] = json!([]);
        let old = serde_json::to_string(&to_json(&sample(), "x")).unwrap();
        let unknown = HashSet::new();
        assert_eq!(keep_lost_devices(&mut doc, &old, &unknown), 0);
        let known = HashSet::from(["a4c1380000000001".to_owned()]);
        assert_eq!(keep_lost_devices(&mut doc, &old, &known), 1);
        // Already present now: not added twice.
        assert_eq!(keep_lost_devices(&mut doc, &old, &known), 0);
    }

    #[test]
    fn keeps_nothing_from_another_network() {
        let mut doc = to_json(&sample(), "x");
        doc["devices"] = json!([]);
        let other = Backup {
            extended_pan_id: [0xee; 8],
            ..sample()
        };
        let old = serde_json::to_string(&to_json(&other, "x")).unwrap();
        let known = HashSet::from(["a4c1380000000001".to_owned()]);
        assert_eq!(keep_lost_devices(&mut doc, &old, &known), 0);
    }

    #[test]
    fn formats_dates_like_javascript() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_796_398_805, 7), "2026-12-04T15:40:05.007Z");
        assert_eq!(rfc3339(951_782_400, 0), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn backup_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordinator_backup.json");
        write_private(&path, "{}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
