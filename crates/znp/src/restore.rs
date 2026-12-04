//! Restoring a coordinator backup onto a Z-Stack 3.x.0 adapter.
//!
//! Follows zigbee-herdsman's `beginRestore` (`adapter/zstack/adapter/manager.ts`)
//! and `restoreBackup` (`adapter-backup.ts`): commission a throwaway network so
//! Z-Stack allocates its NV structures, overwrite them with the backup, write
//! the commissioning items of the backed-up network, reset and start it.
//! Frame counters are raised by [`COUNTER_MARGIN`] so devices do not reject
//! frames as replays.

use crate::backup::{layout, Backup, BackupDevice, Field, Nib, NIB_FIELDS};
use crate::commission::{self, NetworkOptions, Timing};
use crate::mt::{self, Eui64};
use crate::nv::{self, ex, item};
use crate::{client, Client, Error, Subsystem};

/// Added to every restored outgoing frame counter, as zigbee-herdsman does.
pub const COUNTER_MARGIN: u32 = 2500;

const ADDRMGR_USER_DEFAULT: u8 = 0x00;
const ADDRMGR_USER_ASSOC: u8 = 0x01;
const ADDRMGR_USER_SECURITY: u8 = 0x02;
/// Network address of a device whose address is not known.
const NULL_NODE_ID: u16 = 0xFFFE;
/// `ZDSecMgr_Authenticated_CBCK`.
const AUTHENTICATED_CBCK: u8 = 0x01;
/// TCLK entry `keyAttributes`: key derived from the seed.
const TCLK_KEY_ATTRIBUTES: u8 = 2;

/// The network options a backup describes.
pub fn network_options(backup: &Backup) -> NetworkOptions {
    NetworkOptions {
        pan_id: backup.pan_id,
        extended_pan_id: le(backup.extended_pan_id),
        channels: if backup.channel_mask.is_empty() {
            vec![backup.channel]
        } else {
            backup.channel_mask.clone()
        },
        network_key: backup.network_key,
        network_key_distribute: backup.network_key_distribute,
    }
}

/// Erases the adapter and restores `backup` onto it, then starts the network.
/// `provisional` is the throwaway network formed first; give it random values.
pub async fn restore(
    client: &Client,
    backup: &Backup,
    provisional: &NetworkOptions,
    timing: Timing,
) -> Result<mt::NetworkInfo, Error> {
    let options = network_options(backup);
    options.validate()?;
    provisional.validate()?;
    commission::require_zstack_3x0(client, "restore").await?;

    tracing::info!("forming a provisional network");
    commission::commission(client, provisional, timing).await?;

    tracing::info!(devices = backup.devices.len(), "writing the backup");
    let nib = nv::read_item(client, item::NIB)
        .await?
        .ok_or_else(|| Error::Unsupported("provisional network has no NIB".into()))?;
    let aligned = is_aligned(&nib)?;
    let nib = patch_nib(nib, backup)?;
    let capacity = Capacity {
        addr_mgr: nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::ADDRMGR)
            .await?
            .len(),
        sec_mgr: sec_mgr_capacity(
            nv::read_item(client, item::APS_LINK_KEY_TABLE)
                .await?
                .as_deref(),
            aligned,
        )?,
        aps_keys: nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::APS_KEY_DATA_TABLE)
            .await?
            .len(),
        tclk: nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::TCLK_TABLE)
            .await?
            .len(),
        sec_material: nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::NWK_SEC_MATERIAL_TABLE)
            .await?
            .len(),
    };
    let tables = build_tables(backup, capacity, aligned)?;

    nv::write_item(client, item::EXTADDR, &le(backup.coordinator_ieee).0).await?;
    nv::write_item(client, item::NIB, &nib).await?;
    let mut key_info = vec![backup.network_key_sequence];
    key_info.extend_from_slice(&backup.network_key);
    nv::update_item(client, item::NWK_ACTIVE_KEY_INFO, &key_info).await?;
    nv::update_item(client, item::NWK_ALTERN_KEY_INFO, &key_info).await?;
    if let Some(seed) = backup.tclk_seed {
        nv::write_item(client, item::TCLK_SEED, &seed).await?;
    }
    write_table(client, ex::NWK_SEC_MATERIAL_TABLE, &tables.sec_material).await?;
    write_table(client, ex::ADDRMGR, &tables.addr_mgr).await?;
    nv::write_item(client, item::APS_LINK_KEY_TABLE, &tables.sec_mgr).await?;
    write_table(client, ex::APS_KEY_DATA_TABLE, &tables.aps_keys).await?;
    write_table(client, ex::TCLK_TABLE, &tables.tclk).await?;

    commission::write_commissioning_items(client, &options).await?;

    tracing::info!("starting the restored network");
    // zigbee-herdsman lets the adapter settle for a second (or the poll interval, if shorter).
    tokio::time::sleep(std::time::Duration::from_secs(1).min(timing.nib_poll)).await;
    nv::reset(client, timing.reset).await?;
    let mut events = client.subscribe();
    mt::startup_from_app(client, 100).await?;
    client::wait_for_areq(
        &mut events,
        timing.startup,
        Subsystem::Zdo,
        mt::zdo::STATE_CHANGE_IND,
        |d| d.first() == Some(&mt::DEV_ZB_COORD),
    )
    .await?;
    commission::write_configured_flag(client).await?;
    mt::network_info(client).await
}

