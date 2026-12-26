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

//! Reference-compatible `DataBlock` serialization for `WalCmdAppendV2`.
//!
//! Ported from `DataBlock::WriteAdv` / `ColumnVector::WriteAdv` /
//! `VectorBuffer::WriteAdv` / `RoaringBitmap<true>::WriteAdv`:
//!
//! ```text
//! DataBlock = [i32 ncols] + ncols × ColumnVector
//! ColumnVector =
//!     DataType::WriteAdv
//!   + ColumnVectorType (i8: kFlat=1 / kConstant=2 / kCompactBit=3)
//!   + i32 tail_index
//!   + fixed: tail × data_type_size bytes (kCompactBit: (tail+7)/8 bit-packed)
//!   + VectorBuffer::WriteAdv  (only var-length types: [i32 heap_len] + bytes)
//!   + NullBitmap (= RoaringBitmap<true>)::WriteAdv
//! ```
//!
//! `NullBitmap::WriteAdv` = `[u32 count_]` + `[u8 all_true]`, and only when
//! `all_true == false` a `[i32 roaring_size]` + roaring bytes follow.
//! `count_` is the vector capacity (`DEFAULT_VECTOR_SIZE`, 8192).
//!
//! The null bitmap holds the **true** (non-NULL) rows of the whole capacity,
//! not just the written ones: the reference starts from `all_true` and, on the
//! first `SetFalse`, fills `[0, count_)` and then removes the NULL rows
//! (`RoaringBitmap::TryRemoveAllTrueFlag`, `roaring_bitmap.cppm:369`).
//!
//! Fixed slot widths come from `LogicalTypeWidth` (`logical_type.cpp:183`)
//! except `Embedding`, whose width is `EmbeddingInfo::Size()` — `dim × element
//! width`, or `ceil(dim / 8)` for a `Bit` element.

use ::common::LogicalType as PortLogicalType;
use roaring::RoaringBitmap;

use super::ddl_def::{
    put_i32, put_i64, put_u8, DataType, EmbeddingDataType, LogicalType, Reader, TypeInfo,
};
use crate::data_block::{BlockValue, Column, DataBlock};

/// `DEFAULT_VECTOR_SIZE` (`default_values.cppm`).
pub const DEFAULT_VECTOR_SIZE: u32 = 8192;

/// C++ `ColumnVectorType` (`column_vector.cppm:49`, `int8_t`).
pub const VECTOR_FLAT: u8 = 1;
pub const VECTOR_CONSTANT: u8 = 2;
pub const VECTOR_COMPACT_BIT: u8 = 3;

/// Vector-type bit this engine sets on the single column of an append frame
/// whose value is already the row's stored text (`txn::build_append`), so the
/// replay can tell it from a typed one-column table written by the reference.
///
/// `read_values` compares against [`VECTOR_COMPACT_BIT`] alone, so the bit rides
/// along without changing how the values decode - here or in the reference,
/// which only ever asks whether a column is bit-packed.
pub const VECTOR_ROW_TEXT: u8 = VECTOR_FLAT | 0x80;

/// True when `columns` is an append frame this engine wrote: one column that
/// carries the row's stored text rather than a typed value.
pub fn is_row_text_frame(columns: &[BlockColumn]) -> bool {
    columns.len() == 1 && columns[0].vector_type == VECTOR_ROW_TEXT
}

/// `EmbeddingDataType` element width in bytes; `Bit` has no byte width.
pub fn element_width(elem: EmbeddingDataType) -> Option<usize> {
    Some(match elem {
        EmbeddingDataType::Bit => return None,
        EmbeddingDataType::Int8 | EmbeddingDataType::UInt8 => 1,
        EmbeddingDataType::Int16 | EmbeddingDataType::Float16 | EmbeddingDataType::BFloat16 => 2,
        EmbeddingDataType::Int32 | EmbeddingDataType::Float => 4,
        EmbeddingDataType::Int64 | EmbeddingDataType::Double => 8,
        EmbeddingDataType::Invalid => return None,
    })
}

/// `EmbeddingType::EmbeddingSize` (`embedding_type.h:129`).
fn embedding_width(elem: EmbeddingDataType, dimension: i32) -> Option<usize> {
    let dim = usize::try_from(dimension).ok()?;
    Some(match elem {
        EmbeddingDataType::Bit => dim.div_ceil(8),
        other => dim * element_width(other)?,
    })
}

/// `(nnz, indices, values)` of one sparse cell: the triples
/// [`ColumnValues::sparses`] turns into slots plus a heap.
type SparseInput = Option<(i64, Vec<u8>, Vec<u8>)>;

/// A column's values, in the representation the reference writes.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnValues {
    /// `Boolean`, stored bit-packed (`kCompactBit`).
    Bools(Vec<bool>),
    TinyInts(Vec<i8>),
    SmallInts(Vec<i16>),
    /// `Integer` as well as `Date` and `Time` (all four bytes wide).
    Ints(Vec<i32>),
    I64(Vec<i64>),
    /// `Decimal`: `{i64 upper, i64 lower}` of the 128-bit scaled value.
    Decimals(Vec<[u8; 16]>),
    F32(Vec<f32>),
    F64(Vec<f64>),
    /// `Float16` / `BFloat16`, kept as their 16 raw bits.
    Half(Vec<u16>),
    /// `DateTime` / `Timestamp`: `{i32 date, i32 time}`.
    DateTimes(Vec<(i32, i32)>),
    /// `Varchar`: 16-byte slots plus the outline heap.
    Varchar {
        slots: Vec<[u8; 16]>,
        heap: Vec<u8>,
    },
    /// `Json`: `{u64 length, u64 offset}` slots plus the BSON heap.
    Json {
        slots: Vec<[u8; 16]>,
        heap: Vec<u8>,
    },
    /// `Tensor` / `TensorArray` / `MultiVector`: `{u16 count, u48 offset}`
    /// slots plus the raw element heap.
    Tensor {
        slots: Vec<u64>,
        heap: Vec<u8>,
    },
    /// `Sparse`: `{i64 nnz, i64 offset}` slots plus `indices ++ values` per row.
    Sparse {
        slots: Vec<[u8; 16]>,
        heap: Vec<u8>,
    },
    /// `Embedding`: inline bytes, `rows × dim × element width`.
    Embedding {
        data: Vec<u8>,
    },
}

