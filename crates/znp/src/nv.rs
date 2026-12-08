//! Z-Stack NV memory: legacy OSAL items and Z-Stack 3.x.0 extended tables.
//!
//! Follows zigbee-herdsman's `adapter-nv-memory.ts`.

use std::time::Duration;

use crate::{client, mt::Eui64, Client, Error, Subsystem};

pub mod cmd {
    pub const RESET_REQ: u8 = 0x00;
    pub const GET_EXT_ADDR: u8 = 0x04;
    pub const OSAL_NV_ITEM_INIT: u8 = 0x07;
    pub const OSAL_NV_DELETE: u8 = 0x12;
    pub const OSAL_NV_LENGTH: u8 = 0x13;
    pub const OSAL_NV_READ_EXT: u8 = 0x1C;
    pub const OSAL_NV_WRITE_EXT: u8 = 0x1D;
    pub const NV_LENGTH: u8 = 0x32;
    pub const NV_CREATE: u8 = 0x30;
    pub const NV_READ: u8 = 0x33;
    pub const NV_WRITE: u8 = 0x34;
    pub const RESET_IND: u8 = 0x80;
}

/// Legacy OSAL NV item IDs.
pub mod item {
    pub const EXTADDR: u16 = 0x0001;
    pub const STARTUP_OPTION: u16 = 0x0003;
    pub const NIB: u16 = 0x0021;
    pub const NWK_ACTIVE_KEY_INFO: u16 = 0x003A;
    pub const NWK_ALTERN_KEY_INFO: u16 = 0x003B;
    pub const EXTENDED_PAN_ID: u16 = 0x002D;
    pub const APS_USE_EXT_PANID: u16 = 0x0047;
    pub const APS_LINK_KEY_TABLE: u16 = 0x004C;
    pub const HAS_CONFIGURED_ZSTACK3: u16 = 0x0060;
    pub const PRECFGKEY: u16 = 0x0062;
    pub const PRECFGKEYS_ENABLE: u16 = 0x0063;
    pub const NWKKEY: u16 = 0x0082;
    pub const PANID: u16 = 0x0083;
    pub const CHANLIST: u16 = 0x0084;
    pub const LOGICAL_TYPE: u16 = 0x0087;
    pub const ZDO_DIRECT_CB: u16 = 0x008F;
    pub const TCLK_SEED: u16 = 0x0101;
}

/// `osalNvItemInit` created the item; success means it already existed.
const NV_ITEM_INITIALIZED: u8 = 0x09;
/// Largest chunk zigbee-herdsman writes in one `osalNvWriteExt`.
const WRITE_CHUNK: usize = 240;
/// zigbee-herdsman waits this long for the adapter to come back from a reset.
pub const RESET_TIMEOUT: Duration = Duration::from_secs(30);
/// `SYS_RESET_REQ` type: restart the Z-Stack application, keeping the serial link.
const RESET_SOFT: u8 = 1;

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
    let length = item_length(client, id).await? as usize;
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

/// Writes a whole legacy item, creating it with this length when it does not exist.
pub async fn write_item(client: &Client, id: u16, value: &[u8]) -> Result<(), Error> {
    let len = u16::try_from(value.len()).map_err(|_| Error::Invalid("NV item too long"))?;
    if item_length(client, id).await? == 0 {
        let init_len = value.len().min(WRITE_CHUNK);
        let mut data = id.to_le_bytes().to_vec();
        data.extend_from_slice(&len.to_le_bytes());
        data.push(init_len as u8);
        data.extend_from_slice(&value[..init_len]);
        let reply = client
            .request(Subsystem::Sys, cmd::OSAL_NV_ITEM_INIT, data)
            .await?;
        expect_status(
            &reply.data,
            cmd::OSAL_NV_ITEM_INIT,
            &[0, NV_ITEM_INITIALIZED],
        )?;
    }
    for (i, chunk) in value.chunks(WRITE_CHUNK).enumerate() {
        let mut data = id.to_le_bytes().to_vec();
        data.extend_from_slice(&((i * WRITE_CHUNK) as u16).to_le_bytes());
        data.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        data.extend_from_slice(chunk);
        let reply = client
            .request(Subsystem::Sys, cmd::OSAL_NV_WRITE_EXT, data)
            .await?;
        expect_status(&reply.data, cmd::OSAL_NV_WRITE_EXT, &[0])?;
    }
    Ok(())
}

