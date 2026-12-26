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

//! Base column/logical types.
//!
//! Mirrors the subset of `src/common/types/logical_type.cppm` needed by the
//! storage kernel. Extended incrementally as milestones land.

use std::fmt;

/// Monotonic transaction timestamp (Infinity `TxnTimeStamp`).
pub type TxnTimeStamp = u64;

/// Global row identifier (0 == invalid, mirroring Infinity's `INVALID_ROWID`).
pub type RowID = u64;

/// Invalid row id sentinel.
pub const INVALID_ROWID: RowID = u64::MAX;

/// C++: `DateT` (`src/parser/type/datetime/date_type.h`): days since
/// 1970-01-01.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateT {
    pub value: i32,
}

impl DateT {
    pub fn new(value: i32) -> Self {
        Self { value }
    }
}

/// C++ `DateTOld` (`using DateTOld = DateType`): the legacy `DateType`, also a
/// single `i32` day count. The reference asserts both representations have the
/// same size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTOld {
    pub value: i32,
}

impl DateTOld {
    pub fn new(value: i32) -> Self {
        Self { value }
    }
}

/// C++: `TimeT` (`src/parser/type/datetime/time_type.h:79`): **seconds** since
/// midnight, in `0..=86399`. `DateTimeT::GetEpochTime()` adds it to
/// `date * 86400`, which only holds if the unit is a second — the earlier note
/// here said microseconds, which would have made every temporal secondary key
/// 10^6 times too large.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimeT {
    pub value: i32,
}

impl TimeT {
    pub fn new(value: i32) -> Self {
        Self { value }
    }
}

/// Byte width of one embedding element for the codec's element code.
pub fn embedding_element_width(element_type: i32) -> usize {
    match element_type {
        0 => 1,
        1 | 2 => 1,
        3 | 8 | 9 => 2,
        4 | 6 => 4,
        5 | 7 => 8,
        _ => 4,
    }
}

/// Byte width of one embedding/tensor row; bit elements pack `dimension / 8`.
pub fn embedding_row_size(element_code: i32, dimension: usize) -> usize {
    if element_code == 0 {
        dimension.div_ceil(8)
    } else {
        dimension * embedding_element_width(element_code)
    }
}

/// Parses the `HH:MM` prefix and seconds of a `HH:MM:SS` time, optionally
/// allowing a fractional suffix after the seconds field.
pub fn parse_hms_components(text: &str, allow_fraction: bool) -> Option<(i32, i32, i32)> {
    let mut parts = text.trim().split(':');
    let hour: i32 = parts.next()?.trim().parse().ok()?;
    let minute: i32 = parts.next()?.trim().parse().ok()?;
    let seconds_text = parts.next()?.trim();
    let second: i32 = if allow_fraction {
        seconds_text.split('.').next()?.parse().ok()?
    } else {
        seconds_text.parse().ok()?
    };
    Some((hour, minute, second))
}

/// C++: `DateTimeT`: a date and a time of day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTimeT {
    pub date: i32,
    pub time: i32,
}

impl DateTimeT {
    pub fn new(date: i32, time: i32) -> Self {
        Self { date, time }
    }
}

/// C++: `TimestampT`: a date and a time of day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimestampT {
    pub date: i32,
    pub time: i32,
}

impl TimestampT {
    pub fn new(date: i32, time: i32) -> Self {
        Self { date, time }
    }
}

/// C++ `TimeUnit` (`src/parser/type/datetime/interval_type.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimeUnit {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    #[default]
    Invalid,
}

/// C++: `IntervalT` (`src/parser/type/datetime/interval_type.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct IntervalT {
    pub value: i32,
    pub unit: TimeUnit,
}

impl IntervalT {
    /// C++ `IntervalType(int32_t)`: the unit stays `kInvalidUnit`.
    pub fn new(value: i32) -> Self {
        Self {
            value,
            unit: TimeUnit::Invalid,
        }
    }

    pub fn with_unit(value: i32, unit: TimeUnit) -> Self {
        Self { value, unit }
    }

    pub fn reset(&mut self) {
        self.value = 0;
        self.unit = TimeUnit::Invalid;
    }
}

/// C++: `DecimalT` (`src/parser/type/decimal_type.h`): a scaled integer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecimalT {
    pub value: i128,
    pub scale: u32,
}

impl DecimalT {
    pub fn new(value: i128, scale: u32) -> Self {
        Self { value, scale }
    }
}

/// C++: `HugeIntT`: a 128-bit signed integer as two 64-bit halves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct HugeIntT {
    pub upper: i64,
    pub lower: i64,
}

