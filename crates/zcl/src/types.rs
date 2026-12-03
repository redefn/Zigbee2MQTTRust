//! ZCL data types (ZCL spec 2.6.2) used by the MVP clusters. All multi-byte
//! values are little-endian.

use crate::Error;

/// Type identifiers as they appear on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DataType {
    NoData = 0x00,
    Data8 = 0x08,
    Bool = 0x10,
    Bitmap8 = 0x18,
    Bitmap16 = 0x19,
    Uint8 = 0x20,
    Uint16 = 0x21,
    Uint24 = 0x22,
    Uint32 = 0x23,
    Uint40 = 0x24,
    Uint48 = 0x25,
    Int8 = 0x28,
    Int16 = 0x29,
    Int24 = 0x2A,
    Int32 = 0x2B,
    Enum8 = 0x30,
    Enum16 = 0x31,
    OctetStr = 0x41,
    CharStr = 0x42,
    Array = 0x48,
}

impl DataType {
    pub fn from_id(id: u8) -> Result<Self, Error> {
        use DataType::*;
        Ok(match id {
            0x00 => NoData,
            0x08 => Data8,
            0x10 => Bool,
            0x18 => Bitmap8,
            0x19 => Bitmap16,
            0x20 => Uint8,
            0x21 => Uint16,
            0x22 => Uint24,
            0x23 => Uint32,
            0x24 => Uint40,
            0x25 => Uint48,
            0x28 => Int8,
            0x29 => Int16,
            0x2A => Int24,
            0x2B => Int32,
            0x30 => Enum8,
            0x31 => Enum16,
            0x41 => OctetStr,
            0x42 => CharStr,
            0x48 => Array,
            _ => return Err(Error::UnknownType(id)),
        })
    }

    /// Analog types carry a "reportable change" in Configure Reporting;
    /// discrete ones (bool, bitmaps, enums, strings) do not.
    pub fn is_analog(self) -> bool {
        use DataType::*;
        matches!(
            self,
            Uint8 | Uint16 | Uint24 | Uint32 | Uint40 | Uint48 | Int8 | Int16 | Int24 | Int32
        )
    }
}

/// A typed attribute value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    NoData,
    Data8(u8),
    Bool(bool),
    Bitmap8(u8),
    Bitmap16(u16),
    Uint8(u8),
    Uint16(u16),
    Uint24(u32),
    Uint32(u32),
    Uint40(u64),
    Uint48(u64),
    Int8(i8),
    Int16(i16),
    Int24(i32),
    Int32(i32),
    Enum8(u8),
    Enum16(u16),
    OctetStr(Vec<u8>),
    /// Decoded lossily: devices send ASCII, and invalid bytes must not drop the frame.
    CharStr(String),
    Array(DataType, Vec<Value>),
}

impl Value {
    pub fn data_type(&self) -> DataType {
        match self {
            Value::NoData => DataType::NoData,
            Value::Data8(_) => DataType::Data8,
            Value::Bool(_) => DataType::Bool,
            Value::Bitmap8(_) => DataType::Bitmap8,
            Value::Bitmap16(_) => DataType::Bitmap16,
            Value::Uint8(_) => DataType::Uint8,
            Value::Uint16(_) => DataType::Uint16,
            Value::Uint24(_) => DataType::Uint24,
            Value::Uint32(_) => DataType::Uint32,
            Value::Uint40(_) => DataType::Uint40,
            Value::Uint48(_) => DataType::Uint48,
            Value::Int8(_) => DataType::Int8,
            Value::Int16(_) => DataType::Int16,
            Value::Int24(_) => DataType::Int24,
            Value::Int32(_) => DataType::Int32,
            Value::Enum8(_) => DataType::Enum8,
            Value::Enum16(_) => DataType::Enum16,
            Value::OctetStr(_) => DataType::OctetStr,
            Value::CharStr(_) => DataType::CharStr,
            Value::Array(..) => DataType::Array,
        }
    }

