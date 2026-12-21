// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use bytes::Buf;

use crate::processors::recordset_kql_processor::otlp_bridge::{serializer::*, *};

pub struct ProtobufReader<'a> {
    data: &'a [u8],
}

impl<'a> ProtobufReader<'a> {
    pub fn new(protobuf_data: &'a [u8]) -> ProtobufReader<'a> {
        Self {
            data: protobuf_data,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[inline(always)]
    pub fn read_tag(&mut self) -> Result<ProtobufTag, SerializerError> {
        let v = self.read_varint64()? as u32;
        let tag = ProtobufTag::new(v)?;
        if matches!(
            tag.wire_type,
            ProtobufWireType::StartGroup | ProtobufWireType::EndGroup
        ) {
            Err(SerializerError::Deprecated("group wire type"))
        } else {
            Ok(tag)
        }
    }

    #[inline(always)]
    pub fn read_field(&mut self, tag: ProtobufTag) -> Result<ProtobufField, SerializerError> {
        Ok(match tag.wire_type {
            ProtobufWireType::Varint => ProtobufField::Varint {
                field_number: tag.field_number,
                value: self.read_varint64()?,
            },
            ProtobufWireType::Fixed64 => ProtobufField::Fixed64 {
                field_number: tag.field_number,
                value: self.read_fixed64()?,
            },
            ProtobufWireType::LengthDelimited => ProtobufField::LengthDelimited {
                field_number: tag.field_number,
                value: self.read_bytes()?.to_vec(),
            },
            ProtobufWireType::Fixed32 => ProtobufField::Fixed32 {
                field_number: tag.field_number,
                value: self.read_fixed32()?,
            },
            _ => panic!("WireType not supported"),
        })
    }

    #[inline(always)]
    pub fn read_message<F>(&mut self, read_message: F) -> Result<bool, SerializerError>
    where
        F: FnOnce(ProtobufReader) -> Result<(), SerializerError>,
    {
        let message = self.read_bytes()?;
        if message.is_empty() {
            Ok(false)
        } else {
            read_message(ProtobufReader::new(message))?;

            Ok(true)
        }
    }

    #[inline(always)]
    pub fn read_bytes(&mut self) -> Result<&[u8], SerializerError> {
        let length = self.read_varint64()? as usize;
        if length == 0 {
            Ok(&[])
        } else {
            let (result, rest) = self
                .data
                .split_at_checked(length)
                .ok_or(SerializerError::UnexpectedEndOfBuffer)?;

            self.data = rest;

            Ok(result)
        }
    }

    #[inline(always)]
    pub fn read_string(&mut self) -> Result<String, SerializerError> {
        String::from_utf8(self.read_bytes()?.to_vec())
            .map_err(|e| SerializerError::Utf8(e.utf8_error()))
    }

    #[inline(always)]
    fn read_u8(&mut self) -> Result<u8, SerializerError> {
        self.data
            .try_get_u8()
            .map_err(|_| SerializerError::UnexpectedEndOfBuffer)
    }

    #[inline(always)]
    pub fn read_bool(&mut self) -> Result<bool, SerializerError> {
        self.read_u8().map(|r| r != 0)
    }

    #[inline(always)]
    pub fn read_double(&mut self) -> Result<f64, SerializerError> {
        let mut buffer = [0x00; 8];
        self.data
            .try_copy_to_slice(&mut buffer)
            .map_err(|_| SerializerError::UnexpectedEndOfBuffer)?;
        Ok(f64::from_le_bytes(buffer))
    }

    #[inline(always)]
    pub fn read_int64(&mut self) -> Result<i64, SerializerError> {
        Ok(self.read_varint64()? as i64)
    }

    #[inline(always)]
    pub fn read_fixed32(&mut self) -> Result<u32, SerializerError> {
        let mut buffer = [0x00; 4];
        self.data
            .try_copy_to_slice(&mut buffer)
            .map_err(|_| SerializerError::UnexpectedEndOfBuffer)?;
        Ok(u32::from_le_bytes(buffer))
    }

    #[inline(always)]
    pub fn read_fixed64(&mut self) -> Result<u64, SerializerError> {
        let mut buffer = [0x00; 8];
        self.data
            .try_copy_to_slice(&mut buffer)
            .map_err(|_| SerializerError::UnexpectedEndOfBuffer)?;
        Ok(u64::from_le_bytes(buffer))
    }

    pub fn read_varint64(&mut self) -> Result<u64, SerializerError> {
        let mut value = 0;
        for (index, &byte) in self.data.iter().take(10).enumerate() {
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                self.data = &self.data[index + 1..];
                return Ok(value);
            }
        }

        Err(SerializerError::UnexpectedEndOfBuffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: single-byte, multibyte, and non-canonical varints are decoded.
    /// Guarantees: each encoding produces the same u64 value, including
    /// legacy encodings that pad a value or set extra bits in the tenth byte.
    #[test]
    fn test_read_varint64() {
        let run_test = |value: &[u8], expected: u64| {
            let mut reader = ProtobufReader::new(value);

            assert_eq!(expected, reader.read_varint64().unwrap());
        };

        run_test(&[0], 0);
        run_test(&[0x80, 0x80, 0x80, 0], 0);
        run_test(&[1], 1);
        run_test(&[0x7F], 127);
        run_test(&[0xFF, 0xFF, 0xFF, 0x7F], 268435455);
        run_test(
            &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
            u64::MAX,
        );
    }

    /// Scenario: a ten-byte u64 varint is followed by another value.
    /// Guarantees: the reader consumes exactly the first varint and leaves the
    /// following value available for the next read.
    #[test]
    fn test_read_varint64_preserves_following_value() {
        let mut reader = ProtobufReader::new(&[
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 0x2a,
        ]);

        assert_eq!(reader.read_varint64().unwrap(), u64::MAX);
        assert_eq!(reader.read_varint64().unwrap(), 42);
        assert_eq!(reader.len(), 0);
    }

    /// Scenario: input is empty, truncated, or has no terminator in ten bytes.
    /// Guarantees: decoding returns UnexpectedEndOfBuffer without advancing
    /// the reader, even if a terminator follows the ten-byte limit.
    #[test]
    fn test_read_varint64_does_not_consume_unterminated_input() {
        for data in [
            &[][..],
            &[0x80, 0x80],
            &[
                0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0,
            ],
        ] {
            let mut reader = ProtobufReader::new(data);

            assert!(matches!(
                reader.read_varint64(),
                Err(SerializerError::UnexpectedEndOfBuffer)
            ));
            assert_eq!(reader.len(), data.len());
        }
    }

    /// Scenario: a length-delimited field with length 0 is read.
    /// Guarantees: read_bytes returns an empty slice, consumes only the length
    /// prefix, and leaves the following bytes for the next read.
    #[test]
    fn test_read_bytes_empty() {
        let mut reader = ProtobufReader::new(&[0x00, 0xAA]);

        assert_eq!(reader.read_bytes().unwrap(), &[] as &[u8]);
        assert_eq!(reader.len(), 1);
        assert!(reader.read_bool().unwrap());
    }

    /// Scenario: a length-delimited field is followed by more data, and the
    /// field ends exactly at the end of the buffer.
    /// Guarantees: read_bytes returns exactly `length` bytes and advances the
    /// reader past them, so the next read starts on the following field.
    #[test]
    fn test_read_bytes_valid() {
        let mut reader = ProtobufReader::new(&[0x03, 0x01, 0x02, 0x03, 0x02, 0x04, 0x05]);

        assert_eq!(reader.read_bytes().unwrap(), &[0x01, 0x02, 0x03]);
        assert_eq!(reader.len(), 3);
        assert_eq!(reader.read_bytes().unwrap(), &[0x04, 0x05]);
        assert_eq!(reader.len(), 0);
    }

    /// Scenario: the length prefix asks for more bytes than remain in the buffer.
    /// Guarantees: read_bytes fails with UnexpectedEndOfBuffer after consuming
    /// only the length prefix; the remaining bytes are not consumed.
    #[test]
    fn test_read_bytes_truncated() {
        let mut reader = ProtobufReader::new(&[0x04, 0x01, 0x02, 0x03]);

        assert!(matches!(
            reader.read_bytes(),
            Err(SerializerError::UnexpectedEndOfBuffer)
        ));
        assert_eq!(reader.len(), 3);
    }
}
