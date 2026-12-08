//! ZDO: device discovery, binding, leave and permit join, plus the network
//! events the coordinator reports.
//!
//! A ZDO request is an SREQ whose SRSP only says the coordinator accepted it;
//! the device's answer arrives later as an AREQ. Answers are matched on the
//! address they describe: descriptor answers on `nwkaddr` (the parent of a
//! sleepy end device may answer for it), the others on the sender. Requests to
//! one device run one at a time, so answers of the same kind cannot be mixed up.
//! Layouts follow zigbee-herdsman's `znp/definition.ts` (ZDO subsystem).

use std::time::Duration;

use crate::client::wait_for_areq;
use crate::mt::{zdo, Eui64, Reader};
use crate::queue::DeviceQueues;
use crate::{Client, Error, Frame, FrameType, Subsystem};

/// How long to wait for a device's answer. A sleepy end device answers on its
/// next poll, so this is longer than an SREQ timeout.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Broadcast address of every router and the coordinator.
pub const BROADCAST_ROUTERS: u16 = 0xFFFC;

/// ZDP statuses carried in ZDO answers.
pub mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const DEVICE_NOT_FOUND: u8 = 0x81;
    pub const INVALID_EP: u8 = 0x82;
    pub const NOT_ACTIVE: u8 = 0x83;
    pub const NOT_SUPPORTED: u8 = 0x84;
    pub const TIMEOUT: u8 = 0x85;
    pub const NO_MATCH: u8 = 0x86;
    pub const TABLE_FULL: u8 = 0x8C;
    pub const NOT_AUTHORIZED: u8 = 0x8D;
}

/// MT address modes.
const ADDR_MODE_GROUP: u8 = 0x01;
const ADDR_MODE_SHORT: u8 = 0x02;
const ADDR_MODE_IEEE: u8 = 0x03;
const ADDR_MODE_BROADCAST: u8 = 0x0F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalType {
    Coordinator,
    Router,
    EndDevice,
    Unknown(u8),
}

impl From<u8> for LogicalType {
    fn from(bits: u8) -> Self {
        match bits {
            0 => Self::Coordinator,
            1 => Self::Router,
            2 => Self::EndDevice,
            other => Self::Unknown(other),
        }
    }
}

/// MAC capability flags, as in a node descriptor or a device announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacCapabilities(pub u8);

impl MacCapabilities {
    pub fn is_router(self) -> bool {
        self.0 & 0x02 != 0
    }

    pub fn mains_powered(self) -> bool {
        self.0 & 0x04 != 0
    }

    /// False for sleepy end devices, which only hear the network when they poll.
    pub fn rx_on_when_idle(self) -> bool {
        self.0 & 0x08 != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeDescriptor {
    pub nwk_addr: u16,
    pub logical_type: LogicalType,
    pub mac_capabilities: MacCapabilities,
    pub manufacturer_code: u16,
    pub max_buffer_size: u8,
    pub max_in_transfer_size: u16,
    pub server_mask: u16,
    pub max_out_transfer_size: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleDescriptor {
    pub endpoint: u8,
    pub profile: u16,
    pub device_id: u16,
    pub device_version: u8,
    pub input_clusters: Vec<u16>,
    pub output_clusters: Vec<u16>,
}

/// How a neighbour relates to the device whose table lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relationship {
    Parent,
    Child,
    Sibling,
    /// Neither: a router heard nearby.
    None,
    /// A child that has left or moved to another parent.
    PreviousChild,
    Unknown(u8),
}

impl From<u8> for Relationship {
    fn from(bits: u8) -> Self {
        match bits {
            0 => Self::Parent,
            1 => Self::Child,
            2 => Self::Sibling,
            3 => Self::None,
            4 => Self::PreviousChild,
            other => Self::Unknown(other),
        }
    }
}

/// One entry of a router's neighbour table (Mgmt LQI answer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Neighbor {
    pub ext_pan_id: Eui64,
    /// All zeros or all ones when the router does not know it.
    pub ieee: Eui64,
    pub nwk_addr: u16,
    pub logical_type: LogicalType,
    /// `None` when the router does not know.
    pub rx_on_when_idle: Option<bool>,
    pub relationship: Relationship,
    pub depth: u8,
    /// Link quality of frames received from the neighbour, 0–255.
    pub lqi: u8,
}

/// One page of a neighbour table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LqiPage {
    /// Entries in the whole table.
    pub total: u8,
    pub start: u8,
    pub neighbors: Vec<Neighbor>,
}

