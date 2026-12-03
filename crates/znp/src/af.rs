//! APS data path: sending application frames to devices and parsing the
//! frames devices send to the coordinator.
//!
//! Layouts follow zigbee-herdsman's `znp/definition.ts` (AF subsystem). A send
//! is `AF_DATA_REQUEST` (SRSP = accepted by the coordinator) followed by an
//! `AF_DATA_CONFIRM` AREQ carrying the same transaction id once the frame was
//! delivered to the next hop, or failed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::client::wait_for;
use crate::mt::{af, zdo, Eui64, Reader};
use crate::{Client, Error, Frame, FrameType, Subsystem, MAX_DATA_LEN};

/// Default radius, as zigbee-herdsman uses.
pub const DEFAULT_RADIUS: u8 = 30;

/// How long to wait for `AF_DATA_CONFIRM`. Delivery to a sleepy end device
/// waits for its next poll, so this is longer than an SREQ timeout.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// Pause after a route discovery before the retry, giving the route request
/// time to complete.
const ROUTE_DISCOVERY_WAIT: Duration = Duration::from_millis(1500);

/// `AF_DATA_REQUEST` header bytes before the payload.
const DATA_REQUEST_HEADER: usize = 10;

/// Largest payload that fits in one `AF_DATA_REQUEST` frame.
pub const MAX_PAYLOAD: usize = MAX_DATA_LEN - DATA_REQUEST_HEADER;

/// Delivery statuses reported in `AF_DATA_CONFIRM` (Z-Stack `ZStatus_t`).
pub mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const APS_NO_ACK: u8 = 0xB7;
    pub const NWK_NO_ROUTE: u8 = 0xCD;
    pub const MAC_CHANNEL_ACCESS_FAILURE: u8 = 0xE1;
    pub const MAC_NO_ACK: u8 = 0xE9;
    pub const MAC_TRANSACTION_EXPIRED: u8 = 0xF0;
}

/// Statuses after which a route discovery and one retry may succeed.
fn is_route_failure(status: u8) -> bool {
    matches!(status, status::NWK_NO_ROUTE | status::MAC_NO_ACK)
}

/// One frame to send to an endpoint of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRequest {
    pub dst_addr: u16,
    pub dst_endpoint: u8,
    pub src_endpoint: u8,
    pub cluster: u16,
    pub data: Vec<u8>,
}

impl DataRequest {
    fn encode(&self, transid: u8) -> Result<Vec<u8>, Error> {
        if self.data.len() > MAX_PAYLOAD {
            return Err(Error::TooLong(self.data.len()));
        }
        let mut out = Vec::with_capacity(DATA_REQUEST_HEADER + self.data.len());
        out.extend_from_slice(&self.dst_addr.to_le_bytes());
        out.push(self.dst_endpoint);
        out.push(self.src_endpoint);
        out.extend_from_slice(&self.cluster.to_le_bytes());
        out.push(transid);
        // Options: none. APS acknowledgements are not requested, as in zigbee-herdsman's default.
        out.push(0);
        out.push(DEFAULT_RADIUS);
        out.push(self.data.len() as u8);
        out.extend_from_slice(&self.data);
        Ok(out)
    }
}

/// Source address of an incoming frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address {
    Short(u16),
    Ieee(Eui64),
}

/// A frame a device sent to one of the coordinator's endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMsg {
    pub group: u16,
    pub cluster: u16,
    pub src: Address,
    pub src_endpoint: u8,
    pub dst_endpoint: u8,
    pub was_broadcast: bool,
    pub link_quality: u8,
    pub security_use: bool,
    pub timestamp: u32,
    pub seq: u8,
    pub data: Vec<u8>,
}

impl IncomingMsg {
    /// Parses `AF_INCOMING_MSG` and `AF_INCOMING_MSG_EXT`; `None` for any other frame.
    pub fn parse(frame: &Frame) -> Option<Result<Self, Error>> {
        if frame.frame_type != FrameType::Areq || frame.subsystem != Subsystem::Af {
            return None;
        }
        match frame.command {
            af::INCOMING_MSG => Some(parse_incoming(&frame.data)),
            af::INCOMING_MSG_EXT => Some(parse_incoming_ext(&frame.data)),
            _ => None,
        }
    }
}

fn parse_incoming(data: &[u8]) -> Result<IncomingMsg, Error> {
    let mut r = Reader::new(data, "AF_INCOMING_MSG");
    let group = r.u16()?;
    let cluster = r.u16()?;
    let src = Address::Short(r.u16()?);
    let src_endpoint = r.u8()?;
    let dst_endpoint = r.u8()?;
    let was_broadcast = r.u8()? != 0;
    let link_quality = r.u8()?;
    let security_use = r.u8()? != 0;
    let timestamp = r.u32()?;
    let seq = r.u8()?;
    let len = r.u8()? as usize;
    // Z-Stack 3 appends the MAC source address and radius; they are not needed.
    let data = r.take(len)?.to_vec();
    Ok(IncomingMsg {
        group,
        cluster,
        src,
        src_endpoint,
        dst_endpoint,
        was_broadcast,
        link_quality,
        security_use,
        timestamp,
        seq,
        data,
    })
}

