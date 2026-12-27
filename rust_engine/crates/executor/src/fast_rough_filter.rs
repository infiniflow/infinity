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

//! C++ `FastRoughFilter` (`src/storage/fast_rough_filter/`): the per-segment and
//! per-block prefilter the reference builds when a segment is sealed
//! (`BuildFastRoughFilterTask::ExecuteOnNewSealedSegment`, called from
//! `NewTxn::Import` / `NewTxn::Compact`).
//!
//! The record has two halves:
//!
//! ```text
//! [u32 total][u64 build_time]
//!   [u32 probabilistic_total][u32 column_count]{ per column: u8 exists, u8 built }
//!   [u32 minmax_total][u32 column_count]{ per column: u8 variant_id, min, max }
//! ```
//!
//! The probabilistic (binary-fuse) half is only built for a column whose
//! `ColumnDef::build_bloom_filter_` is set, and in the reference that never
//! happens: `CREATE TABLE … PROPERTIES (bloom_filter_columns = '…')` sets the
//! flag on the in-memory `ColumnDef` (`logical_planner_impl.cpp:690`) but
//! `ColumnDef::ToJson` (`column_def.cpp:229`) does not record it, so the
//! transaction that seals a segment - which reads the column defs back from
//! `tbl|col|…` - sees `false` and `BuildOnlyBloomFilter` never runs. Measured on
//! the reference: a `BOOLEAN` column declared with the property still
//! serializes `1, 0` (100 rows, `seg|1|1|0|fast_rough_filter`, twice over two
//! imports). Every column therefore serializes as `1, 0` — the filter object
//! exists, nothing is built into it — and the min/max half is built for every
//! column whose type supports it.
//!
//! The flag does survive in the WAL's `CreateTableV2`
//! (`ColumnDef::WriteAdv`), which is where the port writes it too.
//!
//! `build_time` is the segment's **begin** ts, i.e. the commit ts of the
//! transaction that created it minus one (`segment_meta->begin_ts()`).

use expression::Value;

/// `InnerMinMaxDataFilterVariant`: the index of each alternative in
/// `std::variant<monostate, TinyIntT, SmallIntT, IntegerT, BigIntT, HugeIntT,
/// DateT, TimeT, DateTimeT, TimestampT, VarcharT, FloatT, DoubleT>`
/// (`filter_value_type_classification.cppm:72`).
mod variant {
    pub const MONOSTATE: u8 = 0;
    pub const TINY_INT: u8 = 1;
    pub const SMALL_INT: u8 = 2;
    pub const INTEGER: u8 = 3;
    pub const BIG_INT: u8 = 4;
    pub const HUGE_INT: u8 = 5;
    pub const DATE: u8 = 6;
    pub const TIME: u8 = 7;
    pub const DATE_TIME: u8 = 8;
    pub const TIMESTAMP: u8 = 9;
    pub const VARCHAR: u8 = 10;
    pub const FLOAT: u8 = 11;
    pub const DOUBLE: u8 = 12;
}

/// `InnerMinMaxDataFilterVarcharType::INNER_STORED_LENGTH`.
const VARCHAR_STORED: usize = 16;

/// The variant id a column's declared type maps to, or `None` when the type
/// contributes no min/max filter (bool and decimal only get a bloom filter;
/// vector/sparse/tensor get neither).
fn variant_of(type_text: &str) -> Option<u8> {
    let t = type_text.trim().to_ascii_uppercase();
    let head = t.split(['(', ',']).next().unwrap_or("").trim();
    Some(match head {
        "TINYINT" => variant::TINY_INT,
        "SMALLINT" => variant::SMALL_INT,
        "INTEGER" | "INT" => variant::INTEGER,
        "BIGINT" => variant::BIG_INT,
        "HUGEINT" => variant::HUGE_INT,
        "DATE" => variant::DATE,
        "TIME" => variant::TIME,
        "DATETIME" => variant::DATE_TIME,
        "TIMESTAMP" => variant::TIMESTAMP,
        "VARCHAR" | "JSON" => variant::VARCHAR,
        "FLOAT" | "FLOAT32" => variant::FLOAT,
        "DOUBLE" | "FLOAT64" => variant::DOUBLE,
        _ => return None,
    })
}

