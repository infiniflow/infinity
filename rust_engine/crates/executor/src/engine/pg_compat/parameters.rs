// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::IpAddr;

use expression::Value;

use super::{array::ArrayText, visit_array, QueryError, Type};

pub(super) const BIND_VALUE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindError {
    Count,
    FormatCount,
    InvalidText,
    InvalidBinary,
    ResourceLimit,
    Unsupported(Type),
}

impl BindError {
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::Count | Self::FormatCount => "08P01",
            Self::InvalidText => "22P02",
            Self::InvalidBinary => "22P03",
            Self::ResourceLimit => "54000",
            Self::Unsupported(_) => "0A000",
        }
    }
}

impl std::fmt::Display for BindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Count => {
                formatter.write_str("Bind parameter count does not match the prepared statement")
            }
            Self::FormatCount => formatter
                .write_str("Bind parameter format count must be zero, one, or the parameter count"),
            Self::InvalidText => {
                formatter.write_str("invalid text value for PostgreSQL parameter type")
            }
            Self::InvalidBinary => {
                formatter.write_str("invalid binary value for PostgreSQL parameter type")
            }
            Self::ResourceLimit => {
                formatter.write_str("decoded PostgreSQL Bind values exceed the memory limit")
            }
            Self::Unsupported(data_type) => write!(
                formatter,
                "parameter input for PostgreSQL type OID {} is unsupported",
                data_type.oid()
            ),
        }
    }
}

impl std::error::Error for BindError {}

/// Decodes the Bind values into typed positional slots. SQL and quoted values
/// remain separate throughout the parse and bind cycle.
pub fn decode_parameters(
    parameters: &[Type],
    formats: &[Format],
    values: &[Option<&[u8]>],
) -> Result<Vec<Value>, BindError> {
    if values.len() != parameters.len() {
        return Err(BindError::Count);
    }
    if formats.len() > 1 && formats.len() != parameters.len() {
        return Err(BindError::FormatCount);
    }
    // Binary types such as numeric can expand substantially when decoded into
    // the executor's value representation. Bound this before retaining a portal.
    let mut remaining = BIND_VALUE_BYTES
        .checked_sub(values.len().saturating_mul(size_of::<Value>()))
        .ok_or(BindError::ResourceLimit)?;
    parameters
        .iter()
        .zip(values)
        .enumerate()
        .map(|(index, (&data_type, value))| {
            let Some(value) = value else {
                return Ok(Value::Null);
            };
            let format = match formats {
                [] => Format::Text,
                [format] => *format,
                _ => formats[index],
            };
            let decoded = match format {
                Format::Text => decode_text(data_type, value),
                Format::Binary => decode_binary(data_type, value),
            }?;
            if let Value::Str(text) = &decoded {
                remaining = remaining
                    .checked_sub(text.capacity())
                    .ok_or(BindError::ResourceLimit)?;
            }
            Ok(decoded)
        })
        .collect()
}

pub(super) fn decode_text(data_type: Type, bytes: &[u8]) -> Result<Value, BindError> {
    let value = pg_string(bytes).ok_or(BindError::InvalidText)?;
    let token = value.trim();
    let decoded = match data_type {
        Type::Bool => parser::postgres::parse_boolean(token).map(Value::Bool),
        Type::Int2 => token
            .parse::<i16>()
            .ok()
            .map(|value| Value::Int(value.into())),
        Type::Int4 => token
            .parse::<i32>()
            .ok()
            .map(|value| Value::Int(value.into())),
        Type::Int8 => token.parse::<i64>().ok().map(Value::Int),
        Type::Oid | Type::Xid => token
            .parse::<u32>()
            .ok()
            .map(|value| Value::Int(value.into())),
        Type::Tid => super::TupleId::parse(token).map(|value| Value::Int(value.packed())),
        Type::Float4 => token
            .parse::<f32>()
            .ok()
            .map(|value| Value::Float(value.into())),
        Type::Float8 => token.parse::<f64>().ok().map(Value::Float),
        Type::Text | Type::Varchar | Type::Regclass => Some(Value::Str(value.to_owned())),
        Type::Name => Some(Value::Str(pg_name(value))),
        Type::Inet => parse_inet(token).map(|(addr, bits)| Value::Str(inet_text(addr, bits))),
        Type::Numeric => super::numeric::canonical_text(token).map(Value::Str),
        Type::Date | Type::Time | Type::Timestamp | Type::TimestampTz => {
            super::temporal::canonical_text(data_type, token).map(Value::Str)
        }
        Type::Char if bytes.len() <= 1 => {
            Some(Value::Int(bytes.first().copied().unwrap_or(0).into()))
        }
        Type::Char => value
            .strip_prefix('\\')
            .filter(|octal| {
                octal.len() == 3 && octal.bytes().all(|digit| (b'0'..=b'7').contains(&digit))
            })
            .and_then(|octal| u8::from_str_radix(octal, 8).ok())
            .map(|byte| Value::Int(i64::from(byte))),
        _ if data_type.array_element().is_some() => return decode_array_text(data_type, value),
        _ => return Err(BindError::Unsupported(data_type)),
    };
    decoded.ok_or(BindError::InvalidText)
}