async fn write_table(client: &Client, id: u16, entries: &[Vec<u8>]) -> Result<(), Error> {
    for (sub_id, entry) in entries.iter().enumerate() {
        nv::write_ex_entry(client, ex::SYSTEM_ZSTACK, id, sub_id as u16, entry).await?;
    }
    Ok(())
}

/// Whether the adapter pads 16- and 32-bit fields to 2 bytes, told by the NIB's length.
fn is_aligned(nib: &[u8]) -> Result<bool, Error> {
    let unaligned = NIB_FIELDS
        .iter()
        .map(|f| match f {
            Field::U8 => 1,
            Field::U16 => 2,
            Field::U32 => 4,
            Field::Bytes(n) => *n,
        })
        .sum::<usize>();
    layout(NIB_FIELDS, nib, "NIB")?;
    Ok(nib.len() != unaligned)
}

/// The provisional NIB with the backed-up network's identity, layout kept.
fn patch_nib(mut nib: Vec<u8>, backup: &Backup) -> Result<Vec<u8>, Error> {
    let at = layout(NIB_FIELDS, &nib, "NIB")?;
    let logical_channel = if backup.channel != 0 {
        backup.channel
    } else {
        *backup.channel_mask.first().unwrap_or(&0)
    };
    nib[at[12]] = backup.security_level;
    nib[at[20]] = logical_channel;
    nib[at[23]..at[23] + 2].copy_from_slice(&backup.pan_id.to_le_bytes());
    let mask = commission::channel_mask(&network_options(backup).channels);
    nib[at[25]..at[25] + 4].copy_from_slice(&mask.to_le_bytes());
    nib[at[33]..at[33] + 8].copy_from_slice(&le(backup.extended_pan_id).0);
    nib[at[48]] = backup.nwk_update_id;
    let check = Nib::parse(&nib)?;
    debug_assert_eq!(check.pan_id, backup.pan_id);
    Ok(nib)
}

/// Number of entries in each table of the adapter.
#[derive(Clone, Copy, Debug)]
struct Capacity {
    addr_mgr: usize,
    sec_mgr: usize,
    aps_keys: usize,
    tclk: usize,
    sec_material: usize,
}

/// Serialised table entries, ready to write.
#[derive(Debug, PartialEq)]
struct Tables {
    addr_mgr: Vec<Vec<u8>>,
    /// One item: used count, then every entry.
    sec_mgr: Vec<u8>,
    aps_keys: Vec<Vec<u8>>,
    tclk: Vec<Vec<u8>>,
    sec_material: Vec<Vec<u8>>,
}

fn sec_mgr_capacity(item: Option<&[u8]>, aligned: bool) -> Result<usize, Error> {
    let len = item.map_or(0, <[u8]>::len);
    let entry = if aligned { 6 } else { 5 };
    match len.checked_sub(2) {
        Some(entries) if entries % entry == 0 => Ok(entries / entry),
        None if len == 0 => Ok(0),
        _ => Err(Error::Malformed {
            what: "security manager table",
            len,
        }),
    }
}

