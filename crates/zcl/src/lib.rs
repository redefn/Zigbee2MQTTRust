//! Zigbee Cluster Library: frames, data types, global commands and the
//! clusters the MVP needs.
//!
//! A ZCL frame is the payload of an APS data frame:
//! `frame control | [manufacturer code] | sequence | command | payload`.

pub mod clusters;
pub mod global;
pub mod types;

pub use global::{GlobalCommand, Status};
pub use types::{DataType, Value};

use types::Reader;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("ZCL payload ends early")]
    Truncated,
    #[error("unknown ZCL data type 0x{0:02x}")]
    UnknownType(u8),
    #[error("unsupported global command 0x{0:02x}")]
    UnknownCommand(u8),
    #[error("invalid ZCL data: {0}")]
    Invalid(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    /// Commands every cluster understands (read, write, report, ...).
    Global,
    /// Commands defined by the cluster itself.
    Cluster,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

impl Direction {
    pub fn reverse(self) -> Self {
        match self {
            Self::ClientToServer => Self::ServerToClient,
            Self::ServerToClient => Self::ClientToServer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub frame_type: FrameType,
    pub manufacturer_code: Option<u16>,
    pub direction: Direction,
    pub disable_default_response: bool,
    pub seq: u8,
    pub command: u8,
}

impl Header {
    fn frame_control(&self) -> u8 {
        let mut fc = match self.frame_type {
            FrameType::Global => 0b00,
            FrameType::Cluster => 0b01,
        };
        if self.manufacturer_code.is_some() {
            fc |= 0x04;
        }
        if self.direction == Direction::ServerToClient {
            fc |= 0x08;
        }
        if self.disable_default_response {
            fc |= 0x10;
        }
        fc
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(data);
        let fc = r.u8()?;
        let frame_type = match fc & 0b11 {
            0b00 => FrameType::Global,
            0b01 => FrameType::Cluster,
            _ => return Err(Error::Invalid("reserved frame type")),
        };
        let manufacturer_code = if fc & 0x04 != 0 { Some(r.u16()?) } else { None };
        let header = Header {
            frame_type,
            manufacturer_code,
            direction: if fc & 0x08 != 0 {
                Direction::ServerToClient
            } else {
                Direction::ClientToServer
            },
            disable_default_response: fc & 0x10 != 0,
            seq: r.u8()?,
            command: r.u8()?,
        };
        Ok(Self {
            header,
            payload: r.rest().to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.payload.len());
        out.push(self.header.frame_control());
        if let Some(code) = self.header.manufacturer_code {
            out.extend_from_slice(&code.to_le_bytes());
        }
        out.push(self.header.seq);
        out.push(self.header.command);
        out.extend_from_slice(&self.payload);
        out
    }

    /// A global command, client to server, as the coordinator sends it.
    pub fn global(seq: u8, command: &GlobalCommand) -> Result<Self, Error> {
        Ok(Self {
            header: Header {
                frame_type: FrameType::Global,
                manufacturer_code: None,
                direction: Direction::ClientToServer,
                disable_default_response: true,
                seq,
                command: command.id(),
            },
            payload: command.encode()?,
        })
    }

    /// A cluster-specific command, client to server. The default response is
    /// requested, so failures are reported back.
    pub fn cluster(seq: u8, command: u8, payload: Vec<u8>) -> Self {
        Self {
            header: Header {
                frame_type: FrameType::Cluster,
                manufacturer_code: None,
                direction: Direction::ClientToServer,
                disable_default_response: false,
                seq,
                command,
            },
            payload,
        }
    }

    /// Decodes the payload of a global frame; `None` for cluster-specific ones.
    pub fn global_command(&self) -> Option<Result<GlobalCommand, Error>> {
        (self.header.frame_type == FrameType::Global)
            .then(|| GlobalCommand::parse(self.header.command, &self.payload))
    }

    /// The Default Response this frame asks for, if any.
    ///
    /// The sender expects one unless it set "disable default response", and
    /// a Default Response is never answered. Tuya devices repeat a report
    /// several times until it arrives. Every other frame is answered with
    /// success, as zigbee-herdsman does.
    pub fn default_response(&self) -> Option<Frame> {
        if self.header.disable_default_response {
            return None;
        }
        if self.header.frame_type == FrameType::Global
            && self.header.command == global::id::DEFAULT_RESPONSE
        {
            return None;
        }
        let reply = GlobalCommand::DefaultResponse {
            command: self.header.command,
            status: Status::SUCCESS,
        };
        Some(Frame {
            header: Header {
                frame_type: FrameType::Global,
                manufacturer_code: self.header.manufacturer_code,
                direction: self.header.direction.reverse(),
                disable_default_response: true,
                seq: self.header.seq,
                command: reply.id(),
            },
            payload: reply.encode().expect("default response always encodes"),
        })
    }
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

    #[test]
    fn parses_header_and_round_trips() {
        // Captured from the dimmer: On/Off report, server to client, default response wanted.
        let wire = hex("080b0a00001001");
        let frame = Frame::parse(&wire).unwrap();
        assert_eq!(frame.header.frame_type, FrameType::Global);
        assert_eq!(frame.header.direction, Direction::ServerToClient);
        assert!(!frame.header.disable_default_response);
        assert_eq!((frame.header.seq, frame.header.command), (0x0b, 0x0a));
        assert_eq!(frame.encode(), wire);
    }

    #[test]
    fn round_trips_manufacturer_specific_header() {
        let wire = hex("1d021201f0000102");
        let frame = Frame::parse(&wire).unwrap();
        assert_eq!(frame.header.manufacturer_code, Some(0x1202));
        assert_eq!(frame.header.frame_type, FrameType::Cluster);
        assert_eq!(frame.header.command, 0xf0);
        assert_eq!(frame.payload, [0x00, 0x01, 0x02]);
        assert_eq!(frame.encode(), wire);
    }

    #[test]
    fn answers_report_with_default_response() {
        let report = Frame::parse(&hex("080b0a00001001")).unwrap();
        let reply = report.default_response().unwrap();
        // Client to server, default response disabled, same sequence, command 0x0b, for 0x0a, success.
        assert_eq!(reply.encode(), hex("100b0b0a00"));
    }

    #[test]
    fn no_default_response_when_disabled_or_for_default_response() {
        // The same report with "disable default response" set: arrived only once from the dimmer.
        assert!(Frame::parse(&hex("18110a00001001"))
            .unwrap()
            .default_response()
            .is_none());
        assert!(Frame::parse(&hex("080b0b0a00"))
            .unwrap()
            .default_response()
            .is_none());
    }

    #[test]
    fn rejects_truncated_header() {
        assert_eq!(Frame::parse(&hex("0805")), Err(Error::Truncated));
    }
}