impl ColumnValues {
    fn len(&self) -> usize {
        match self {
            ColumnValues::Bools(v) => v.len(),
            ColumnValues::TinyInts(v) => v.len(),
            ColumnValues::SmallInts(v) => v.len(),
            ColumnValues::Ints(v) => v.len(),
            ColumnValues::I64(v) => v.len(),
            ColumnValues::Decimals(v) => v.len(),
            ColumnValues::F32(v) => v.len(),
            ColumnValues::F64(v) => v.len(),
            ColumnValues::Half(v) => v.len(),
            ColumnValues::DateTimes(v) => v.len(),
            ColumnValues::Varchar { slots, .. } => slots.len(),
            ColumnValues::Json { slots, .. } => slots.len(),
            ColumnValues::Tensor { slots, .. } => slots.len(),
            ColumnValues::Sparse { slots, .. } => slots.len(),
            ColumnValues::Embedding { .. } => 0,
        }
    }

    /// Builds `Varchar` values, laying the outline out the way the reference
    /// does: at most 13 bytes inline, longer payloads appended to the heap.
    pub fn varchars(values: &[Option<&str>]) -> Self {
        let mut slots = Vec::with_capacity(values.len());
        let mut heap = Vec::new();
        for text in values {
            let Some(text) = text else {
                slots.push([0u8; 16]);
                continue;
            };
            let bytes = text.as_bytes();
            let mut slot = [0u8; 16];
            slot[..3].copy_from_slice(&(bytes.len() as u32).to_le_bytes()[..3]);
            if bytes.len() <= 13 {
                slot[3..3 + bytes.len()].copy_from_slice(bytes);
            } else {
                slot[3..8].copy_from_slice(&bytes[..5]);
                slot[8..16].copy_from_slice(&(heap.len() as u64).to_le_bytes());
                heap.extend_from_slice(bytes);
            }
            slots.push(slot);
        }
        ColumnValues::Varchar { slots, heap }
    }

    /// Builds `Json` values from their BSON encodings.
    pub fn jsons(values: &[Option<&[u8]>]) -> Self {
        let mut slots = Vec::with_capacity(values.len());
        let mut heap = Vec::new();
        for bson in values {
            let Some(bson) = bson else {
                slots.push([0u8; 16]);
                continue;
            };
            let mut slot = [0u8; 16];
            slot[..8].copy_from_slice(&(bson.len() as u64).to_le_bytes());
            slot[8..].copy_from_slice(&(heap.len() as u64).to_le_bytes());
            heap.extend_from_slice(bson);
            slots.push(slot);
        }
        ColumnValues::Json { slots, heap }
    }

    /// Builds `Tensor`/`MultiVector` values from `(embedding count, raw bytes)`
    /// pairs, appending the raw bytes to the shared heap.
    pub fn tensors(values: &[Option<(u16, Vec<u8>)>]) -> Self {
        let mut slots = Vec::with_capacity(values.len());
        let mut heap = Vec::new();
        for value in values {
            let Some((count, raw)) = value else {
                slots.push(0);
                continue;
            };
            // `{u16 embedding_num, u48 file_offset}`, packed little-endian.
            let offset = heap.len() as u64;
            slots.push(*count as u64 | offset << 16);
            heap.extend_from_slice(raw);
        }
        ColumnValues::Tensor { slots, heap }
    }

    /// Builds `Sparse` values from `(nnz, indices, values)` triples.
    pub fn sparses(values: &[SparseInput]) -> Self {
        let mut slots = Vec::with_capacity(values.len());
        let mut heap = Vec::new();
        for value in values {
            let Some((nnz, indices, raw)) = value else {
                slots.push([0u8; 16]);
                continue;
            };
            let mut slot = [0u8; 16];
            slot[..8].copy_from_slice(&nnz.to_le_bytes());
            slot[8..].copy_from_slice(&(heap.len() as u64).to_le_bytes());
            heap.extend_from_slice(indices);
            heap.extend_from_slice(raw);
            slots.push(slot);
        }
        ColumnValues::Sparse { slots, heap }
    }

    /// The text of one `Varchar` row, for the replay path.
    pub fn varchar(&self, row: usize) -> Option<String> {
        let ColumnValues::Varchar { slots, heap } = self else {
            return None;
        };
        let slot = slots.get(row)?;
        let len = u32::from_le_bytes([slot[0], slot[1], slot[2], 0]) as usize;
        let bytes = if len <= 13 {
            slot[3..3 + len].to_vec()
        } else {
            let offset = u64::from_le_bytes(slot[8..16].try_into().ok()?) as usize;
            heap.get(offset..offset + len)?.to_vec()
        };
        String::from_utf8(bytes).ok()
    }

    /// The BSON bytes of one `Json` row.
    pub fn json(&self, row: usize) -> Option<&[u8]> {
        let ColumnValues::Json { slots, heap } = self else {
            return None;
        };
        let slot = slots.get(row)?;
        let len = u64::from_le_bytes(slot[..8].try_into().ok()?) as usize;
        let offset = u64::from_le_bytes(slot[8..].try_into().ok()?) as usize;
        heap.get(offset..offset + len)
    }
}

/// One column of the block.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockColumn {
    pub data_type: DataType,
    pub vector_type: u8,
    pub values: ColumnValues,
    /// Row indices whose value is NULL. Empty means the `all_true` fast path.
    pub nulls: Vec<u32>,
    /// Row count of an `Embedding` column, whose values carry no per-row
    /// structure of their own.
    pub embedding_rows: usize,
}

impl BlockColumn {
    pub fn new(data_type: DataType, values: ColumnValues) -> Self {
        let vector_type = match values {
            ColumnValues::Bools(_) => VECTOR_COMPACT_BIT,
            _ => VECTOR_FLAT,
        };
        Self {
            data_type,
            vector_type,
            values,
            nulls: Vec::new(),
            embedding_rows: 0,
        }
    }

    /// An `Embedding` column with `rows` vectors of `data_type`'s dimension.
    pub fn embedding(data_type: DataType, rows: usize, data: Vec<u8>) -> Self {
        Self {
            data_type,
            vector_type: VECTOR_FLAT,
            values: ColumnValues::Embedding { data },
            nulls: Vec::new(),
            embedding_rows: rows,
        }
    }

    /// The number of rows this column holds (a frame's row count is the first
    /// column's, as `to_data_block` reads it).
    pub fn rows(&self) -> usize {
        match &self.values {
            ColumnValues::Embedding { data } => {
                if self.embedding_rows > 0 {
                    return self.embedding_rows;
                }
                let width = match &self.data_type.type_info {
                    TypeInfo::Embedding {
                        element_type,
                        dimension,
                    } => embedding_width(*element_type, *dimension).unwrap_or(0),
                    _ => 0,
                };
                data.len().checked_div(width).unwrap_or(0)
            }
            other => other.len(),
        }
    }

