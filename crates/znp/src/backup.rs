//! Coordinator backup: reads the network parameters, keys and device tables
//! from NV, the way zigbee-herdsman's `adapter-backup.ts` does for Z-Stack 3.x.0.
//!
//! Only reading is implemented. The result serialises to the
//! `zigpy/open-coordinator-backup` format that Zigbee2MQTT writes as
//! `coordinator_backup.json`.

use crate::mt::{self, Eui64};
use crate::nv::{self, ex, item};
use crate::{Client, Error};

/// `SYS_VERSION.product` of Z-Stack 3.x.0, the firmware on CC2652/CC1352 adapters.
pub const PRODUCT_ZSTACK_3X0: u8 = 1;

/// Network key frame counter assumed when the adapter has no security material entry.
const DEFAULT_FRAME_COUNTER: u32 = 1250;

const ADDRMGR_USER_ASSOC: u8 = 0x01;
const ADDRMGR_USER_SECURITY: u8 = 0x02;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    /// Big-endian, as written in the JSON.
    pub coordinator_ieee: [u8; 8],
    pub pan_id: u16,
    pub extended_pan_id: [u8; 8],
    pub channel: u8,
    pub channel_mask: Vec<u8>,
    pub nwk_update_id: u8,
    pub security_level: u8,
    pub network_key: [u8; 16],
    pub network_key_sequence: u8,
    pub network_key_frame_counter: u32,
    pub network_key_distribute: bool,
    pub tclk_seed: Option<[u8; 16]>,
    pub devices: Vec<BackupDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDevice {
    pub nwk_address: Option<u16>,
    /// Big-endian.
    pub ieee: [u8; 8],
    pub is_child: bool,
    pub link_key: Option<LinkKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkKey {
    pub key: [u8; 16],
    pub rx_counter: u32,
    pub tx_counter: u32,
}

/// Reads everything a backup needs. Sends only reads to the adapter.
pub async fn read(client: &Client) -> Result<Backup, Error> {
    let version = mt::version(client).await?;
    if version.product != PRODUCT_ZSTACK_3X0 {
        return Err(Error::Unsupported(format!(
            "backup supports Z-Stack 3.x.0 adapters only, this one reports product {}",
            version.product
        )));
    }
    let coordinator_ieee = be(nv::ext_addr(client).await?);
    let nib = nv::read_item(client, item::NIB)
        .await?
        .ok_or_else(|| Error::Unsupported("adapter not commissioned: no NIB".into()))?;
    let nib = Nib::parse(&nib)?;
    let key_info = nv::read_item(client, item::NWK_ACTIVE_KEY_INFO)
        .await?
        .ok_or_else(|| Error::Unsupported("adapter has no active network key".into()))?;
    let key_info = KeyDescriptor::parse(&key_info)?;
    let precfg_enabled = nv::read_item(client, item::PRECFGKEYS_ENABLE).await?;
    let tclk_seed = nv::read_item(client, item::TCLK_SEED)
        .await?
        .map(|seed| fixed::<16>(&seed, "TCLK seed"))
        .transpose()?;

    let addr_mgr = nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::ADDRMGR).await?;
    let sec_mgr = nv::read_item(client, item::APS_LINK_KEY_TABLE)
        .await?
        .unwrap_or_default();
    let aps_keys = nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::APS_KEY_DATA_TABLE).await?;
    let tclk = nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::TCLK_TABLE).await?;
    let sec_material =
        nv::read_ex_table(client, ex::SYSTEM_ZSTACK, ex::NWK_SEC_MATERIAL_TABLE).await?;

    let tables = Tables {
        addr_mgr: parse_all(&addr_mgr, AddrMgrEntry::parse)?,
        sec_mgr: parse_sec_mgr(&sec_mgr)?,
        aps_keys: parse_all(&aps_keys, ApsKeyEntry::parse)?,
        tclk: parse_all(&tclk, TclkEntry::parse)?,
        sec_material: parse_all(&sec_material, SecMaterialEntry::parse)?,
    };
    Ok(assemble(
        coordinator_ieee,
        &nib,
        &key_info,
        precfg_enabled.as_deref(),
        tclk_seed,
        &tables,
    ))
}

struct Tables {
    addr_mgr: Vec<AddrMgrEntry>,
    sec_mgr: Vec<SecMgrEntry>,
    aps_keys: Vec<ApsKeyEntry>,
    tclk: Vec<TclkEntry>,
    sec_material: Vec<SecMaterialEntry>,
}