/// Writes a legacy item only when it differs from `value`, sparing flash wear.
pub async fn update_item(client: &Client, id: u16, value: &[u8]) -> Result<(), Error> {
    if read_item(client, id).await?.as_deref() != Some(value) {
        write_item(client, id, value).await?;
    }
    Ok(())
}

/// Deletes a legacy item; a missing one is not an error.
pub async fn delete_item(client: &Client, id: u16) -> Result<(), Error> {
    let len = item_length(client, id).await?;
    if len == 0 {
        return Ok(());
    }
    let mut data = id.to_le_bytes().to_vec();
    data.extend_from_slice(&(len as u16).to_le_bytes());
    let reply = client
        .request(Subsystem::Sys, cmd::OSAL_NV_DELETE, data)
        .await?;
    expect_status(&reply.data, cmd::OSAL_NV_DELETE, &[0, NV_ITEM_INITIALIZED])
}

/// Restarts the Z-Stack application and waits until it reports it is back.
pub async fn reset(client: &Client, timeout: Duration) -> Result<(), Error> {
    let mut events = client.subscribe();
    client
        .send_areq(Subsystem::Sys, cmd::RESET_REQ, vec![RESET_SOFT])
        .await?;
    client::wait_for_areq(&mut events, timeout, Subsystem::Sys, cmd::RESET_IND, |_| {
        true
    })
    .await?;
    Ok(())
}

async fn item_length(client: &Client, id: u16) -> Result<u32, Error> {
    let reply = client
        .request(
            Subsystem::Sys,
            cmd::OSAL_NV_LENGTH,
            id.to_le_bytes().to_vec(),
        )
        .await?;
    le_uint(&reply.data, "SYS_OSAL_NV_LENGTH")
}

fn expect_status(data: &[u8], command: u8, ok: &[u8]) -> Result<(), Error> {
    match data.first() {
        Some(status) if ok.contains(status) => Ok(()),
        Some(&status) => Err(Error::Status {
            subsystem: Subsystem::Sys,
            command,
            status,
        }),
        None => Err(Error::Malformed {
            what: "SYS NV status",
            len: 0,
        }),
    }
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

/// Writes one entry of a Z-Stack 3.x.0 extended table, creating it when missing.
pub async fn write_ex_entry(
    client: &Client,
    sys_id: u8,
    item_id: u16,
    sub_id: u16,
    value: &[u8],
) -> Result<(), Error> {
    let len = u8::try_from(value.len()).map_err(|_| Error::Invalid("NV table entry too long"))?;
    let mut key = vec![sys_id];
    key.extend_from_slice(&item_id.to_le_bytes());
    key.extend_from_slice(&sub_id.to_le_bytes());
    let reply = client
        .request(Subsystem::Sys, cmd::NV_LENGTH, key.clone())
        .await?;
    if le_uint(&reply.data, "SYS_NV_LENGTH")? == 0 {
        let mut data = key.clone();
        data.extend_from_slice(&u32::from(len).to_le_bytes());
        let reply = client.request(Subsystem::Sys, cmd::NV_CREATE, data).await?;
        expect_status(&reply.data, cmd::NV_CREATE, &[0])?;
    }
    let mut data = key;
    data.extend_from_slice(&0u16.to_le_bytes());
    data.push(len);
    data.extend_from_slice(value);
    let reply = client.request(Subsystem::Sys, cmd::NV_WRITE, data).await?;
    expect_status(&reply.data, cmd::NV_WRITE, &[0])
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