    fn write_adv(&self, out: &mut Vec<u8>) {
        self.data_type.write_adv(out);
        put_u8(out, self.vector_type);
        let rows = self.rows();
        put_i32(out, rows as i32);
        if !self.write_small_adv(out) && !self.write_int_adv(out) && !self.write_float_adv(out) {
            self.write_heap_adv(out);
        }
        write_nulls(out, &self.nulls);
    }

    fn write_small_adv(&self, out: &mut Vec<u8>) -> bool {
        match &self.values {
            ColumnValues::Bools(v) => {
                let rows = v.len();
                let mut bytes = vec![0u8; rows.div_ceil(8)];
                for (row, value) in v.iter().enumerate() {
                    if *value {
                        bytes[row / 8] |= 1 << (row % 8);
                    }
                }
                out.extend_from_slice(&bytes);
                true
            }
            ColumnValues::TinyInts(v) => {
                for value in v {
                    put_u8(out, *value as u8);
                }
                true
            }
            _ => false,
        }
    }

    fn write_int_adv(&self, out: &mut Vec<u8>) -> bool {
        match &self.values {
            ColumnValues::SmallInts(v) => {
                for value in v {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                true
            }
            ColumnValues::Ints(v) => {
                for value in v {
                    put_i32(out, *value);
                }
                true
            }
            ColumnValues::I64(v) => {
                for value in v {
                    put_i64(out, *value);
                }
                true
            }
            ColumnValues::DateTimes(v) => {
                for (date, time) in v {
                    put_i32(out, *date);
                    put_i32(out, *time);
                }
                true
            }
            _ => false,
        }
    }

    fn write_float_adv(&self, out: &mut Vec<u8>) -> bool {
        match &self.values {
            ColumnValues::Decimals(v) => {
                for slot in v {
                    out.extend_from_slice(slot);
                }
                true
            }
            ColumnValues::F32(v) => {
                for value in v {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                true
            }
            ColumnValues::F64(v) => {
                for value in v {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                true
            }
            ColumnValues::Half(v) => {
                for value in v {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                true
            }
            _ => false,
        }
    }

    fn write_heap_adv(&self, out: &mut Vec<u8>) {
        match &self.values {
            ColumnValues::Varchar { slots, heap } | ColumnValues::Json { slots, heap } => {
                write_slot16_heap(out, slots, heap);
            }
            ColumnValues::Tensor { slots, heap } => {
                for slot in slots {
                    out.extend_from_slice(&slot.to_le_bytes());
                }
                put_i32(out, heap.len() as i32);
                out.extend_from_slice(heap);
            }
            ColumnValues::Sparse { slots, heap } => {
                write_slot16_heap(out, slots, heap);
            }
            ColumnValues::Embedding { data } => out.extend_from_slice(data),
            _ => {}
        }
    }
}

fn write_slot16_heap(out: &mut Vec<u8>, slots: &[[u8; 16]], heap: &[u8]) {
    for slot in slots {
        out.extend_from_slice(slot);
    }
    put_i32(out, heap.len() as i32);
    out.extend_from_slice(heap);
}

/// `NullBitmap::WriteAdv` for a column of `rows` values.
fn write_nulls(out: &mut Vec<u8>, nulls: &[u32]) {
    put_i32(out, DEFAULT_VECTOR_SIZE as i32);
    if nulls.is_empty() {
        put_u8(out, 1);
        return;
    }
    put_u8(out, 0);
    let mut bitmap = RoaringBitmap::new();
    bitmap.insert_range(0..DEFAULT_VECTOR_SIZE);
    for row in nulls {
        bitmap.remove(*row);
    }
    let mut bytes = Vec::new();
    bitmap
        .serialize_into(&mut bytes)
        .expect("serializing a roaring bitmap into a Vec cannot fail");
    put_i32(out, bytes.len() as i32);
    out.extend_from_slice(&bytes);
}

/// `DataBlock::WriteAdv`.
pub fn encode_block(columns: &[BlockColumn]) -> Vec<u8> {
    let mut out = Vec::new();
    put_i32(&mut out, columns.len() as i32);
    for c in columns {
        c.write_adv(&mut out);
    }
    out
}

/// `DataBlock::ReadAdv`: the inverse of [`encode_block`]. Returns the columns
/// and the number of bytes consumed.
pub fn decode_block(buf: &[u8]) -> Option<(Vec<BlockColumn>, usize)> {
    let mut r = Reader::new(buf);
    let ncols = r.i32().ok()?;
    let mut cols = Vec::new();
    for _ in 0..ncols {
        cols.push(read_block_column(&mut r)?);
    }
    Some((cols, r.pos()))
}

fn read_block_column(r: &mut Reader<'_>) -> Option<BlockColumn> {
    let data_type = DataType::read_adv(r).ok()?;
    let vector_type = r.u8().ok()?;
    let tail = r.i32().ok()? as usize;
    let values = read_values(r, &data_type, vector_type, tail)?;
    let nulls = read_null_bitmap(r)?;
    let is_embedding = matches!(values, ColumnValues::Embedding { .. });
    Some(BlockColumn {
        data_type,
        vector_type,
        values,
        nulls,
        embedding_rows: if is_embedding { tail } else { 0 },
    })
}

fn read_null_bitmap(r: &mut Reader<'_>) -> Option<Vec<u32>> {
    // NullBitmap::ReadAdv
    let count = r.i32().ok()? as u32;
    let all_true = r.u8().ok()?;
    let mut nulls = Vec::new();
    if all_true == 0 {
        let size = r.i32().ok()? as usize;
        let bytes = r.take(size).ok()?;
        let bitmap = RoaringBitmap::deserialize_from(bytes).ok()?;
        for row in 0..count {
            if !bitmap.contains(row) {
                nulls.push(row);
            }
        }
    }
    Some(nulls)
}

fn read_slot16_heap(r: &mut Reader<'_>, tail: usize) -> Option<(Vec<[u8; 16]>, Vec<u8>)> {
    let mut slots = Vec::with_capacity(tail);
    for _ in 0..tail {
        slots.push(r.take(16).ok()?.try_into().ok()?);
    }
    let heap_len = r.i32().ok()? as usize;
    let heap = r.take(heap_len).ok()?.to_vec();
    Some((slots, heap))
}

fn read_values(
    r: &mut Reader<'_>,
    data_type: &DataType,
    vector_type: u8,
    tail: usize,
) -> Option<ColumnValues> {
    let bits = vector_type == VECTOR_COMPACT_BIT;
    match data_type.logical_type {
        LogicalType::Boolean => read_bool_values(r, bits, tail),
        LogicalType::TinyInt
        | LogicalType::SmallInt
        | LogicalType::Integer
        | LogicalType::Date
        | LogicalType::Time
        | LogicalType::BigInt => read_int_values(r, data_type.logical_type, tail),
        LogicalType::Decimal
        | LogicalType::Float
        | LogicalType::Double
        | LogicalType::Float16
        | LogicalType::BFloat16
        | LogicalType::DateTime
        | LogicalType::Timestamp => read_float_values(r, data_type.logical_type, tail),
        LogicalType::Varchar
        | LogicalType::Json
        | LogicalType::Tensor
        | LogicalType::TensorArray
        | LogicalType::MultiVector
        | LogicalType::Sparse
        | LogicalType::Embedding => read_heap_values(r, data_type, tail),
        _ => None,
    }
}

fn read_bool_values(r: &mut Reader<'_>, bits: bool, tail: usize) -> Option<ColumnValues> {
    if bits {
        let bytes = r.take(tail.div_ceil(8)).ok()?;
        return Some(ColumnValues::Bools(
            (0..tail)
                .map(|row| bytes[row / 8] >> (row % 8) & 1 == 1)
                .collect(),
        ));
    }
    let bytes = r.take(tail).ok()?;
    Some(ColumnValues::Bools(bytes.iter().map(|b| *b != 0).collect()))
}

fn read_int_values(
    r: &mut Reader<'_>,
    logical_type: LogicalType,
    tail: usize,
) -> Option<ColumnValues> {
    match logical_type {
        LogicalType::TinyInt => Some(ColumnValues::TinyInts(
            r.take(tail).ok()?.iter().map(|b| *b as i8).collect(),
        )),
        LogicalType::SmallInt => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(i16::from_le_bytes(r.take(2).ok()?.try_into().ok()?));
            }
            Some(ColumnValues::SmallInts(v))
        }
        LogicalType::Integer | LogicalType::Date | LogicalType::Time => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(r.i32().ok()?);
            }
            Some(ColumnValues::Ints(v))
        }
        LogicalType::BigInt => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(r.i64().ok()?);
            }
            Some(ColumnValues::I64(v))
        }
        _ => None,
    }
}