impl HugeIntT {
    pub fn new(upper: i64, lower: i64) -> Self {
        Self { upper, lower }
    }

    /// Two's-complement 128-bit value (matching C++ `HugeIntT` layout).
    pub fn to_i128(self) -> i128 {
        ((self.upper as i128) << 64) | (self.lower as u64 as i128)
    }

    pub fn from_i128(value: i128) -> Self {
        Self {
            upper: (value >> 64) as i64,
            lower: value as i64,
        }
    }
}

/// C++: `UuidT` (`src/parser/type/complex/uuid_type.h`): 16 raw bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct UuidT(pub [u8; UuidT::LENGTH]);

impl UuidT {
    pub const LENGTH: usize = 16;

    pub const fn new() -> Self {
        Self([0; Self::LENGTH])
    }

    pub fn set(&mut self, input: &[u8; Self::LENGTH]) {
        self.0 = *input;
    }

    pub fn reset(&mut self) {
        self.0 = [0; Self::LENGTH];
    }

    /// The C++ `ToString()` keeps the trailing NULs; `EXPECT_STREQ` therefore
    /// compares up to the first NUL.
    pub fn to_string_value(&self) -> String {
        let end = self.0.iter().position(|b| *b == 0).unwrap_or(Self::LENGTH);
        String::from_utf8_lossy(&self.0[..end]).into_owned()
    }
}

/// C++: `MixedValueType` (`src/parser/type/base_mixed_type.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MixedValueType {
    #[default]
    Invalid,
    Integer,
    Float,
    ShortStr,
    LongStr,
    Tuple,
    Array,
    Null,
    Missing,
    Dummy,
}

impl MixedValueType {
    /// C++: `BaseMixedType::GetTypeName`.
    pub fn type_name(self) -> &'static str {
        match self {
            Self::Invalid => "Invalid",
            Self::Integer => "Integer",
            Self::Float => "Float",
            Self::ShortStr => "Short String",
            Self::LongStr => "Long String",
            Self::Tuple => "Tuple",
            Self::Array => "Array",
            Self::Null => "Null",
            Self::Missing => "Missing",
            Self::Dummy => "Dummy",
        }
    }
}

/// The payload of a [`MixedT`] value.
///
/// C++: the `MixedType` union (`src/parser/type/mixed_type.h`). The reference's
/// short/long string split mirrors its inline header (14 bytes); the payload is
/// otherwise an owned value, so Rust's move semantics replace the reference's
/// moved-from `kInvalid` state.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum MixedValue {
    #[default]
    Invalid,
    Integer(i64),
    Float(f64),
    ShortStr(String),
    LongStr(String),
    /// C++ `TupleMixedType`: a fixed number of named slots.
    Tuple {
        count: usize,
        entries: Vec<(String, MixedT)>,
    },
    /// C++ `ArrayMixedType`: a fixed number of positional slots.
    Array {
        count: usize,
        entries: Vec<Option<MixedT>>,
    },
    Null,
    Missing,
    Dummy,
}

/// C++: `MixedT` (`src/parser/type/mixed_type.h`) — a heterogeneous value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MixedT {
    pub value: MixedValue,
}

/// C++ `ShortStrMixedType`'s inline capacity.
pub const MIXED_SHORT_STR_MAX: usize = 14;

macro_rules! mixed_scalar_getter {
    ($name:ident, $variant:ident, $ty:ty) => {
        pub fn $name(&self) -> Option<$ty> {
            match self.value {
                MixedValue::$variant(v) => Some(v),
                _ => None,
            }
        }
    };
}

impl MixedT {
    /// The textual constructor used by the column/block mirror.
    pub fn new(value: impl Into<String>) -> Self {
        Self::make_string(&value.into())
    }

    pub fn make_integer(value: i64) -> Self {
        Self {
            value: MixedValue::Integer(value),
        }
    }

    pub fn make_float(value: f64) -> Self {
        Self {
            value: MixedValue::Float(value),
        }
    }

    /// C++ `MixedType::MakeString`: up to 14 bytes stay inline (`kShortStr`).
    pub fn make_string(value: &str) -> Self {
        let value = value.to_string();
        Self {
            value: if value.len() <= MIXED_SHORT_STR_MAX {
                MixedValue::ShortStr(value)
            } else {
                MixedValue::LongStr(value)
            },
        }
    }

