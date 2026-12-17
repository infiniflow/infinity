// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Minimal JSON value model + parser + compact serializer.
//!
//! This is the one JSON representation in the engine: the storage-layer value
//! of `LogicalType::kJson` in the reference, and the model the expression
//! crate's path-extraction helpers (`json_extract*`, `json_contains`) read.
//! There is deliberately a single parser, so a number or escape fix lands once.

/// A parsed JSON value (object key order is preserved).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    /// An unsigned integer that does not fit `i64`. JSON has one number type,
    /// so this exists to keep a `u64` value (`nlohmann::json`'s
    /// `number_unsigned`, e.g. a segment's
    /// `first_delete_ts = 18446744073709551615`) exact instead of rounding it
    /// through `f64`.
    Uint(u64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// BSON, as `JsonManager::to_bson` writes it into a block column
    /// (`json_manager_impl.cpp:139`): the value wrapped in `{"data": <value>}`,
    /// keys sorted (`nlohmann::json`'s `std::map` order), integral numbers as
    /// `int32` when they fit and `int64` otherwise.
    ///
    /// `None` when the value cannot be represented in BSON: nlohmann's writer
    /// throws `out_of_range` for an integer that does not fit `int64`, and a
    /// caller that has an error to attach (a rejected `INSERT`) does the same
    /// here rather than storing a rounded number.
    pub fn to_bson(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        write_bson_document(&mut out, &[("data".to_string(), self.clone())])?;
        Some(out)
    }

    /// The value inside a BSON document's `data` field - the inverse of
    /// [`Self::to_bson`]. A document without that field is returned whole.
    pub fn from_bson(bytes: &[u8]) -> Option<Json> {
        let (document, used) = decode_bson_document(bytes)?;
        if used != bytes.len() {
            return None;
        }
        if let Json::Obj(entries) = &document {
            if let Some((_, value)) = entries.iter().find(|(key, _)| key == "data") {
                return Some(value.clone());
            }
        }
        Some(document)
    }

    /// Compact serialization (no spaces); object keys are rendered sorted, as
    /// the reference's JSON writer does.
    pub fn compact(&self) -> String {
        match self {
            Json::Null => "null".to_string(),
            Json::Bool(b) => b.to_string(),
            Json::Int(i) => i.to_string(),
            Json::Uint(u) => u.to_string(),
            Json::Float(f) => fmt_json_float(*f),
            Json::Str(s) => format!("\"{}\"", escape(s)),
            Json::Arr(items) => {
                let inner: Vec<String> = items.iter().map(|v| v.compact()).collect();
                format!("[{}]", inner.join(","))
            }
            Json::Obj(entries) => {
                let mut sorted: Vec<&(String, Json)> = entries.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                let inner: Vec<String> = sorted
                    .iter()
                    .map(|(k, v)| format!("\"{}\":{}", escape(k), v.compact()))
                    .collect();
                format!("{{{}}}", inner.join(","))
            }
        }
    }
}

fn fmt_json_float(f: f64) -> String {
    let text = if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{f:.1}")
    } else {
        format!("{f}")
    };
    // A float must still parse as a float: an integral rendering such as
    // 10000000000000000000 would otherwise be re-read as an unsigned integer,
    // which BSON cannot represent.
    if text.contains(['.', 'e', 'E']) {
        text
    } else {
        format!("{text}.0")
    }
}

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// Parses a JSON document, returning `None` on malformed input.
pub fn parse(text: &str) -> Option<Json> {
    parse_document(text, usize::MAX, |_| Ok(())).expect("unmetered JSON accepts all allocations")
}

/// Parses JSON with admission before growing the parser's owned buffers.
/// Malformed documents return `Ok(None)`, and reservation failures propagate
/// separately so a caller can report quota exhaustion.
pub fn parse_bounded(
    text: &str,
    reserve: impl FnMut(usize) -> crate::Result<()>,
) -> crate::Result<Option<Json>> {
    // The parser recurses through containers. Bounded callers also limit
    // nesting so even a small document has bounded parser stack usage.
    parse_document(text, 128, reserve)
}

fn parse_document<R: FnMut(usize) -> crate::Result<()>>(
    text: &str,
    depth_limit: usize,
    mut reserve: R,
) -> crate::Result<Option<Json>> {
    reserve(text.len().saturating_mul(2 * size_of::<char>()))?;
    let mut p = Parser {
        chars: text.chars().collect(),
        pos: 0,
        depth_limit,
        reserve,
        error: None,
    };
    p.skip_ws();
    let parsed = p.value(0);
    p.skip_ws();
    match p.error {
        Some(error) => Err(error),
        None => Ok(parsed),
    }
}