fn read_float_values(
    r: &mut Reader<'_>,
    logical_type: LogicalType,
    tail: usize,
) -> Option<ColumnValues> {
    if let Some(values) = read_fixed_float_values(r, logical_type, tail) {
        return Some(values);
    }
    read_datetime_values(r, logical_type, tail)
}

fn read_fixed_float_values(
    r: &mut Reader<'_>,
    logical_type: LogicalType,
    tail: usize,
) -> Option<ColumnValues> {
    match logical_type {
        LogicalType::Decimal => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(r.take(16).ok()?.try_into().ok()?);
            }
            Some(ColumnValues::Decimals(v))
        }
        LogicalType::Float => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(f32::from_le_bytes(r.take(4).ok()?.try_into().ok()?));
            }
            Some(ColumnValues::F32(v))
        }
        LogicalType::Double => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(f64::from_le_bytes(r.take(8).ok()?.try_into().ok()?));
            }
            Some(ColumnValues::F64(v))
        }
        LogicalType::Float16 | LogicalType::BFloat16 => {
            let mut v = Vec::with_capacity(tail);
            for _ in 0..tail {
                v.push(u16::from_le_bytes(r.take(2).ok()?.try_into().ok()?));
            }
            Some(ColumnValues::Half(v))
        }
        _ => None,
    }
}

fn read_datetime_values(
    r: &mut Reader<'_>,
    logical_type: LogicalType,
    tail: usize,
) -> Option<ColumnValues> {
    if !matches!(logical_type, LogicalType::DateTime | LogicalType::Timestamp) {
        return None;
    }
    let mut v = Vec::with_capacity(tail);
    for _ in 0..tail {
        v.push((r.i32().ok()?, r.i32().ok()?));
    }
    Some(ColumnValues::DateTimes(v))
}

fn read_heap_values(r: &mut Reader<'_>, data_type: &DataType, tail: usize) -> Option<ColumnValues> {
    match data_type.logical_type {
        LogicalType::Varchar | LogicalType::Json => {
            let (slots, heap) = read_slot16_heap(r, tail)?;
            if data_type.logical_type == LogicalType::Varchar {
                Some(ColumnValues::Varchar { slots, heap })
            } else {
                Some(ColumnValues::Json { slots, heap })
            }
        }
        LogicalType::Tensor | LogicalType::TensorArray | LogicalType::MultiVector => {
            let mut slots = Vec::with_capacity(tail);
            for _ in 0..tail {
                slots.push(u64::from_le_bytes(r.take(8).ok()?.try_into().ok()?));
            }
            let heap_len = r.i32().ok()? as usize;
            let heap = r.take(heap_len).ok()?.to_vec();
            Some(ColumnValues::Tensor { slots, heap })
        }
        LogicalType::Sparse => {
            let (slots, heap) = read_slot16_heap(r, tail)?;
            Some(ColumnValues::Sparse { slots, heap })
        }
        LogicalType::Embedding => {
            let width = match &data_type.type_info {
                TypeInfo::Embedding {
                    element_type,
                    dimension,
                } => embedding_width(*element_type, *dimension)?,
                _ => return None,
            };
            Some(ColumnValues::Embedding {
                data: r.take(tail * width).ok()?.to_vec(),
            })
        }
        _ => None,
    }
}

/// Maps a port `LogicalType` to the reference's `ddl_def::LogicalType`.
fn to_ref_type(lt: &PortLogicalType) -> Option<LogicalType> {
    Some(match lt {
        PortLogicalType::Boolean => LogicalType::Boolean,
        PortLogicalType::TinyInt => LogicalType::TinyInt,
        PortLogicalType::SmallInt => LogicalType::SmallInt,
        PortLogicalType::Integer => LogicalType::Integer,
        PortLogicalType::BigInt => LogicalType::BigInt,
        PortLogicalType::HugeInt => LogicalType::HugeInt,
        PortLogicalType::Float => LogicalType::Float,
        PortLogicalType::Double => LogicalType::Double,
        PortLogicalType::Varchar => LogicalType::Varchar,
        PortLogicalType::Date => LogicalType::Date,
        PortLogicalType::Time => LogicalType::Time,
        PortLogicalType::DateTime => LogicalType::DateTime,
        PortLogicalType::Timestamp => LogicalType::Timestamp,
        PortLogicalType::Json => LogicalType::Json,
        _ => return None,
    })
}

