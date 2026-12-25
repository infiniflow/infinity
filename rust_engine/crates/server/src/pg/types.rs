// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;

use executor::pg_compat::{parse_inet, visit_array, Format, ResultColumn, TupleId, Type};
use executor::{Batch, ColumnData, Value};

use super::session::QueryError;

const MAX_SEND_FRAME: usize = 1024 * 1024;

pub(super) fn row_description_frame(
    columns: &[ResultColumn],
    formats: &[Format],
) -> Result<Vec<u8>, QueryError> {
    let mut payload = vec![b'T', 0, 0, 0, 0];
    payload.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for (index, column) in columns.iter().enumerate() {
        reserve_frame(&mut payload, column.name.len() + 19)?;
        payload.extend_from_slice(column.name.as_bytes());
        payload.push(0);
        let origin = column.origin;
        payload.extend_from_slice(&origin.map_or(0, |origin| origin.relation_oid).to_be_bytes());
        payload.extend_from_slice(
            &origin
                .map_or(0, |origin| origin.attribute_number)
                .to_be_bytes(),
        );
        payload.extend_from_slice(&column.data_type.oid().to_be_bytes());
        payload.extend_from_slice(&column.data_type.length().to_be_bytes());
        payload.extend_from_slice(&column.type_modifier.to_be_bytes());
        let code: i16 = if format_at(formats, index) == Format::Binary {
            1
        } else {
            0
        };
        payload.extend_from_slice(&code.to_be_bytes());
    }
    Ok(finish_frame(payload))
}

pub(super) fn data_row_frame(
    rows: &Batch,
    row: usize,
    columns: &[ResultColumn],
    formats: &[Format],
) -> Result<Vec<u8>, QueryError> {
    let mut payload = vec![b'D', 0, 0, 0, 0];
    payload.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for (index, column) in columns.iter().enumerate() {
        let Some(cell) = rows.data.get(index).and_then(|column| cell_at(column, row)) else {
            reserve_frame(&mut payload, 4)?;
            payload.extend_from_slice(&(-1_i32).to_be_bytes());
            continue;
        };
        let format = format_at(formats, index);
        if column.data_type == Type::Tid {
            let tid = match &cell {
                Cell::Int(packed) => TupleId::from_packed(*packed),
                _ => None,
            }
            .ok_or_else(|| QueryError::new("22003", "invalid PostgreSQL tid result"))?;
            match format {
                Format::Text => append_field(&mut payload, tid.to_string().as_bytes())?,
                Format::Binary => append_field(&mut payload, &tid.to_binary())?,
            }
            continue;
        }
        match format {
            Format::Text => {
                append_field(&mut payload, text_value(&cell, column.data_type).as_bytes())?
            }
            Format::Binary => {
                let cell_text = match &cell {
                    Cell::Text(text) => Some(*text),
                    Cell::OwnedText(text) => Some(text.as_str()),
                    _ => None,
                };
                if let (Some(text), Some(element)) = (cell_text, column.data_type.array_element()) {
                    append_array_field(&mut payload, text, column.data_type, element)?;
                } else if let (
                    Some(text),
                    Type::Text | Type::Varchar | Type::Name | Type::PgNodeTree | Type::Void,
                ) = (cell_text, column.data_type)
                {
                    append_field(&mut payload, text.as_bytes())?;
                } else {
                    let mut field = Vec::new();
                    binary_value(&mut field, &cell, column.data_type)?;
                    append_field(&mut payload, &field)?;
                }
            }
        }
    }
    Ok(finish_frame(payload))
}

fn reserve_frame(frame: &mut Vec<u8>, additional: usize) -> Result<(), QueryError> {
    let length = frame.len().saturating_add(additional);
    if length > MAX_SEND_FRAME {
        return Err(QueryError::new(
            "54000",
            "PostgreSQL response exceeds the send buffer limit",
        ));
    }
    if length > frame.capacity() {
        let capacity = length
            .max(frame.capacity().saturating_mul(2))
            .min(MAX_SEND_FRAME);
        frame
            .try_reserve_exact(capacity - frame.len())
            .map_err(|_| QueryError::new("53200", "could not allocate PostgreSQL response"))?;
    }
    Ok(())
}

fn finish_frame(mut frame: Vec<u8>) -> Vec<u8> {
    let length = (frame.len() - 1) as u32;
    frame[1..5].copy_from_slice(&length.to_be_bytes());
    frame
}

fn format_at(formats: &[Format], index: usize) -> Format {
    match formats {
        [] => Format::Text,
        [format] => *format,
        _ => formats[index],
    }
}