    /// Numeric value of integer, enum, bitmap and bool types, for converters.
    pub fn as_i64(&self) -> Option<i64> {
        Some(match *self {
            Value::Bool(v) => v as i64,
            Value::Data8(v) | Value::Bitmap8(v) | Value::Uint8(v) | Value::Enum8(v) => v as i64,
            Value::Bitmap16(v) | Value::Uint16(v) | Value::Enum16(v) => v as i64,
            Value::Uint24(v) | Value::Uint32(v) => v as i64,
            Value::Uint40(v) | Value::Uint48(v) => v as i64,
            Value::Int8(v) => v as i64,
            Value::Int16(v) => v as i64,
            Value::Int24(v) | Value::Int32(v) => v as i64,
            _ => return None,
        })
    }

    pub fn read(r: &mut Reader, ty: DataType) -> Result<Self, Error> {
        use DataType as T;
        Ok(match ty {
            T::NoData => Value::NoData,
            T::Data8 => Value::Data8(r.u8()?),
            T::Bool => Value::Bool(r.u8()? != 0),
            T::Bitmap8 => Value::Bitmap8(r.u8()?),
            T::Bitmap16 => Value::Bitmap16(r.uint(2)? as u16),
            T::Uint8 => Value::Uint8(r.u8()?),
            T::Uint16 => Value::Uint16(r.uint(2)? as u16),
            T::Uint24 => Value::Uint24(r.uint(3)? as u32),
            T::Uint32 => Value::Uint32(r.uint(4)? as u32),
            T::Uint40 => Value::Uint40(r.uint(5)?),
            T::Uint48 => Value::Uint48(r.uint(6)?),
            T::Int8 => Value::Int8(r.u8()? as i8),
            T::Int16 => Value::Int16(r.uint(2)? as u16 as i16),
            T::Int24 => Value::Int24(sign_extend(r.uint(3)?, 24) as i32),
            T::Int32 => Value::Int32(r.uint(4)? as u32 as i32),
            T::Enum8 => Value::Enum8(r.u8()?),
            T::Enum16 => Value::Enum16(r.uint(2)? as u16),
            T::OctetStr => Value::OctetStr(read_string(r)?.to_vec()),
            T::CharStr => Value::CharStr(String::from_utf8_lossy(read_string(r)?).into_owned()),
            T::Array => {
                let elem = DataType::from_id(r.u8()?)?;
                let count = r.uint(2)? as usize;
                // 0xFFFF marks an invalid (absent) array.
                let count = if count == 0xFFFF { 0 } else { count };
                let items = (0..count)
                    .map(|_| Value::read(r, elem))
                    .collect::<Result<_, _>>()?;
                Value::Array(elem, items)
            }
        })
    }

    pub fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let le = |out: &mut Vec<u8>, v: u64, n: usize| out.extend_from_slice(&v.to_le_bytes()[..n]);
        match self {
            Value::NoData => {}
            Value::Data8(v) | Value::Bitmap8(v) | Value::Uint8(v) | Value::Enum8(v) => out.push(*v),
            Value::Bool(v) => out.push(*v as u8),
            Value::Bitmap16(v) | Value::Uint16(v) | Value::Enum16(v) => le(out, *v as u64, 2),
            Value::Uint24(v) => le(out, *v as u64, 3),
            Value::Uint32(v) => le(out, *v as u64, 4),
            Value::Uint40(v) => le(out, *v, 5),
            Value::Uint48(v) => le(out, *v, 6),
            Value::Int8(v) => out.push(*v as u8),
            Value::Int16(v) => le(out, *v as u16 as u64, 2),
            Value::Int24(v) => le(out, *v as u32 as u64, 3),
            Value::Int32(v) => le(out, *v as u32 as u64, 4),
            Value::OctetStr(v) => write_string(out, v)?,
            Value::CharStr(v) => write_string(out, v.as_bytes())?,
            Value::Array(elem, items) => {
                out.push(*elem as u8);
                le(out, items.len() as u64, 2);
                for item in items {
                    if item.data_type() != *elem {
                        return Err(Error::Invalid("array element of the wrong type"));
                    }
                    item.write(out)?;
                }
            }
        }
        Ok(())
    }
}