/// Where a bound cluster sends its reports and commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindTarget {
    Endpoint { ieee: Eui64, endpoint: u8 },
    Group(u16),
}

/// One binding table entry on the source device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub src_ieee: Eui64,
    pub src_endpoint: u8,
    pub cluster: u16,
    pub target: BindTarget,
}

impl Binding {
    fn encode(&self, dst_addr: u16) -> Vec<u8> {
        let mut out = dst_addr.to_le_bytes().to_vec();
        out.extend_from_slice(&self.src_ieee.0);
        out.push(self.src_endpoint);
        out.extend_from_slice(&self.cluster.to_le_bytes());
        // The address field is 8 bytes in both modes; a group fills the first two.
        let (mode, address, endpoint) = match self.target {
            BindTarget::Endpoint { ieee, endpoint } => (ADDR_MODE_IEEE, ieee.0, endpoint),
            BindTarget::Group(group) => {
                let mut address = [0; 8];
                address[..2].copy_from_slice(&group.to_le_bytes());
                (ADDR_MODE_GROUP, address, 0xFF)
            }
        };
        out.push(mode);
        out.extend_from_slice(&address);
        out.push(endpoint);
        out
    }
}

/// Network events the coordinator reports without being asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Indication {
    /// A device joined or rejoined, possibly with a new network address.
    DeviceAnnounce {
        nwk_addr: u16,
        ieee: Eui64,
        capabilities: MacCapabilities,
    },
    /// The trust center let a device in; it comes before the announce.
    TrustCenterDevice {
        nwk_addr: u16,
        ieee: Eui64,
        parent: u16,
    },
    Leave {
        nwk_addr: u16,
        ieee: Eui64,
        /// The device was asked to leave, as opposed to leaving by itself.
        request: bool,
        remove_children: bool,
        rejoin: bool,
    },
    /// Joining was opened for `duration` seconds, or closed when 0.
    PermitJoin {
        duration: u8,
    },
    SourceRoute {
        dst_addr: u16,
        relays: Vec<u16>,
    },
}

impl Indication {
    /// Parses a ZDO indication AREQ; `None` for any other frame.
    pub fn parse(frame: &Frame) -> Option<Result<Self, Error>> {
        if frame.frame_type != FrameType::Areq || frame.subsystem != Subsystem::Zdo {
            return None;
        }
        let parse = match frame.command {
            zdo::END_DEVICE_ANNCE_IND => parse_announce,
            zdo::TC_DEV_IND => parse_tc_device,
            zdo::LEAVE_IND => parse_leave,
            zdo::PERMIT_JOIN_IND => parse_permit_join,
            zdo::SRC_RTG_IND => parse_source_route,
            _ => return None,
        };
        Some(parse(&frame.data))
    }
}

fn parse_announce(data: &[u8]) -> Result<Indication, Error> {
    let mut r = Reader::new(data, "ZDO_END_DEVICE_ANNCE_IND");
    let _src_addr = r.u16()?;
    Ok(Indication::DeviceAnnounce {
        nwk_addr: r.u16()?,
        ieee: r.eui64()?,
        capabilities: MacCapabilities(r.u8()?),
    })
}

fn parse_tc_device(data: &[u8]) -> Result<Indication, Error> {
    let mut r = Reader::new(data, "ZDO_TC_DEV_IND");
    Ok(Indication::TrustCenterDevice {
        nwk_addr: r.u16()?,
        ieee: r.eui64()?,
        parent: r.u16()?,
    })
}

