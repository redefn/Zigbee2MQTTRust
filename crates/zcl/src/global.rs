//! Global (profile-wide) commands: read, write, configure reporting, report
//! and default response (ZCL spec 2.5).

use crate::types::{DataType, Reader, Value};
use crate::Error;

pub mod id {
    pub const READ_ATTRIBUTES: u8 = 0x00;
    pub const READ_ATTRIBUTES_RESPONSE: u8 = 0x01;
    pub const WRITE_ATTRIBUTES: u8 = 0x02;
    pub const WRITE_ATTRIBUTES_RESPONSE: u8 = 0x04;
    pub const CONFIGURE_REPORTING: u8 = 0x06;
    pub const CONFIGURE_REPORTING_RESPONSE: u8 = 0x07;
    pub const REPORT_ATTRIBUTES: u8 = 0x0A;
    pub const DEFAULT_RESPONSE: u8 = 0x0B;
}

/// ZCL status code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Status(pub u8);

impl Status {
    pub const SUCCESS: Status = Status(0x00);
    pub const FAILURE: Status = Status(0x01);
    pub const UNSUP_CLUSTER_COMMAND: Status = Status(0x81);
    pub const UNSUPPORTED_ATTRIBUTE: Status = Status(0x86);
    pub const INVALID_VALUE: Status = Status(0x87);
    pub const READ_ONLY: Status = Status(0x88);
    pub const UNREPORTABLE_ATTRIBUTE: Status = Status(0x8C);

    pub fn is_success(self) -> bool {
        self == Self::SUCCESS
    }
}

impl std::fmt::Debug for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match *self {
            Self::SUCCESS => "SUCCESS",
            Self::FAILURE => "FAILURE",
            Self::UNSUP_CLUSTER_COMMAND => "UNSUP_CLUSTER_COMMAND",
            Self::UNSUPPORTED_ATTRIBUTE => "UNSUPPORTED_ATTRIBUTE",
            Self::INVALID_VALUE => "INVALID_VALUE",
            Self::READ_ONLY => "READ_ONLY",
            Self::UNREPORTABLE_ATTRIBUTE => "UNREPORTABLE_ATTRIBUTE",
            Status(other) => return write!(f, "Status(0x{other:02x})"),
        };
        f.write_str(name)
    }
}

/// One record of a Read Attributes Response: a value, or the error status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    pub attribute: u16,
    pub result: Result<Value, Status>,
}

/// A failed attribute in a Write Attributes or Configure Reporting response.
/// An empty list in either response means every record succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeStatus {
    pub status: Status,
    pub attribute: u16,
}

/// One attribute to report, sent from the device to the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportingConfig {
    pub attribute: u16,
    pub data_type: DataType,
    /// Seconds.
    pub min_interval: u16,
    /// Seconds; 0xFFFF disables periodic reports.
    pub max_interval: u16,
    /// Required for analog types, absent for discrete ones.
    pub reportable_change: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalCommand {
    ReadAttributes(Vec<u16>),
    ReadAttributesResponse(Vec<ReadRecord>),
    WriteAttributes(Vec<(u16, Value)>),
    WriteAttributesResponse(Vec<AttributeStatus>),
    ConfigureReporting(Vec<ReportingConfig>),
    ConfigureReportingResponse(Vec<AttributeStatus>),
    ReportAttributes(Vec<(u16, Value)>),
    DefaultResponse { command: u8, status: Status },
}

/// Direction byte in Configure Reporting records: the device reports.
const REPORTED: u8 = 0x00;