fn build_tables(backup: &Backup, capacity: Capacity, aligned: bool) -> Result<Tables, Error> {
    let w = Writer { aligned };
    let full = |table: &'static str, size: usize| {
        Error::Unsupported(format!(
            "the adapter's {table} table is too small for this backup ({size} entries)"
        ))
    };
    let mut addr_mgr = Vec::new();
    let mut sec_mgr = Vec::new();
    let mut aps_keys = Vec::new();
    let mut tclk = Vec::new();

    for device in backup
        .devices
        .iter()
        .filter(|d| d.is_child || d.link_key.is_some())
    {
        let ami = addr_mgr.len();
        if ami == capacity.addr_mgr {
            return Err(full("address manager", capacity.addr_mgr));
        }
        let mut user = if device.is_child {
            ADDRMGR_USER_ASSOC
        } else {
            ADDRMGR_USER_DEFAULT
        };
        let ext_addr = le(device.ieee).0;
        if let Some(key) = &device.link_key {
            user |= ADDRMGR_USER_SECURITY;
            match backup.tclk_seed.and_then(|seed| seed_shift(device, seed)) {
                Some(shift) => {
                    if tclk.len() == capacity.tclk {
                        return Err(full("TCLK", capacity.tclk));
                    }
                    tclk.push(w.entry(0x00, |e| {
                        e.u32(key.tx_counter.saturating_add(COUNTER_MARGIN));
                        e.u32(key.rx_counter);
                        e.bytes(&ext_addr);
                        e.u8(TCLK_KEY_ATTRIBUTES);
                        e.u8(0);
                        e.u8(shift);
                    }));
                }
                None => {
                    if aps_keys.len() == capacity.aps_keys {
                        return Err(full("APS link key", capacity.aps_keys));
                    }
                    if sec_mgr.len() == capacity.sec_mgr {
                        return Err(full("security manager", capacity.sec_mgr));
                    }
                    let key_nv_id = aps_keys.len() as u16;
                    aps_keys.push(w.entry(0x00, |e| {
                        e.bytes(&key.key);
                        e.u32(key.tx_counter.saturating_add(COUNTER_MARGIN));
                        e.u32(key.rx_counter);
                    }));
                    sec_mgr.push(w.entry(0x00, |e| {
                        e.u16(ami as u16);
                        e.u16(key_nv_id);
                        e.u8(AUTHENTICATED_CBCK);
                    }));
                }
            }
        }
        addr_mgr.push(w.entry(0xFF, |e| {
            e.u8(user);
            e.u16(device.nwk_address.unwrap_or(NULL_NODE_ID));
            e.bytes(&ext_addr);
        }));
    }

    let empty_addr = w.entry(0xFF, |e| {
        e.u8(0);
        e.u16(0);
        e.bytes(&[0; 8]);
    });
    let empty_sec_mgr = w.entry(0x00, |e| {
        e.u16(0xFFFE);
        e.u16(0);
        e.u8(0);
    });
    let empty_aps = w.entry(0x00, |e| {
        e.bytes(&[0; 16]);
        e.u32(0);
        e.u32(0);
    });
    let empty_tclk = w.entry(0x00, |e| {
        e.u32(0);
        e.u32(0);
        e.bytes(&[0; 8]);
        e.u8(0);
        e.u8(0);
        e.u8(0);
    });

    let used_sec_mgr = sec_mgr.len() as u16;
    sec_mgr.resize(capacity.sec_mgr, empty_sec_mgr);
    let mut sec_mgr_item = used_sec_mgr.to_le_bytes().to_vec();
    sec_mgr_item.extend(sec_mgr.concat());
    addr_mgr.resize(capacity.addr_mgr, empty_addr);
    aps_keys.resize(capacity.aps_keys, empty_aps);
    tclk.resize(capacity.tclk, empty_tclk);

    // First entry: this network; last entry: the generic one (extended PAN ID all ones).
    let frame_counter = backup
        .network_key_frame_counter
        .saturating_add(COUNTER_MARGIN);
    let material = |ext_pan_id: [u8; 8]| {
        w.entry(0x00, |e| {
            e.u32(frame_counter);
            e.bytes(&ext_pan_id);
        })
    };
    let mut sec_material = vec![
        w.entry(0x00, |e| {
            e.u32(0);
            e.bytes(&[0; 8]);
        });
        capacity.sec_material
    ];
    if let Some(first) = sec_material.first_mut() {
        *first = material(le(backup.extended_pan_id).0);
    }
    if let Some(last) = sec_material.last_mut() {
        *last = material([0xFF; 8]);
    }

    Ok(Tables {
        addr_mgr,
        sec_mgr: sec_mgr_item,
        aps_keys,
        tclk,
        sec_material,
    })
}