/// Converts a port `DataBlock` into reference `BlockColumn`s.
///
/// The port's block does not carry a column's declared parameters, so types
/// whose wire form depends on them (`Decimal`'s precision/scale, an
/// `Embedding`'s element type and dimension) are not inferred here; the caller
/// builds those columns itself. `NULL` slots are dropped from the value list
/// and recorded in [`BlockColumn::nulls`].
///
/// Returns `None` when a column has a type this encoder does not cover, so the
/// caller can fall back to the text block.
pub fn from_data_block(block: &DataBlock) -> Option<Vec<BlockColumn>> {
    from_data_block_with(block, None)
}

/// [`from_data_block`] with the declared column types supplied, which is what
/// `Decimal` and `Embedding` columns need.
macro_rules! scalar_values {
    ($cells:expr, $variant:ident, $pat:pat => $value:expr) => {
        collect_scalar($cells, |v| match v {
            $pat => Some($value),
            _ => None,
        })
        .map(ColumnValues::$variant)
    };
}

pub fn from_data_block_with(
    block: &DataBlock,
    declared: Option<&[DataType]>,
) -> Option<Vec<BlockColumn>> {
    if let Some(declared) = declared {
        if declared.len() != block.column_count() {
            return None;
        }
    }
    let rows = block.row_count();
    let mut cols = Vec::with_capacity(block.column_count());
    for ci in 0..block.column_count() {
        let column = block.column(ci)?;
        let data_type = match declared {
            Some(declared) => declared[ci].clone(),
            None => DataType {
                logical_type: to_ref_type(&column.logical_type())?,
                type_info: TypeInfo::None,
            },
        };
        // `None` is a NULL row: the reference leaves its slot zeroed and
        // records the row in the null bitmap.
        let mut cells: Vec<Option<BlockValue>> = Vec::with_capacity(rows);
        let mut nulls = Vec::new();
        for row in 0..rows {
            // The port's `get_value` answers `None` for a NULL slot, not
            // `BlockValue::Null`.
            match block.get_value(ci, row) {
                None | Some(BlockValue::Null) => {
                    nulls.push(row as u32);
                    cells.push(None);
                }
                Some(value) => cells.push(Some(value)),
            }
        }
        let (coverage, embedding_rows) = match simple_column_values(data_type.logical_type, &cells)
        {
            Some(Some(values)) => (values, 0),
            Some(None) => return None,
            None => complex_column_values(&data_type, &cells, rows)?,
        };
        cols.push(BlockColumn {
            data_type,
            vector_type: match coverage {
                ColumnValues::Bools(_) => VECTOR_COMPACT_BIT,
                _ => VECTOR_FLAT,
            },
            values: coverage,
            nulls,
            embedding_rows,
        });
    }
    Some(cols)
}

fn simple_column_values(
    logical_type: LogicalType,
    cells: &[Option<BlockValue>],
) -> Option<Option<ColumnValues>> {
    let extractor = scalar_extractor(logical_type)?;
    let values = extractor(cells)?;
    Some(Some(values))
}

type ScalarExtractor = fn(&[Option<BlockValue>]) -> Option<ColumnValues>;

fn scalar_extractor(logical_type: LogicalType) -> Option<ScalarExtractor> {
    const TABLE: &[(LogicalType, ScalarExtractor)] = &[
        (LogicalType::Boolean, bool_column),
        (LogicalType::TinyInt, tiny_int_column),
        (LogicalType::SmallInt, small_int_column),
        (LogicalType::Integer, integer_column),
        (LogicalType::BigInt, big_int_column),
        (LogicalType::Float, float_column),
        (LogicalType::Double, double_column),
        (LogicalType::Float16, float16_column),
        (LogicalType::BFloat16, bfloat16_column),
        (LogicalType::Date, date_column),
        (LogicalType::Time, time_column),
        (LogicalType::DateTime, datetime_column),
        (LogicalType::Timestamp, timestamp_column),
    ];
    TABLE
        .iter()
        .find_map(|(candidate, extractor)| (*candidate == logical_type).then_some(*extractor))
}

fn bool_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, Bools, BlockValue::Bool(x) => *x)
}

fn tiny_int_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, TinyInts, BlockValue::TinyInt(x) => *x)
}

fn small_int_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, SmallInts, BlockValue::SmallInt(x) => *x)
}

fn integer_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, Ints, BlockValue::Int32(x) => *x)
}

fn big_int_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, I64, BlockValue::Int(x) => *x)
}

fn float_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, F32, BlockValue::Float(x) => *x)
}

fn double_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, F64, BlockValue::Double(x) => *x)
}

fn float16_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(
        cells,
        Half,
        BlockValue::Float(x) => crate::format::f32_to_f16_bits(*x)
    )
}

fn bfloat16_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(
        cells,
        Half,
        BlockValue::Float(x) => (x.to_bits() >> 16) as u16
    )
}

fn date_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, Ints, BlockValue::Date(x) => x.value)
}

fn time_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, Ints, BlockValue::Time(x) => x.value)
}

fn datetime_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(cells, DateTimes, BlockValue::DateTime(x) => (x.date, x.time))
}

fn timestamp_column(cells: &[Option<BlockValue>]) -> Option<ColumnValues> {
    scalar_values!(
        cells,
        DateTimes,
        BlockValue::Timestamp(x) => (x.date, x.time)
    )
}