impl GlobalCommand {
    pub fn id(&self) -> u8 {
        match self {
            Self::ReadAttributes(_) => id::READ_ATTRIBUTES,
            Self::ReadAttributesResponse(_) => id::READ_ATTRIBUTES_RESPONSE,
            Self::WriteAttributes(_) => id::WRITE_ATTRIBUTES,
            Self::WriteAttributesResponse(_) => id::WRITE_ATTRIBUTES_RESPONSE,
            Self::ConfigureReporting(_) => id::CONFIGURE_REPORTING,
            Self::ConfigureReportingResponse(_) => id::CONFIGURE_REPORTING_RESPONSE,
            Self::ReportAttributes(_) => id::REPORT_ATTRIBUTES,
            Self::DefaultResponse { .. } => id::DEFAULT_RESPONSE,
        }
    }

    pub fn parse(command: u8, payload: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(payload);
        let cmd = match command {
            id::READ_ATTRIBUTES => Self::ReadAttributes(until_empty(&mut r, |r| r.u16())?),
            id::READ_ATTRIBUTES_RESPONSE => {
                Self::ReadAttributesResponse(until_empty(&mut r, |r| {
                    let attribute = r.u16()?;
                    let status = Status(r.u8()?);
                    let result = if status.is_success() {
                        Ok(typed_value(r)?)
                    } else {
                        Err(status)
                    };
                    Ok(ReadRecord { attribute, result })
                })?)
            }
            id::WRITE_ATTRIBUTES => {
                Self::WriteAttributes(until_empty(&mut r, |r| Ok((r.u16()?, typed_value(r)?)))?)
            }
            id::WRITE_ATTRIBUTES_RESPONSE => {
                Self::WriteAttributesResponse(status_records(&mut r, false)?)
            }
            id::CONFIGURE_REPORTING => Self::ConfigureReporting(until_empty(&mut r, |r| {
                if r.u8()? != REPORTED {
                    return Err(Error::Invalid(
                        "only reported-attribute records are supported",
                    ));
                }
                let attribute = r.u16()?;
                let data_type = DataType::from_id(r.u8()?)?;
                let min_interval = r.u16()?;
                let max_interval = r.u16()?;
                let reportable_change = if data_type.is_analog() {
                    Some(Value::read(r, data_type)?)
                } else {
                    None
                };
                Ok(ReportingConfig {
                    attribute,
                    data_type,
                    min_interval,
                    max_interval,
                    reportable_change,
                })
            })?),
            id::CONFIGURE_REPORTING_RESPONSE => {
                Self::ConfigureReportingResponse(status_records(&mut r, true)?)
            }
            id::REPORT_ATTRIBUTES => {
                Self::ReportAttributes(until_empty(&mut r, |r| Ok((r.u16()?, typed_value(r)?)))?)
            }
            id::DEFAULT_RESPONSE => Self::DefaultResponse {
                command: r.u8()?,
                status: Status(r.u8()?),
            },
            other => return Err(Error::UnknownCommand(other)),
        };
        Ok(cmd)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = vec![];
        match self {
            Self::ReadAttributes(attrs) => attrs
                .iter()
                .for_each(|a| out.extend_from_slice(&a.to_le_bytes())),
            Self::ReadAttributesResponse(records) => {
                for rec in records {
                    out.extend_from_slice(&rec.attribute.to_le_bytes());
                    match &rec.result {
                        Ok(value) => {
                            out.push(Status::SUCCESS.0);
                            write_typed(&mut out, value)?;
                        }
                        Err(status) => out.push(status.0),
                    }
                }
            }
            Self::WriteAttributes(attrs) | Self::ReportAttributes(attrs) => {
                for (attribute, value) in attrs {
                    out.extend_from_slice(&attribute.to_le_bytes());
                    write_typed(&mut out, value)?;
                }
            }
            Self::WriteAttributesResponse(failed) => write_status_records(&mut out, failed, false),
            Self::ConfigureReporting(configs) => {
                for c in configs {
                    out.push(REPORTED);
                    out.extend_from_slice(&c.attribute.to_le_bytes());
                    out.push(c.data_type as u8);
                    out.extend_from_slice(&c.min_interval.to_le_bytes());
                    out.extend_from_slice(&c.max_interval.to_le_bytes());
                    match (&c.reportable_change, c.data_type.is_analog()) {
                        (Some(change), true) if change.data_type() == c.data_type => {
                            change.write(&mut out)?
                        }
                        (None, false) => {}
                        _ => {
                            return Err(Error::Invalid(
                                "reportable change must match an analog attribute type",
                            ))
                        }
                    }
                }
            }
            Self::ConfigureReportingResponse(failed) => {
                write_status_records(&mut out, failed, true)
            }
            Self::DefaultResponse { command, status } => {
                out.extend_from_slice(&[*command, status.0])
            }
        }
        Ok(out)
    }
}