    pub fn make_tuple(values: Vec<MixedT>) -> Self {
        let count = values.len();
        let entries = values
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("key{i}"), v))
            .collect();
        Self {
            value: MixedValue::Tuple { count, entries },
        }
    }

    /// C++ `MixedType::MakeTuple(count)`: a tuple with `count` empty slots. A
    /// zero count is a parser error in the reference.
    pub fn make_tuple_with_count(count: usize) -> crate::Result<Self> {
        if count == 0 {
            return Err(crate::Error::Invalid(
                "mixed tuple capacity must be positive".to_string(),
            ));
        }
        Ok(Self {
            value: MixedValue::Tuple {
                count,
                entries: Vec::new(),
            },
        })
    }

    pub fn make_array(values: Vec<MixedT>) -> Self {
        let count = values.len();
        Self {
            value: MixedValue::Array {
                count,
                entries: values.into_iter().map(Some).collect(),
            },
        }
    }

    /// C++ `MixedType::MakeArray(count)`.
    pub fn make_array_with_count(count: usize) -> crate::Result<Self> {
        if count == 0 {
            return Err(crate::Error::Invalid(
                "mixed array capacity must be positive".to_string(),
            ));
        }
        Ok(Self {
            value: MixedValue::Array {
                count,
                entries: (0..count).map(|_| None).collect(),
            },
        })
    }

    /// C++ `Insert<Type>IntoTuple`: the key must be new and a slot must remain.
    pub fn insert_into_tuple(&mut self, key: &str, value: MixedT) -> crate::Result<()> {
        let MixedValue::Tuple { count, entries } = &mut self.value else {
            return Err(crate::Error::Invalid(
                "value is not a mixed tuple".to_string(),
            ));
        };
        if entries.iter().any(|(k, _)| k == key) {
            return Err(crate::Error::Invalid(format!(
                "mixed tuple key '{key}' already exists"
            )));
        }
        if entries.len() >= *count {
            return Err(crate::Error::Invalid("mixed tuple is full".to_string()));
        }
        entries.push((key.to_string(), value));
        Ok(())
    }

    /// C++ `CopyIntoTuple`: copies a value into a new slot.
    pub fn copy_into_tuple(&mut self, key: &str, value: &MixedT) -> crate::Result<()> {
        self.insert_into_tuple(key, value.clone())
    }

    /// C++ `CopyIntoArray`.
    pub fn copy_into_array(&mut self, index: usize, value: &MixedT) -> crate::Result<()> {
        self.insert_into_array(index, value.clone())
    }

    /// C++ `GetFromTuple`.
    pub fn get_from_tuple(&self, key: &str) -> Option<&MixedT> {
        match &self.value {
            MixedValue::Tuple { entries, .. } => {
                entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }

    /// C++ `Insert<Type>IntoArray`.
    pub fn insert_into_array(&mut self, index: usize, value: MixedT) -> crate::Result<()> {
        let MixedValue::Array { count, entries } = &mut self.value else {
            return Err(crate::Error::Invalid(
                "value is not a mixed array".to_string(),
            ));
        };
        if index >= *count {
            return Err(crate::Error::Invalid(format!(
                "mixed array index {index} out of range {count}"
            )));
        }
        entries[index] = Some(value);
        Ok(())
    }

    /// C++ `InsertIntegerIntoTuple`.
    pub fn insert_integer_into_tuple(&mut self, key: &str, value: i64) -> crate::Result<()> {
        self.insert_into_tuple(key, Self::make_integer(value))
    }

    /// C++ `InsertFloatIntoTuple`.
    pub fn insert_float_into_tuple(&mut self, key: &str, value: f64) -> crate::Result<()> {
        self.insert_into_tuple(key, Self::make_float(value))
    }

    /// C++ `InsertStringIntoTuple`.
    pub fn insert_string_into_tuple(&mut self, key: &str, value: &str) -> crate::Result<()> {
        self.insert_into_tuple(key, Self::make_string(value))
    }

    /// C++ `InsertNullIntoTuple`.
    pub fn insert_null_into_tuple(&mut self, key: &str) -> crate::Result<()> {
        self.insert_into_tuple(key, Self::make_null())
    }

    /// C++ `InsertIntegerIntoArray`.
    pub fn insert_integer_into_array(&mut self, value: i64, index: usize) -> crate::Result<()> {
        self.insert_into_array(index, Self::make_integer(value))
    }

    /// C++ `InsertFloatIntoArray`.
    pub fn insert_float_into_array(&mut self, value: f64, index: usize) -> crate::Result<()> {
        self.insert_into_array(index, Self::make_float(value))
    }

    /// C++ `InsertStringIntoArray`.
    pub fn insert_string_into_array(&mut self, value: &str, index: usize) -> crate::Result<()> {
        self.insert_into_array(index, Self::make_string(value))
    }

    /// C++ `InsertNullIntoArray`.
    pub fn insert_null_into_array(&mut self, index: usize) -> crate::Result<()> {
        self.insert_into_array(index, Self::make_null())
    }

    /// C++ `GetByIndex`.
    pub fn get_by_index(&self, index: usize) -> Option<&MixedT> {
        match &self.value {
            MixedValue::Array { entries, .. } => entries.get(index)?.as_ref(),
            _ => None,
        }
    }

    /// The declared slot count of a tuple/array.
    pub fn slot_count(&self) -> Option<usize> {
        match &self.value {
            MixedValue::Tuple { count, .. } | MixedValue::Array { count, .. } => Some(*count),
            _ => None,
        }
    }

    fn with_value(value: MixedValue) -> Self {
        Self { value }
    }

    /// C++ `MixedType::MakeNull`.
    pub fn make_null() -> Self {
        Self::with_value(MixedValue::Null)
    }

    /// C++ `MixedType::MakeMiss`.
    pub fn make_missing() -> Self {
        Self::with_value(MixedValue::Missing)
    }

    /// C++ `NullValue<MixedT>()`: the value's type tag is `kNull`.
    pub fn null() -> Self {
        Self::make_null()
    }

    /// C++ `MixedType::Reset`: back to `kInvalid`.
    pub fn reset(&mut self) {
        self.value = MixedValue::Invalid;
    }

    /// C++ `MixedType::type`.
    pub fn value_type(&self) -> MixedValueType {
        match self.value {
            MixedValue::Invalid => MixedValueType::Invalid,
            MixedValue::Integer(_) => MixedValueType::Integer,
            MixedValue::Float(_) => MixedValueType::Float,
            MixedValue::ShortStr(_) => MixedValueType::ShortStr,
            MixedValue::LongStr(_) => MixedValueType::LongStr,
            MixedValue::Tuple { .. } => MixedValueType::Tuple,
            MixedValue::Array { .. } => MixedValueType::Array,
            MixedValue::Null => MixedValueType::Null,
            MixedValue::Missing => MixedValueType::Missing,
            MixedValue::Dummy => MixedValueType::Dummy,
        }
    }

    mixed_scalar_getter!(as_integer, Integer, i64);
    mixed_scalar_getter!(as_float, Float, f64);

    pub fn as_text(&self) -> Option<&str> {
        match &self.value {
            MixedValue::ShortStr(s) | MixedValue::LongStr(s) => Some(s),
            _ => None,
        }
    }

    /// The rendered form used by the block mirror.
    pub fn text(&self) -> String {
        match &self.value {
            MixedValue::Invalid => String::new(),
            MixedValue::Integer(v) => v.to_string(),
            MixedValue::Float(v) => v.to_string(),
            MixedValue::ShortStr(s) | MixedValue::LongStr(s) => s.clone(),
            MixedValue::Null => "null".to_string(),
            MixedValue::Missing => "missing".to_string(),
            MixedValue::Dummy => "dummy".to_string(),
            MixedValue::Tuple { entries, .. } => {
                let inner: Vec<String> = entries.iter().map(|(_, v)| v.text()).collect();
                format!("[{}]", inner.join(","))
            }
            MixedValue::Array { entries, .. } => {
                let inner: Vec<String> = entries
                    .iter()
                    .map(|v| v.as_ref().map(MixedT::text).unwrap_or_default())
                    .collect();
                format!("[{}]", inner.join(","))
            }
        }
    }

    /// Approximate heap bytes (used by the column-vector accounting).
    pub fn heap_len(&self) -> usize {
        match &self.value {
            MixedValue::ShortStr(s) | MixedValue::LongStr(s) => s.len(),
            MixedValue::Tuple { entries, .. } => entries
                .iter()
                .map(|(k, v)| k.len() + v.heap_len() + 24)
                .sum::<usize>(),
            MixedValue::Array { entries, .. } => {
                entries
                    .iter()
                    .flatten()
                    .map(MixedT::heap_len)
                    .sum::<usize>()
                    + entries.len() * 24
            }
            _ => 0,
        }
    }
}

/// Logical column type (subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicalType {
    Invalid,
    Boolean,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    HugeInt,
    Float,
    Double,
    Decimal,
    Varchar,
    /// A parsed JSON document (`LogicalType::kJson`).
    Json,
    Date,
    Time,
    DateTime,
    Timestamp,
    Interval,
    Uuid,
    Array,
    /// A nested tuple (the C++ `kTuple`).
    Tuple,
    Mixed,
    /// Embedded vector of `dim` f32 elements.
    Embedding(u32),
    /// Internal global row id.
    RowID,
    Null,
    /// Internal missing value used by heterogeneous columns.
    Missing,
}