fn decode_binary(data_type: Type, bytes: &[u8]) -> Result<Value, BindError> {
    let value = match data_type {
        Type::Bool => match bytes {
            [0] => Value::Bool(false),
            [1] => Value::Bool(true),
            _ => return Err(BindError::InvalidBinary),
        },
        Type::Char => Value::Int(u8::from_be_bytes(exact(bytes)?).into()),
        Type::Int2 => Value::Int(i16::from_be_bytes(exact(bytes)?).into()),
        Type::Int4 => Value::Int(i32::from_be_bytes(exact(bytes)?).into()),
        Type::Int8 => Value::Int(i64::from_be_bytes(exact(bytes)?)),
        Type::Oid | Type::Xid | Type::Regclass => {
            Value::Int(u32::from_be_bytes(exact(bytes)?).into())
        }
        Type::Tid => Value::Int(super::TupleId::from_binary(exact(bytes)?).packed()),
        Type::Float4 => Value::Float(f32::from_be_bytes(exact(bytes)?).into()),
        Type::Float8 => Value::Float(f64::from_be_bytes(exact(bytes)?)),
        Type::Text | Type::Varchar => {
            Value::Str(pg_string(bytes).ok_or(BindError::InvalidBinary)?.to_owned())
        }
        Type::Name => Value::Str(pg_name(pg_string(bytes).ok_or(BindError::InvalidBinary)?)),
        Type::Numeric => {
            Value::Str(super::numeric::from_binary(bytes).ok_or(BindError::InvalidBinary)?)
        }
        Type::Date | Type::Time | Type::Timestamp | Type::TimestampTz => Value::Str(
            super::temporal::from_binary(data_type, bytes).ok_or(BindError::InvalidBinary)?,
        ),
        Type::Inet => {
            let (bits, addr) = match bytes {
                [2, bits, 0, 4, addr @ ..] if *bits <= 32 => {
                    (*bits, IpAddr::from(exact::<4>(addr)?))
                }
                [3, bits, 0, 16, addr @ ..] if *bits <= 128 => {
                    (*bits, IpAddr::from(exact::<16>(addr)?))
                }
                _ => return Err(BindError::InvalidBinary),
            };
            Value::Str(inet_text(addr, bits))
        }
        _ if data_type.array_element().is_some() => return decode_array_binary(data_type, bytes),
        _ => return Err(BindError::Unsupported(data_type)),
    };
    Ok(value)
}

fn decode_array_text(data_type: Type, value: &str) -> Result<Value, BindError> {
    let element = data_type
        .array_element()
        .ok_or(BindError::Unsupported(data_type))?;
    let mut array = ArrayText::new(data_type);
    let shape = visit_array(value, data_type, |_, cell| {
        let scalar = cell
            .map(|cell| decode_text(element, cell.as_bytes()).map(Value::into_slt_string))
            .transpose()?;
        Ok::<_, QueryError>(array.push(scalar.as_deref())?)
    })
    .map_err(|error| {
        if error.code == "54000" {
            BindError::ResourceLimit
        } else {
            BindError::InvalidText
        }
    })?;
    array.finish(shape.lower_bound).map(Value::Str)
}

fn decode_array_binary(data_type: Type, mut bytes: &[u8]) -> Result<Value, BindError> {
    let element = data_type
        .array_element()
        .ok_or(BindError::Unsupported(data_type))?;
    let dims = take_i32(&mut bytes)?;
    let flags = take_i32(&mut bytes)?;
    let oid = take_i32(&mut bytes)? as u32;
    if !(0..=1).contains(&dims) || !(0..=1).contains(&flags) || oid != element.oid() {
        return Err(BindError::InvalidBinary);
    }
    let vector = data_type == Type::Int2Vector;
    let mut array = ArrayText::new(data_type);
    if dims == 0 {
        return if vector || !bytes.is_empty() {
            Err(BindError::InvalidBinary)
        } else {
            array.finish(1).map(Value::Str)
        };
    }
    let length = usize::try_from(take_i32(&mut bytes)?).map_err(|_| BindError::InvalidBinary)?;
    let lower = take_i32(&mut bytes)?;
    if length > bytes.len() / 4 || (vector && (lower != 0 || flags != 0)) {
        return Err(BindError::InvalidBinary);
    }
    for _ in 0..length {
        let width = take_i32(&mut bytes)?;
        if width == -1 && flags == 1 {
            array.push(None)?;
        } else {
            let width = usize::try_from(width).map_err(|_| BindError::InvalidBinary)?;
            let (cell, rest) = bytes
                .split_at_checked(width)
                .ok_or(BindError::InvalidBinary)?;
            bytes = rest;
            let scalar = decode_binary(element, cell)?.into_slt_string();
            array.push(Some(&scalar))?;
        }
    }
    if !bytes.is_empty() {
        return Err(BindError::InvalidBinary);
    }
    array.finish(lower).map(Value::Str)
}

fn take_i32(bytes: &mut &[u8]) -> Result<i32, BindError> {
    let (head, tail) = bytes.split_at_checked(4).ok_or(BindError::InvalidBinary)?;
    *bytes = tail;
    Ok(i32::from_be_bytes(exact(head)?))
}