fn until_empty<T>(
    r: &mut Reader,
    mut item: impl FnMut(&mut Reader) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    let mut items = vec![];
    while !r.is_empty() {
        items.push(item(r)?);
    }
    Ok(items)
}

fn typed_value(r: &mut Reader) -> Result<Value, Error> {
    let ty = DataType::from_id(r.u8()?)?;
    Value::read(r, ty)
}

fn write_typed(out: &mut Vec<u8>, value: &Value) -> Result<(), Error> {
    out.push(value.data_type() as u8);
    value.write(out)
}

/// Write / Configure Reporting responses: a single SUCCESS byte when all
/// records succeeded, otherwise one record per failed attribute.
/// The failed records of a Write Attributes or Configure Reporting response.
/// All-success is a lone SUCCESS byte, but some devices (the Tuya TS110E) send
/// a full record with SUCCESS instead; those are dropped, as herdsman does.
fn status_records(r: &mut Reader, with_direction: bool) -> Result<Vec<AttributeStatus>, Error> {
    let mut failed = vec![];
    while !r.is_empty() {
        let status = Status(r.u8()?);
        if status.is_success() && r.is_empty() {
            break;
        }
        if with_direction {
            r.u8()?;
        }
        let attribute = r.u16()?;
        if !status.is_success() {
            failed.push(AttributeStatus { status, attribute });
        }
    }
    Ok(failed)
}