impl LogicalType {
    /// C++ `LogicalType2Str` (`src/parser/type/logical_type.cpp`).
    pub fn type_name(&self) -> &'static str {
        if let Some(name) = logical_type_name_a(self) {
            return name;
        }
        logical_type_name_b(self)
    }

    /// C++ `DataType::TypeToString<T>()` for the scalar Rust types.
    pub fn scalar_type_name<T: 'static>() -> &'static str {
        use std::any::TypeId;
        let table: [(TypeId, &'static str); 16] = [
            (TypeId::of::<bool>(), "Boolean"),
            (TypeId::of::<i8>(), "TinyInt"),
            (TypeId::of::<i16>(), "SmallInt"),
            (TypeId::of::<i32>(), "Integer"),
            (TypeId::of::<i64>(), "BigInt"),
            (TypeId::of::<HugeIntT>(), "HugeInt"),
            (TypeId::of::<f32>(), "Float"),
            (TypeId::of::<f64>(), "Double"),
            (TypeId::of::<DecimalT>(), "Decimal"),
            (TypeId::of::<String>(), "Varchar"),
            (TypeId::of::<DateT>(), "Date"),
            (TypeId::of::<TimeT>(), "Time"),
            (TypeId::of::<DateTimeT>(), "DateTime"),
            (TypeId::of::<TimestampT>(), "Timestamp"),
            (TypeId::of::<IntervalT>(), "Interval"),
            (TypeId::of::<UuidT>(), "UUID"),
        ];
        let id = TypeId::of::<T>();
        table
            .iter()
            .find(|(kind, _)| *kind == id)
            .map(|(_, name)| *name)
            .unwrap_or("Invalid")
    }

    /// Fixed inline width in bytes, or `None` for variable-length types.
    pub fn fixed_width(&self) -> Option<usize> {
        use LogicalType::*;
        Some(match self {
            Boolean | TinyInt => 1,
            SmallInt => 2,
            Integer | Float => 4,
            BigInt | Double | DateTime | Timestamp | Tuple | RowID => 8,
            HugeInt => 16,
            Decimal => 16,
            Uuid => 16,
            Embedding(dim) => (*dim as usize) * 4,
            Varchar | Json | Array | Mixed | Date | Time | Interval | Invalid | Null | Missing => {
                if matches!(self, Date | Time | Interval) {
                    4
                } else {
                    return None;
                }
            }
        })
    }

    pub fn is_variable_length(&self) -> bool {
        self.fixed_width().is_none()
    }
}

