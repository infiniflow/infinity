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
    let scalar = decode_text_bool_int(data_type, token)
        .or_else(|| decode_text_float(data_type, token))
        .or_else(|| decode_text_string(data_type, token, value))
        .or_else(|| decode_text_char(data_type, bytes));
    match scalar {
        Some(decoded) => decoded.ok_or(BindError::InvalidText),
        None if data_type.array_element().is_some() => decode_array_text(data_type, value),
        None => Err(BindError::Unsupported(data_type)),
    }
}

fn decode_text_bool_int(data_type: Type, token: &str) -> Option<Option<Value>> {
    Some(match data_type {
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
        _ => return None,
    })
}

fn decode_text_float(data_type: Type, token: &str) -> Option<Option<Value>> {
    Some(match data_type {
        Type::Float4 => token
            .parse::<f32>()
            .ok()
            .map(|value| Value::Float(value.into())),
        Type::Float8 => token.parse::<f64>().ok().map(Value::Float),
        _ => return None,
    })
}

fn decode_text_string(data_type: Type, token: &str, value: &str) -> Option<Option<Value>> {
    Some(match data_type {
        Type::Text | Type::Varchar | Type::Regclass => Some(Value::Str(value.to_owned())),
        Type::Name => Some(Value::Str(pg_name(value))),
        Type::Inet => parse_inet(token).map(|(addr, bits)| Value::Str(inet_text(addr, bits))),
        Type::Numeric => super::numeric::canonical_text(token).map(Value::Str),
        Type::Date | Type::Time | Type::Timestamp | Type::TimestampTz => {
            super::temporal::canonical_text(data_type, token).map(Value::Str)
        }
        _ => return None,
    })
}

fn decode_text_char(data_type: Type, bytes: &[u8]) -> Option<Option<Value>> {
    if data_type != Type::Char {
        return None;
    }
    let value = pg_string(bytes)?;
    if bytes.len() <= 1 {
        return Some(Some(Value::Int(bytes.first().copied().unwrap_or(0).into())));
    }
    let decoded = value
        .strip_prefix('\\')
        .filter(|octal| {
            octal.len() == 3 && octal.bytes().all(|digit| (b'0'..=b'7').contains(&digit))
        })
        .and_then(|octal| u8::from_str_radix(octal, 8).ok())
        .map(|byte| Value::Int(i64::from(byte)));
    Some(decoded)
}

fn decode_binary(data_type: Type, bytes: &[u8]) -> Result<Value, BindError> {
    if let Some(value) = decode_binary_bool_char(data_type, bytes)? {
        return Ok(value);
    }
    if let Some(value) = decode_binary_int(data_type, bytes)? {
        return Ok(value);
    }
    if let Some(value) = decode_binary_float(data_type, bytes)? {
        return Ok(value);
    }
    if let Some(value) = decode_binary_text(data_type, bytes)? {
        return Ok(value);
    }
    if data_type.array_element().is_some() {
        return decode_array_binary(data_type, bytes);
    }
    Err(BindError::Unsupported(data_type))
}

fn decode_binary_bool_char(data_type: Type, bytes: &[u8]) -> Result<Option<Value>, BindError> {
    Ok(Some(match data_type {
        Type::Bool => match bytes {
            [0] => Value::Bool(false),
            [1] => Value::Bool(true),
            _ => return Err(BindError::InvalidBinary),
        },
        Type::Char => Value::Int(u8::from_be_bytes(exact(bytes)?).into()),
        _ => return Ok(None),
    }))
}

fn decode_binary_int(data_type: Type, bytes: &[u8]) -> Result<Option<Value>, BindError> {
    Ok(Some(match data_type {
        Type::Int2 => Value::Int(i16::from_be_bytes(exact(bytes)?).into()),
        Type::Int4 => Value::Int(i32::from_be_bytes(exact(bytes)?).into()),
        Type::Int8 => Value::Int(i64::from_be_bytes(exact(bytes)?)),
        Type::Oid | Type::Xid | Type::Regclass => {
            Value::Int(u32::from_be_bytes(exact(bytes)?).into())
        }
        Type::Tid => Value::Int(super::TupleId::from_binary(exact(bytes)?).packed()),
        _ => return Ok(None),
    }))
}