/// Address modes in `AF_INCOMING_MSG_EXT`.
const ADDR_MODE_SHORT: u8 = 2;
const ADDR_MODE_IEEE: u8 = 3;

fn parse_incoming_ext(data: &[u8]) -> Result<IncomingMsg, Error> {
    let mut r = Reader::new(data, "AF_INCOMING_MSG_EXT");
    let group = r.u16()?;
    let cluster = r.u16()?;
    let mode = r.u8()?;
    let raw = r.eui64()?;
    let src = match mode {
        ADDR_MODE_IEEE => Address::Ieee(raw),
        ADDR_MODE_SHORT => Address::Short(u16::from_le_bytes([raw.0[0], raw.0[1]])),
        _ => {
            return Err(Error::Malformed {
                what: "AF_INCOMING_MSG_EXT address mode",
                len: data.len(),
            })
        }
    };
    let src_endpoint = r.u8()?;
    let _src_pan = r.u16()?;
    let dst_endpoint = r.u8()?;
    let was_broadcast = r.u8()? != 0;
    let link_quality = r.u8()?;
    let security_use = r.u8()? != 0;
    let timestamp = r.u32()?;
    let seq = r.u8()?;
    let len = r.u16()? as usize;
    // A payload too large for one MT frame is left in the coordinator and must be
    // fetched with AF_DATA_RETRIEVE, which is not implemented: such frames fail here.
    let data = r.take(len)?.to_vec();
    Ok(IncomingMsg {
        group,
        cluster,
        src,
        src_endpoint,
        dst_endpoint,
        was_broadcast,
        link_quality,
        security_use,
        timestamp,
        seq,
        data,
    })
}

/// Sends frames to devices. Sends to one device are queued, so a sleepy end
/// device that confirms slowly holds up only its own frames.
#[derive(Clone)]
pub struct Af {
    client: Client,
    transid: Arc<AtomicU8>,
    queues: Arc<std::sync::Mutex<HashMap<u16, Arc<Mutex<()>>>>>,
    confirm_timeout: Duration,
}

impl Af {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            transid: Arc::new(AtomicU8::new(1)),
            queues: Default::default(),
            confirm_timeout: CONFIRM_TIMEOUT,
        }
    }

    pub fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    /// Sends `req` and waits for its delivery confirmation. After a route
    /// failure it asks the coordinator to discover a route and retries once.
    pub async fn send(&self, req: &DataRequest) -> Result<(), Error> {
        let queue = self.queue(req.dst_addr);
        let _turn = queue.lock().await;
        match self.send_once(req).await {
            Err(Error::Status { status, .. }) if is_route_failure(status) => {
                tracing::debug!(
                    dst = format!("0x{:04x}", req.dst_addr),
                    status = format!("0x{status:02x}"),
                    "delivery failed, discovering route and retrying"
                );
                if let Err(err) = discover_route(&self.client, req.dst_addr).await {
                    tracing::debug!(%err, "route discovery request failed");
                }
                tokio::time::sleep(ROUTE_DISCOVERY_WAIT).await;
                self.send_once(req).await
            }
            other => other,
        }
    }

    async fn send_once(&self, req: &DataRequest) -> Result<(), Error> {
        let transid = self.transid.fetch_add(1, Ordering::Relaxed);
        let payload = req.encode(transid)?;
        // Subscribe before sending: the confirm can arrive right after the SRSP.
        let mut events = self.client.subscribe();
        let reply = self
            .client
            .request(Subsystem::Af, af::DATA_REQUEST, payload)
            .await?;
        let accepted = Reader::new(&reply.data, "AF_DATA_REQUEST").u8()?;
        if accepted != status::SUCCESS {
            return Err(Error::Status {
                subsystem: Subsystem::Af,
                command: af::DATA_REQUEST,
                status: accepted,
            });
        }
        let confirm = wait_for(&mut events, self.confirm_timeout, |f| {
            f.frame_type == FrameType::Areq
                && f.subsystem == Subsystem::Af
                && f.command == af::DATA_CONFIRM
                && f.data.get(2) == Some(&transid)
        })
        .await
        .map_err(|err| match err {
            Error::EventTimeout { timeout_ms } => Error::Timeout {
                subsystem: Subsystem::Af,
                command: af::DATA_CONFIRM,
                timeout_ms,
            },
            other => other,
        })?;
        match confirm.data[0] {
            status::SUCCESS => Ok(()),
            status => Err(Error::Status {
                subsystem: Subsystem::Af,
                command: af::DATA_CONFIRM,
                status,
            }),
        }
    }

    fn queue(&self, addr: u16) -> Arc<Mutex<()>> {
        let mut queues = self.queues.lock().unwrap();
        queues.entry(addr).or_default().clone()
    }
}