fn parse_leave(data: &[u8]) -> Result<Indication, Error> {
    let mut r = Reader::new(data, "ZDO_LEAVE_IND");
    Ok(Indication::Leave {
        nwk_addr: r.u16()?,
        ieee: r.eui64()?,
        request: r.u8()? != 0,
        remove_children: r.u8()? != 0,
        rejoin: r.u8()? != 0,
    })
}

fn parse_permit_join(data: &[u8]) -> Result<Indication, Error> {
    let mut r = Reader::new(data, "ZDO_PERMIT_JOIN_IND");
    Ok(Indication::PermitJoin { duration: r.u8()? })
}

fn parse_source_route(data: &[u8]) -> Result<Indication, Error> {
    let mut r = Reader::new(data, "ZDO_SRC_RTG_IND");
    let dst_addr = r.u16()?;
    let count = r.u8()?;
    let relays = (0..count).map(|_| r.u16()).collect::<Result<_, _>>()?;
    Ok(Indication::SourceRoute { dst_addr, relays })
}

/// Reads `srcaddr` and `status` at the start of every ZDO answer and turns a
/// failure status into an error.
fn answer<'a>(data: &'a [u8], what: &'static str, command: u8) -> Result<Reader<'a>, Error> {
    let mut r = Reader::new(data, what);
    let _src_addr = r.u16()?;
    match r.u8()? {
        status::SUCCESS => Ok(r),
        status => Err(Error::Status {
            subsystem: Subsystem::Zdo,
            command,
            status,
        }),
    }
}

/// Matches an answer sent by `addr`.
fn from(addr: u16) -> impl Fn(&[u8]) -> bool {
    move |data| data.get(..2) == Some(&addr.to_le_bytes()[..])
}

/// Matches an answer describing `addr`.
fn about(addr: u16) -> impl Fn(&[u8]) -> bool {
    move |data| data.get(3..5) == Some(&addr.to_le_bytes()[..])
}

fn parse_node_descriptor(data: &[u8]) -> Result<NodeDescriptor, Error> {
    let mut r = answer(data, "ZDO_NODE_DESC_RSP", zdo::NODE_DESC_RSP)?;
    let nwk_addr = r.u16()?;
    let logical_type = LogicalType::from(r.u8()? & 0x07);
    let _aps_flags_freq_band = r.u8()?;
    Ok(NodeDescriptor {
        nwk_addr,
        logical_type,
        mac_capabilities: MacCapabilities(r.u8()?),
        manufacturer_code: r.u16()?,
        max_buffer_size: r.u8()?,
        max_in_transfer_size: r.u16()?,
        server_mask: r.u16()?,
        max_out_transfer_size: r.u16()?,
    })
}

fn parse_active_endpoints(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut r = answer(data, "ZDO_ACTIVE_EP_RSP", zdo::ACTIVE_EP_RSP)?;
    let _nwk_addr = r.u16()?;
    let count = r.u8()? as usize;
    Ok(r.take(count)?.to_vec())
}

fn parse_simple_descriptor(data: &[u8]) -> Result<SimpleDescriptor, Error> {
    let mut r = answer(data, "ZDO_SIMPLE_DESC_RSP", zdo::SIMPLE_DESC_RSP)?;
    let _nwk_addr = r.u16()?;
    let _len = r.u8()?;
    let endpoint = r.u8()?;
    let profile = r.u16()?;
    let device_id = r.u16()?;
    let device_version = r.u8()?;
    let clusters = |r: &mut Reader| -> Result<Vec<u16>, Error> {
        let count = r.u8()?;
        (0..count).map(|_| r.u16()).collect()
    };
    let input_clusters = clusters(&mut r)?;
    let output_clusters = clusters(&mut r)?;
    Ok(SimpleDescriptor {
        endpoint,
        profile,
        device_id,
        device_version,
        input_clusters,
        output_clusters,
    })
}