fn decode_binary_float(data_type: Type, bytes: &[u8]) -> Result<Option<Value>, BindError> {
    Ok(Some(match data_type {
        Type::Float4 => Value::Float(f32::from_be_bytes(exact(bytes)?).into()),
        Type::Float8 => Value::Float(f64::from_be_bytes(exact(bytes)?)),
        _ => return Ok(None),
    }))
}

fn decode_binary_text(data_type: Type, bytes: &[u8]) -> Result<Option<Value>, BindError> {
    Ok(Some(match data_type {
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
        Type::Inet => Value::Str(decode_binary_inet(bytes)?),
        _ => return Ok(None),
    }))
}

fn decode_binary_inet(bytes: &[u8]) -> Result<String, BindError> {
    let (bits, addr) = match bytes {
        [2, bits, 0, 4, addr @ ..] if *bits <= 32 => (*bits, IpAddr::from(exact::<4>(addr)?)),
        [3, bits, 0, 16, addr @ ..] if *bits <= 128 => (*bits, IpAddr::from(exact::<16>(addr)?)),
        _ => return Err(BindError::InvalidBinary),
    };
    Ok(inet_text(addr, bits))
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
    let (dims, flags, oid) = take_array_header(&mut bytes)?;
    if !(0..=1).contains(&dims) || !(0..=1).contains(&flags) || oid != element.oid() {
        return Err(BindError::InvalidBinary);
    }
    let vector = data_type == Type::Int2Vector;
    let mut array = ArrayText::new(data_type);
    if dims == 0 {
        return empty_array_result(vector, bytes, array);
    }
    let (length, lower) = take_array_dimension(&mut bytes, vector, flags)?;
    for _ in 0..length {
        push_array_element(&mut bytes, element, flags, &mut array)?;
    }
    if !bytes.is_empty() {
        return Err(BindError::InvalidBinary);
    }
    array.finish(lower).map(Value::Str)
}

fn take_array_header(bytes: &mut &[u8]) -> Result<(i32, i32, u32), BindError> {
    let dims = take_i32(bytes)?;
    let flags = take_i32(bytes)?;
    let oid = take_i32(bytes)? as u32;
    Ok((dims, flags, oid))
}

fn empty_array_result(vector: bool, bytes: &[u8], array: ArrayText) -> Result<Value, BindError> {
    if vector || !bytes.is_empty() {
        return Err(BindError::InvalidBinary);
    }
    array.finish(1).map(Value::Str)
}

fn take_array_dimension(
    bytes: &mut &[u8],
    vector: bool,
    flags: i32,
) -> Result<(usize, i32), BindError> {
    let length = usize::try_from(take_i32(bytes)?).map_err(|_| BindError::InvalidBinary)?;
    let lower = take_i32(bytes)?;
    if length > bytes.len() / 4 || (vector && (lower != 0 || flags != 0)) {
        return Err(BindError::InvalidBinary);
    }
    Ok((length, lower))
}

fn push_array_element(
    bytes: &mut &[u8],
    element: Type,
    flags: i32,
    array: &mut ArrayText,
) -> Result<(), BindError> {
    let width = take_i32(bytes)?;
    if width == -1 && flags == 1 {
        array.push(None)?;
        return Ok(());
    }
    let width = usize::try_from(width).map_err(|_| BindError::InvalidBinary)?;
    let (cell, rest) = bytes
        .split_at_checked(width)
        .ok_or(BindError::InvalidBinary)?;
    *bytes = rest;
    let scalar = decode_binary(element, cell)?.into_slt_string();
    array.push(Some(&scalar))?;
    Ok(())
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
#[path = "parameters_tests_ut.rs"]
mod tests;
