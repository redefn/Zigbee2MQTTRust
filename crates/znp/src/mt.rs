//! Typed MT commands used to bring up the coordinator.
//!
//! IDs and payload layouts follow zigbee-herdsman's
//! `src/adapter/z-stack/znp/definition.ts`. All multi-byte fields are little-endian.

use crate::{Client, Error, Subsystem};

pub mod sys {
    pub const PING: u8 = 0x01;
    pub const VERSION: u8 = 0x02;
    pub const OSAL_NV_READ: u8 = 0x08;
    pub const RESET_IND: u8 = 0x80;
}

pub mod util {
    pub const GET_DEVICE_INFO: u8 = 0x00;
}

pub mod zdo {
    pub const NODE_DESC_REQ: u8 = 0x02;
    pub const SIMPLE_DESC_REQ: u8 = 0x04;
    pub const ACTIVE_EP_REQ: u8 = 0x05;
    pub const BIND_REQ: u8 = 0x21;
    pub const UNBIND_REQ: u8 = 0x22;
    pub const MGMT_LQI_REQ: u8 = 0x31;
    pub const MGMT_LEAVE_REQ: u8 = 0x34;
    pub const MGMT_PERMIT_JOIN_REQ: u8 = 0x36;
    pub const STARTUP_FROM_APP: u8 = 0x40;
    pub const EXT_ROUTE_DISC: u8 = 0x45;
    pub const EXT_NWK_INFO: u8 = 0x50;
    pub const NODE_DESC_RSP: u8 = 0x82;
    pub const SIMPLE_DESC_RSP: u8 = 0x84;
    pub const ACTIVE_EP_RSP: u8 = 0x85;
    pub const BIND_RSP: u8 = 0xA1;
    pub const UNBIND_RSP: u8 = 0xA2;
    pub const MGMT_LQI_RSP: u8 = 0xB1;
    pub const MGMT_LEAVE_RSP: u8 = 0xB4;
    pub const MGMT_PERMIT_JOIN_RSP: u8 = 0xB6;
    pub const STATE_CHANGE_IND: u8 = 0xC0;
    pub const END_DEVICE_ANNCE_IND: u8 = 0xC1;
    pub const SRC_RTG_IND: u8 = 0xC4;
    pub const LEAVE_IND: u8 = 0xC9;
    pub const TC_DEV_IND: u8 = 0xCA;
    pub const PERMIT_JOIN_IND: u8 = 0xCB;
}

pub mod af {
    pub const REGISTER: u8 = 0x00;
    pub const DATA_REQUEST: u8 = 0x01;
    pub const DATA_CONFIRM: u8 = 0x80;
    pub const INCOMING_MSG: u8 = 0x81;
    pub const INCOMING_MSG_EXT: u8 = 0x82;
}

/// NV item IDs (Z-Stack 3.x).
pub mod nv {
    /// zigbee-herdsman writes 0x55 here once it has commissioned the adapter.
    pub const HAS_CONFIGURED_ZSTACK3: u16 = 0x0060;
    pub const CONFIGURED_MARKER: u8 = 0x55;
}

/// `devState` value of a running coordinator.
pub const DEV_ZB_COORD: u8 = 9;

/// Zigbee Home Automation profile.
pub const PROFILE_HA: u16 = 0x0104;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub transport_rev: u8,
    pub product: u8,
    pub major: u8,
    pub minor: u8,
    pub maint: u8,
    /// Firmware build, e.g. 20240710. Older Z-Stack builds omit it.
    pub revision: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub ieee: Eui64,
    pub short_addr: u16,
    pub device_type: u8,
    pub device_state: u8,
    pub associated: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInfo {
    pub short_addr: u16,
    pub device_state: u8,
    pub pan_id: u16,
    pub parent_addr: u16,
    pub ext_pan_id: Eui64,
    pub parent_ext_addr: Eui64,
    pub channel: u8,
}

/// 64-bit IEEE address as sent on the wire (little-endian).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Eui64(pub [u8; 8]);