fn complex_column_values(
    data_type: &DataType,
    cells: &[Option<BlockValue>],
    rows: usize,
) -> Option<(ColumnValues, usize)> {
    let value = match data_type.logical_type {
        LogicalType::Decimal => {
            let decimals = cells
                .iter()
                .map(|cell| match cell {
                    None => Some([0u8; 16]),
                    Some(BlockValue::Decimal(x)) => Some(decimal_slot(x.value)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            ColumnValues::Decimals(decimals)
        }
        LogicalType::Varchar => {
            let texts: Vec<Option<&str>> = cells
                .iter()
                .map(|cell| match cell {
                    None => Some(None),
                    Some(BlockValue::Str(x)) => Some(Some(x.as_str())),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            ColumnValues::varchars(&texts)
        }
        LogicalType::Json => {
            let docs: Vec<Option<Vec<u8>>> = cells
                .iter()
                .map(|cell| match cell {
                    None => Some(None),
                    Some(BlockValue::Json(x)) => Some(Some(x.to_bson()?)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let docs: Vec<Option<&[u8]>> = docs.iter().map(|d| d.as_deref()).collect();
            ColumnValues::jsons(&docs)
        }
        LogicalType::Embedding => {
            return embedding_column_values(data_type, cells, rows).map(|v| (v, rows));
        }
        _ => return None,
    };
    Some((value, 0))
}

fn embedding_column_values(
    data_type: &DataType,
    cells: &[Option<BlockValue>],
    rows: usize,
) -> Option<ColumnValues> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = &data_type.type_info
    else {
        return None;
    };
    let width = embedding_width(*element_type, *dimension)?;
    let mut data = Vec::with_capacity(rows * width);
    for cell in cells {
        match cell {
            None => data.extend(std::iter::repeat_n(0u8, width)),
            Some(value) => {
                data.extend_from_slice(&encode_embedding_row(value, &data_type.type_info)?)
            }
        }
    }
    Some(ColumnValues::Embedding { data })
}

/// One column's values with NULL rows filled by the type's zero value.
fn collect_scalar<T: Copy + Default>(
    cells: &[Option<BlockValue>],
    extract: impl Fn(&BlockValue) -> Option<T>,
) -> Option<Vec<T>> {
    cells
        .iter()
        .map(|cell| match cell {
            None => Some(T::default()),
            Some(value) => extract(value),
        })
        .collect()
}

/// `DecimalType{upper, lower}` of a scaled 128-bit value.
fn decimal_slot(value: i128) -> [u8; 16] {
    let mut slot = [0u8; 16];
    slot[..8].copy_from_slice(&((value >> 64) as i64).to_le_bytes());
    slot[8..].copy_from_slice(&(value as i64).to_le_bytes());
    slot
}

/// Packs one float vector into the declared element type's raw bytes.
fn encode_embedding_row(value: &BlockValue, type_info: &TypeInfo) -> Option<Vec<u8>> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = type_info
    else {
        return None;
    };
    let dim = *dimension as usize;
    let BlockValue::Embedding(vector) = value else {
        return None;
    };
    if vector.len() != dim {
        return None;
    }
    encode_embedding_elements(vector, *element_type)
}

fn encode_embedding_elements(vector: &[f32], element_type: EmbeddingDataType) -> Option<Vec<u8>> {
    match element_type {
        EmbeddingDataType::Bit => Some(encode_bit_vector(vector)),
        EmbeddingDataType::Float
        | EmbeddingDataType::Double
        | EmbeddingDataType::Float16
        | EmbeddingDataType::BFloat16 => Some(encode_float_embedding(vector, element_type)),
        EmbeddingDataType::Int8
        | EmbeddingDataType::UInt8
        | EmbeddingDataType::Int16
        | EmbeddingDataType::Int32
        | EmbeddingDataType::Int64 => Some(encode_int_embedding(vector, element_type)),
        EmbeddingDataType::Invalid => None,
    }
}

fn encode_bit_vector(vector: &[f32]) -> Vec<u8> {
    let dim = vector.len();
    let mut bytes = vec![0u8; dim.div_ceil(8)];
    for (i, x) in vector.iter().enumerate() {
        if *x != 0.0 {
            bytes[i / 8] |= 1 << (i % 8);
        }
    }
    bytes
}

fn encode_float_embedding(vector: &[f32], element_type: EmbeddingDataType) -> Vec<u8> {
    let mut out = Vec::new();
    for x in vector {
        let bytes = match element_type {
            EmbeddingDataType::Float => x.to_le_bytes().to_vec(),
            EmbeddingDataType::Double => (*x as f64).to_le_bytes().to_vec(),
            EmbeddingDataType::Float16 => crate::format::f32_to_f16_bits(*x).to_le_bytes().to_vec(),
            _ => ((x.to_bits() >> 16) as u16).to_le_bytes().to_vec(),
        };
        out.extend_from_slice(&bytes);
    }
    out
}

fn encode_int_embedding(vector: &[f32], element_type: EmbeddingDataType) -> Vec<u8> {
    let mut out = Vec::new();
    for x in vector {
        let bytes = match element_type {
            EmbeddingDataType::Int8 => vec![*x as i8 as u8],
            EmbeddingDataType::UInt8 => vec![*x as u8],
            EmbeddingDataType::Int16 => (*x as i16).to_le_bytes().to_vec(),
            EmbeddingDataType::Int32 => (*x as i32).to_le_bytes().to_vec(),
            _ => (*x as i64).to_le_bytes().to_vec(),
        };
        out.extend_from_slice(&bytes);
    }
    out
}

fn port_type_of(logical_type: LogicalType) -> Option<PortLogicalType> {
    const TABLE: &[(LogicalType, PortLogicalType)] = &[
        (LogicalType::Boolean, PortLogicalType::Boolean),
        (LogicalType::TinyInt, PortLogicalType::TinyInt),
        (LogicalType::SmallInt, PortLogicalType::SmallInt),
        (LogicalType::Integer, PortLogicalType::Integer),
        (LogicalType::BigInt, PortLogicalType::BigInt),
        (LogicalType::Float, PortLogicalType::Float),
        (LogicalType::Double, PortLogicalType::Double),
        // The port has no half-precision column; replay renders the value
        // as text, so a float column carries it.
        (LogicalType::Float16, PortLogicalType::Float),
        (LogicalType::BFloat16, PortLogicalType::Float),
        (LogicalType::Varchar, PortLogicalType::Varchar),
        (LogicalType::Date, PortLogicalType::Date),
        (LogicalType::Time, PortLogicalType::Time),
        (LogicalType::DateTime, PortLogicalType::DateTime),
        (LogicalType::Timestamp, PortLogicalType::Timestamp),
        (LogicalType::Json, PortLogicalType::Json),
        (LogicalType::Embedding, PortLogicalType::Embedding(0)),
        (LogicalType::Decimal, PortLogicalType::Varchar),
        (LogicalType::Tensor, PortLogicalType::Varchar),
        (LogicalType::TensorArray, PortLogicalType::Varchar),
        (LogicalType::MultiVector, PortLogicalType::Varchar),
        (LogicalType::Sparse, PortLogicalType::Varchar),
    ];
    TABLE
        .iter()
        .find_map(|(candidate, ty)| (*candidate == logical_type).then_some(*ty))
}

/// The inverse of [`from_data_block`]: rebuild a port `DataBlock`.
///
/// A column the port's block model has no type for (`Decimal`, `Tensor`,
/// `TensorArray`, `MultiVector`, `Sparse`) becomes a text column: the replay
/// path only reads the cells as text, and the rendering mirrors what the
/// insert path stores in the KV (`fmt_num`, six decimals for a float sparse
/// value, the decimal point at the declared scale).
pub fn to_data_block(columns: &[BlockColumn]) -> Option<DataBlock> {
    let rows = columns.first().map(|c| c.rows()).unwrap_or(0);
    let mut port_columns = Vec::with_capacity(columns.len());
    for c in columns {
        let port_type = port_type_of(c.data_type.logical_type)?;
        port_columns.push(Column::new(port_type)?);
    }
    let mut block = DataBlock::new(port_columns, rows);
    for row in 0..rows {
        for (ci, c) in columns.iter().enumerate() {
            let value = if c.nulls.contains(&(row as u32)) {
                BlockValue::Null
            } else {
                value_at(c, row)?
            };
            block.append_value(ci, value).ok()?;
        }
    }
    block.finalize();
    Some(block)
}

fn value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    packed_numeric_value_at(column, row)
        .or_else(|| packed_float_value_at(column, row))
        .or_else(|| heap_value_at(column, row))
}

fn packed_numeric_value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    Some(match &column.values {
        ColumnValues::Bools(v) => BlockValue::Bool(*v.get(row)?),
        ColumnValues::TinyInts(v) => BlockValue::TinyInt(*v.get(row)?),
        ColumnValues::SmallInts(v) => BlockValue::SmallInt(*v.get(row)?),
        ColumnValues::Ints(v) => int_value(column.data_type.logical_type, *v.get(row)?),
        ColumnValues::I64(v) => BlockValue::Int(*v.get(row)?),
        _ => return None,
    })
}

fn packed_float_value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    Some(match &column.values {
        ColumnValues::F32(v) => BlockValue::Float(*v.get(row)?),
        ColumnValues::F64(v) => BlockValue::Double(*v.get(row)?),
        ColumnValues::Half(v) => half_value(column.data_type.logical_type, *v.get(row)?)?,
        ColumnValues::DateTimes(v) => {
            let (date, time) = *v.get(row)?;
            datetime_value(column.data_type.logical_type, date, time)
        }
        _ => return None,
    })
}

fn int_value(logical_type: LogicalType, value: i32) -> BlockValue {
    match logical_type {
        LogicalType::Date => BlockValue::Date(::common::DateT::new(value)),
        LogicalType::Time => BlockValue::Time(::common::TimeT::new(value)),
        _ => BlockValue::Int32(value),
    }
}

fn half_value(logical_type: LogicalType, bits: u16) -> Option<BlockValue> {
    match logical_type {
        LogicalType::Float16 => Some(BlockValue::Float(common::fp16::f16_bits_to_f32(bits))),
        LogicalType::BFloat16 => Some(BlockValue::Float(common::fp16::bf16_bits_to_f32(bits))),
        _ => None,
    }
}

fn datetime_value(logical_type: LogicalType, date: i32, time: i32) -> BlockValue {
    match logical_type {
        LogicalType::Timestamp => BlockValue::Timestamp(::common::TimestampT::new(date, time)),
        _ => BlockValue::DateTime(::common::DateTimeT::new(date, time)),
    }
}

fn heap_value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    heap_bytes_value_at(column, row).or_else(|| heap_text_value_at(column, row))
}

fn heap_bytes_value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    Some(match &column.values {
        ColumnValues::Varchar { .. } => BlockValue::Str(column.values.varchar(row)?),
        ColumnValues::Json { .. } => {
            BlockValue::Json(::common::json::Json::from_bson(column.values.json(row)?)?)
        }
        ColumnValues::Embedding { data } => {
            BlockValue::Embedding(embedding_value(column, data, row)?)
        }
        _ => return None,
    })
}

fn heap_text_value_at(column: &BlockColumn, row: usize) -> Option<BlockValue> {
    Some(match &column.values {
        ColumnValues::Decimals(v) => decimal_value(column, v.get(row)?),
        ColumnValues::Tensor { slots, heap } => {
            BlockValue::Str(tensor_text(column, *slots.get(row)?, heap)?)
        }
        ColumnValues::Sparse { slots, heap } => {
            BlockValue::Str(sparse_text(column, *slots.get(row)?, heap)?)
        }
        _ => return None,
    })
}

fn embedding_value(column: &BlockColumn, data: &[u8], row: usize) -> Option<Vec<f32>> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = &column.data_type.type_info
    else {
        return None;
    };
    let width = embedding_width(*element_type, *dimension)?;
    let start = row * width;
    let raw = data.get(start..start + width)?;
    decode_embedding(raw, &column.data_type.type_info)
}

