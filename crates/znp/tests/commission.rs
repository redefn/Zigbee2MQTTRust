//! Forms a network on a fake Z-Stack 3.x.0 adapter that keeps legacy NV items in memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use znp::backup::{Backup, BackupDevice, LinkKey};
use znp::commission::{self, NetworkOptions, Timing};
use znp::mt::Eui64;
use znp::nv::{cmd, ex, item};
use znp::restore;
use znp::{Client, Frame, FrameType, Subsystem, ZnpCodec};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// Aligned NIB from zigbee-herdsman's structs test: channel 21, no PAN ID.
const NIB: &str = "fb050279147900640000000105018f000700020d1e000000150000000000000000000000ffff0800000020000f0f0400010000000100000000779fd609004b1200010000000000000000000000000000000000000000000000000000000000000000000000003c0c0001780a0100000006020000";

#[derive(Default)]
struct Adapter {
    items: HashMap<u16, Vec<u8>>,
    /// Z-Stack 3.x.0 extended tables, by item id.
    tables: HashMap<u16, Vec<Vec<u8>>>,
    /// Requests and resets in order, e.g. `write 0x0003 03`, `reset`.
    log: Vec<String>,
    /// PAN ID the adapter ends up with instead of the configured one.
    collision_pan_id: Option<u16>,
}

impl Adapter {
    /// Answers one frame from the host with the frames the adapter sends back.
    fn handle(&mut self, req: &Frame) -> Vec<Frame> {
        let u16_at = |i: usize| u16::from_le_bytes([req.data[i], req.data[i + 1]]);
        let srsp = |data: Vec<u8>| Frame::new(FrameType::Srsp, req.subsystem, req.command, data);
        match (req.subsystem, req.command) {
            (Subsystem::Sys, cmd::RESET_REQ) => {
                self.log.push("reset".into());
                if self.items.get(&item::STARTUP_OPTION) == Some(&vec![3]) {
                    // Clearing keeps the item that asked for it, as Z-Stack does.
                    self.items.retain(|id, _| *id == item::STARTUP_OPTION);
                    self.tables.clear();
                }
                vec![Frame::new(
                    FrameType::Areq,
                    Subsystem::Sys,
                    cmd::RESET_IND,
                    vec![0, 2, 1, 2, 7, 1],
                )]
            }
            (Subsystem::Sys, cmd::GET_EXT_ADDR) => vec![srsp(
                self.items
                    .get(&item::EXTADDR)
                    .cloned()
                    .unwrap_or_else(|| hex("0102030405060708")),
            )],
            (Subsystem::Sys, cmd::NV_LENGTH) => {
                let entry = self.ex_entry(u16_at(1), u16_at(3));
                vec![srsp(vec![entry.map_or(0, Vec::len) as u8, 0, 0, 0])]
            }
            (Subsystem::Sys, cmd::NV_READ) => {
                let entry = self.ex_entry(u16_at(1), u16_at(3)).unwrap();
                vec![srsp([&[0, entry.len() as u8][..], entry].concat())]
            }
            (Subsystem::Sys, cmd::NV_CREATE) => {
                let table = self.tables.entry(u16_at(1)).or_default();
                assert_eq!(
                    table.len(),
                    u16_at(3) as usize,
                    "entries are created in order"
                );
                table.push(vec![0; req.data[5] as usize]);
                vec![srsp(vec![0])]
            }
            (Subsystem::Sys, cmd::NV_WRITE) => {
                let (id, sub, len) = (u16_at(1), u16_at(3) as usize, req.data[7] as usize);
                let entry = &mut self.tables.get_mut(&id).unwrap()[sub];
                assert_eq!(entry.len(), len, "entries are written whole");
                entry.copy_from_slice(&req.data[8..8 + len]);
                vec![srsp(vec![0])]
            }
            (Subsystem::Zdo, 0x40) => {
                self.log.push("startup".into());
                vec![
                    srsp(vec![0]),
                    Frame::new(FrameType::Areq, Subsystem::Zdo, 0xC0, vec![9]),
                ]
            }
            (Subsystem::Sys, 0x02) => vec![srsp(vec![2, 1, 2, 7, 1, 0x86, 0x0b, 0x35, 0x01])],
            (Subsystem::Sys, cmd::OSAL_NV_LENGTH) => {
                let len = self.items.get(&u16_at(0)).map_or(0, Vec::len) as u16;
                vec![srsp(len.to_le_bytes().to_vec())]
            }
            (Subsystem::Sys, cmd::OSAL_NV_READ_EXT) => {
                let value = &self.items[&u16_at(0)][u16_at(2) as usize..];
                vec![srsp([&[0, value.len() as u8][..], value].concat())]
            }
            (Subsystem::Sys, cmd::OSAL_NV_ITEM_INIT) => {
                let (id, len) = (u16_at(0), u16_at(2) as usize);
                self.items.insert(id, vec![0; len]);
                vec![srsp(vec![0x09])]
            }
            (Subsystem::Sys, cmd::OSAL_NV_WRITE_EXT) => {
                let (id, offset, len) = (u16_at(0), u16_at(2) as usize, u16_at(4) as usize);
                let value = &req.data[6..6 + len];
                self.log.push(format!("write 0x{id:04x} {}", to_hex(value)));
                self.items.get_mut(&id).unwrap()[offset..offset + len].copy_from_slice(value);
                vec![srsp(vec![0])]
            }
            (Subsystem::Sys, cmd::OSAL_NV_DELETE) => {
                self.log.push(format!("delete 0x{:04x}", u16_at(0)));
                self.items.remove(&u16_at(0));
                vec![srsp(vec![0])]
            }
            (Subsystem::AppCnf, commission::cmd::BDB_SET_CHANNEL) => {
                self.log.push(format!("channel {}", to_hex(&req.data)));
                vec![srsp(vec![0])]
            }
            (Subsystem::AppCnf, commission::cmd::BDB_START_COMMISSIONING) => {
                self.log.push(format!("commission {}", to_hex(&req.data)));
                // The fixture has no PAN ID yet (0xffff, its first such bytes); take the configured one.
                let mut nib = hex(NIB);
                let at = nib.windows(2).position(|w| w == [0xFF, 0xFF]).unwrap();
                nib[at..at + 2].copy_from_slice(&self.items[&item::PANID]);
                self.items.insert(item::NIB, nib);
                // Z-Stack allocates its tables (aligned entries) when it forms a network.
                let mut key_info = vec![0];
                key_info.extend_from_slice(&self.items[&item::PRECFGKEY]);
                self.items.insert(item::NWK_ACTIVE_KEY_INFO, key_info);
                let mut sec_mgr = vec![0, 0];
                sec_mgr.extend(hex("feff00000000").repeat(TABLE_SIZE));
                self.items.insert(item::APS_LINK_KEY_TABLE, sec_mgr);
                for (id, len) in [
                    (ex::ADDRMGR, 12),
                    (ex::TCLK_TABLE, 20),
                    (ex::APS_KEY_DATA_TABLE, 24),
                    (ex::NWK_SEC_MATERIAL_TABLE, 12),
                ] {
                    self.tables.insert(id, vec![vec![0; len]; TABLE_SIZE]);
                }
                vec![
                    srsp(vec![0]),
                    Frame::new(FrameType::Areq, Subsystem::Zdo, 0xC0, vec![9]),
                ]
            }
            (Subsystem::Zdo, 0x50) => {
                let pan_id = self.collision_pan_id.unwrap_or_else(|| {
                    u16::from_le_bytes(self.items[&item::PANID][..].try_into().unwrap())
                });
                let mut data = vec![0x00, 0x00, 9];
                data.extend_from_slice(&pan_id.to_le_bytes());
                data.extend_from_slice(&[0xFF, 0xFF]);
                data.extend_from_slice(&self.items[&item::EXTENDED_PAN_ID]);
                data.extend_from_slice(&[0; 8]);
                data.push(15);
                vec![srsp(data)]
            }
            _ => panic!("unexpected request {req:?}"),
        }
    }
}