impl std::fmt::Display for Eui64 {
    /// Formats like Zigbee2MQTT: `0x00124b0012345678`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("0x")?;
        self.0.iter().rev().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl std::str::FromStr for Eui64 {
    type Err = Error;

    /// Parses the Zigbee2MQTT form, `0x` and 16 hex digits.
    fn from_str(text: &str) -> Result<Self, Error> {
        let digits = text
            .strip_prefix("0x")
            .filter(|d| d.len() == 16 && d.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(Error::Invalid("IEEE address must be 0x and 16 hex digits"))?;
        let value = u64::from_str_radix(digits, 16)
            .map_err(|_| Error::Invalid("IEEE address must be 0x and 16 hex digits"))?;
        Ok(Self(value.to_le_bytes()))
    }
}

impl std::fmt::Debug for Eui64 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

pub(crate) struct Reader<'a> {
    data: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8], what: &'static str) -> Self {
        Self { data, what }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.data.len() < n {
            return Err(Error::Malformed {
                what: self.what,
                len: self.data.len(),
            });
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn eui64(&mut self) -> Result<Eui64, Error> {
        let mut out = [0; 8];
        out.copy_from_slice(self.take(8)?);
        Ok(Eui64(out))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

pub async fn ping(client: &Client) -> Result<u16, Error> {
    let reply = client.request(Subsystem::Sys, sys::PING, vec![]).await?;
    Reader::new(&reply.data, "SYS_PING").u16()
}

pub async fn version(client: &Client) -> Result<Version, Error> {
    let reply = client.request(Subsystem::Sys, sys::VERSION, vec![]).await?;
    parse_version(&reply.data)
}

/// Reads an NV item, or `None` when the item does not exist.
pub async fn nv_read(client: &Client, id: u16, offset: u8) -> Result<Option<Vec<u8>>, Error> {
    let mut data = id.to_le_bytes().to_vec();
    data.push(offset);
    let reply = client
        .request(Subsystem::Sys, sys::OSAL_NV_READ, data)
        .await?;
    let mut r = Reader::new(&reply.data, "SYS_OSAL_NV_READ");
    let status = r.u8()?;
    if status != 0 {
        return Ok(None);
    }
    let len = r.u8()? as usize;
    Ok(Some(r.take(len)?.to_vec()))
}

/// Whether zigbee-herdsman (or a previous run of z2m-rs) has commissioned the adapter.
pub async fn has_configured(client: &Client) -> Result<bool, Error> {
    let value = nv_read(client, nv::HAS_CONFIGURED_ZSTACK3, 0).await?;
    Ok(value.as_deref().and_then(|v| v.first()) == Some(&nv::CONFIGURED_MARKER))
}

pub async fn device_info(client: &Client) -> Result<DeviceInfo, Error> {
    let reply = client
        .request(Subsystem::Util, util::GET_DEVICE_INFO, vec![])
        .await?;
    parse_device_info(&reply.data)
}

pub async fn network_info(client: &Client) -> Result<NetworkInfo, Error> {
    let reply = client
        .request(Subsystem::Zdo, zdo::EXT_NWK_INFO, vec![])
        .await?;
    parse_network_info(&reply.data)
}

/// Starts the network stored in NV. Returns the raw status: 0 restored the
/// existing network, 1 formed a new one, 2 did not start.
pub async fn startup_from_app(client: &Client, delay_ms: u16) -> Result<u8, Error> {
    let reply = client
        .request(
            Subsystem::Zdo,
            zdo::STARTUP_FROM_APP,
            delay_ms.to_le_bytes().to_vec(),
        )
        .await?;
    Reader::new(&reply.data, "ZDO_STARTUP_FROM_APP").u8()
}

/// Registers an application endpoint with no clusters, like zigbee-herdsman does.
pub async fn af_register(
    client: &Client,
    endpoint: u8,
    profile: u16,
    device_id: u16,
) -> Result<(), Error> {
    let mut data = vec![endpoint];
    data.extend_from_slice(&profile.to_le_bytes());
    data.extend_from_slice(&device_id.to_le_bytes());
    // Device version, latency, no input clusters, no output clusters.
    data.extend_from_slice(&[0, 0, 0, 0]);
    let reply = client.request(Subsystem::Af, af::REGISTER, data).await?;
    match Reader::new(&reply.data, "AF_REGISTER").u8()? {
        0 => Ok(()),
        status => Err(Error::Status {
            subsystem: Subsystem::Af,
            command: af::REGISTER,
            status,
        }),
    }
}

fn parse_version(data: &[u8]) -> Result<Version, Error> {
    let mut r = Reader::new(data, "SYS_VERSION");
    Ok(Version {
        transport_rev: r.u8()?,
        product: r.u8()?,
        major: r.u8()?,
        minor: r.u8()?,
        maint: r.u8()?,
        revision: if r.is_empty() { None } else { Some(r.u32()?) },
    })
}

fn parse_device_info(data: &[u8]) -> Result<DeviceInfo, Error> {
    let mut r = Reader::new(data, "UTIL_GET_DEVICE_INFO");
    let _status = r.u8()?;
    let ieee = r.eui64()?;
    let short_addr = r.u16()?;
    let device_type = r.u8()?;
    let device_state = r.u8()?;
    let count = r.u8()?;
    let associated = (0..count).map(|_| r.u16()).collect::<Result<_, _>>()?;
    Ok(DeviceInfo {
        ieee,
        short_addr,
        device_type,
        device_state,
        associated,
    })
}

fn parse_network_info(data: &[u8]) -> Result<NetworkInfo, Error> {
    let mut r = Reader::new(data, "ZDO_EXT_NWK_INFO");
    Ok(NetworkInfo {
        short_addr: r.u16()?,
        device_state: r.u8()?,
        pan_id: r.u16()?,
        parent_addr: r.u16()?,
        ext_pan_id: r.eui64()?,
        parent_ext_addr: r.eui64()?,
        channel: r.u8()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_with_and_without_revision() {
        let v = parse_version(&[2, 1, 2, 7, 1, 0x86, 0x0b, 0x35, 0x01]).unwrap();
        assert_eq!((v.product, v.major, v.minor, v.maint), (1, 2, 7, 1));
        assert_eq!(v.revision, Some(20_253_574));
        assert_eq!(parse_version(&[2, 0, 2, 6, 3]).unwrap().revision, None);
        assert!(parse_version(&[2, 0]).is_err());
    }

    #[test]
    fn parses_network_info() {
        let mut data = vec![0x00, 0x00, 0x09, 0x62, 0x1a, 0xfe, 0xff];
        data.extend_from_slice(&[0xdd; 8]);
        data.extend_from_slice(&[0; 8]);
        data.push(11);
        let info = parse_network_info(&data).unwrap();
        assert_eq!(info.device_state, DEV_ZB_COORD);
        assert_eq!(info.pan_id, 0x1a62);
        assert_eq!(info.channel, 11);
        assert_eq!(info.ext_pan_id.to_string(), "0xdddddddddddddddd");
    }

    #[test]
    fn ieee_address_round_trips_through_text() {
        let ieee: Eui64 = "0xa4c1380123456789".parse().unwrap();
        assert_eq!(ieee.0, [0x89, 0x67, 0x45, 0x23, 0x01, 0x38, 0xc1, 0xa4]);
        assert_eq!(ieee.to_string(), "0xa4c1380123456789");
        for bad in [
            "a4c1380123456789",
            "0xa4c13801234567",
            "0xa4c138012345678g",
            "0x+4c1380123456789",
        ] {
            assert!(bad.parse::<Eui64>().is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_device_info_with_associated_devices() {
        let mut data = vec![0x00];
        data.extend_from_slice(&[0x78, 0x56, 0x34, 0x12, 0x00, 0x4b, 0x12, 0x00]);
        data.extend_from_slice(&[0x00, 0x00, 0x07, 0x09, 0x02, 0x34, 0x12, 0x78, 0x56]);
        let info = parse_device_info(&data).unwrap();
        assert_eq!(info.ieee.to_string(), "0x00124b0012345678");
        assert_eq!(info.associated, vec![0x1234, 0x5678]);
    }
}