fn assemble(
    coordinator_ieee: [u8; 8],
    nib: &Nib,
    key_info: &KeyDescriptor,
    precfg_enabled: Option<&[u8]>,
    tclk_seed: Option<[u8; 16]>,
    tables: &Tables,
) -> Backup {
    // The entry for this network, else the generic one (extended PAN ID all 0xff).
    let frame_counter = tables
        .sec_material
        .iter()
        .filter(|e| e.is_set())
        .find(|e| e.ext_pan_id == nib.ext_pan_id)
        .or_else(|| {
            tables
                .sec_material
                .iter()
                .find(|e| e.is_set() && e.ext_pan_id == [0xff; 8])
        })
        .map_or(DEFAULT_FRAME_COUNTER, |e| e.frame_counter);

    let devices = tables
        .addr_mgr
        .iter()
        .enumerate()
        .filter(|(_, e)| e.is_set() && e.user & (ADDRMGR_USER_ASSOC | ADDRMGR_USER_SECURITY) != 0)
        .map(|(ami, e)| BackupDevice {
            nwk_address: (e.nwk_addr != 0xffff && e.nwk_addr != 0xfffe).then_some(e.nwk_addr),
            ieee: e.ext_addr,
            is_child: e.user & ADDRMGR_USER_ASSOC != 0,
            link_key: link_key(ami, e, tables, tclk_seed),
        })
        .collect();

    Backup {
        coordinator_ieee,
        pan_id: nib.pan_id,
        extended_pan_id: nib.ext_pan_id,
        channel: nib.logical_channel,
        channel_mask: (11..=26)
            .filter(|c| nib.channel_list & (1 << c) != 0)
            .collect(),
        nwk_update_id: nib.update_id,
        security_level: nib.security_level,
        network_key: key_info.key,
        network_key_sequence: key_info.seq_num,
        network_key_frame_counter: frame_counter,
        network_key_distribute: precfg_enabled.and_then(|v| v.first()) == Some(&1),
        tclk_seed,
        devices,
    }
}

fn link_key(
    ami: usize,
    entry: &AddrMgrEntry,
    tables: &Tables,
    tclk_seed: Option<[u8; 16]>,
) -> Option<LinkKey> {
    if let Some(sme) = tables
        .sec_mgr
        .iter()
        .find(|s| s.is_used() && usize::from(s.ami) == ami)
    {
        // On Z-Stack 3.x.0 `keyNvId` indexes the APS key data table directly.
        let data = tables.aps_keys.get(usize::from(sme.key_nv_id))?;
        return data.is_used().then_some(LinkKey {
            key: data.key,
            rx_counter: data.rx_counter,
            tx_counter: data.tx_counter,
        });
    }
    let seed = tclk_seed?;
    let tc = tables
        .tclk
        .iter()
        .find(|t| t.is_used() && t.ext_addr == entry.ext_addr)?;
    // Key = seed rotated left by SeedShift, XOR the little-endian IEEE address repeated twice.
    let shift = usize::from(tc.seed_shift) % 16;
    let mut key = [0u8; 16];
    for (i, k) in key.iter_mut().enumerate() {
        *k = seed[(i + shift) % 16] ^ entry.ext_addr[7 - i % 8];
    }
    Some(LinkKey {
        key,
        rx_counter: tc.rx_counter,
        tx_counter: tc.tx_counter,
    })
}

// ---- NV structures -------------------------------------------------------

/// A field of an NV structure. Z-Stack builds differ in whether 16- and 32-bit
/// fields are 2-byte aligned; zigbee-herdsman tells them apart by length.
#[derive(Clone, Copy)]
pub(crate) enum Field {
    U8,
    U16,
    U32,
    Bytes(usize),
}

/// Byte offsets of every field in `data`, which must be the unaligned or the
/// aligned length of `fields`.
pub(crate) fn layout(
    fields: &[Field],
    data: &[u8],
    what: &'static str,
) -> Result<Vec<usize>, Error> {
    let place = |aligned: bool| {
        let mut offset = 0;
        let mut offsets = Vec::with_capacity(fields.len());
        for field in fields {
            if aligned && matches!(field, Field::U16 | Field::U32) {
                offset += offset % 2;
            }
            offsets.push(offset);
            offset += match field {
                Field::U8 => 1,
                Field::U16 => 2,
                Field::U32 => 4,
                Field::Bytes(n) => *n,
            };
        }
        if aligned {
            offset += offset % 2;
        }
        (offsets, offset)
    };
    for aligned in [false, true] {
        let (offsets, len) = place(aligned);
        if len == data.len() {
            return Ok(offsets);
        }
    }
    Err(Error::Malformed {
        what,
        len: data.len(),
    })
}

struct Fields<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
}

impl<'a> Fields<'a> {
    fn new(fields: &[Field], data: &'a [u8], what: &'static str) -> Result<Self, Error> {
        Ok(Self {
            data,
            offsets: layout(fields, data, what)?,
        })
    }

    fn u8(&self, i: usize) -> u8 {
        self.data[self.offsets[i]]
    }

    fn u16(&self, i: usize) -> u16 {
        let o = self.offsets[i];
        u16::from_le_bytes([self.data[o], self.data[o + 1]])
    }