/// One column's `InnerMinMaxDataFilterVarcharType`: 16 stored bytes plus the
/// length they were truncated to.
#[derive(Clone, Copy)]
struct Text {
    bytes: [u8; VARCHAR_STORED],
    len: u8,
}

impl Text {
    /// `InnerMinMaxDataFilterVarcharType::lowest()` — an empty string over a
    /// zeroed buffer.
    fn lowest() -> Self {
        Text {
            bytes: [0; VARCHAR_STORED],
            len: 0,
        }
    }

    /// `InnerMinMaxDataFilterVarcharType::max()` — a full-length string of
    /// `char` 127 over a 0x7f-filled buffer.
    fn highest() -> Self {
        Text {
            bytes: [0x7f; VARCHAR_STORED],
            len: VARCHAR_STORED as u8,
        }
    }

    /// `SetToTruncate`: copy at most 16 bytes, keep the rest of the buffer.
    fn truncate(mut self, input: &[u8]) -> Self {
        let len = input.len().min(VARCHAR_STORED);
        self.bytes[..len].copy_from_slice(&input[..len]);
        self.len = len as u8;
        self
    }

    fn view(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// A column's min and max in the prefilter's representation.
#[derive(Clone, Copy)]
enum Bound {
    /// TinyInt … BigInt.
    Integral(i64),
    /// Float / Double, widened for comparison.
    Real(f64),
    /// Date / Time: the ordered day or second count.
    Day(i32),
    /// DateTime / Timestamp: `(date, time)`.
    Stamp(i32, i32),
    Text(Text),
}

fn bound_of(variant: u8, value: &Value) -> Option<Bound> {
    match variant {
        variant::TINY_INT
        | variant::SMALL_INT
        | variant::INTEGER
        | variant::BIG_INT
        | variant::HUGE_INT => Some(Bound::Integral(integer_value_of(value)?)),
        variant::FLOAT | variant::DOUBLE => Some(Bound::Real(real_value_of(value)?)),
        variant::DATE | variant::TIME => day_bound(variant, value),
        variant::DATE_TIME | variant::TIMESTAMP => stamp_bound(variant, value),
        variant::VARCHAR => Some(Bound::Text(Text::lowest().truncate(&text_bytes(value)))),
        _ => None,
    }
}

fn integer_value_of(value: &Value) -> Option<i64> {
    match value {
        Value::Int(i) => Some(*i),
        Value::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub(crate) fn real_value_of(value: &Value) -> Option<f64> {
    match value {
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        Value::Str(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Str(s) => s.clone(),
        other => other.to_slt_string(),
    }
}

fn day_bound(variant: u8, value: &Value) -> Option<Bound> {
    let text = value_text(value);
    // `DateT` / `TimeT` hold the ordered day / second count; the
    // storage layer already renders the text form, so the count comes
    // from the same conversion the block writer uses.
    Some(Bound::Day(ordinal_of(variant, &text)?))
}

fn stamp_bound(_variant: u8, value: &Value) -> Option<Bound> {
    let text = value_text(value);
    Some(Bound::Stamp(
        ordinal_of(variant::DATE, &text)?,
        ordinal_of(variant::TIME, &text)?,
    ))
}

/// The raw bytes of a string value, for the comparisons `SetToTruncate`'s
/// callers make: they compare the **full** input string against the stored
/// (truncated) view.
/// The bytes of a cell, borrowed when it is already text.
///
/// A VARCHAR column's bound update only compares and truncates, so copying the
/// string per cell was pure waste - and it is the filter's innermost loop, run
/// once per cell of every block written.
fn text_bytes(value: &Value) -> std::borrow::Cow<'_, [u8]> {
    match value {
        Value::Str(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
        other => std::borrow::Cow::Owned(other.to_slt_string().into_bytes()),
    }
}

/// The ordered integer behind a `DATE`/`TIME` column's text.
fn ordinal_of(variant: u8, text: &str) -> Option<i32> {
    let text = text.trim();
    if variant == variant::TIME {
        let (h, m, s) = split_time(text)?;
        return Some(h as i32 * 3600 + m as i32 * 60 + s as i32);
    }
    let date = text.split([' ', 'T']).next().unwrap_or(text);
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: i32 = parts.next()?.parse().ok()?;
    let d: i32 = parts.next()?.parse().ok()?;
    Some(days_from_civil(y, m, d))
}

/// `days_from_civil` (Howard Hinnant): days since 1970-01-01.
fn days_from_civil(y: i32, m: i32, d: i32) -> i32 {
    common::datetime::days_from_civil(i64::from(y), i64::from(m), i64::from(d)) as i32
}

fn split_time(text: &str) -> Option<(u32, u32, u32)> {
    let time = text.split([' ', 'T']).nth(1).unwrap_or(text);
    let mut parts = time.split(':');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts
            .next()
            .unwrap_or("0")
            .split('.')
            .next()?
            .parse()
            .ok()?,
    ))
}

/// `<` for two bounds of one variant (`InnerMinMaxDataFilterT`'s comparison;
/// text compares the truncated views, as `GetStringView()` does).
fn less(variant: u8, a: &Bound, b: &Bound) -> bool {
    match (variant, a, b) {
        (_, Bound::Integral(x), Bound::Integral(y)) => x < y,
        (_, Bound::Real(x), Bound::Real(y)) => x < y,
        (_, Bound::Day(x), Bound::Day(y)) => x < y,
        (_, Bound::Stamp(x0, x1), Bound::Stamp(y0, y1)) => (x0, x1) < (y0, y1),
        (_, Bound::Text(x), Bound::Text(y)) => x.view() < y.view(),
        _ => false,
    }
}

/// Reads one bound of `variant` from `bytes` at `at`.
fn decode_bound(variant: u8, bytes: &[u8], at: &mut usize) -> Option<Bound> {
    match variant {
        variant::TINY_INT
        | variant::SMALL_INT
        | variant::INTEGER
        | variant::BIG_INT
        | variant::HUGE_INT => decode_integral_bound(variant, bytes, at),
        variant::FLOAT | variant::DOUBLE => decode_real_bound(variant, bytes, at),
        variant::DATE | variant::TIME | variant::DATE_TIME | variant::TIMESTAMP => {
            decode_temporal_bound(variant, bytes, at)
        }
        variant::VARCHAR => decode_text_bound(bytes, at),
        _ => None,
    }
}

fn read_filter_u32(bytes: &[u8], at: &mut usize) -> Option<usize> {
    Some(u32::from_le_bytes(take_bound_bytes(bytes, at, 4)?.try_into().ok()?) as usize)
}

fn take_bound_bytes<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
    let out = bytes.get(*at..*at + n)?;
    *at += n;
    Some(out)
}

fn read_u8_bound(bytes: &[u8], at: &mut usize) -> Option<u8> {
    take_bound_bytes(bytes, at, 1)?.first().copied()
}

fn read_i16_bound(bytes: &[u8], at: &mut usize) -> Option<i16> {
    Some(i16::from_le_bytes(
        take_bound_bytes(bytes, at, 2)?.try_into().ok()?,
    ))
}

fn read_i32_bound(bytes: &[u8], at: &mut usize) -> Option<i32> {
    Some(i32::from_le_bytes(
        take_bound_bytes(bytes, at, 4)?.try_into().ok()?,
    ))
}

fn read_i64_bound(bytes: &[u8], at: &mut usize) -> Option<i64> {
    Some(i64::from_le_bytes(
        take_bound_bytes(bytes, at, 8)?.try_into().ok()?,
    ))
}

fn read_f32_bound(bytes: &[u8], at: &mut usize) -> Option<f32> {
    Some(f32::from_le_bytes(
        take_bound_bytes(bytes, at, 4)?.try_into().ok()?,
    ))
}

fn read_f64_bound(bytes: &[u8], at: &mut usize) -> Option<f64> {
    Some(f64::from_le_bytes(
        take_bound_bytes(bytes, at, 8)?.try_into().ok()?,
    ))
}

fn decode_huge_int_bound(bytes: &[u8], at: &mut usize) -> Option<i64> {
    let upper = read_i64_bound(bytes, at)?;
    let lower = read_i64_bound(bytes, at)?;
    // The min/max half only ever stores a sign-extended i64 (see
    // `encode`), so the lower half carries the value.
    let _ = upper;
    Some(lower)
}

fn decode_integral_bound(variant: u8, bytes: &[u8], at: &mut usize) -> Option<Bound> {
    let value = match variant {
        variant::TINY_INT => i64::from(read_u8_bound(bytes, at)? as i8),
        variant::SMALL_INT => i64::from(read_i16_bound(bytes, at)?),
        variant::INTEGER => i64::from(read_i32_bound(bytes, at)?),
        variant::BIG_INT => read_i64_bound(bytes, at)?,
        variant::HUGE_INT => decode_huge_int_bound(bytes, at)?,
        _ => return None,
    };
    Some(Bound::Integral(value))
}

fn decode_real_bound(variant: u8, bytes: &[u8], at: &mut usize) -> Option<Bound> {
    let value = match variant {
        variant::FLOAT => f64::from(read_f32_bound(bytes, at)?),
        variant::DOUBLE => read_f64_bound(bytes, at)?,
        _ => return None,
    };
    Some(Bound::Real(value))
}

fn decode_temporal_bound(variant: u8, bytes: &[u8], at: &mut usize) -> Option<Bound> {
    match variant {
        variant::DATE | variant::TIME => Some(Bound::Day(read_i32_bound(bytes, at)?)),
        variant::DATE_TIME | variant::TIMESTAMP => Some(Bound::Stamp(
            read_i32_bound(bytes, at)?,
            read_i32_bound(bytes, at)?,
        )),
        _ => None,
    }
}

fn decode_text_bound(bytes: &[u8], at: &mut usize) -> Option<Bound> {
    let mut text = Text::lowest();
    text.bytes
        .copy_from_slice(take_bound_bytes(bytes, at, VARCHAR_STORED)?);
    text.len = read_u8_bound(bytes, at)?;
    Some(Bound::Text(text))
}

fn encode(variant: u8, bound: &Bound, out: &mut Vec<u8>) {
    match bound {
        Bound::Integral(v) => match variant {
            variant::TINY_INT => out.push(*v as u8),
            variant::SMALL_INT => out.extend_from_slice(&(*v as i16).to_le_bytes()),
            variant::INTEGER => out.extend_from_slice(&(*v as i32).to_le_bytes()),
            variant::BIG_INT => out.extend_from_slice(&v.to_le_bytes()),
            // `HugeIntT`: (upper, lower), each an i64.
            variant::HUGE_INT => {
                out.extend_from_slice(&0i64.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            _ => {}
        },
        Bound::Real(v) => {
            if variant == variant::FLOAT {
                out.extend_from_slice(&(*v as f32).to_le_bytes());
            } else {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Bound::Day(v) => out.extend_from_slice(&v.to_le_bytes()),
        Bound::Stamp(d, t) => {
            out.extend_from_slice(&d.to_le_bytes());
            out.extend_from_slice(&t.to_le_bytes());
        }
        Bound::Text(text) => {
            out.extend_from_slice(&text.bytes);
            out.push(text.len);
        }
    }
}

/// The "no values" sentinels: `numeric_limits<InnerValueType>::max()` for the
/// min and `lowest()` for the max, exactly as the reference starts them.
fn initial(variant: u8) -> (Bound, Bound) {
    match variant {
        variant::TINY_INT => (
            Bound::Integral(i8::MAX as i64),
            Bound::Integral(i8::MIN as i64),
        ),
        variant::SMALL_INT => (
            Bound::Integral(i16::MAX as i64),
            Bound::Integral(i16::MIN as i64),
        ),
        variant::INTEGER => (
            Bound::Integral(i32::MAX as i64),
            Bound::Integral(i32::MIN as i64),
        ),
        variant::BIG_INT | variant::HUGE_INT => {
            (Bound::Integral(i64::MAX), Bound::Integral(i64::MIN))
        }
        variant::DATE | variant::TIME => (Bound::Day(i32::MAX), Bound::Day(i32::MIN)),
        variant::DATE_TIME | variant::TIMESTAMP => (
            Bound::Stamp(i32::MAX, i32::MAX),
            Bound::Stamp(i32::MIN, i32::MIN),
        ),
        variant::FLOAT => (Bound::Real(f32::MAX as f64), Bound::Real(f32::MIN as f64)),
        variant::DOUBLE => (Bound::Real(f64::MAX), Bound::Real(f64::MIN)),
        _ => (Bound::Text(Text::highest()), Bound::Text(Text::lowest())),
    }
}

/// The prefilter of one segment or block: per column, its variant and the
/// running min/max.
///
/// Built incrementally so a segment's filter does not hold its rows: the block
/// loop adds each block and merges it into the segment's.
#[derive(Clone)]
pub struct Filters {
    columns: Vec<Option<(u8, Bound, Bound)>>,
    types: usize,
}

impl Filters {
    pub fn new(types: &[String]) -> Self {
        Filters {
            columns: types
                .iter()
                .map(|t| {
                    variant_of(t).map(|v| {
                        let (min, max) = initial(v);
                        (v, min, max)
                    })
                })
                .collect(),
            types: types.len(),
        }
    }

    /// True when no column of this filter tracks a value.
    ///
    /// A table whose columns are all `EMBEDDING`/`TENSOR`/`BIT` has nothing for
    /// the filter to bound (`variant_of` answers `None` for each), so a caller
    /// that would otherwise decode rows only to feed `add_row` can skip it.
    pub fn tracks_nothing(&self) -> bool {
        self.columns.iter().all(|c| c.is_none())
    }

    /// Whether `column` is one this filter bounds.
    pub fn tracks(&self, column: usize) -> bool {
        self.columns.get(column).is_some_and(|c| c.is_some())
    }

    pub fn add_row(&mut self, cells: &[Value]) {
        for (column, slot) in self.columns.iter_mut().enumerate() {
            let Some((variant, min, max)) = slot else {
                continue;
            };
            let Some(value) = cells.get(column) else {
                continue;
            };
            if matches!(value, Value::Null) {
                continue;
            }
            if *variant == variant::VARCHAR {
                // `UpdateMin(InnerMinMaxDataFilterVarcharType&, const std::string&)`:
                // the comparison uses the whole string, the store truncates the
                // struct that is already there - so its unused bytes keep the
                // sentinel filler (0x7f for the min, 0x00 for the max).
                let text = text_bytes(value);
                if let Bound::Text(current) = *min {
                    if text.as_ref() < current.view() {
                        *min = Bound::Text(current.truncate(&text));
                    }
                }
                if let Bound::Text(current) = *max {
                    if text.as_ref() > current.view() {
                        *max = Bound::Text(current.truncate(&text));
                    }
                }
                continue;
            }
            let Some(bound) = bound_of(*variant, value) else {
                continue;
            };
            if less(*variant, &bound, min) {
                *min = bound;
            }
            if less(*variant, max, &bound) {
                *max = bound;
            }
        }
    }

    /// Folds another filter's min/max into this one (`UpdateMin`/`UpdateMax`
    /// over the block values, as the reference merges block min/max into the
    /// segment's).
    pub fn merge(&mut self, other: &Filters) {
        for (column, slot) in self.columns.iter_mut().enumerate() {
            let Some((variant, min, max)) = slot else {
                continue;
            };
            let Some((_, other_min, other_max)) =
                other.columns.get(column).and_then(|c| c.as_ref())
            else {
                continue;
            };
            if less(*variant, other_min, min) {
                *min = *other_min;
            }
            if less(*variant, max, other_max) {
                *max = *other_max;
            }
        }
    }

    /// Parses a `seg|…|fast_rough_filter` / `blk|…|fast_rough_filter` record.
    ///
    /// Returns `None` for a record this reader does not understand (a different
    /// layout), which the caller treats as "cannot prune".
    pub fn decode(bytes: &[u8]) -> Option<Filters> {
        let mut at = 0usize;
        let total = read_filter_u32(bytes, &mut at)?;
        if total != bytes.len() {
            return None;
        }
        take_bound_bytes(bytes, &mut at, 8)?; // build_time
                                              // Both halves' size fields include themselves: `probabilistic` spans
                                              // `[size(4)][count(4)][2 * column_count]`.
        let probabilistic = read_filter_u32(bytes, &mut at)?;
        let probabilistic_at = at - 4;
        let columns = read_filter_u32(bytes, &mut at)?;
        let minmax_at = probabilistic_at + probabilistic;
        at = minmax_at;
        let minmax = read_filter_u32(bytes, &mut at)?;
        let minmax_columns = read_filter_u32(bytes, &mut at)?;
        if minmax_columns != columns || minmax_at + minmax > bytes.len() {
            return None;
        }
        let mut out = Vec::with_capacity(columns);
        for _ in 0..columns {
            let variant = *take_bound_bytes(bytes, &mut at, 1)?.first()?;
            if variant == variant::MONOSTATE {
                out.push(None);
                continue;
            }
            let min = decode_bound(variant, bytes, &mut at)?;
            let max = decode_bound(variant, bytes, &mut at)?;
            out.push(Some((variant, min, max)));
        }
        Some(Filters {
            columns: out,
            types: columns,
        })
    }

    /// Whether a row matching `cond` can exist in the block this filter
    /// describes. Conservative: `true` whenever the answer is not provable.
    ///
    /// C++ `FastRoughFilter::MayContain` consults the bloom half for equality
    /// and the min/max half for ranges; the bloom half is only built for a
    /// column that declared `bloom_filter`, so equality falls back to min/max.
    pub fn may_contain(&self, column: usize, op: PruneOp, value: &Value) -> bool {
        let Some(Some((variant, min, max))) = self.columns.get(column) else {
            return true;
        };
        let Some(value) = bound_of(*variant, value) else {
            return true;
        };
        // An empty column keeps the sentinel pair (min > max); nothing is known.
        if less(*variant, max, min) {
            return true;
        }
        match op {
            PruneOp::Eq => !less(*variant, &value, min) && !less(*variant, max, &value),
            PruneOp::Lt => less(*variant, min, &value),
            PruneOp::Le => less(*variant, min, &value) || !less(*variant, &value, min),
            PruneOp::Gt => less(*variant, &value, max),
            PruneOp::Ge => less(*variant, &value, max) || !less(*variant, max, &value),
        }
    }

    /// Whether every `(column index, op, value)` can hold for some row of the
    /// block.
    pub fn may_contain_all(&self, conds: &[(usize, PruneOp, Value)]) -> bool {
        conds
            .iter()
            .all(|(column, op, value)| self.may_contain(*column, *op, value))
    }

    /// The record `seg|…|fast_rough_filter` / `blk|…|fast_rough_filter` holds.
    ///
    /// `build_time` is the segment's begin ts (the creating transaction's
    /// commit ts minus one).
    pub fn encode(&self, build_time: u64) -> Vec<u8> {
        let mut minmax: Vec<u8> = Vec::new();
        for slot in &self.columns {
            match slot {
                None => minmax.push(variant::MONOSTATE),
                Some((variant, min, max)) => {
                    minmax.push(*variant);
                    encode(*variant, min, &mut minmax);
                    encode(*variant, max, &mut minmax);
                }
            }
        }
        let column_count = self.types as u32;
        // Every column gets a filter object (the vector is sized to the column
        // count); `built = 0` because the reference never builds one (see the
        // module comment: the DDL flag does not survive into the sealing
        // transaction).
        let probabilistic_size = 8 + 2 * column_count as usize;
        let minmax_size = 8 + minmax.len();
        let total = 12 + probabilistic_size + minmax_size;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&build_time.to_le_bytes());
        out.extend_from_slice(&(probabilistic_size as u32).to_le_bytes());
        out.extend_from_slice(&column_count.to_le_bytes());
        for _ in 0..column_count {
            out.push(1); // the filter object exists
            out.push(0); // nothing was built into it
        }
        out.extend_from_slice(&(minmax_size as u32).to_le_bytes());
        out.extend_from_slice(&column_count.to_le_bytes());
        out.extend_from_slice(&minmax);
        out
    }
}

/// One comparison the scan can test against a block's min/max before reading
/// the block. Only conjunctions are pushed down; a disjunction is left to the
/// filter operator.
#[derive(Clone, Debug)]
pub struct PruneCond {
    /// The column's name (the record's columns follow the table schema).
    pub column: String,
    pub op: PruneOp,
    pub value: Value,
}

/// The comparison operators a min/max prefilter can answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PruneOp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

/// [`Filters`] over one set of rows (the tests' entry point).
#[cfg(test)]
pub fn build(types: &[String], rows: &[(usize, Vec<Value>)], build_time: u64) -> Vec<u8> {
    let mut filters = Filters::new(types);
    for (_, cells) in rows {
        filters.add_row(cells);
    }
    filters.encode(build_time)
}

#[cfg(test)]
#[path = "fast_rough_filter_tests_ut.rs"]
mod tests;