struct Parser<R> {
    chars: Vec<char>,
    pos: usize,
    depth_limit: usize,
    reserve: R,
    error: Option<crate::Error>,
}

impl<R: FnMut(usize) -> crate::Result<()>> Parser<R> {
    fn reserve(&mut self, bytes: usize) -> Option<()> {
        if let Err(error) = (self.reserve)(bytes) {
            self.error = Some(error);
            return None;
        }
        Some(())
    }

    fn reserve_slot<T>(&mut self, items: &Vec<T>) -> Option<()> {
        if items.len() == items.capacity() {
            self.reserve(items.capacity().max(4).saturating_mul(2 * size_of::<T>()))?;
        }
        Some(())
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }
    fn value(&mut self, depth: usize) -> Option<Json> {
        self.skip_ws();
        match self.peek()? {
            '{' | '[' if depth >= self.depth_limit => {
                self.error = Some(crate::Error::ResourceLimit(
                    "JSON nesting limit exceeded".into(),
                ));
                None
            }
            '{' => self.object(depth + 1),
            '[' => self.array(depth + 1),
            '"' => self.string().map(Json::Str),
            't' | 'f' => self.boolean(),
            'n' => self.null(),
            _ => self.number(),
        }
    }
    fn object(&mut self, depth: usize) -> Option<Json> {
        self.bump(); // {
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.bump();
            return Some(Json::Obj(entries));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            if self.bump() != Some(':') {
                return None;
            }
            let val = self.value(depth)?;
            self.reserve_slot(&entries)?;
            entries.push((key, val));
            self.skip_ws();
            match self.bump() {
                Some(',') => continue,
                Some('}') => break,
                _ => return None,
            }
        }
        Some(Json::Obj(entries))
    }
    fn array(&mut self, depth: usize) -> Option<Json> {
        self.bump(); // [
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.bump();
            return Some(Json::Arr(items));
        }
        loop {
            let value = self.value(depth)?;
            self.reserve_slot(&items)?;
            items.push(value);
            self.skip_ws();
            match self.bump() {
                Some(',') => continue,
                Some(']') => break,
                _ => return None,
            }
        }
        Some(Json::Arr(items))
    }
    fn string(&mut self) -> Option<String> {
        if self.bump() != Some('"') {
            return None;
        }
        let mut s = String::new();
        loop {
            let c = match self.bump()? {
                '"' => break,
                '\\' => match self.bump()? {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'u' => {
                        self.reserve(16)?;
                        let hex: String = (0..4).filter_map(|_| self.bump()).collect();
                        let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                        else {
                            continue;
                        };
                        ch
                    }
                    other => other,
                },
                other => other,
            };
            let required = s.len().saturating_add(c.len_utf8());
            if required > s.capacity() {
                self.reserve(required.max(s.capacity().saturating_mul(2)).max(8))?;
            }
            s.push(c);
        }
        Some(s)
    }
    fn boolean(&mut self) -> Option<Json> {
        if self.chars[self.pos..].starts_with(&['t', 'r', 'u', 'e']) {
            self.pos += 4;
            Some(Json::Bool(true))
        } else if self.chars[self.pos..].starts_with(&['f', 'a', 'l', 's', 'e']) {
            self.pos += 5;
            Some(Json::Bool(false))
        } else {
            None
        }
    }
    fn null(&mut self) -> Option<Json> {
        if self.chars[self.pos..].starts_with(&['n', 'u', 'l', 'l']) {
            self.pos += 4;
            Some(Json::Null)
        } else {
            None
        }
    }
    fn number(&mut self) -> Option<Json> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E'))
        {
            self.pos += 1;
        }
        self.reserve((self.pos - start).saturating_mul(2))?;
        let text: String = self.chars[start..self.pos].iter().collect();
        if text.is_empty() {
            return None;
        }
        if !text.contains(['.', 'e', 'E']) {
            if let Ok(i) = text.parse::<i64>() {
                return Some(Json::Int(i));
            }
            // An integer above `i64::MAX` is `number_unsigned` in the
            // reference, not a float: parsing it as `f64` rounds it
            // (`18446744073709551615` -> `18446744073709552000`).
            if let Ok(u) = text.parse::<u64>() {
                return Some(Json::Uint(u));
            }
        }
        text.parse::<f64>().ok().map(Json::Float)
    }
}

use crate::types::EmbeddingDataType;