    fn u32(&self, i: usize) -> u32 {
        let o = self.offsets[i];
        u32::from_le_bytes(self.data[o..o + 4].try_into().expect("4 bytes"))
    }

    fn bytes<const N: usize>(&self, i: usize) -> [u8; N] {
        let o = self.offsets[i];
        self.data[o..o + N].try_into().expect("N bytes")
    }

    /// A little-endian address, returned big-endian.
    fn addr(&self, i: usize) -> [u8; 8] {
        let mut a = self.bytes::<8>(i);
        a.reverse();
        a
    }
}

use Field::{Bytes, U16, U32, U8};

/// `nwkKeyDescriptor` as nested in the NIB: never padded.
const KEY_DESCRIPTOR: usize = 17;

pub(crate) const NIB_FIELDS: &[Field] = &[
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8, // SequenceNum .. SecureAllFrames
    U8, // 12 SecurityLevel
    U8,
    U8,  // SymLink, CapabilityFlags
    U16, // TransactionPersistenceTime
    U8,
    U8,
    U8,       // nwkProtocolVersion, RouteDiscoveryTime, RouteExpiryTime
    U16,      // nwkDevAddress
    U8,       // 20 nwkLogicalChannel
    U16,      // nwkCoordAddress
    Bytes(8), // nwkCoordExtAddress
    U16,      // 23 nwkPanId
    U8,       // nwkState
    U32,      // 25 channelList
    U8,
    U8,
    U8,
    U8, // beaconOrder .. battLifeExt
    U32,
    U32,      // allocated router / end device addresses
    U8,       // nodeDepth
    Bytes(8), // 33 extendedPANID
    U8,       // nwkKeyLoaded
    Bytes(KEY_DESCRIPTOR),
    Bytes(KEY_DESCRIPTOR),
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8,
    U8, // spare3 .. nwkAllFresh
    U16,
    U16, // nwkManagerAddr, nwkTotalTransmissions
    U8,  // 48 nwkUpdateId
];

pub(crate) struct Nib {
    security_level: u8,
    pub(crate) logical_channel: u8,
    pub(crate) pan_id: u16,
    channel_list: u32,
    ext_pan_id: [u8; 8],
    update_id: u8,
}

impl Nib {
    pub(crate) fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(NIB_FIELDS, data, "NIB")?;
        Ok(Self {
            security_level: f.u8(12),
            logical_channel: f.u8(20),
            pan_id: f.u16(23),
            channel_list: f.u32(25),
            ext_pan_id: f.addr(33),
            update_id: f.u8(48),
        })
    }
}

struct KeyDescriptor {
    seq_num: u8,
    key: [u8; 16],
}

impl KeyDescriptor {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(&[U8, Bytes(16)], data, "network key descriptor")?;
        Ok(Self {
            seq_num: f.u8(0),
            key: f.bytes(1),
        })
    }
}

struct AddrMgrEntry {
    user: u8,
    nwk_addr: u16,
    /// Big-endian.
    ext_addr: [u8; 8],
}

impl AddrMgrEntry {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(&[U8, U16, Bytes(8)], data, "address manager entry")?;
        Ok(Self {
            user: f.u8(0),
            nwk_addr: f.u16(1),
            ext_addr: f.addr(2),
        })
    }

    fn is_set(&self) -> bool {
        self.user != 0 && self.ext_addr != [0; 8] && self.ext_addr != [0xff; 8]
    }
}

struct SecMgrEntry {
    ami: u16,
    key_nv_id: u16,
    auth_option: u8,
}

impl SecMgrEntry {
    const FIELDS: &'static [Field] = &[U16, U16, U8];

    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(Self::FIELDS, data, "security manager entry")?;
        Ok(Self {
            ami: f.u16(0),
            key_nv_id: f.u16(1),
            auth_option: f.u8(2),
        })
    }

    fn is_used(&self) -> bool {
        self.ami != 0xfffe && self.ami != 0xffff && !(self.ami == 0 && self.auth_option == 0)
    }
}

/// The security manager table is one item: a 16-bit count, then the entries.
fn parse_sec_mgr(data: &[u8]) -> Result<Vec<SecMgrEntry>, Error> {
    let Some(entries) = data.get(2..) else {
        return Ok(Vec::new());
    };
    // 5 bytes unaligned, 6 aligned; the table length decides which.
    let size = [5, 6]
        .into_iter()
        .find(|size| entries.len() % size == 0)
        .ok_or(Error::Malformed {
            what: "security manager table",
            len: data.len(),
        })?;
    entries.chunks(size).map(SecMgrEntry::parse).collect()
}

struct ApsKeyEntry {
    key: [u8; 16],
    tx_counter: u32,
    rx_counter: u32,
}