fn sign_extend(v: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((v << shift) as i64) >> shift
}

/// Length-prefixed string; length 0xFF marks an invalid (absent) string.
fn read_string<'a>(r: &mut Reader<'a>) -> Result<&'a [u8], Error> {
    match r.u8()? {
        0xFF => Ok(&[]),
        len => r.take(len as usize),
    }
}

fn write_string(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() >= 0xFF {
        return Err(Error::Invalid("string longer than 254 bytes"));
    }
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
    Ok(())
}

/// Cursor over a ZCL payload.
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.data.len() < n {
            return Err(Error::Truncated);
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        Ok(self.uint(2)? as u16)
    }

    /// Little-endian unsigned integer of `n` bytes (at most 8).
    pub fn uint(&mut self, n: usize) -> Result<u64, Error> {
        let mut buf = [0; 8];
        buf[..n].copy_from_slice(self.take(n)?);
        Ok(u64::from_le_bytes(buf))
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(value: Value, wire: &[u8]) {
        let mut out = vec![];
        value.write(&mut out).unwrap();
        assert_eq!(out, wire, "{value:?}");
        let mut r = Reader::new(wire);
        assert_eq!(Value::read(&mut r, value.data_type()).unwrap(), value);
        assert!(r.is_empty());
    }

    #[test]
    fn round_trips_every_type() {
        round_trip(Value::NoData, &[]);
        round_trip(Value::Data8(0xAB), &[0xAB]);
        round_trip(Value::Bool(true), &[0x01]);
        round_trip(Value::Bitmap8(0x81), &[0x81]);
        round_trip(Value::Bitmap16(0x0102), &[0x02, 0x01]);
        round_trip(Value::Uint8(254), &[0xFE]);
        round_trip(Value::Uint16(996), &[0xE4, 0x03]);
        round_trip(Value::Uint24(0x010203), &[0x03, 0x02, 0x01]);
        round_trip(Value::Uint32(0x01020304), &[0x04, 0x03, 0x02, 0x01]);
        round_trip(Value::Uint40(0x0102030405), &[5, 4, 3, 2, 1]);
        round_trip(Value::Uint48(0x010203040506), &[6, 5, 4, 3, 2, 1]);
        round_trip(Value::Int8(-2), &[0xFE]);
        round_trip(Value::Int16(-300), &[0xD4, 0xFE]);
        round_trip(Value::Int24(-2), &[0xFE, 0xFF, 0xFF]);
        round_trip(Value::Int24(0x7FFFFF), &[0xFF, 0xFF, 0x7F]);
        round_trip(Value::Int32(-1), &[0xFF; 4]);
        round_trip(Value::Enum8(3), &[0x03]);
        round_trip(Value::Enum16(0x0201), &[0x01, 0x02]);
        round_trip(Value::OctetStr(vec![1, 2]), &[2, 1, 2]);
        round_trip(Value::CharStr("TS110E".into()), b"\x06TS110E");
        round_trip(
            Value::Array(DataType::Uint8, vec![Value::Uint8(1), Value::Uint8(2)]),
            &[0x20, 0x02, 0x00, 1, 2],
        );
    }

    #[test]
    fn reads_invalid_string_as_empty() {
        let mut r = Reader::new(&[0xFF]);
        assert_eq!(
            Value::read(&mut r, DataType::CharStr).unwrap(),
            Value::CharStr(String::new())
        );
    }

    #[test]
    fn rejects_truncated_and_unknown() {
        assert!(matches!(
            Value::read(&mut Reader::new(&[0x01]), DataType::Uint16),
            Err(Error::Truncated)
        ));
        assert!(matches!(
            DataType::from_id(0x39),
            Err(Error::UnknownType(0x39))
        ));
        let mixed = Value::Array(DataType::Uint8, vec![Value::Uint16(1)]);
        assert!(mixed.write(&mut vec![]).is_err());
    }
}