impl Adapter {
    fn ex_entry(&self, id: u16, sub: u16) -> Option<&Vec<u8>> {
        self.tables.get(&id).and_then(|t| t.get(sub as usize))
    }
}

/// Entries per table on the fake adapter.
const TABLE_SIZE: usize = 8;

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn start(adapter: Adapter) -> (Client, Arc<Mutex<Adapter>>) {
    let (host, coordinator) = tokio::io::duplex(4096);
    let adapter = Arc::new(Mutex::new(adapter));
    let shared = adapter.clone();
    tokio::spawn(async move {
        let mut framed = Framed::new(coordinator, ZnpCodec);
        while let Some(Ok(req)) = framed.next().await {
            let replies = shared.lock().unwrap().handle(&req);
            for frame in replies {
                framed.send(frame).await.unwrap();
            }
        }
    });
    let client = Client::spawn(host)
        .0
        .with_timeout(Duration::from_millis(500));
    (client, adapter)
}

fn options() -> NetworkOptions {
    NetworkOptions {
        pan_id: 0x1a62,
        extended_pan_id: Eui64(hex("779fd609004b1200").try_into().unwrap()),
        channels: vec![15, 20],
        network_key: [0x42; 16],
        network_key_distribute: false,
    }
}

fn timing() -> Timing {
    Timing {
        reset: Duration::from_millis(500),
        formation: Duration::from_millis(500),
        startup: Duration::from_millis(500),
        nib_poll: Duration::from_millis(10),
        nib_reads: 3,
    }
}