fn append_field(payload: &mut Vec<u8>, bytes: &[u8]) -> Result<(), QueryError> {
    reserve_frame(payload, bytes.len().saturating_add(4))?;
    let length = i32::try_from(bytes.len()).map_err(|_| QueryError {
        code: "54000",
        message: "PostgreSQL result field exceeds the length limit".into(),
    })?;
    payload.extend_from_slice(&length.to_be_bytes());
    payload.extend_from_slice(bytes);
    Ok(())
}

fn append_array_field(
    payload: &mut Vec<u8>,
    text: &str,
    data_type: Type,
    element: Type,
) -> Result<(), QueryError> {
    if text.len() > MAX_SEND_FRAME {
        return Err(QueryError::new(
            "54000",
            "PostgreSQL array exceeds the send buffer limit",
        ));
    }
    let start = payload.len();
    let vector = data_type == Type::Int2Vector;
    let header = if vector { 24 } else { 16 };
    reserve_frame(payload, header)?;
    payload.extend_from_slice(&[0; 24][..header]);
    let mut has_null = false;
    let shape = visit_array(text, data_type, |_, value| {
        if payload.len() == start + 16 {
            reserve_frame(payload, 8)?;
            payload.extend_from_slice(&[0; 8]);
        }
        match value {
            None => {
                has_null = true;
                reserve_frame(payload, 4)?;
                payload.extend_from_slice(&(-1_i32).to_be_bytes());
            }
            Some(value) if element == Type::Int8 => {
                let integer = value
                    .parse::<i64>()
                    .map_err(|_| QueryError::new("22P02", "invalid integer array element"))?;
                append_field(payload, &integer.to_be_bytes())?;
            }
            Some(value) if element == Type::Int2 => {
                let integer = value
                    .parse::<i16>()
                    .map_err(|_| QueryError::new("22P02", "invalid smallint array element"))?;
                append_field(payload, &integer.to_be_bytes())?;
            }
            Some(value) if element == Type::Int4 => {
                let integer = value
                    .parse::<i32>()
                    .map_err(|_| QueryError::new("22P02", "invalid integer array element"))?;
                append_field(payload, &integer.to_be_bytes())?;
            }
            Some(value) => append_field(payload, value.as_bytes())?,
        }
        Ok(())
    })?;
    let dimensions = i32::from(vector || shape.length != 0);
    payload[start + 4..start + 8].copy_from_slice(&dimensions.to_be_bytes());
    payload[start + 8..start + 12].copy_from_slice(&i32::from(has_null).to_be_bytes());
    payload[start + 12..start + 16].copy_from_slice(&element.oid().to_be_bytes());
    if dimensions != 0 {
        payload[start + 16..start + 20].copy_from_slice(&shape.length.to_be_bytes());
        payload[start + 20..start + 24].copy_from_slice(&shape.lower_bound.to_be_bytes());
    }
    let length = (payload.len() - start - 4) as i32;
    payload[start..start + 4].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

#[derive(Clone)]
enum Cell<'a> {
    Text(&'a str),
    OwnedText(String),
    Bool(bool),
    Int(i64),
    Float(f64),
}

fn cell_at(column: &ColumnData, row: usize) -> Option<Cell<'_>> {
    if !column.valid().get(row) {
        return None;
    }
    match column {
        ColumnData::Empty { .. } => None,
        ColumnData::Int32 { values, .. } => {
            values.get(row).map(|value| Cell::Int(i64::from(*value)))
        }
        ColumnData::Int64 { values, .. } => values.get(row).copied().map(Cell::Int),
        ColumnData::Float64 { values, .. } => values.get(row).copied().map(Cell::Float),
        ColumnData::Bool { values, .. } => values.get(row).copied().map(Cell::Bool),
        ColumnData::Utf8 { text, .. } => (row < text.len()).then(|| Cell::Text(text.get(row))),
        ColumnData::Embedding {
            dimension,
            element_type,
            data,
            ..
        } => {
            let width = executor::columnar::embedding_row_width(*dimension, *element_type);
            let at = row.saturating_mul(width);
            if width == 0 || at + width > data.len() {
                None
            } else {
                Some(Cell::OwnedText(
                    Value::Embedding {
                        dimension: *dimension,
                        element_type: *element_type,
                        bytes: data[at..at + width].to_vec(),
                    }
                    .to_slt_string(),
                ))
            }
        }
    }
}