impl fmt::Display for LogicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.type_name())
    }
}

/// C++: `DecimalInfo` (`src/parser/type/info/decimal_info.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecimalInfo {
    precision: i64,
    scale: i64,
}

impl DecimalInfo {
    /// C++ `DecimalInfo::Make`: `(0, 0)` means the maximum `(38, 38)`.
    pub fn make(precision: i64, scale: i64) -> crate::Result<Self> {
        let (precision, scale) = if precision == 0 && scale == 0 {
            (38, 38)
        } else {
            (precision, scale)
        };
        if scale > precision {
            return Err(crate::Error::Invalid(format!(
                "parser: Decimal scale {scale} is greater than precision {precision}."
            )));
        }
        if precision > 38 {
            return Err(crate::Error::Invalid(format!(
                "parser: Decimal precision {precision} is greater than 38."
            )));
        }
        Ok(Self { precision, scale })
    }

    pub fn precision(&self) -> i64 {
        self.precision
    }

    pub fn scale(&self) -> i64 {
        self.scale
    }

    /// C++ `DecimalInfo::Size()`: 16 bytes regardless of precision.
    pub fn size(&self) -> usize {
        16
    }

    /// C++ `DecimalInfo::ToString()`.
    pub fn to_string_value(&self) -> String {
        format!("decimal({}, {})", self.precision, self.scale)
    }
}

/// C++: `EmbeddingDataType` (`src/parser/type/info/embedding_info.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingDataType {
    Bit,
    UInt8,
    Int8,
    Int16,
    Int32,
    Int64,
    Float,
    Double,
    Float16,
    BFloat16,
}

impl EmbeddingDataType {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Bit => "bit",
            Self::UInt8 => "uint8",
            Self::Int8 => "int8",
            Self::Int16 => "int16",
            Self::Int32 => "int32",
            Self::Int64 => "int64",
            Self::Float => "float",
            Self::Double => "double",
            Self::Float16 => "float16",
            Self::BFloat16 => "bfloat16",
        }
    }
}