impl ApsKeyEntry {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(&[Bytes(16), U32, U32], data, "APS link key entry")?;
        Ok(Self {
            key: f.bytes(0),
            tx_counter: f.u32(1),
            rx_counter: f.u32(2),
        })
    }

    fn is_used(&self) -> bool {
        self.key != [0; 16]
    }
}

struct TclkEntry {
    tx_counter: u32,
    rx_counter: u32,
    /// Big-endian.
    ext_addr: [u8; 8],
    seed_shift: u8,
}

impl TclkEntry {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(&[U32, U32, Bytes(8), U8, U8, U8], data, "TCLK entry")?;
        Ok(Self {
            tx_counter: f.u32(0),
            rx_counter: f.u32(1),
            ext_addr: f.addr(2),
            seed_shift: f.u8(5),
        })
    }

    fn is_used(&self) -> bool {
        self.ext_addr != [0; 8]
    }
}

struct SecMaterialEntry {
    frame_counter: u32,
    /// Big-endian.
    ext_pan_id: [u8; 8],
}

impl SecMaterialEntry {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let f = Fields::new(&[U32, Bytes(8)], data, "security material entry")?;
        Ok(Self {
            frame_counter: f.u32(0),
            ext_pan_id: f.addr(1),
        })
    }

    fn is_set(&self) -> bool {
        self.ext_pan_id != [0; 8]
    }
}

fn parse_all<T>(raw: &[Vec<u8>], parse: fn(&[u8]) -> Result<T, Error>) -> Result<Vec<T>, Error> {
    raw.iter().map(|entry| parse(entry)).collect()
}

fn fixed<const N: usize>(data: &[u8], what: &'static str) -> Result<[u8; N], Error> {
    data.get(..N)
        .and_then(|b| b.try_into().ok())
        .ok_or(Error::Malformed {
            what,
            len: data.len(),
        })
}

fn be(addr: Eui64) -> [u8; 8] {
    let mut a = addr.0;
    a.reverse();
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // zigbee-herdsman test/adapter/z-stack/structs.test.ts
    const NIB_ALIGNED: &str = "fb050279147900640000000105018f000700020d1e000000150000000000000000000000ffff0800000020000f0f0400010000000100000000779fd609004b1200010000000000000000000000000000000000000000000000000000000000000000000000003c0c0001780a0100000006020000";
    const NIB_UNALIGNED: &str = "fb050279147900640000000105018f0700020d1e00001500000000000000000000ffff08000020000f0f0400010000000100000000779fd609004b1200010000000000000000000000000000000000000000000000000000000000000000000000003c0c0001780a010000060200";

    #[test]
    fn parses_nib_in_both_alignments() {
        let aligned = hex(NIB_ALIGNED);
        let unaligned = hex(NIB_UNALIGNED);
        assert_eq!((aligned.len(), unaligned.len()), (116, 110));
        for data in [aligned, unaligned] {
            let nib = Nib::parse(&data).unwrap();
            assert_eq!(nib.logical_channel, 21);
            assert_eq!(nib.ext_pan_id, hex("00124b0009d69f77")[..]);
            assert_eq!(nib.security_level, 5);
            assert_eq!(nib.channel_list, 0x0020_0000);
        }
        assert!(Nib::parse(&[0; 4]).is_err());
    }

    #[test]
    fn derives_tclk_link_key_from_seed() {
        let seed: [u8; 16] = hex("928a2c479e72a9a53e3b5133fc55021f").try_into().unwrap();
        let ieee: [u8; 8] = hex("00124b0012345678").try_into().unwrap();
        let tables = Tables {
            addr_mgr: vec![],
            sec_mgr: vec![],
            aps_keys: vec![],
            tclk: vec![TclkEntry {
                tx_counter: 0,
                rx_counter: 7,
                ext_addr: ieee,
                seed_shift: 3,
            }],
            sec_material: vec![],
        };
        let entry = AddrMgrEntry {
            user: ADDRMGR_USER_SECURITY,
            nwk_addr: 0x1234,
            ext_addr: ieee,
        };
        let key = link_key(0, &entry, &tables, Some(seed)).unwrap();
        // rotated seed: 479e72a9a53e3b5133fc55021f928a2c, XOR 78563412004b1200 twice.
        assert_eq!(key.key[..], hex("3fc846bba57529514baa61101fd9982c")[..]);
        assert_eq!(key.rx_counter, 7);
    }

    #[test]
    fn security_manager_table_skips_unused_entries() {
        let mut data = vec![2, 0];
        data.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x01]);
        data.extend_from_slice(&[0xfe, 0xff, 0x00, 0x00, 0x00]);
        let table = parse_sec_mgr(&data).unwrap();
        assert_eq!(table.len(), 2);
        assert!(table[0].is_used());
        assert!(!table[1].is_used());
    }
}