fn text_value<'a>(cell: &'a Cell<'_>, data_type: Type) -> Cow<'a, str> {
    match cell {
        Cell::Text(value) => Cow::Borrowed(value),
        Cell::OwnedText(value) => Cow::Borrowed(value.as_str()),
        Cell::Bool(value) => Cow::Borrowed(if *value { "t" } else { "f" }),
        Cell::Int(0) if data_type == Type::Char => Cow::Borrowed(""),
        Cell::Int(value) if data_type == Type::Char => {
            Cow::Owned(char::from(*value as u8).to_string())
        }
        Cell::Int(value) => Cow::Owned(value.to_string()),
        Cell::Float(value) if value.is_nan() => Cow::Borrowed("NaN"),
        Cell::Float(value) if *value == f64::INFINITY => Cow::Borrowed("Infinity"),
        Cell::Float(value) if *value == f64::NEG_INFINITY => Cow::Borrowed("-Infinity"),
        Cell::Float(value) if data_type == Type::Float4 => Cow::Owned((*value as f32).to_string()),
        Cell::Float(value) => Cow::Owned(value.to_string()),
    }
}

fn binary_value(out: &mut Vec<u8>, cell: &Cell<'_>, data_type: Type) -> Result<(), QueryError> {
    let out_of_range = |_| QueryError {
        code: "22003",
        message: "PostgreSQL integer result is out of range".into(),
    };
    match (data_type, cell) {
        (Type::Bool, Cell::Bool(value)) => out.push(u8::from(*value)),
        (Type::Char, Cell::Int(value)) => out.push(u8::try_from(*value).map_err(out_of_range)?),
        (Type::Int2, Cell::Int(value)) => {
            out.extend_from_slice(&i16::try_from(*value).map_err(out_of_range)?.to_be_bytes())
        }
        (Type::Int4, Cell::Int(value)) => {
            out.extend_from_slice(&i32::try_from(*value).map_err(out_of_range)?.to_be_bytes())
        }
        (Type::Int8, Cell::Int(value)) => out.extend_from_slice(&value.to_be_bytes()),
        (Type::Oid | Type::Xid | Type::Regclass, Cell::Int(value)) => {
            out.extend_from_slice(&u32::try_from(*value).map_err(out_of_range)?.to_be_bytes())
        }
        (Type::Float4, Cell::Float(value)) => out.extend_from_slice(&(*value as f32).to_be_bytes()),
        (Type::Float8, Cell::Float(value)) => out.extend_from_slice(&value.to_be_bytes()),
        (Type::Numeric, cell) => {
            let text = text_value(cell, Type::Numeric);
            out.extend_from_slice(&executor::pg_compat::numeric_binary(&text)?);
        }
        (
            data_type @ (Type::Date | Type::Time | Type::Timestamp | Type::TimestampTz),
            Cell::Text(value),
        ) => {
            out.extend_from_slice(&executor::pg_compat::temporal_binary(data_type, value)?);
        }
        (Type::Inet, Cell::Text(value)) => {
            use std::net::IpAddr;
            let (address, bits) =
                parse_inet(value).ok_or_else(|| QueryError::new("22P02", "invalid inet result"))?;
            match address {
                IpAddr::V4(address) => {
                    out.extend_from_slice(&[2, bits, 0, 4]);
                    out.extend_from_slice(&address.octets());
                }
                IpAddr::V6(address) => {
                    out.extend_from_slice(&[3, bits, 0, 16]);
                    out.extend_from_slice(&address.octets());
                }
            }
        }
        _ => {
            return Err(QueryError {
                code: "0A000",
                message: format!(
                    "unsupported binary result for PostgreSQL OID {}",
                    data_type.oid()
                ),
            })
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use executor::Value;

    #[test]
    fn sends_binary_data_with_matching_description_and_null() {
        let columns = [
            ResultColumn::expression("number", Type::Int4, false),
            ResultColumn::expression("note", Type::Text, true),
        ];
        let formats = [Format::Binary];
        let description = row_description_frame(&columns, &formats).unwrap();
        assert_eq!(&description[20..24], &23_u32.to_be_bytes());
        assert_eq!(&description[30..32], &1_i16.to_be_bytes());
        let batch = Batch::from_rows(vec![vec![Value::Int(42), Value::Null]]);
        let data = data_row_frame(&batch, 0, &columns, &formats).unwrap();
        assert_eq!(&data[5..], b"\0\x02\0\0\0\x04\0\0\0\x2a\xff\xff\xff\xff");
    }

    #[test]
    fn rejects_an_oversized_borrowed_field_in_either_format() {
        let columns = [ResultColumn::expression("large", Type::Text, false)];
        let batch = Batch::from_rows(vec![vec![Value::Str("a".repeat(MAX_SEND_FRAME))]]);
        for format in [Format::Text, Format::Binary] {
            let error = data_row_frame(&batch, 0, &columns, &[format]).unwrap_err();
            assert_eq!(error.code, "54000");
        }
    }
}