/// C++ `PARSER_EMBEDDING_LIMIT` (`src/parser/parser_defaults.cppm`).
pub const PARSER_EMBEDDING_LIMIT: usize = 65536;

/// C++: `EmbeddingInfo` (`src/parser/type/info/embedding_info.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingInfo {
    data_type: EmbeddingDataType,
    dimension: usize,
}

impl EmbeddingInfo {
    /// C++ `EmbeddingInfo::Make`; dimensions above the parser limit are a
    /// `ParserException`.
    pub fn make(data_type: EmbeddingDataType, dimension: usize) -> crate::Result<Self> {
        if dimension > PARSER_EMBEDDING_LIMIT {
            return Err(crate::Error::Invalid(format!(
                "parser: Embedding dimension should less than {PARSER_EMBEDDING_LIMIT}"
            )));
        }
        Ok(Self {
            data_type,
            dimension,
        })
    }

    /// `EmbeddingType::EmbeddingSize`.
    pub fn size(&self) -> usize {
        let elem_bits = match self.data_type {
            EmbeddingDataType::Bit => 1,
            EmbeddingDataType::UInt8 | EmbeddingDataType::Int8 => 8,
            EmbeddingDataType::Int16 | EmbeddingDataType::Float16 | EmbeddingDataType::BFloat16 => {
                16
            }
            EmbeddingDataType::Int32 | EmbeddingDataType::Float => 32,
            EmbeddingDataType::Int64 | EmbeddingDataType::Double => 64,
        };
        (self.dimension * elem_bits).div_ceil(8)
    }

    pub fn data_type(&self) -> EmbeddingDataType {
        self.data_type
    }

    pub fn dimension(&self) -> usize {
        self.dimension
    }

    pub fn to_string_value(&self) -> String {
        format!("{},{}", self.data_type.name(), self.dimension)
    }
}

/// C++: `TypeInfo` (`src/parser/type/info/type_info.h`), the variants the
/// scalar engine needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeInfo {
    Decimal(DecimalInfo),
    Embedding(EmbeddingInfo),
}

impl TypeInfo {
    pub fn size(&self) -> usize {
        match self {
            TypeInfo::Decimal(info) => info.size(),
            TypeInfo::Embedding(info) => info.size(),
        }
    }

    pub fn to_string_value(&self) -> String {
        match self {
            TypeInfo::Decimal(info) => info.to_string_value(),
            TypeInfo::Embedding(info) => info.to_string_value(),
        }
    }
}

/// C++: `DataType` (`src/parser/type/data_type.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataType {
    ty: LogicalType,
    info: Option<TypeInfo>,
}

impl DataType {
    pub fn new(ty: LogicalType) -> Self {
        Self { ty, info: None }
    }

    pub fn with_info(ty: LogicalType, info: TypeInfo) -> Self {
        Self {
            ty,
            info: Some(info),
        }
    }

    pub fn ty(&self) -> LogicalType {
        self.ty
    }

    pub fn info(&self) -> Option<TypeInfo> {
        self.info
    }

    /// C++ `DataType::Serialize()` (`src/parser/type/data_type.cpp:427`):
    /// `{"data_type": <LogicalType ordinal>, "type_info": …}`.
    ///
    /// The Rust port stores type metadata as JSON rather than the reference's
    /// `WriteAdv` byte layout (the registered catalog design change). The
    /// ordinals mirror `catalog::value_format::logical`; types that
    /// the catalog wire format never encodes return `None`.
    pub fn to_json(&self) -> Option<crate::json::Json> {
        let mut entries = vec![(
            "data_type".to_string(),
            crate::json::Json::Int(logical_type_code(self.ty)?),
        )];
        if let Some(info) = self.info {
            let (name, value) = match info {
                TypeInfo::Decimal(info) => (
                    "type_info",
                    crate::json::Json::Obj(vec![
                        (
                            "precision".to_string(),
                            crate::json::Json::Int(info.precision()),
                        ),
                        ("scale".to_string(), crate::json::Json::Int(info.scale())),
                    ]),
                ),
                TypeInfo::Embedding(info) => (
                    "type_info",
                    crate::json::Json::Obj(vec![
                        (
                            "dimension".to_string(),
                            crate::json::Json::Int(info.dimension() as i64),
                        ),
                        (
                            "embedding_type".to_string(),
                            crate::json::Json::Int(embedding_type_code(info.data_type())),
                        ),
                    ]),
                ),
            };
            entries.push((name.to_string(), value));
        }
        Some(crate::json::Json::Obj(entries))
    }