/// Width of one sparse index / value element, in bytes.
fn element_width(dtype: EmbeddingDataType) -> crate::Result<usize> {
    match dtype {
        EmbeddingDataType::Bit => Err(crate::Error::Invalid(
            "bit is not a valid sparse element type".to_string(),
        )),
        EmbeddingDataType::UInt8 | EmbeddingDataType::Int8 => Ok(1),
        EmbeddingDataType::Int16 | EmbeddingDataType::Float16 | EmbeddingDataType::BFloat16 => {
            Ok(2)
        }
        EmbeddingDataType::Int32 | EmbeddingDataType::Float => Ok(4),
        EmbeddingDataType::Int64 | EmbeddingDataType::Double => Ok(8),
    }
}

fn read_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
        data[offset + 4],
        data[offset + 5],
        data[offset + 6],
        data[offset + 7],
    ])
}

/// IEEE binary16 bits -> `f32`, matching `static_cast<float>(Float16T)`.
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = ((bits >> 10) & 0x1f) as i32;
    let fraction = (bits & 0x03ff) as f32 / 1024.0;
    match exponent {
        0 => sign * 2f32.powi(-14) * fraction,
        0x1f => {
            if fraction == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * 2f32.powi(exponent - 15) * (1.0 + fraction),
    }
}

/// bfloat16 bits -> `f32` (the top 16 bits of an IEEE binary32).
fn bf16_bits_to_f32(bits: u16) -> f32 {
    f32::from_bits((bits as u32) << 16)
}

fn scalar_to_json(data: &[u8], offset: usize, dtype: EmbeddingDataType) -> crate::Result<Json> {
    Ok(match dtype {
        EmbeddingDataType::UInt8 => Json::Int(data[offset] as i64),
        EmbeddingDataType::Int8 => Json::Int(data[offset] as i8 as i64),
        EmbeddingDataType::Int16 => Json::Int(read_u16(data, offset) as i16 as i64),
        EmbeddingDataType::Int32 => Json::Int(read_u32(data, offset) as i32 as i64),
        EmbeddingDataType::Int64 => Json::Int(read_u64(data, offset) as i64),
        EmbeddingDataType::Float => Json::Float(f32::from_bits(read_u32(data, offset)) as f64),
        EmbeddingDataType::Double => Json::Float(f64::from_bits(read_u64(data, offset))),
        EmbeddingDataType::Float16 => Json::Float(f16_bits_to_f32(read_u16(data, offset)) as f64),
        EmbeddingDataType::BFloat16 => Json::Float(bf16_bits_to_f32(read_u16(data, offset)) as f64),
        EmbeddingDataType::Bit => {
            return Err(crate::Error::Invalid(
                "bit is not a scalar sparse element type".to_string(),
            ))
        }
    })
}

/// C++ `Embedding2Json` (`value_impl.cpp`): raw little-endian element bytes to
/// a JSON array of `dimension` numbers.
pub fn embedding_to_json(
    data: &[u8],
    dtype: EmbeddingDataType,
    dimension: usize,
) -> crate::Result<Json> {
    let expected = crate::types::EmbeddingInfo::make(dtype, dimension)?.size();
    if data.len() < expected {
        return Err(crate::Error::Invalid(format!(
            "embedding data size {} is smaller than {}",
            data.len(),
            expected
        )));
    }
    if dtype == EmbeddingDataType::Bit {
        if !dimension.is_multiple_of(8) {
            return Err(crate::Error::Invalid(
                "binary embedding dimension should be a multiple of 8".to_string(),
            ));
        }
        let mut items = Vec::with_capacity(dimension);
        for i in 0..dimension {
            let byte = data[i / 8];
            items.push(Json::Int(((byte >> (i % 8)) & 1) as i64));
        }
        return Ok(Json::Arr(items));
    }

    let width = element_width(dtype)?;
    let mut items = Vec::with_capacity(dimension);
    for i in 0..dimension {
        items.push(scalar_to_json(data, i * width, dtype)?);
    }
    Ok(Json::Arr(items))
}

/// C++ `Tensor2Json`: split the concatenated rows into `embedding_size`-byte
/// embeddings and render each one as a JSON array.
pub fn tensor_to_json(
    data: &[u8],
    dtype: EmbeddingDataType,
    dimension: usize,
) -> crate::Result<Json> {
    let row_bytes = crate::types::EmbeddingInfo::make(dtype, dimension)?.size();
    if row_bytes == 0 || data.is_empty() || !data.len().is_multiple_of(row_bytes) {
        return Err(crate::Error::Invalid(format!(
            "tensor data size {} is not a multiple of embedding size {}",
            data.len(),
            row_bytes
        )));
    }
    let mut rows = Vec::with_capacity(data.len() / row_bytes);
    for row in data.chunks(row_bytes) {
        rows.push(embedding_to_json(row, dtype, dimension)?);
    }
    Ok(Json::Arr(rows))
}