/// The seed shift that derives `device`'s link key from `seed`, if any does.
fn seed_shift(device: &BackupDevice, seed: [u8; 16]) -> Option<u8> {
    let key = device.link_key.as_ref()?.key;
    let addr = le(device.ieee).0;
    let mut recovered = [0u8; 16];
    for (i, r) in recovered.iter_mut().enumerate() {
        *r = key[i] ^ addr[i % 8];
    }
    // Key = seed rotated left by the shift, so rotating it right by the shift gives the seed.
    (0..16u8).find(|&shift| {
        let mut rotated = recovered;
        rotated.rotate_right(usize::from(shift));
        rotated == seed
    })
}

/// A big-endian address as Z-Stack stores it.
fn le(be: [u8; 8]) -> Eui64 {
    let mut a = be;
    a.reverse();
    Eui64(a)
}

/// Serialises NV structures the way zigbee-herdsman does: packed, or with 16-
/// and 32-bit fields 2-byte aligned and the total padded to an even length.
#[derive(Clone, Copy)]
struct Writer {
    aligned: bool,
}

struct Entry {
    buf: Vec<u8>,
    aligned: bool,
    pad: u8,
}

impl Writer {
    fn entry(self, pad: u8, fill: impl FnOnce(&mut Entry)) -> Vec<u8> {
        let mut e = Entry {
            buf: Vec::new(),
            aligned: self.aligned,
            pad,
        };
        fill(&mut e);
        e.align();
        e.buf
    }
}