fn decimal_value(column: &BlockColumn, slot: &[u8; 16]) -> BlockValue {
    let value = i128::from_le_bytes(*slot);
    let scale = match &column.data_type.type_info {
        TypeInfo::Decimal { scale, .. } => *scale,
        _ => 0,
    };
    BlockValue::Str(decimal_text(value, scale))
}

/// A scaled 128-bit decimal as the insert path stores it (`3.25`).
fn decimal_text(value: i128, scale: i64) -> String {
    if scale <= 0 {
        return value.to_string();
    }
    let scale = scale as u32;
    let divisor = 10u128.pow(scale);
    let magnitude = value.unsigned_abs();
    let sign = if value < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:0width$}",
        magnitude / divisor,
        magnitude % divisor,
        width = scale as usize
    )
}

// `fmt_num` of the insert path: whole numbers lose their `.0`.

/// `TensorType` / `MultiVectorType` rows as `[[..],[..]]`
/// (`TensorType::Tensor2String`), which is what the insert path stores.
fn tensor_text(column: &BlockColumn, slot: u64, heap: &[u8]) -> Option<String> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = &column.data_type.type_info
    else {
        return None;
    };
    let count = (slot & 0xffff) as usize;
    let offset = (slot >> 16) as usize;
    let dim = usize::try_from(*dimension).ok()?;
    // `width` is already one vector's bytes (`dim * element_width`); the slot's
    // `count` is how many such vectors the row holds (`tensor_column`,
    // `TensorType{embedding_num, file_offset}`).
    let width = embedding_width(*element_type, *dimension)?;
    let raw = heap.get(offset..offset + count * width)?;
    let values = decode_embedding(raw, &column.data_type.type_info)?;
    let groups: Vec<String> = values
        .chunks(dim.max(1))
        .map(|chunk| {
            let cells: Vec<String> = chunk
                .iter()
                .map(|v| common::float_fmt::fmt_num(*v as f64))
                .collect();
            format!("[{}]", cells.join(","))
        })
        .collect();
    Some(format!("[{}]", groups.join(",")))
}