/// C++ `TensorArray2Json`: one tensor (array of embedding rows) per input
/// slice.
pub fn tensor_array_to_json(
    tensors: &[&[u8]],
    dtype: EmbeddingDataType,
    dimension: usize,
) -> crate::Result<Json> {
    let mut items = Vec::with_capacity(tensors.len());
    for tensor in tensors {
        items.push(tensor_to_json(tensor, dtype, dimension)?);
    }
    Ok(Json::Arr(items))
}

/// C++ `Sparse2Json`: `nnz` index/value pairs rendered as an object keyed by
/// the decimal index (`{"100":1.0,...}`).
pub fn sparse_to_json(
    indices: &[u8],
    values: &[u8],
    nnz: usize,
    index_type: EmbeddingDataType,
    value_type: EmbeddingDataType,
) -> crate::Result<Json> {
    let index_width = element_width(index_type)?;
    let value_width = element_width(value_type)?;
    if indices.len() < nnz * index_width || values.len() < nnz * value_width {
        return Err(crate::Error::Invalid(format!(
            "sparse buffers are too small for nnz={nnz}"
        )));
    }
    let mut entries = Vec::with_capacity(nnz);
    for i in 0..nnz {
        let index = match index_type {
            EmbeddingDataType::UInt8 => indices[i * index_width] as i64,
            EmbeddingDataType::Int8 => indices[i * index_width] as i8 as i64,
            EmbeddingDataType::Int16 => read_u16(indices, i * index_width) as i16 as i64,
            EmbeddingDataType::Int32 => read_u32(indices, i * index_width) as i32 as i64,
            EmbeddingDataType::Int64 => read_u64(indices, i * index_width) as i64,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "{} is not a valid sparse index type",
                    other.name()
                )))
            }
        };
        let value = scalar_to_json(values, i * value_width, value_type)?;
        entries.push((index.to_string(), value));
    }
    Ok(Json::Obj(entries))
}

/// BSON element type tags (`bson_type` in nlohmann's writer).
const BSON_DOUBLE: u8 = 0x01;
const BSON_STRING: u8 = 0x02;
const BSON_DOCUMENT: u8 = 0x03;
const BSON_ARRAY: u8 = 0x04;
const BSON_BOOL: u8 = 0x08;
const BSON_NULL: u8 = 0x0A;
const BSON_INT32: u8 = 0x10;
const BSON_INT64: u8 = 0x12;

fn write_bson_cstring(out: &mut Vec<u8>, key: &str) {
    out.extend_from_slice(key.as_bytes());
    out.push(0);
}

/// `{"a": …, "b": …}` as a BSON document. Keys are written sorted, which is
/// what `nlohmann::json`'s `std::map` does.
fn write_bson_document(out: &mut Vec<u8>, entries: &[(String, Json)]) -> Option<()> {
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    let mut sorted: Vec<&(String, Json)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, value) in sorted {
        write_bson_element(out, key, value)?;
    }
    out.push(0);
    let len = (out.len() - start) as i32;
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    Some(())
}