impl Entry {
    fn align(&mut self) {
        if self.aligned && self.buf.len() % 2 == 1 {
            self.buf.push(self.pad);
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.align();
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.align();
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::LinkKey;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const SEED: [u8; 16] = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10,
    ];

    /// The key Z-Stack derives for `ieee` (big-endian) with `shift`.
    fn derived(ieee: [u8; 8], shift: usize) -> [u8; 16] {
        let mut key = [0u8; 16];
        for (i, k) in key.iter_mut().enumerate() {
            *k = SEED[(i + shift) % 16] ^ ieee[7 - i % 8];
        }
        key
    }

    fn device(ieee: u8, is_child: bool, key: Option<[u8; 16]>) -> BackupDevice {
        BackupDevice {
            nwk_address: Some(0x1000 + u16::from(ieee)),
            ieee: [0xa4, 0xc1, 0x38, 0, 0, 0, 0, ieee],
            is_child,
            link_key: key.map(|key| LinkKey {
                key,
                rx_counter: 7,
                tx_counter: 9,
            }),
        }
    }

    fn backup(devices: Vec<BackupDevice>) -> Backup {
        Backup {
            coordinator_ieee: [0x00, 0x12, 0x4b, 0x00, 0x09, 0xd6, 0x9f, 0x77],
            pan_id: 0x71c0,
            extended_pan_id: [0x00, 0x12, 0x4b, 0x00, 0x09, 0xd6, 0x9f, 0x77],
            channel: 11,
            channel_mask: vec![11],
            nwk_update_id: 3,
            security_level: 5,
            network_key: [0x01; 16],
            network_key_sequence: 0,
            network_key_frame_counter: 16754,
            network_key_distribute: false,
            tclk_seed: Some(SEED),
            devices,
        }
    }

    const CAPACITY: Capacity = Capacity {
        addr_mgr: 4,
        sec_mgr: 3,
        aps_keys: 3,
        tclk: 3,
        sec_material: 3,
    };

    #[test]
    fn recovers_the_seed_shift_of_derived_keys() {
        let ieee = [0xa4, 0xc1, 0x38, 0, 0, 0, 0, 1];
        for shift in [0, 5, 15] {
            let d = device(1, false, Some(derived(ieee, shift)));
            assert_eq!(seed_shift(&d, SEED), Some(shift as u8));
        }
        assert_eq!(seed_shift(&device(1, false, Some([0x55; 16])), SEED), None);
    }

    #[test]
    fn builds_aligned_tables_like_zigbee_herdsman() {
        let ieee2 = [0xa4, 0xc1, 0x38, 0, 0, 0, 0, 2];
        let devices = vec![
            // A sleepy child with no key of its own.
            device(1, true, None),
            // A router whose key comes from the seed: TCLK table.
            device(2, false, Some(derived(ieee2, 4))),
            // A device with an installed key: APS key data and security manager.
            device(3, false, Some([0x33; 16])),
            // Neither a child nor keyed: not restored.
            device(4, false, None),
        ];
        let t = build_tables(&backup(devices), CAPACITY, true).unwrap();

        assert_eq!(
            t.addr_mgr,
            vec![
                hex("01ff0110010000000038c1a4"),
                hex("02ff0210020000000038c1a4"),
                hex("02ff0310030000000038c1a4"),
                hex("00ff00000000000000000000"),
            ]
        );
        assert_eq!(
            t.tclk,
            vec![
                // tx 9 + 2500, rx 7, address, attributes 2, type 0, shift 4, padding.
                hex("cd09000007000000020000000038c1a402000400"),
                vec![0; 20],
                vec![0; 20],
            ]
        );
        let mut aps = vec![0x33; 16];
        aps.extend_from_slice(&hex("cd09000007000000"));
        assert_eq!(t.aps_keys, vec![aps, vec![0; 24], vec![0; 24]]);
        // One used entry: address manager index 2, key 0, authenticated.
        assert_eq!(t.sec_mgr, hex("0100020000000100feff00000000feff00000000"));
        // Frame counter 16754 + 2500, this network first and the generic entry last.
        assert_eq!(
            t.sec_material,
            vec![
                hex("364b0000779fd609004b1200"),
                vec![0; 12],
                hex("364b0000ffffffffffffffff"),
            ]
        );
    }

    #[test]
    fn packed_tables_have_no_padding() {
        let t = build_tables(&backup(vec![device(1, true, None)]), CAPACITY, false).unwrap();
        // User, network address 0x1001, address; no padding byte.
        assert_eq!(t.addr_mgr[0], hex("010110010000000038c1a4"));
        assert_eq!(t.tclk[0].len(), 19);
        assert_eq!(t.sec_mgr.len(), 2 + 3 * 5);
    }

    #[test]
    fn refuses_a_backup_larger_than_the_tables() {
        let devices = (1..=5).map(|i| device(i, true, None)).collect();
        let err = build_tables(&backup(devices), CAPACITY, true).unwrap_err();
        assert!(err.to_string().contains("address manager"), "{err}");
    }

    #[test]
    fn patches_the_nib_in_place() {
        // Aligned NIB from zigbee-herdsman's structs test.
        let nib = hex("fb050279147900640000000105018f000700020d1e000000150000000000000000000000ffff0800000020000f0f0400010000000100000000779fd609004b1200010000000000000000000000000000000000000000000000000000000000000000000000003c0c0001780a0100000006020000");
        assert!(is_aligned(&nib).unwrap());
        let patched = patch_nib(nib.clone(), &backup(vec![])).unwrap();
        assert_eq!(patched.len(), nib.len());
        let parsed = Nib::parse(&patched).unwrap();
        assert_eq!((parsed.pan_id, parsed.logical_channel), (0x71c0, 11));
    }

    #[test]
    fn security_manager_capacity_follows_alignment() {
        assert_eq!(sec_mgr_capacity(Some(&[0; 2 + 6 * 4]), true).unwrap(), 4);
        assert_eq!(sec_mgr_capacity(Some(&[0; 2 + 5 * 4]), false).unwrap(), 4);
        assert_eq!(sec_mgr_capacity(None, true).unwrap(), 0);
        assert!(sec_mgr_capacity(Some(&[0; 7]), true).is_err());
    }
}