/// `ZDO_EXT_ROUTE_DISC`: asks the coordinator to find a route to `addr`.
pub async fn discover_route(client: &Client, addr: u16) -> Result<(), Error> {
    let mut data = addr.to_le_bytes().to_vec();
    // Options: none (normal route discovery).
    data.extend_from_slice(&[0, DEFAULT_RADIUS]);
    let reply = client
        .request(Subsystem::Zdo, zdo::EXT_ROUTE_DISC, data)
        .await?;
    match Reader::new(&reply.data, "ZDO_EXT_ROUTE_DISC").u8()? {
        0 => Ok(()),
        status => Err(Error::Status {
            subsystem: Subsystem::Zdo,
            command: zdo::EXT_ROUTE_DISC,
            status,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn areq(command: u8, data: Vec<u8>) -> Frame {
        Frame::new(FrameType::Areq, Subsystem::Af, command, data)
    }

    #[test]
    fn encodes_data_request() {
        let req = DataRequest {
            dst_addr: 0x1234,
            dst_endpoint: 1,
            src_endpoint: 1,
            cluster: 0x0006,
            data: vec![0x01, 0x05, 0x01],
        };
        assert_eq!(
            req.encode(7).unwrap(),
            [0x34, 0x12, 1, 1, 0x06, 0x00, 7, 0, 30, 3, 0x01, 0x05, 0x01]
        );
        let too_long = DataRequest {
            data: vec![0; MAX_PAYLOAD + 1],
            ..req
        };
        assert!(matches!(too_long.encode(0), Err(Error::TooLong(_))));
    }

    #[test]
    fn parses_incoming_msg_with_trailing_fields() {
        // On/Off attribute report from 0x8f2a endpoint 1, LQI 120, then macSrcAddr + radius.
        let data = vec![
            0x00, 0x00, 0x06, 0x00, 0x2a, 0x8f, 0x01, 0x01, 0x00, 0x78, 0x00, 0x10, 0x20, 0x30,
            0x40, 0x05, 0x07, 0x18, 0x0c, 0x0a, 0x00, 0x00, 0x10, 0x01, 0x2a, 0x8f, 0x1d,
        ];
        let msg = IncomingMsg::parse(&areq(af::INCOMING_MSG, data))
            .unwrap()
            .unwrap();
        assert_eq!(msg.cluster, 0x0006);
        assert_eq!(msg.src, Address::Short(0x8f2a));
        assert_eq!((msg.src_endpoint, msg.dst_endpoint), (1, 1));
        assert_eq!(msg.link_quality, 0x78);
        assert_eq!(msg.timestamp, 0x4030_2010);
        assert_eq!(msg.seq, 5);
        assert_eq!(msg.data, [0x18, 0x0c, 0x0a, 0x00, 0x00, 0x10, 0x01]);
    }

    #[test]
    fn rejects_truncated_incoming_msg() {
        let data = vec![0x00, 0x00, 0x06, 0x00, 0x2a, 0x8f, 0x01, 0x01, 0x00, 0x78];
        assert!(IncomingMsg::parse(&areq(af::INCOMING_MSG, data))
            .unwrap()
            .is_err());
    }

    #[test]
    fn parses_incoming_msg_ext_with_ieee_source() {
        let mut data = vec![0x00, 0x00, 0x00, 0xef, ADDR_MODE_IEEE];
        data.extend_from_slice(&[0x78, 0x56, 0x34, 0x12, 0x00, 0x4b, 0x12, 0x00]);
        data.extend_from_slice(&[0x01, 0x62, 0x1a, 0x01, 0x00, 0x50, 0x00]);
        data.extend_from_slice(&[0, 0, 0, 0, 9, 0x02, 0x00, 0xaa, 0xbb]);
        let msg = IncomingMsg::parse(&areq(af::INCOMING_MSG_EXT, data))
            .unwrap()
            .unwrap();
        assert_eq!(msg.cluster, 0xef00);
        assert_eq!(
            msg.src,
            Address::Ieee(Eui64([0x78, 0x56, 0x34, 0x12, 0x00, 0x4b, 0x12, 0x00]))
        );
        assert_eq!(msg.data, [0xaa, 0xbb]);
    }

    #[test]
    fn ignores_other_frames() {
        assert!(IncomingMsg::parse(&areq(af::DATA_CONFIRM, vec![0, 1, 2])).is_none());
    }
}