fn write_bson_element(out: &mut Vec<u8>, key: &str, value: &Json) -> Option<()> {
    match value {
        Json::Null => {
            out.push(BSON_NULL);
            write_bson_cstring(out, key);
        }
        Json::Bool(v) => {
            out.push(BSON_BOOL);
            write_bson_cstring(out, key);
            out.push(u8::from(*v));
        }
        Json::Int(v) => {
            // Integer literals are `number_integer`; nlohmann narrows them to
            // `int32` when they fit, which is what the block bytes show.
            if i32::try_from(*v).is_ok() {
                out.push(BSON_INT32);
                write_bson_cstring(out, key);
                out.extend_from_slice(&(*v as i32).to_le_bytes());
            } else {
                out.push(BSON_INT64);
                write_bson_cstring(out, key);
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Json::Uint(v) => {
            // `number_unsigned`: the same int32/int64 narrowing, and the same
            // refusal past `i64::MAX` (nlohmann throws `out_of_range` there).
            let signed = i64::try_from(*v).ok()?;
            if i32::try_from(signed).is_ok() {
                out.push(BSON_INT32);
                write_bson_cstring(out, key);
                out.extend_from_slice(&(signed as i32).to_le_bytes());
            } else {
                out.push(BSON_INT64);
                write_bson_cstring(out, key);
                out.extend_from_slice(&signed.to_le_bytes());
            }
        }
        Json::Float(v) => {
            out.push(BSON_DOUBLE);
            write_bson_cstring(out, key);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Json::Str(v) => {
            out.push(BSON_STRING);
            write_bson_cstring(out, key);
            out.extend_from_slice(&((v.len() + 1) as i32).to_le_bytes());
            out.extend_from_slice(v.as_bytes());
            out.push(0);
        }
        Json::Arr(items) => {
            out.push(BSON_ARRAY);
            write_bson_cstring(out, key);
            let entries: Vec<(String, Json)> = items
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone()))
                .collect();
            write_bson_document(out, &entries)?;
        }
        Json::Obj(entries) => {
            out.push(BSON_DOCUMENT);
            write_bson_cstring(out, key);
            write_bson_document(out, entries)?;
        }
    }
    Some(())
}

fn decode_bson_document(bytes: &[u8]) -> Option<(Json, usize)> {
    let len = i32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    if len < 5 || len > bytes.len() || bytes[len - 1] != 0 {
        return None;
    }
    let mut pos = 4;
    let mut entries: Vec<(String, Json)> = Vec::new();
    while pos < len - 1 {
        let tag = *bytes.get(pos)?;
        pos += 1;
        let end = bytes[pos..len].iter().position(|b| *b == 0)? + pos;
        let key = std::str::from_utf8(&bytes[pos..end]).ok()?.to_string();
        pos = end + 1;
        let (value, next) = decode_bson_value(bytes, pos, tag)?;
        pos = next;
        entries.push((key, value));
    }
    if pos != len - 1 {
        return None;
    }
    Some((Json::Obj(entries), len))
}

fn decode_bson_value(bytes: &[u8], pos: usize, tag: u8) -> Option<(Json, usize)> {
    match tag {
        BSON_NULL => Some((Json::Null, pos)),
        BSON_BOOL => Some((Json::Bool(*bytes.get(pos)? != 0), pos + 1)),
        BSON_INT32 => Some((
            Json::Int(i32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as i64),
            pos + 4,
        )),
        BSON_INT64 => Some((
            Json::Int(i64::from_le_bytes(
                bytes.get(pos..pos + 8)?.try_into().ok()?,
            )),
            pos + 8,
        )),
        BSON_DOUBLE => Some((
            Json::Float(f64::from_le_bytes(
                bytes.get(pos..pos + 8)?.try_into().ok()?,
            )),
            pos + 8,
        )),
        BSON_STRING => {
            let len = i32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
            if len == 0 {
                return None;
            }
            let start = pos + 4;
            let text = std::str::from_utf8(bytes.get(start..start + len - 1)?)
                .ok()?
                .to_string();
            Some((Json::Str(text), start + len))
        }
        BSON_DOCUMENT => {
            let (value, used) = decode_bson_document(bytes.get(pos..)?)?;
            Some((value, pos + used))
        }
        BSON_ARRAY => {
            let (value, used) = decode_bson_document(bytes.get(pos..)?)?;
            let items = match value {
                Json::Obj(entries) => entries.into_iter().map(|(_, v)| v).collect(),
                other => vec![other],
            };
            Some((Json::Arr(items), pos + used))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact bytes the reference writes for a JSON cell: BSON, outside
    /// `{"data": …}`, keys sorted, small integers as `int32`. Measured from a
    /// block the reference wrote (`col_14_out`, row 0).
    #[test]
    fn writes_bson_like_the_reference() {
        let json = parse(r#"{"k":0,"n":[1,2,0],"s":"v0"}"#).unwrap();
        let expected: &[u8] = b">\x00\x00\x00\x03data\x003\x00\x00\x00\x10k\x00\x00\x00\x00\x00\
\x04n\x00\x1a\x00\x00\x00\x100\x00\x01\x00\x00\x00\x101\x00\x02\x00\x00\x00\x102\x00\x00\x00\
\x00\x00\x00\x02s\x00\x03\x00\x00\x00v0\x00\x00\x00";
        assert_eq!(json.to_bson().unwrap(), expected);
        assert_eq!(Json::from_bson(expected), Some(json));
    }

    /// An integer above `i64::MAX` is kept exact rather than rounded through
    /// `f64`, and BSON refuses it (nlohmann's `to_bson` throws there) instead
    /// of storing a different number.
    #[test]
    fn unsigned_beyond_i64_is_exact_and_bson_refuses_it() {
        let big = "18446744073709551615";
        let json = parse(big).unwrap();
        assert_eq!(json, Json::Uint(u64::MAX));
        assert_eq!(json.compact(), big);
        assert_eq!(json.to_bson(), None);

        // A second value that still exceeds `i64::MAX` is refused as well.
        assert_eq!(
            parse("18446744073709551614").unwrap(),
            Json::Uint(u64::MAX - 1)
        );

        // Anything that fits `i64` parses as a signed integer and round-trips
        // through BSON (here past `i32::MAX`, so it is written as `int64`).
        let fits = parse("4294967296").unwrap();
        assert_eq!(fits, Json::Int(4_294_967_296));
        assert_eq!(
            Json::from_bson(&fits.to_bson().unwrap()),
            Some(Json::Int(4_294_967_296))
        );
    }

    #[test]
    fn parses_and_compacts_objects() {
        let text = "{\"key\": \"value\", \"number\": 42}";
        let json = parse(text).unwrap();
        assert_eq!(
            json,
            Json::Obj(vec![
                ("key".to_string(), Json::Str("value".to_string())),
                ("number".to_string(), Json::Int(42)),
            ])
        );
        assert_eq!(json.compact(), "{\"key\":\"value\",\"number\":42}");
        assert_eq!(parse("not json"), None);
    }

    /// Independent binary16 decoder used only for expected values.
    fn expected_f16(bits: u16) -> f32 {
        let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
        let exp = ((bits >> 10) & 0x1f) as i32;
        let frac = (bits & 0x03ff) as f32 / 1024.0;
        match exp {
            0 => sign * 2f32.powi(-14) * frac,
            0x1f if frac == 0.0 => sign * f32::INFINITY,
            0x1f => f32::NAN,
            _ => sign * 2f32.powi(exp - 15) * (1.0 + frac),
        }
    }

    fn expected_bf16(bits: u16) -> f32 {
        f32::from_bits(u32::from(bits) << 16)
    }

    fn write_low_bytes(dst: &mut [u8], value: i64) {
        let bytes = value.to_le_bytes();
        dst.copy_from_slice(&bytes[..dst.len()]);
    }

    /// C++ `Value2JsonTest.test_embedding`.
    #[test]
    fn embedding_to_json_matches_reference() {
        const DIM: usize = 16;

        // Bit: 16 true elements => two 0xFF bytes.
        let bit_data = [0xff_u8, 0xff];
        let expected: Vec<Json> = (0..DIM).map(|_| Json::Int(1)).collect();
        assert_eq!(
            embedding_to_json(&bit_data, EmbeddingDataType::Bit, DIM).unwrap(),
            Json::Arr(expected)
        );

        for dtype in [
            EmbeddingDataType::Int8,
            EmbeddingDataType::Int16,
            EmbeddingDataType::Int32,
            EmbeddingDataType::Int64,
            EmbeddingDataType::UInt8,
        ] {
            let width = element_width(dtype).unwrap();
            let mut data = vec![0_u8; DIM * width];
            for j in 0..DIM {
                write_low_bytes(&mut data[j * width..(j + 1) * width], j as i64);
            }
            let expected: Vec<Json> = (0..DIM).map(|j| Json::Int(j as i64)).collect();
            assert_eq!(
                embedding_to_json(&data, dtype, DIM).unwrap(),
                Json::Arr(expected),
                "{dtype:?}"
            );
        }

        let mut float_data = vec![0_u8; DIM * 4];
        for j in 0..DIM {
            let value = (0.1_f64 * j as f64) as f32;
            float_data[j * 4..(j + 1) * 4].copy_from_slice(&value.to_le_bytes());
        }
        let expected: Vec<Json> = (0..DIM)
            .map(|j| Json::Float(((0.1_f64 * j as f64) as f32) as f64))
            .collect();
        assert_eq!(
            embedding_to_json(&float_data, EmbeddingDataType::Float, DIM).unwrap(),
            Json::Arr(expected)
        );

        let mut double_data = vec![0_u8; DIM * 8];
        for j in 0..DIM {
            let value = 0.1_f64 * j as f64;
            double_data[j * 8..(j + 1) * 8].copy_from_slice(&value.to_le_bytes());
        }
        let expected: Vec<Json> = (0..DIM).map(|j| Json::Float(0.1_f64 * j as f64)).collect();
        assert_eq!(
            embedding_to_json(&double_data, EmbeddingDataType::Double, DIM).unwrap(),
            Json::Arr(expected)
        );

        for dtype in [EmbeddingDataType::Float16, EmbeddingDataType::BFloat16] {
            let mut data = vec![0_u8; DIM * 2];
            for j in 0..DIM {
                data[j * 2..(j + 1) * 2].copy_from_slice(&(j as u16).to_le_bytes());
            }
            let expected: Vec<Json> = (0..DIM)
                .map(|j| {
                    let bits = j as u16;
                    let value = if dtype == EmbeddingDataType::Float16 {
                        expected_f16(bits)
                    } else {
                        expected_bf16(bits)
                    };
                    Json::Float(value as f64)
                })
                .collect();
            assert_eq!(
                embedding_to_json(&data, dtype, DIM).unwrap(),
                Json::Arr(expected),
                "{dtype:?}"
            );
        }
    }

    /// C++ `Value2JsonTest.test_sparse`.
    #[test]
    fn sparse_to_json_matches_reference() {
        // float data / int32 index.
        let values: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];
        let indices: Vec<i32> = vec![100, 1000, 10000, 20000];
        let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let index_bytes: Vec<u8> = indices.iter().flat_map(|v| v.to_le_bytes()).collect();
        let json = sparse_to_json(
            &index_bytes,
            &value_bytes,
            4,
            EmbeddingDataType::Int32,
            EmbeddingDataType::Float,
        )
        .unwrap();
        assert_eq!(
            json.compact(),
            "{\"100\":1.0,\"1000\":2.0,\"10000\":3.0,\"20000\":4.0}"
        );

        // double data / int64 index, same values.
        let values: Vec<f64> = vec![1.0, 2.0, 3.0, 4.0];
        let indices: Vec<i64> = vec![100, 1000, 10000, 20000];
        let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let index_bytes: Vec<u8> = indices.iter().flat_map(|v| v.to_le_bytes()).collect();
        let json = sparse_to_json(
            &index_bytes,
            &value_bytes,
            4,
            EmbeddingDataType::Int64,
            EmbeddingDataType::Double,
        )
        .unwrap();
        assert_eq!(
            json.compact(),
            "{\"100\":1.0,\"1000\":2.0,\"10000\":3.0,\"20000\":4.0}"
        );

        // double data / int8, int16, int32, int64 indices.
        let values: Vec<f64> = vec![1.0, 2.0, 3.0, 4.0];
        let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let cases: [(EmbeddingDataType, Vec<u8>); 4] = [
            (EmbeddingDataType::Int8, vec![1_u8, 2, 3, 4]),
            (
                EmbeddingDataType::Int16,
                [1_i16, 2, 3, 4]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect(),
            ),
            (
                EmbeddingDataType::Int32,
                [1_i32, 2, 3, 4]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect(),
            ),
            (
                EmbeddingDataType::Int64,
                [1_i64, 2, 3, 4]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect(),
            ),
        ];
        for (index_type, index_bytes) in cases {
            let json = sparse_to_json(
                &index_bytes,
                &value_bytes,
                4,
                index_type,
                EmbeddingDataType::Double,
            )
            .unwrap();
            assert_eq!(
                json.compact(),
                "{\"1\":1.0,\"2\":2.0,\"3\":3.0,\"4\":4.0}",
                "{index_type:?}"
            );
        }
    }

    /// C++ `Value2JsonTest.test_tensor`.
    #[test]
    fn tensor_to_json_matches_reference() {
        let mut float_data = Vec::new();
        for value in [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0] {
            float_data.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            tensor_to_json(&float_data, EmbeddingDataType::Float, 4)
                .unwrap()
                .compact(),
            "[[1.0,2.0,3.0,4.0],[5.0,6.0,7.0,8.0]]"
        );

        let mut double_data = Vec::new();
        for value in [1.0_f64, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0] {
            double_data.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            tensor_to_json(&double_data, EmbeddingDataType::Double, 4)
                .unwrap()
                .compact(),
            "[[1.0,2.0,3.0,4.0],[5.0,6.0,7.0,8.0]]"
        );
    }

    /// C++ `Value2JsonTest.test_tensor_array`. The reference appends a 256-byte
    /// `new char[256]` buffer (uninitialized) and asserts nothing; the port
    /// uses a zero-filled buffer and asserts the complete shape/values.
    #[test]
    fn tensor_array_to_json_matches_reference() {
        let types = [
            EmbeddingDataType::Bit,
            EmbeddingDataType::Int8,
            EmbeddingDataType::Int16,
            EmbeddingDataType::Int32,
            EmbeddingDataType::Int64,
            EmbeddingDataType::Float,
            EmbeddingDataType::Double,
            EmbeddingDataType::UInt8,
            EmbeddingDataType::Float16,
            EmbeddingDataType::BFloat16,
        ];
        const DIM: usize = 16;
        for dtype in types {
            let row_bytes = crate::types::EmbeddingInfo::make(dtype, DIM)
                .unwrap()
                .size();
            let expected_rows = 256 / row_bytes;
            let data = vec![0_u8; 256];
            let json = tensor_array_to_json(&[&data], dtype, DIM).unwrap();
            let Json::Arr(tensors) = json else {
                panic!("tensor array must be an array");
            };
            assert_eq!(tensors.len(), 1, "{dtype:?}");
            let Json::Arr(rows) = &tensors[0] else {
                panic!("one tensor must be an array");
            };
            assert_eq!(rows.len(), expected_rows, "{dtype:?}");
            let is_integer = matches!(
                dtype,
                EmbeddingDataType::Bit
                    | EmbeddingDataType::Int8
                    | EmbeddingDataType::Int16
                    | EmbeddingDataType::Int32
                    | EmbeddingDataType::Int64
                    | EmbeddingDataType::UInt8
            );
            for row in rows {
                let Json::Arr(elements) = row else {
                    panic!("tensor row must be an array");
                };
                assert_eq!(elements.len(), DIM, "{dtype:?}");
                for element in elements {
                    let expected = if is_integer {
                        Json::Int(0)
                    } else {
                        Json::Float(0.0)
                    };
                    assert_eq!(element, &expected, "{dtype:?}");
                }
            }
        }
    }

    /// C++ `Value2JsonTest.test_basic_type`. The reference asserts
    /// `Value::ToFloat/ToDouble` identity; the Rust port has no `Value`, so it
    /// asserts the Json tree's numeric/string round-trip.
    #[test]
    fn basic_type_json_round_trip() {
        let float_value: f32 = 0.01;
        let json = Json::Float(float_value as f64);
        let parsed = parse(&json.compact()).expect("parsed float");
        let Json::Float(got) = parsed else {
            panic!("float must round-trip as a number");
        };
        assert!((got - float_value as f64).abs() < 1e-7);

        let double_value: f64 = 0.01;
        let json = Json::Float(double_value);
        let parsed = parse(&json.compact()).expect("parsed double");
        let Json::Float(got) = parsed else {
            panic!("double must round-trip as a number");
        };
        assert!((got - double_value).abs() < 1e-12);

        let text = "some string".to_string();
        let json = Json::Str(text.clone());
        assert_eq!(parse(&json.compact()), Some(Json::Str(text)));
    }

    #[test]
    fn compact_keeps_float_numbers_as_floats() {
        for value in [1e19_f64, -1e19_f64, 1e100_f64, 1e-20_f64] {
            let json = Json::Float(value);
            let compact = json.compact();
            assert!(
                compact.contains(['.', 'e', 'E']),
                "a float rendering needs a float marker: {compact}"
            );
            match parse(&compact) {
                Some(Json::Float(got)) => assert_eq!(got, value, "roundtrip: {compact}"),
                other => panic!("{compact} reparsed as {other:?}"),
            }
            assert!(json.to_bson().is_some(), "BSON double for {compact}");
        }
    }

    fn get<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
        match value {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn twitter_document() -> Json {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../test/data/json/twitter.json"
        );
        let text = std::fs::read_to_string(path).expect("twitter.json fixture");
        parse(&text).expect("twitter.json parses")
    }

    /// C++: `JsonTest.nlohmann_test` — parse the twitter fixture and read a
    /// nested unsigned value.
    #[test]
    fn nlohmann_test_parses_twitter_metadata() {
        let doc = twitter_document();
        let metadata = get(&doc, "search_metadata").expect("search_metadata");
        assert_eq!(get(metadata, "count"), Some(&Json::Int(100)));
    }

    /// C++: `JsonTest.simdjson_test` — the same value through a typed walk,
    /// plus the literal document whose fields the reference prints by type.
    #[test]
    #[allow(clippy::approx_constant)]
    fn simdjson_test_walks_documents_by_type() {
        let doc = twitter_document();
        let count = get(
            get(&doc, "search_metadata").expect("search_metadata"),
            "count",
        )
        .expect("count");
        assert!(matches!(count, Json::Int(100)));

        let text = "{\"hello\":\"world\",\"t\":true,\"f\":false,\"n\":null,\"i\":123,\"pi\":3.1416,"
            .to_string()
            + "\"a\":[0,1,2],\"o\":{\"v0\":\"v0\",\"v1\":\"v1\",\"v2\":\"v2\"}}";
        let doc = parse(&text).expect("literal parses");
        assert_eq!(get(&doc, "hello"), Some(&Json::Str("world".to_string())));
        assert_eq!(get(&doc, "t"), Some(&Json::Bool(true)));
        assert_eq!(get(&doc, "f"), Some(&Json::Bool(false)));
        assert_eq!(get(&doc, "n"), Some(&Json::Null));
        assert_eq!(get(&doc, "i"), Some(&Json::Int(123)));
        match get(&doc, "pi") {
            Some(Json::Float(v)) => assert!((v - 3.1416).abs() < 1e-9),
            other => panic!("pi must be a float, got {other:?}"),
        }
        assert_eq!(
            get(&doc, "a"),
            Some(&Json::Arr(vec![Json::Int(0), Json::Int(1), Json::Int(2)]))
        );
        let object = get(&doc, "o").expect("o");
        for key in ["v0", "v1", "v2"] {
            assert_eq!(get(object, key), Some(&Json::Str(key.to_string())));
        }
    }
}