fn write_status_records(out: &mut Vec<u8>, failed: &[AttributeStatus], with_direction: bool) {
    if failed.is_empty() {
        out.push(Status::SUCCESS.0);
    }
    for rec in failed {
        out.push(rec.status.0);
        if with_direction {
            out.push(REPORTED);
        }
        out.extend_from_slice(&rec.attribute.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(cmd: GlobalCommand, wire: &[u8]) {
        assert_eq!(cmd.encode().unwrap(), wire, "{cmd:?}");
        assert_eq!(GlobalCommand::parse(cmd.id(), wire).unwrap(), cmd);
    }

    #[test]
    fn round_trips_commands() {
        round_trip(
            GlobalCommand::ReadAttributes(vec![0x0004, 0x0005]),
            &[0x04, 0x00, 0x05, 0x00],
        );
        round_trip(
            GlobalCommand::ReadAttributesResponse(vec![
                ReadRecord {
                    attribute: 0x0005,
                    result: Ok(Value::CharStr("TS110E".into())),
                },
                ReadRecord {
                    attribute: 0x4000,
                    result: Err(Status::UNSUPPORTED_ATTRIBUTE),
                },
            ]),
            b"\x05\x00\x00\x42\x06TS110E\x00\x40\x86",
        );
        round_trip(
            GlobalCommand::WriteAttributes(vec![(0xFC03, Value::Uint16(10))]),
            &[0x03, 0xFC, 0x21, 0x0A, 0x00],
        );
        round_trip(GlobalCommand::WriteAttributesResponse(vec![]), &[0x00]);
        round_trip(
            GlobalCommand::WriteAttributesResponse(vec![AttributeStatus {
                status: Status::READ_ONLY,
                attribute: 0x0000,
            }]),
            &[0x88, 0x00, 0x00],
        );
        round_trip(
            GlobalCommand::ConfigureReporting(vec![
                ReportingConfig {
                    attribute: 0x0000,
                    data_type: DataType::Bool,
                    min_interval: 0,
                    max_interval: 3600,
                    reportable_change: None,
                },
                ReportingConfig {
                    attribute: 0x0000,
                    data_type: DataType::Uint8,
                    min_interval: 1,
                    max_interval: 300,
                    reportable_change: Some(Value::Uint8(1)),
                },
            ]),
            &[
                0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x10, 0x0E, //
                0x00, 0x00, 0x00, 0x20, 0x01, 0x00, 0x2C, 0x01, 0x01,
            ],
        );
        round_trip(GlobalCommand::ConfigureReportingResponse(vec![]), &[0x00]);
        round_trip(
            GlobalCommand::ConfigureReportingResponse(vec![AttributeStatus {
                status: Status::UNREPORTABLE_ATTRIBUTE,
                attribute: 0xF000,
            }]),
            &[0x8C, 0x00, 0x00, 0xF0],
        );
        round_trip(
            GlobalCommand::DefaultResponse {
                command: 0x0A,
                status: Status::SUCCESS,
            },
            &[0x0A, 0x00],
        );
    }

    #[test]
    fn success_records_are_not_failures() {
        let decode = |payload: &[u8]| {
            GlobalCommand::parse(id::CONFIGURE_REPORTING_RESPONSE, payload).unwrap()
        };
        // The TS110E answers On/Off reporting with a full SUCCESS record.
        assert_eq!(
            decode(&[0x00, 0x00, 0x00, 0x00]),
            GlobalCommand::ConfigureReportingResponse(vec![])
        );
        assert_eq!(
            decode(&[0x00, 0x00, 0x00, 0x00, 0x8C, 0x00, 0x00, 0xF0]),
            GlobalCommand::ConfigureReportingResponse(vec![AttributeStatus {
                status: Status::UNREPORTABLE_ATTRIBUTE,
                attribute: 0xF000,
            }])
        );
    }

    #[test]
    fn decodes_captured_reports() {
        // Payloads of reports captured from the TS110E dimmer.
        assert_eq!(
            GlobalCommand::parse(id::REPORT_ATTRIBUTES, &[0x00, 0x00, 0x10, 0x01]).unwrap(),
            GlobalCommand::ReportAttributes(vec![(0x0000, Value::Bool(true))])
        );
        assert_eq!(
            GlobalCommand::parse(id::REPORT_ATTRIBUTES, &[0x00, 0xF0, 0x21, 0xE4, 0x03]).unwrap(),
            GlobalCommand::ReportAttributes(vec![(0xF000, Value::Uint16(996))])
        );
        // Basic cluster: appVersion and two Tuya attributes in one report.
        assert_eq!(
            GlobalCommand::parse(
                id::REPORT_ATTRIBUTES,
                &[0x01, 0x00, 0x20, 0x45, 0xE2, 0xFF, 0x20, 0x36, 0xE4, 0xFF, 0x20, 0x01]
            )
            .unwrap(),
            GlobalCommand::ReportAttributes(vec![
                (0x0001, Value::Uint8(0x45)),
                (0xFFE2, Value::Uint8(0x36)),
                (0xFFE4, Value::Uint8(0x01)),
            ])
        );
    }

    #[test]
    fn rejects_bad_payloads() {
        assert_eq!(
            GlobalCommand::parse(id::REPORT_ATTRIBUTES, &[0x00, 0x00, 0x21, 0x01]),
            Err(Error::Truncated)
        );
        assert_eq!(
            GlobalCommand::parse(0x0D, &[]),
            Err(Error::UnknownCommand(0x0D))
        );
        let mismatched = GlobalCommand::ConfigureReporting(vec![ReportingConfig {
            attribute: 0,
            data_type: DataType::Uint16,
            min_interval: 0,
            max_interval: 0,
            reportable_change: None,
        }]);
        assert!(mismatched.encode().is_err());
    }
}