/// `SparseType` rows as `[i:v,i:v]` (`reshape_sparse`: six decimals for a
/// floating element, the plain number otherwise) or `[i,i]` for a bit vector.
fn sparse_text(column: &BlockColumn, slot: [u8; 16], heap: &[u8]) -> Option<String> {
    let TypeInfo::Sparse {
        data_type: value_type,
        index_type,
        ..
    } = &column.data_type.type_info
    else {
        return None;
    };
    let nnz = i64::from_le_bytes(slot[..8].try_into().ok()?) as usize;
    let offset = u64::from_le_bytes(slot[8..].try_into().ok()?) as usize;
    let index_width = element_width(*index_type)?;
    let value_width = element_width(*value_type).unwrap_or(0);
    let index_bytes = heap.get(offset..offset + nnz * index_width)?;
    let value_bytes = if *value_type == EmbeddingDataType::Bit {
        &[][..]
    } else {
        heap.get(offset + nnz * index_width..offset + nnz * index_width + nnz * value_width)?
    };
    let mut cells = Vec::with_capacity(nnz);
    for i in 0..nnz {
        let index = read_integer(&index_bytes[i * index_width..], *index_type)?;
        if *value_type == EmbeddingDataType::Bit {
            cells.push(index.to_string());
        } else {
            let raw = &value_bytes[i * value_width..];
            let value = read_float(raw, *value_type)?;
            if matches!(
                value_type,
                EmbeddingDataType::Float | EmbeddingDataType::Double
            ) {
                cells.push(format!("{index}:{value:.6}"));
            } else {
                cells.push(format!("{index}:{}", common::float_fmt::fmt_num(value)));
            }
        }
    }
    Some(format!("[{}]", cells.join(",")))
}

fn read_integer(raw: &[u8], kind: EmbeddingDataType) -> Option<i64> {
    Some(match kind {
        EmbeddingDataType::Int8 => *raw.first()? as i8 as i64,
        EmbeddingDataType::UInt8 => *raw.first()? as i64,
        EmbeddingDataType::Int16 => i16::from_le_bytes(raw.get(..2)?.try_into().ok()?) as i64,
        EmbeddingDataType::Int32 => i32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as i64,
        EmbeddingDataType::Int64 => i64::from_le_bytes(raw.get(..8)?.try_into().ok()?),
        _ => return None,
    })
}

fn read_float(raw: &[u8], kind: EmbeddingDataType) -> Option<f64> {
    Some(match kind {
        EmbeddingDataType::Float => f32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as f64,
        EmbeddingDataType::Double => f64::from_le_bytes(raw.get(..8)?.try_into().ok()?),
        EmbeddingDataType::Float16 => {
            common::fp16::f16_bits_to_f32(u16::from_le_bytes(raw.get(..2)?.try_into().ok()?)) as f64
        }
        EmbeddingDataType::BFloat16 => {
            common::fp16::bf16_bits_to_f32(u16::from_le_bytes(raw.get(..2)?.try_into().ok()?))
                as f64
        }
        other => read_integer(raw, other)? as f64,
    })
}

/// Rebuilds a float vector from the reference's raw element bytes.
fn decode_embedding(raw: &[u8], type_info: &TypeInfo) -> Option<Vec<f32>> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = type_info
    else {
        return None;
    };
    let dim = *dimension as usize;
    match element_type {
        EmbeddingDataType::Bit => Some(decode_bit_embedding(raw, dim)),
        EmbeddingDataType::Float => Some(decode_float32_embedding(raw, dim)),
        EmbeddingDataType::Double => Some(decode_float64_embedding(raw, dim)),
        EmbeddingDataType::Float16 | EmbeddingDataType::BFloat16 => {
            Some(decode_half_embedding(raw, *element_type))
        }
        EmbeddingDataType::Int8
        | EmbeddingDataType::UInt8
        | EmbeddingDataType::Int16
        | EmbeddingDataType::Int32
        | EmbeddingDataType::Int64 => decode_int_embedding(raw, *element_type),
        EmbeddingDataType::Invalid => None,
    }
}

fn decode_bit_embedding(raw: &[u8], dim: usize) -> Vec<f32> {
    (0..dim)
        .map(|i| (raw[i / 8] >> (i % 8) & 1) as f32)
        .collect()
}

fn decode_float32_embedding(raw: &[u8], dim: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dim);
    for chunk in raw.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(*chunk));
    }
    out
}

fn decode_float64_embedding(raw: &[u8], dim: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dim);
    for chunk in raw.as_chunks::<8>().0 {
        out.push(f64::from_le_bytes(*chunk) as f32);
    }
    out
}

fn decode_half_embedding(raw: &[u8], element_type: EmbeddingDataType) -> Vec<f32> {
    let mut out = Vec::new();
    for chunk in raw.as_chunks::<2>().0 {
        let bits = u16::from_le_bytes(*chunk);
        out.push(if element_type == EmbeddingDataType::Float16 {
            common::fp16::f16_bits_to_f32(bits)
        } else {
            common::fp16::bf16_bits_to_f32(bits)
        });
    }
    out
}

fn decode_int_embedding(raw: &[u8], element_type: EmbeddingDataType) -> Option<Vec<f32>> {
    let width = element_width(element_type)?;
    let mut out = Vec::new();
    for chunk in raw.chunks_exact(width) {
        let value = decode_int_element(chunk, element_type)?;
        out.push(value);
    }
    Some(out)
}

fn decode_int_element(chunk: &[u8], element_type: EmbeddingDataType) -> Option<f32> {
    Some(match element_type {
        EmbeddingDataType::Int8 => *chunk.first()? as i8 as f32,
        EmbeddingDataType::UInt8 => *chunk.first()? as f32,
        EmbeddingDataType::Int16 => i16::from_le_bytes(chunk.get(..2)?.try_into().ok()?) as f32,
        EmbeddingDataType::Int32 => i32::from_le_bytes(chunk.get(..4)?.try_into().ok()?) as f32,
        EmbeddingDataType::Int64 => i64::from_le_bytes(chunk.get(..8)?.try_into().ok()?) as f32,
        _ => return None,
    })
}

#[cfg(test)]
#[path = "block_tests_ut.rs"]
mod tests;