/// An adapter that holds an old network and has been configured before.
fn old_network() -> Adapter {
    Adapter {
        items: HashMap::from([
            (item::NIB, vec![0xAA; 116]),
            (item::PANID, vec![0xc0, 0x71]),
            (item::HAS_CONFIGURED_ZSTACK3, vec![0x55]),
        ]),
        ..Adapter::default()
    }
}

#[tokio::test]
async fn forms_a_network_like_zigbee_herdsman() {
    let (client, adapter) = start(old_network());
    let info = commission::form(&client, &options(), timing())
        .await
        .unwrap();
    assert_eq!(info.pan_id, 0x1a62);
    assert_eq!(info.ext_pan_id, options().extended_pan_id);

    let adapter = adapter.lock().unwrap();
    let key = "42".repeat(16);
    let expected = [
        "delete 0x0021",
        "write 0x0003 03",
        "reset",
        "write 0x0003 00",
        "write 0x0087 00",
        "write 0x008f 01",
        // Channels 15 and 20.
        "write 0x0084 00801000",
        "write 0x0083 621a",
        "write 0x002d 779fd609004b1200",
        "write 0x0047 779fd609004b1200",
        "write 0x0063 00",
        &format!("write 0x0062 {key}"),
        "channel 0100801000",
        "channel 0000000000",
        "commission 04",
        "write 0x0060 55",
    ];
    assert_eq!(adapter.log, expected);
}

#[tokio::test]
async fn reports_a_pan_id_collision_and_leaves_the_adapter_unconfigured() {
    let (client, adapter) = start(Adapter {
        collision_pan_id: Some(0x1a63),
        ..old_network()
    });
    let err = commission::form(&client, &options(), timing())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("collision"), "{err}");
    let adapter = adapter.lock().unwrap();
    assert!(!adapter.items.contains_key(&item::HAS_CONFIGURED_ZSTACK3));
}

#[tokio::test]
async fn refuses_invalid_options_before_touching_the_adapter() {
    let (client, adapter) = start(old_network());
    let bad = NetworkOptions {
        pan_id: 0xFFFF,
        ..options()
    };
    assert!(commission::form(&client, &bad, timing()).await.is_err());
    assert!(adapter.lock().unwrap().log.is_empty());
}

fn sample_backup() -> Backup {
    let seed = [0x0f; 16];
    let router = [0xa4, 0xc1, 0x38, 0, 0, 0, 0, 0x02];
    // The key Z-Stack derives for the router from the seed with shift 0.
    let mut derived = [0u8; 16];
    for (i, k) in derived.iter_mut().enumerate() {
        *k = seed[i] ^ router[7 - i % 8];
    }
    Backup {
        coordinator_ieee: hex("00124b0009d69f77").try_into().unwrap(),
        pan_id: 0x71c0,
        extended_pan_id: hex("00124b0009d69f77").try_into().unwrap(),
        channel: 11,
        channel_mask: vec![11],
        nwk_update_id: 0,
        security_level: 5,
        network_key: [0x11; 16],
        network_key_sequence: 0,
        network_key_frame_counter: 16754,
        network_key_distribute: false,
        tclk_seed: Some(seed),
        devices: vec![
            BackupDevice {
                nwk_address: Some(0x1a2b),
                ieee: [0xa4, 0xc1, 0x38, 0, 0, 0, 0, 0x01],
                is_child: true,
                link_key: None,
            },
            BackupDevice {
                nwk_address: Some(0x3c4d),
                ieee: router,
                is_child: false,
                link_key: Some(LinkKey {
                    key: derived,
                    rx_counter: 5,
                    tx_counter: 9,
                }),
            },
            BackupDevice {
                nwk_address: Some(0x5e6f),
                ieee: [0xa4, 0xc1, 0x38, 0, 0, 0, 0, 0x03],
                is_child: false,
                link_key: Some(LinkKey {
                    key: [0x33; 16],
                    rx_counter: 1,
                    tx_counter: 2,
                }),
            },
        ],
    }
}

#[tokio::test]
async fn restored_adapter_backs_up_the_same_network() {
    let (client, adapter) = start(old_network());
    let backup = sample_backup();
    let info = restore::restore(&client, &backup, &options(), timing())
        .await
        .unwrap();
    assert_eq!(info.pan_id, 0x71c0);
    {
        let adapter = adapter.lock().unwrap();
        assert_eq!(adapter.items[&item::HAS_CONFIGURED_ZSTACK3], vec![0x55]);
        let log = &adapter.log;
        let startup = log.iter().position(|l| l == "startup").unwrap();
        assert_eq!(log[startup - 1], "reset", "starts right after a reset");
    }

    let again = znp::backup::read(&client).await.unwrap();
    let margin = restore::COUNTER_MARGIN;
    let mut expected = backup.clone();
    expected.network_key_frame_counter += margin;
    for device in &mut expected.devices {
        if let Some(key) = &mut device.link_key {
            key.tx_counter += margin;
        }
    }
    assert_eq!(again, expected);
}