fn exact<const N: usize>(bytes: &[u8]) -> Result<[u8; N], BindError> {
    bytes.try_into().map_err(|_| BindError::InvalidBinary)
}

fn pg_string(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn pg_name(value: &str) -> String {
    value[..value.floor_char_boundary(63)].to_owned()
}

pub fn parse_inet(value: &str) -> Option<(IpAddr, u8)> {
    let (address, suffix) = value
        .split_once('/')
        .map_or((value, None), |(addr, bits)| (addr, Some(bits)));
    let address: IpAddr = address.parse().ok()?;
    let max_bits = if address.is_ipv4() { 32 } else { 128 };
    let bits = match suffix {
        Some(bits) => bits.parse::<u8>().ok()?,
        None => max_bits,
    };
    (bits <= max_bits).then_some((address, bits))
}

fn inet_text(address: IpAddr, bits: u8) -> String {
    if bits == if address.is_ipv4() { 32 } else { 128 } {
        address.to_string()
    } else {
        format!("{address}/{bits}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_bind_preserves_text_and_separates_null() {
        let text = b"a'; SELECT 1; --";
        let values = decode_parameters(
            &[Type::Text, Type::Text, Type::Text, Type::Int4],
            &[Format::Text, Format::Text, Format::Binary, Format::Binary],
            &[
                Some(text),
                Some(b"null"),
                None,
                Some(&i32::MIN.to_be_bytes()),
            ],
        )
        .unwrap();
        assert_eq!(
            values,
            [
                Value::Str(String::from_utf8_lossy(text).into_owned()),
                Value::Str("null".into()),
                Value::Null,
                Value::Int(i64::from(i32::MIN))
            ]
        );
    }

    #[test]
    fn postgres_bind_rejects_invalid_counts_and_values() {
        assert_eq!(
            decode_parameters(&[Type::Int4], &[], &[]),
            Err(BindError::Count)
        );
        assert_eq!(
            decode_parameters(
                &[Type::Int4],
                &[Format::Text, Format::Binary],
                &[Some(b"5")]
            ),
            Err(BindError::FormatCount)
        );
        assert_eq!(
            decode_parameters(&[Type::Int2], &[], &[Some(b"32768")]),
            Err(BindError::InvalidText)
        );
        assert_eq!(
            decode_parameters(&[Type::Int4], &[Format::Binary], &[Some(&[0, 1])]),
            Err(BindError::InvalidBinary)
        );
        assert_eq!(
            decode_parameters(&[Type::Text], &[Format::Binary], &[Some(b"\0")]),
            Err(BindError::InvalidBinary)
        );
    }

    #[test]
    fn postgres_bind_decodes_tuple_and_transaction_ids() {
        let tid = super::super::TupleId {
            block: 1025,
            offset: 8192,
        };
        let xid = u32::MAX - 1;
        let expected = [Value::Int(tid.packed()), Value::Int(i64::from(xid))];
        assert_eq!(
            decode_parameters(
                &[Type::Tid, Type::Xid],
                &[Format::Binary],
                &[Some(&tid.to_binary()), Some(&xid.to_be_bytes())]
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            decode_parameters(
                &[Type::Tid, Type::Xid],
                &[Format::Text],
                &[Some(b"(1025,8192)"), Some(b"4294967294")]
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            decode_text(Type::Tid, b"(1,65536)"),
            Err(BindError::InvalidText)
        );
        assert_eq!(
            decode_text(Type::Xid, b"4294967296"),
            Err(BindError::InvalidText)
        );
    }

    #[test]
    fn array_bind_preserves_bounds_and_rejects_malformed_payloads() {
        let text = br#"[-2:1]={"",NULL,"null",trail\ }"#;
        assert_eq!(
            decode_text(Type::TextArray, text).unwrap(),
            Value::Str(r#"[-2:1]={"",NULL,"null","trail "}"#.into())
        );
        for malformed in [b"[1:3]={a,b}".as_slice(), b"{a,}", b"{{a}}", b"{a,,b}"] {
            assert_eq!(
                decode_text(Type::TextArray, malformed),
                Err(BindError::InvalidText)
            );
        }
        let valid = [1_i32, 1, 23, 2, -3, 4, 9, -1]
            .map(i32::to_be_bytes)
            .concat();
        assert_eq!(
            decode_binary(Type::Int4Array, &valid).unwrap(),
            Value::Str("[-3:-2]={9,NULL}".into())
        );
        for (offset, replacement) in [(0, 2_i32), (4, 0), (8, 25), (12, i32::MAX), (20, 5)] {
            let mut malformed = valid.clone();
            malformed[offset..offset + 4].copy_from_slice(&replacement.to_be_bytes());
            assert_eq!(
                decode_binary(Type::Int4Array, &malformed),
                Err(BindError::InvalidBinary)
            );
        }
        assert_eq!(
            decode_binary(Type::Int4Array, &valid[..valid.len() - 1]),
            Err(BindError::InvalidBinary)
        );
    }
}
