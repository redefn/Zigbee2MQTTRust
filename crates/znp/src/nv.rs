//! Reading Z-Stack NV memory: legacy OSAL items and Z-Stack 3.x.0 extended tables.
//!
//! Follows zigbee-herdsman's `adapter-nv-memory.ts`. Writes are not here on
//! purpose: nothing in z2m-rs changes NV yet.

use crate::{mt::Eui64, Client, Error, Subsystem};

pub mod cmd {
    pub const GET_EXT_ADDR: u8 = 0x04;
    pub const OSAL_NV_LENGTH: u8 = 0x13;
    pub const OSAL_NV_READ_EXT: u8 = 0x1C;
    pub const NV_LENGTH: u8 = 0x32;
    pub const NV_READ: u8 = 0x33;
}

/// Legacy OSAL NV item IDs.
pub mod item {
    pub const NIB: u16 = 0x0021;
    pub const NWK_ACTIVE_KEY_INFO: u16 = 0x003A;
    pub const APS_LINK_KEY_TABLE: u16 = 0x004C;
    pub const PRECFGKEYS_ENABLE: u16 = 0x0063;
    pub const NWKKEY: u16 = 0x0082;
    pub const TCLK_SEED: u16 = 0x0101;
}

/// Z-Stack 3.x.0 extended table IDs (system id `ZSTACK`).
pub mod ex {
    pub const SYSTEM_ZSTACK: u8 = 1;
    pub const ADDRMGR: u16 = 1;
    pub const TCLK_TABLE: u16 = 4;
    pub const APS_KEY_DATA_TABLE: u16 = 6;
    pub const NWK_SEC_MATERIAL_TABLE: u16 = 7;
}

/// Extended tables are read entry by entry until a missing one; this caps a
/// misbehaving adapter.
const MAX_TABLE_ENTRIES: u16 = 1024;

/// The adapter's own IEEE address.
pub async fn ext_addr(client: &Client) -> Result<Eui64, Error> {
    let reply = client
        .request(Subsystem::Sys, cmd::GET_EXT_ADDR, vec![])
        .await?;
    let bytes: [u8; 8] =
        reply
            .data
            .get(..8)
            .and_then(|b| b.try_into().ok())
            .ok_or(Error::Malformed {
                what: "SYS_GET_EXT_ADDR",
                len: reply.data.len(),
            })?;
    Ok(Eui64(bytes))
}

/// Reads a whole legacy item in pages, or `None` when it does not exist.
pub async fn read_item(client: &Client, id: u16) -> Result<Option<Vec<u8>>, Error> {
    let reply = client
        .request(
            Subsystem::Sys,
            cmd::OSAL_NV_LENGTH,
            id.to_le_bytes().to_vec(),
        )
        .await?;
    let length = le_uint(&reply.data, "SYS_OSAL_NV_LENGTH")? as usize;
    if length == 0 {
        return Ok(None);
    }
    let mut value = Vec::with_capacity(length);
    while value.len() < length {
        let mut data = id.to_le_bytes().to_vec();
        data.extend_from_slice(&(value.len() as u16).to_le_bytes());
        let reply = client
            .request(Subsystem::Sys, cmd::OSAL_NV_READ_EXT, data)
            .await?;
        let page = status_value(&reply.data, cmd::OSAL_NV_READ_EXT, "SYS_OSAL_NV_READ_EXT")?;
        if page.is_empty() {
            return Err(Error::Malformed {
                what: "SYS_OSAL_NV_READ_EXT",
                len: 0,
            });
        }
        value.extend_from_slice(page);
    }
    value.truncate(length);
    Ok(Some(value))
}

/// Reads every entry of a Z-Stack 3.x.0 extended table, stopping at the first missing one.
pub async fn read_ex_table(
    client: &Client,
    sys_id: u8,
    item_id: u16,
) -> Result<Vec<Vec<u8>>, Error> {
    let mut entries = Vec::new();
    for sub_id in 0..MAX_TABLE_ENTRIES {
        match read_ex_entry(client, sys_id, item_id, sub_id).await? {
            Some(entry) => entries.push(entry),
            None => break,
        }
    }
    Ok(entries)
}

async fn read_ex_entry(
    client: &Client,
    sys_id: u8,
    item_id: u16,
    sub_id: u16,
) -> Result<Option<Vec<u8>>, Error> {
    let mut key = vec![sys_id];
    key.extend_from_slice(&item_id.to_le_bytes());
    key.extend_from_slice(&sub_id.to_le_bytes());
    let reply = client
        .request(Subsystem::Sys, cmd::NV_LENGTH, key.clone())
        .await?;
    let length = le_uint(&reply.data, "SYS_NV_LENGTH")?;
    if length == 0 {
        return Ok(None);
    }
    // Entries are small (at most a few dozen bytes), one read covers them.
    let length = u8::try_from(length).map_err(|_| Error::Malformed {
        what: "SYS_NV_LENGTH",
        len: reply.data.len(),
    })?;
    let mut data = key;
    data.extend_from_slice(&0u16.to_le_bytes());
    data.push(length);
    let reply = client.request(Subsystem::Sys, cmd::NV_READ, data).await?;
    Ok(Some(
        status_value(&reply.data, cmd::NV_READ, "SYS_NV_READ")?.to_vec(),
    ))
}

/// A length field: zigbee-herdsman reads one byte, newer firmware may send more.
fn le_uint(data: &[u8], what: &'static str) -> Result<u32, Error> {
    if data.is_empty() || data.len() > 4 {
        return Err(Error::Malformed {
            what,
            len: data.len(),
        });
    }
    Ok(data
        .iter()
        .rev()
        .fold(0u32, |acc, b| (acc << 8) | u32::from(*b)))
}

/// `status | len | value[len]`.
fn status_value<'a>(data: &'a [u8], command: u8, what: &'static str) -> Result<&'a [u8], Error> {
    let malformed = || Error::Malformed {
        what,
        len: data.len(),
    };
    let (&status, rest) = data.split_first().ok_or_else(malformed)?;
    if status != 0 {
        return Err(Error::Status {
            subsystem: Subsystem::Sys,
            command,
            status,
        });
    }
    let (&len, rest) = rest.split_first().ok_or_else(malformed)?;
    rest.get(..len as usize).ok_or_else(malformed)
}