fn parse_lqi(data: &[u8]) -> Result<LqiPage, Error> {
    let mut r = answer(data, "ZDO_MGMT_LQI_RSP", zdo::MGMT_LQI_RSP)?;
    let total = r.u8()?;
    let start = r.u8()?;
    let count = r.u8()?;
    let neighbors = (0..count)
        .map(|_| {
            let ext_pan_id = r.eui64()?;
            let ieee = r.eui64()?;
            let nwk_addr = r.u16()?;
            let bits = r.u8()?;
            let _permit_join = r.u8()?;
            Ok(Neighbor {
                ext_pan_id,
                ieee,
                nwk_addr,
                logical_type: LogicalType::from(bits & 0x03),
                rx_on_when_idle: match (bits >> 2) & 0x03 {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                },
                relationship: Relationship::from((bits >> 4) & 0x07),
                depth: r.u8()?,
                lqi: r.u8()?,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(LqiPage {
        total,
        start,
        neighbors,
    })
}

#[derive(Clone)]
pub struct Zdo {
    client: Client,
    queues: DeviceQueues,
    timeout: Duration,
}

impl Zdo {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            queues: Default::default(),
            timeout: RESPONSE_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub async fn node_descriptor(&self, addr: u16) -> Result<NodeDescriptor, Error> {
        let data = [addr.to_le_bytes(), addr.to_le_bytes()].concat();
        let answer = self
            .exchange(
                addr,
                zdo::NODE_DESC_REQ,
                data,
                zdo::NODE_DESC_RSP,
                about(addr),
            )
            .await?;
        parse_node_descriptor(&answer.data)
    }

    pub async fn active_endpoints(&self, addr: u16) -> Result<Vec<u8>, Error> {
        let data = [addr.to_le_bytes(), addr.to_le_bytes()].concat();
        let answer = self
            .exchange(
                addr,
                zdo::ACTIVE_EP_REQ,
                data,
                zdo::ACTIVE_EP_RSP,
                about(addr),
            )
            .await?;
        parse_active_endpoints(&answer.data)
    }

    pub async fn simple_descriptor(
        &self,
        addr: u16,
        endpoint: u8,
    ) -> Result<SimpleDescriptor, Error> {
        let mut data = [addr.to_le_bytes(), addr.to_le_bytes()].concat();
        data.push(endpoint);
        let answer = self
            .exchange(
                addr,
                zdo::SIMPLE_DESC_REQ,
                data,
                zdo::SIMPLE_DESC_RSP,
                about(addr),
            )
            .await?;
        parse_simple_descriptor(&answer.data)
    }

    /// Adds `binding` to the binding table of the device at `addr`.
    pub async fn bind(&self, addr: u16, binding: &Binding) -> Result<(), Error> {
        let answer = self
            .exchange(
                addr,
                zdo::BIND_REQ,
                binding.encode(addr),
                zdo::BIND_RSP,
                from(addr),
            )
            .await?;
        answer_status(&answer.data, "ZDO_BIND_RSP", zdo::BIND_RSP)
    }

    pub async fn unbind(&self, addr: u16, binding: &Binding) -> Result<(), Error> {
        let answer = self
            .exchange(
                addr,
                zdo::UNBIND_REQ,
                binding.encode(addr),
                zdo::UNBIND_RSP,
                from(addr),
            )
            .await?;
        answer_status(&answer.data, "ZDO_UNBIND_RSP", zdo::UNBIND_RSP)
    }

    /// One page of the neighbour table of the router (or coordinator) at
    /// `addr`, from entry `start`.
    pub async fn mgmt_lqi(&self, addr: u16, start: u8) -> Result<LqiPage, Error> {
        let mut data = addr.to_le_bytes().to_vec();
        data.push(start);
        let answer = self
            .exchange(addr, zdo::MGMT_LQI_REQ, data, zdo::MGMT_LQI_RSP, from(addr))
            .await?;
        parse_lqi(&answer.data)
    }

    /// The whole neighbour table of the router at `addr`, page by page.
    pub async fn neighbors(&self, addr: u16) -> Result<Vec<Neighbor>, Error> {
        let mut all = Vec::new();
        loop {
            let page = self.mgmt_lqi(addr, all.len() as u8).await?;
            let added = page.neighbors.len();
            all.extend(page.neighbors);
            // An empty page would ask for the same entries again.
            if added == 0 || all.len() >= page.total as usize {
                return Ok(all);
            }
        }
    }

    /// Asks the device at `addr` to leave the network, keeping its children.
    pub async fn leave(&self, addr: u16, ieee: Eui64) -> Result<(), Error> {
        let mut data = addr.to_le_bytes().to_vec();
        data.extend_from_slice(&ieee.0);
        // No rejoin, children are not removed.
        data.push(0);
        let answer = self
            .exchange(
                addr,
                zdo::MGMT_LEAVE_REQ,
                data,
                zdo::MGMT_LEAVE_RSP,
                from(addr),
            )
            .await?;
        answer_status(&answer.data, "ZDO_MGMT_LEAVE_RSP", zdo::MGMT_LEAVE_RSP)
    }

    /// Opens joining for `duration` seconds (0 closes it, 255 would keep it
    /// open for good and is refused). `None` broadcasts to every router and the
    /// coordinator; a broadcast has no answer, so only the coordinator's
    /// acceptance is checked. `Some(addr)` opens joining through one router.
    pub async fn permit_join(&self, target: Option<u16>, duration: u8) -> Result<(), Error> {
        if duration == 0xFF {
            return Err(Error::Invalid("permit join duration 255 would never close"));
        }
        let (mode, addr) = match target {
            None => (ADDR_MODE_BROADCAST, BROADCAST_ROUTERS),
            Some(addr) => (ADDR_MODE_SHORT, addr),
        };
        let mut data = vec![mode];
        data.extend_from_slice(&addr.to_le_bytes());
        // Trust center significance: 0, as zigbee-herdsman sends.
        data.extend_from_slice(&[duration, 0]);
        match target {
            None => {
                let reply = self
                    .client
                    .request(Subsystem::Zdo, zdo::MGMT_PERMIT_JOIN_REQ, data)
                    .await?;
                accepted(&reply.data, zdo::MGMT_PERMIT_JOIN_REQ)
            }
            Some(addr) => {
                let answer = self
                    .exchange(
                        addr,
                        zdo::MGMT_PERMIT_JOIN_REQ,
                        data,
                        zdo::MGMT_PERMIT_JOIN_RSP,
                        from(addr),
                    )
                    .await?;
                answer_status(
                    &answer.data,
                    "ZDO_MGMT_PERMIT_JOIN_RSP",
                    zdo::MGMT_PERMIT_JOIN_RSP,
                )
            }
        }
    }

    /// Sends `request` to the coordinator and returns the device's answer.
    async fn exchange(
        &self,
        addr: u16,
        request: u8,
        data: Vec<u8>,
        response: u8,
        matches: impl Fn(&[u8]) -> bool,
    ) -> Result<Frame, Error> {
        let _turn = self.queues.turn(addr).await;
        // Subscribe before sending: the answer can arrive right after the SRSP.
        let mut events = self.client.subscribe();
        let reply = self.client.request(Subsystem::Zdo, request, data).await?;
        accepted(&reply.data, request)?;
        wait_for_areq(&mut events, self.timeout, Subsystem::Zdo, response, matches).await
    }
}

fn accepted(srsp: &[u8], command: u8) -> Result<(), Error> {
    match Reader::new(srsp, "ZDO SRSP").u8()? {
        0 => Ok(()),
        status => Err(Error::Status {
            subsystem: Subsystem::Zdo,
            command,
            status,
        }),
    }
}

fn answer_status(data: &[u8], what: &'static str, command: u8) -> Result<(), Error> {
    answer(data, what, command).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn areq(command: u8, data: Vec<u8>) -> Frame {
        Frame::new(FrameType::Areq, Subsystem::Zdo, command, data)
    }

    const IEEE: Eui64 = Eui64([0x89, 0x67, 0x45, 0x23, 0x01, 0x38, 0xc1, 0xa4]);

    #[test]
    fn parses_node_descriptor_of_a_router() {
        // Tuya router, manufacturer 0x1002, mains powered, receiver always on.
        let data = vec![
            0x2b, 0x1a, 0x00, 0x2b, 0x1a, 0x01, 0x40, 0x8e, 0x02, 0x10, 0x52, 0x52, 0x00, 0x00,
            0x2c, 0x52, 0x00, 0x00,
        ];
        let desc = parse_node_descriptor(&data).unwrap();
        assert_eq!(desc.nwk_addr, 0x1a2b);
        assert_eq!(desc.logical_type, LogicalType::Router);
        assert!(desc.mac_capabilities.is_router());
        assert!(desc.mac_capabilities.mains_powered());
        assert!(desc.mac_capabilities.rx_on_when_idle());
        assert_eq!(desc.manufacturer_code, 0x1002);
        assert_eq!(desc.max_in_transfer_size, 0x0052);
        assert_eq!(desc.server_mask, 0x2c00);
    }

    #[test]
    fn failed_answer_is_a_status_error() {
        // A shortened answer with "device not found" carries no descriptor.
        let err = parse_node_descriptor(&[0x2b, 0x1a, 0x81, 0x2b, 0x1a]).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Status {
                    command: zdo::NODE_DESC_RSP,
                    status: status::DEVICE_NOT_FOUND,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn parses_active_endpoints() {
        let data = vec![0x2b, 0x1a, 0x00, 0x2b, 0x1a, 0x02, 0x01, 0x02];
        assert_eq!(parse_active_endpoints(&data).unwrap(), [1, 2]);
        assert!(parse_active_endpoints(&[0x2b, 0x1a, 0x00, 0x2b, 0x1a, 0x03, 0x01]).is_err());
    }

    #[test]
    fn parses_simple_descriptor() {
        // Endpoint 1, HA dimmable light: Basic, Groups, Scenes, On/Off, Level in; OTA out.
        let data = vec![
            0x2b, 0x1a, 0x00, 0x2b, 0x1a, 0x16, 0x01, 0x04, 0x01, 0x01, 0x01, 0x01, 0x05, 0x00,
            0x00, 0x04, 0x00, 0x05, 0x00, 0x06, 0x00, 0x08, 0x00, 0x01, 0x19, 0x00,
        ];
        let desc = parse_simple_descriptor(&data).unwrap();
        assert_eq!(desc.endpoint, 1);
        assert_eq!(desc.profile, 0x0104);
        assert_eq!(desc.device_id, 0x0101);
        assert_eq!(desc.device_version, 1);
        assert_eq!(
            desc.input_clusters,
            [0x0000, 0x0004, 0x0005, 0x0006, 0x0008]
        );
        assert_eq!(desc.output_clusters, [0x0019]);
    }

    #[test]
    fn encodes_bind_to_coordinator_and_to_group() {
        let coordinator = Eui64([0x78, 0x56, 0x34, 0x12, 0x00, 0x4b, 0x12, 0x00]);
        let mut binding = Binding {
            src_ieee: IEEE,
            src_endpoint: 2,
            cluster: 0x0008,
            target: BindTarget::Endpoint {
                ieee: coordinator,
                endpoint: 1,
            },
        };
        let mut expected = vec![0x2b, 0x1a];
        expected.extend_from_slice(&IEEE.0);
        expected.extend_from_slice(&[0x02, 0x08, 0x00, ADDR_MODE_IEEE]);
        expected.extend_from_slice(&coordinator.0);
        expected.push(0x01);
        assert_eq!(binding.encode(0x1a2b), expected);

        binding.target = BindTarget::Group(0x1234);
        let encoded = binding.encode(0x1a2b);
        assert_eq!(encoded.len(), expected.len());
        assert_eq!(
            encoded[13..],
            [ADDR_MODE_GROUP, 0x34, 0x12, 0, 0, 0, 0, 0, 0, 0xff]
        );
    }

    fn lqi_entry(ieee: Eui64, nwk: u16, bits: u8, depth: u8, lqi: u8) -> Vec<u8> {
        let mut out = vec![0xdd; 8];
        out.extend_from_slice(&ieee.0);
        out.extend_from_slice(&nwk.to_le_bytes());
        out.extend_from_slice(&[bits, 0x02, depth, lqi]);
        out
    }

    #[test]
    fn parses_mgmt_lqi_page() {
        // Coordinator's table: entries 1-2 of 3, a router sibling and a sleepy child.
        let mut data = vec![0x00, 0x00, 0x00, 3, 1, 2];
        data.extend(lqi_entry(IEEE, 0x1a2b, 0x25, 1, 180));
        data.extend(lqi_entry(Eui64([0xff; 8]), 0x3c4d, 0x1a, 2, 40));
        let page = parse_lqi(&data).unwrap();
        assert_eq!((page.total, page.start), (3, 1));
        let [router, child] = &page.neighbors[..] else {
            panic!("{page:?}")
        };
        assert_eq!(router.ieee, IEEE);
        assert_eq!(router.ext_pan_id, Eui64([0xdd; 8]));
        assert_eq!(router.nwk_addr, 0x1a2b);
        assert_eq!(router.logical_type, LogicalType::Router);
        assert_eq!(router.rx_on_when_idle, Some(true));
        assert_eq!(router.relationship, Relationship::Sibling);
        assert_eq!((router.depth, router.lqi), (1, 180));
        assert_eq!(child.logical_type, LogicalType::EndDevice);
        assert_eq!(child.rx_on_when_idle, None);
        assert_eq!(child.relationship, Relationship::Child);
        assert_eq!(child.lqi, 40);

        assert!(parse_lqi(&data[..data.len() - 1]).is_err());
        let err = parse_lqi(&[0x2b, 0x1a, status::NOT_SUPPORTED]).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Status {
                    status: status::NOT_SUPPORTED,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn parses_device_announce() {
        let mut data = vec![0x2b, 0x1a, 0x2b, 0x1a];
        data.extend_from_slice(&IEEE.0);
        data.push(0x8e);
        let ind = Indication::parse(&areq(zdo::END_DEVICE_ANNCE_IND, data))
            .unwrap()
            .unwrap();
        assert_eq!(
            ind,
            Indication::DeviceAnnounce {
                nwk_addr: 0x1a2b,
                ieee: IEEE,
                capabilities: MacCapabilities(0x8e),
            }
        );
        assert_eq!(IEEE.to_string(), "0xa4c1380123456789");
    }

    #[test]
    fn parses_trust_center_and_leave_indications() {
        let mut data = vec![0x34, 0x12];
        data.extend_from_slice(&IEEE.0);
        data.extend_from_slice(&[0x00, 0x00]);
        assert_eq!(
            Indication::parse(&areq(zdo::TC_DEV_IND, data))
                .unwrap()
                .unwrap(),
            Indication::TrustCenterDevice {
                nwk_addr: 0x1234,
                ieee: IEEE,
                parent: 0x0000,
            }
        );

        let mut data = vec![0x34, 0x12];
        data.extend_from_slice(&IEEE.0);
        data.extend_from_slice(&[0, 0, 1]);
        assert_eq!(
            Indication::parse(&areq(zdo::LEAVE_IND, data))
                .unwrap()
                .unwrap(),
            Indication::Leave {
                nwk_addr: 0x1234,
                ieee: IEEE,
                request: false,
                remove_children: false,
                rejoin: true,
            }
        );
    }

    #[test]
    fn parses_permit_join_and_source_route() {
        assert_eq!(
            Indication::parse(&areq(zdo::PERMIT_JOIN_IND, vec![0]))
                .unwrap()
                .unwrap(),
            Indication::PermitJoin { duration: 0 }
        );
        assert_eq!(
            Indication::parse(&areq(
                zdo::SRC_RTG_IND,
                vec![0x2b, 0x1a, 2, 0x01, 0x00, 0x02, 0x00]
            ))
            .unwrap()
            .unwrap(),
            Indication::SourceRoute {
                dst_addr: 0x1a2b,
                relays: vec![0x0001, 0x0002],
            }
        );
    }

    #[test]
    fn ignores_other_frames() {
        assert!(Indication::parse(&areq(zdo::STATE_CHANGE_IND, vec![9])).is_none());
        assert!(Indication::parse(&areq(zdo::NODE_DESC_RSP, vec![])).is_none());
    }
}