    /// C++ `DataType::Deserialize()`: reverses [`Self::to_json`].
    pub fn from_json(json: &crate::json::Json) -> Option<Self> {
        let crate::json::Json::Obj(entries) = json else {
            return None;
        };
        let field = |name: &str| {
            entries
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        };
        let crate::json::Json::Int(code) = field("data_type")? else {
            return None;
        };
        let ty = logical_type_from_code(*code)?;
        let info = match field("type_info") {
            None => None,
            Some(crate::json::Json::Obj(fields)) => {
                let get = |name: &str| {
                    fields
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value)
                };
                match ty {
                    LogicalType::Decimal => {
                        let crate::json::Json::Int(precision) = get("precision")? else {
                            return None;
                        };
                        let crate::json::Json::Int(scale) = get("scale")? else {
                            return None;
                        };
                        Some(TypeInfo::Decimal(
                            DecimalInfo::make(*precision, *scale).ok()?,
                        ))
                    }
                    LogicalType::Embedding(_) => {
                        let crate::json::Json::Int(element) = get("embedding_type")? else {
                            return None;
                        };
                        let crate::json::Json::Int(dimension) = get("dimension")? else {
                            return None;
                        };
                        Some(TypeInfo::Embedding(
                            EmbeddingInfo::make(
                                embedding_type_from_code(*element)?,
                                *dimension as usize,
                            )
                            .ok()?,
                        ))
                    }
                    _ => None,
                }
            }
            Some(_) => return None,
        };
        // An embedding's dimension lives in both the logical type (`Embedding`)
        // and its `EmbeddingInfo`; keep them in sync on the way back.
        let ty = match info {
            Some(TypeInfo::Embedding(info)) => LogicalType::Embedding(info.dimension() as u32),
            _ => ty,
        };
        Some(DataType { ty, info })
    }

    /// C++ `DataType::GetSizeInBytes` for the types this crate models.
    pub fn size_in_bytes(&self) -> usize {
        match self.info {
            Some(info) => info.size(),
            None => self.ty.fixed_width().unwrap_or(0),
        }
    }
}

impl fmt::Display for DataType {
    /// C++ `DataType::ToString`: `Type` or `Type(type_info)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.info {
            Some(info) => write!(f, "{}({})", self.ty.type_name(), info.to_string_value()),
            None => write!(f, "{}", self.ty.type_name()),
        }
    }
}

/// C++ `LogicalType` ordinals used by `DataType::Serialize()`. These mirror
/// `catalog::value_format::logical`; `Tuple` has no catalog encoding
/// and keeps its C++ enum ordinal.
fn logical_type_code(ty: LogicalType) -> Option<i64> {
    logical_type_code_a(ty).or_else(|| logical_type_code_b(ty))
}

fn logical_type_code_a(ty: LogicalType) -> Option<i64> {
    use LogicalType::*;
    Some(match ty {
        Boolean => 0,
        TinyInt => 1,
        SmallInt => 2,
        Integer => 3,
        BigInt => 4,
        HugeInt => 5,
        Decimal => 6,
        Float => 7,
        Double => 8,
        Varchar => 11,
        Embedding(_) => 12,
        _ => return None,
    })
}

fn logical_type_code_b(ty: LogicalType) -> Option<i64> {
    use LogicalType::*;
    Some(match ty {
        Tuple => 16,
        Date => 17,
        Time => 18,
        DateTime => 19,
        Timestamp => 20,
        Interval => 21,
        Array => 22,
        Json => 23,
        _ => return None,
    })
}

fn logical_type_from_code(code: i64) -> Option<LogicalType> {
    logical_type_from_code_a(code).or_else(|| logical_type_from_code_b(code))
}

fn logical_type_from_code_a(code: i64) -> Option<LogicalType> {
    use LogicalType::*;
    Some(match code {
        0 => Boolean,
        1 => TinyInt,
        2 => SmallInt,
        3 => Integer,
        4 => BigInt,
        5 => HugeInt,
        6 => Decimal,
        7 => Float,
        8 => Double,
        11 => Varchar,
        // The embedding dimension is restored from the `EmbeddingInfo`.
        12 => Embedding(0),
        _ => return None,
    })
}

fn logical_type_from_code_b(code: i64) -> Option<LogicalType> {
    use LogicalType::*;
    Some(match code {
        16 => Tuple,
        17 => Date,
        18 => Time,
        19 => DateTime,
        20 => Timestamp,
        21 => Interval,
        22 => Array,
        23 => Json,
        _ => return None,
    })
}

