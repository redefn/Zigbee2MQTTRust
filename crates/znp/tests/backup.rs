//! Reads a backup from a fake Z-Stack 3.x.0 adapter whose NV holds one device.

use std::collections::HashMap;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use znp::nv::{cmd, ex, item};
use znp::{Client, Frame, FrameType, Subsystem, ZnpCodec};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// Aligned NIB from zigbee-herdsman's structs test: channel 21, extended PAN ID 00124b0009d69f77.
const NIB: &str = "fb050279147900640000000105018f000700020d1e000000150000000000000000000000ffff0800000020000f0f0400010000000100000000779fd609004b1200010000000000000000000000000000000000000000000000000000000000000000000000003c0c0001780a0100000006020000";

/// Device a4c1380000000001 at 0x1a2b, joined through a router (security user only).
const DEVICE_LE: [u8; 8] = [0x01, 0, 0, 0, 0, 0x38, 0xc1, 0xa4];

struct Adapter {
    items: HashMap<u16, Vec<u8>>,
    tables: HashMap<u16, Vec<Vec<u8>>>,
}

impl Adapter {
    fn new() -> Self {
        let mut key_info = vec![0x00];
        key_info.extend_from_slice(&[0x11; 16]);
        let mut addr_entry = vec![0x02, 0x00, 0x2b, 0x1a];
        addr_entry.extend_from_slice(&DEVICE_LE);
        // A network key frame counter for this network.
        let mut sec_material = 4000u32.to_le_bytes().to_vec();
        sec_material.extend_from_slice(&hex("779fd609004b1200"));
        // TCLK entry for the device, seed shift 0.
        let mut tclk = 9u32.to_le_bytes().to_vec();
        tclk.extend_from_slice(&5u32.to_le_bytes());
        tclk.extend_from_slice(&DEVICE_LE);
        tclk.extend_from_slice(&[0, 0, 0]);
        Self {
            items: HashMap::from([
                (item::NIB, hex(NIB)),
                (item::NWK_ACTIVE_KEY_INFO, key_info),
                (item::PRECFGKEYS_ENABLE, vec![0x00]),
                (item::TCLK_SEED, vec![0x0f; 16]),
                (item::APS_LINK_KEY_TABLE, vec![0x00, 0x00]),
            ]),
            tables: HashMap::from([
                (ex::ADDRMGR, vec![addr_entry]),
                (ex::NWK_SEC_MATERIAL_TABLE, vec![sec_material]),
                (ex::TCLK_TABLE, vec![tclk]),
            ]),
        }
    }

    fn reply(&self, req: &Frame) -> Vec<u8> {
        let u16_at = |i: usize| u16::from_le_bytes([req.data[i], req.data[i + 1]]);
        match req.command {
            0x02 => vec![2, 1, 2, 7, 1, 0x86, 0x0b, 0x35, 0x01],
            cmd::GET_EXT_ADDR => hex("779fd609004b1200"),
            cmd::OSAL_NV_LENGTH => {
                let len = self.items.get(&u16_at(0)).map_or(0, Vec::len) as u16;
                len.to_le_bytes().to_vec()
            }
            cmd::OSAL_NV_READ_EXT => {
                // Pages of at most 100 bytes, to exercise paging.
                let value = &self.items[&u16_at(0)];
                let page = &value[u16_at(2) as usize..];
                let page = &page[..page.len().min(100)];
                [&[0, page.len() as u8][..], page].concat()
            }
            cmd::NV_LENGTH => {
                let entry = self
                    .tables
                    .get(&u16_at(1))
                    .and_then(|t| t.get(u16_at(3) as usize));
                vec![entry.map_or(0, Vec::len) as u8, 0, 0, 0]
            }
            cmd::NV_READ => {
                let entry = &self.tables[&u16_at(1)][u16_at(3) as usize];
                [&[0, entry.len() as u8][..], entry].concat()
            }
            _ => panic!("unexpected request {req:?}"),
        }
    }
}

fn start() -> Client {
    let (host, coordinator) = tokio::io::duplex(4096);
    let adapter = Adapter::new();
    tokio::spawn(async move {
        let mut framed = Framed::new(coordinator, ZnpCodec);
        while let Some(Ok(req)) = framed.next().await {
            assert_eq!(req.subsystem, Subsystem::Sys);
            let data = adapter.reply(&req);
            let srsp = Frame::new(FrameType::Srsp, req.subsystem, req.command, data);
            framed.send(srsp).await.unwrap();
        }
    });
    Client::spawn(host)
        .0
        .with_timeout(Duration::from_millis(500))
}

#[tokio::test]
async fn reads_network_and_devices() {
    let backup = znp::backup::read(&start()).await.unwrap();
    assert_eq!(backup.coordinator_ieee, hex("00124b0009d69f77")[..]);
    assert_eq!(backup.extended_pan_id, hex("00124b0009d69f77")[..]);
    assert_eq!(backup.channel, 21);
    assert_eq!(backup.channel_mask, vec![21]);
    assert_eq!(backup.network_key, [0x11; 16]);
    assert_eq!(backup.network_key_frame_counter, 4000);
    assert!(!backup.network_key_distribute);
    assert_eq!(backup.tclk_seed, Some([0x0f; 16]));

    assert_eq!(backup.devices.len(), 1);
    let device = &backup.devices[0];
    assert_eq!(device.ieee, hex("a4c1380000000001")[..]);
    assert_eq!(device.nwk_address, Some(0x1a2b));
    assert!(!device.is_child);
    let key = device.link_key.as_ref().unwrap();
    // Seed 0x0f.. XOR the little-endian address, twice.
    let expected: Vec<u8> = DEVICE_LE
        .iter()
        .chain(&DEVICE_LE)
        .map(|b| b ^ 0x0f)
        .collect();
    assert_eq!(key.key[..], expected[..]);
    assert_eq!((key.tx_counter, key.rx_counter), (9, 5));
}