/// `EmbeddingDataType` ordinals (`catalog::value_format::element`).
fn embedding_type_code(ty: EmbeddingDataType) -> i64 {
    match ty {
        EmbeddingDataType::Bit => 0,
        EmbeddingDataType::UInt8 => 1,
        EmbeddingDataType::Int8 => 2,
        EmbeddingDataType::Int16 => 3,
        EmbeddingDataType::Int32 => 4,
        EmbeddingDataType::Int64 => 5,
        EmbeddingDataType::Float => 6,
        EmbeddingDataType::Double => 7,
        EmbeddingDataType::Float16 => 8,
        EmbeddingDataType::BFloat16 => 9,
    }
}

fn embedding_type_from_code(code: i64) -> Option<EmbeddingDataType> {
    const TYPES: [EmbeddingDataType; 10] = [
        EmbeddingDataType::Bit,
        EmbeddingDataType::UInt8,
        EmbeddingDataType::Int8,
        EmbeddingDataType::Int16,
        EmbeddingDataType::Int32,
        EmbeddingDataType::Int64,
        EmbeddingDataType::Float,
        EmbeddingDataType::Double,
        EmbeddingDataType::Float16,
        EmbeddingDataType::BFloat16,
    ];
    usize::try_from(code)
        .ok()
        .and_then(|i| TYPES.get(i).copied())
}

/// C++ `NullValue<T>()` (`src/common/types/null_value.h`): the in-band sentinel
/// each fixed-width type reserves for NULL.
pub trait NullValue {
    fn null_value() -> Self;
}

impl NullValue for bool {
    fn null_value() -> Self {
        false
    }
}

macro_rules! int_null_value {
    ($ty:ty) => {
        impl NullValue for $ty {
            fn null_value() -> Self {
                <$ty>::MIN
            }
        }
    };
}
int_null_value!(i8);
int_null_value!(i16);
int_null_value!(i32);
int_null_value!(i64);

impl NullValue for HugeIntT {
    fn null_value() -> Self {
        HugeIntT::new(i64::MIN, i64::MIN)
    }
}

impl NullValue for f32 {
    fn null_value() -> Self {
        f32::NEG_INFINITY
    }
}

impl NullValue for f64 {
    fn null_value() -> Self {
        f64::NEG_INFINITY
    }
}

impl NullValue for DecimalT {
    fn null_value() -> Self {
        DecimalT::new(i128::MIN, 0)
    }
}

impl NullValue for DateT {
    fn null_value() -> Self {
        DateT::new(i32::MIN)
    }
}

impl NullValue for TimeT {
    fn null_value() -> Self {
        TimeT::new(i32::MIN)
    }
}

impl NullValue for DateTimeT {
    fn null_value() -> Self {
        DateTimeT::new(i32::MIN, i32::MIN)
    }
}

impl NullValue for TimestampT {
    fn null_value() -> Self {
        TimestampT::new(i32::MIN, i32::MIN)
    }
}

impl NullValue for IntervalT {
    fn null_value() -> Self {
        IntervalT::with_unit(i32::MIN, TimeUnit::Invalid)
    }
}

impl NullValue for MixedT {
    fn null_value() -> Self {
        MixedT::null()
    }
}

impl NullValue for UuidT {
    fn null_value() -> Self {
        UuidT::new()
    }
}

fn logical_type_name_a(ty: &LogicalType) -> Option<&'static str> {
    use LogicalType::*;
    Some(match ty {
        Invalid => "Invalid",
        Boolean => "Boolean",
        TinyInt => "TinyInt",
        SmallInt => "SmallInt",
        Integer => "Integer",
        BigInt => "BigInt",
        HugeInt => "HugeInt",
        Float => "Float",
        Double => "Double",
        Decimal => "Decimal",
        Varchar => "Varchar",
        Json => "Json",
        _ => return None,
    })
}

fn logical_type_name_b(ty: &LogicalType) -> &'static str {
    use LogicalType::*;
    match ty {
        Date => "Date",
        Time => "Time",
        DateTime => "DateTime",
        Timestamp => "Timestamp",
        Interval => "Interval",
        Uuid => "UUID",
        Array => "Array",
        Tuple => "Tuple",
        Mixed => "Heterogeneous",
        Embedding(_) => "Embedding",
        RowID => "RowID",
        Null => "Null",
        Missing => "Missing",
        _ => "Invalid",
    }
}

#[cfg(test)]
#[path = "types_tests_ut.rs"]
mod tests;
