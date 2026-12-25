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

//! Typed in-memory blocks — the counterpart of the reference's
//! `ColumnVector<T>` and `DataBlock`
//! (`src/storage/column_vector/column_vector.cppm`,
//! `src/storage/column_vector/data_block.cppm`).
//!
//! The executor still evaluates expressions over `Value` rows; this module
//! provides the typed column container the block decoder fills and the class
//! boundary the reference uses for its memory blocks. A `ColumnVector<T>` is a
//! value array plus a validity vector (the Rust form of the C++ null bitmap);
//! a [`DataBlock`] is a row-aligned set of typed columns.

use ::common::LogicalType;

/// `DEFAULT_VECTOR_SIZE` (`src/common/default_values.cppm:58`): the initial
/// capacity of a freshly initialized flat vector.
pub const DEFAULT_VECTOR_SIZE: usize = 8192;

/// C++ `RowID` (`src/common/types/row_id.h`): the segment and the row offset
/// inside it. The Rust engine mostly uses the packed `u64` alias from
/// `infinity_common`; a column needs the two fields to stay addressable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowIdT {
    pub segment_id: u32,
    pub segment_offset: u32,
}

impl RowIdT {
    pub fn new(segment_id: u32, segment_offset: u32) -> Self {
        Self {
            segment_id,
            segment_offset,
        }
    }
}

/// C++: `ColumnVectorType` (`column_vector.cppm:49-62`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColumnVectorType {
    #[default]
    Invalid,
    /// One value per row.
    Flat,
    /// Every row has the same value.
    Constant,
    /// Compact bit encoding.
    CompactBit,
    /// Rows may have missing values.
    Heterogeneous,
}

/// C++ `ColumnVector<T>`: `data_` plus the null bitmap, the vector type and
/// (for constant vectors) the single stored value.
///
/// The reference's `VectorBuffer`/`BufferObj` plumbing is not reproduced: the
/// executor's memory blocks are plain Rust vectors, and a slice/selection is a
/// copy instead of a shared buffer (registered as a design change).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnVector<T> {
    data: Vec<T>,
    /// `true` for a non-NULL row (the C++ `null_bitmap_` bit).
    validity: Vec<bool>,
    vector_type: ColumnVectorType,
    capacity: usize,
    /// `tail_index_`: the row count of a constant vector (flat vectors use
    /// `data.len()`).
    size: usize,
    /// The single value of a constant vector.
    constant: Option<T>,
}

impl<T> ColumnVector<T> {
    /// C++ `ColumnVector::Make`: an empty vector.
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            validity: Vec::new(),
            vector_type: ColumnVectorType::Invalid,
            capacity: 0,
            size: 0,
            constant: None,
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            data: Vec::with_capacity(capacity),
            validity: Vec::with_capacity(capacity),
            vector_type: ColumnVectorType::Flat,
            capacity,
            size: 0,
            constant: None,
        }
    }

    /// C++ `ColumnVector::Initialize(vector_type, capacity)`. `capacity`
    /// defaults to [`DEFAULT_VECTOR_SIZE`].
    pub fn initialize(&mut self, vector_type: ColumnVectorType, capacity: usize) {
        self.vector_type = vector_type;
        self.capacity = capacity;
        self.data.clear();
        self.validity.clear();
        self.size = 0;
        self.constant = None;
    }

    /// C++ `ColumnVector::Initialize()`: a flat vector with the default
    /// capacity.
    pub fn initialize_flat(&mut self) {
        self.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    }

    /// C++ `ColumnVector::SetVectorType`: an already initialized vector cannot
    /// change its type (the reference throws).
    pub fn set_vector_type(&mut self, vector_type: ColumnVectorType) -> Result<(), String> {
        if self.vector_type != ColumnVectorType::Invalid {
            return Err("column vector is already initialized".to_string());
        }
        self.vector_type = vector_type;
        Ok(())
    }

    pub fn vector_type(&self) -> ColumnVectorType {
        self.vector_type
    }

    /// C++ `capacity()`.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// C++ `Size()`: the number of rows (including deleted slots).
    pub fn size(&self) -> usize {
        match self.vector_type {
            ColumnVectorType::Constant => self.size,
            _ => self.data.len(),
        }
    }

    /// C++ `ColumnVector::GetValue`: `None` for a NULL slot or an index past
    /// the vector's size.
    pub fn get(&self, row: usize) -> Option<&T> {
        if row >= self.size() {
            return None;
        }
        match self.vector_type {
            ColumnVectorType::Constant => {
                if self.validity.first().copied().unwrap_or(true) {
                    self.constant.as_ref()
                } else {
                    None
                }
            }
            _ => {
                if self.validity.get(row).copied().unwrap_or(false) {
                    self.data.get(row)
                } else {
                    None
                }
            }
        }
    }

    /// C++ `ColumnVector::GetValueByIndex` (same as [`Self::get`]).
    pub fn get_value_by_index(&self, row: usize) -> Option<&T> {
        self.get(row)
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// C++ `ColumnVector::nulls()`: NULL slots in the vector.
    pub fn null_count(&self) -> usize {
        self.validity.iter().filter(|v| !**v).count()
    }

    pub fn values(&self) -> &[T] {
        &self.data
    }

    pub fn validity(&self) -> &[bool] {
        &self.validity
    }

    /// C++ `ColumnVector::Reset`: back to the uninitialized state.
    pub fn reset(&mut self) {
        self.vector_type = ColumnVectorType::Invalid;
        self.capacity = 0;
        self.data.clear();
        self.validity.clear();
        self.size = 0;
        self.constant = None;
    }

    pub fn clear(&mut self) {
        self.data.clear();
        self.validity.clear();
        self.size = 0;
        self.constant = None;
    }

    /// C++ `ColumnVector::Finalize(index)`: fixes the vector's row count.
    pub fn finalize(&mut self, index: usize) {
        self.size = index;
    }

    /// C++ `ColumnVector::IsNullAt`.
    pub fn is_null_at(&self, row: usize) -> bool {
        row >= self.size() || self.get(row).is_none()
    }

    /// C++ `ColumnVector::SetNullAt`.
    pub fn set_null_at(&mut self, row: usize) {
        if row < self.validity.len() {
            self.validity[row] = false;
        }
    }
}

impl<T: Clone + Default> ColumnVector<T> {
    /// C++ `ColumnVector::ShallowCopy`: shares the other vector's storage.
    /// The Rust port copies (ownership is per-vector), registered as a design
    /// change.
    pub fn shallow_copy(&mut self, other: &Self) {
        *self = other.clone();
    }

    /// C++ `ColumnVector::Initialize(other, start_idx, end_idx)`.
    pub fn initialize_slice(&mut self, other: &Self, start: usize, end: usize) {
        self.vector_type = ColumnVectorType::Flat;
        self.capacity = end.saturating_sub(start);
        self.data.clear();
        self.validity.clear();
        for row in start..end {
            self.data.push(other.get(row).cloned().unwrap_or_default());
            self.validity.push(other.get(row).is_some());
        }
        self.size = self.data.len();
        self.constant = None;
    }

    /// C++ `ColumnVector::Initialize(other, const Selection &)`.
    pub fn initialize_selection(&mut self, other: &Self, selection: &[usize]) {
        self.vector_type = ColumnVectorType::Flat;
        self.capacity = selection.len();
        self.data.clear();
        self.validity.clear();
        for &row in selection {
            self.data.push(other.get(row).cloned().unwrap_or_default());
            self.validity.push(other.get(row).is_some());
        }
        self.size = self.data.len();
        self.constant = None;
    }
}

impl<T: Clone + Default> ColumnVector<T> {
    /// C++ `ColumnVector::AppendValue` / `AppendByPtr`: a `None` appends a
    /// NULL slot.
    pub fn push(&mut self, value: Option<T>) {
        match value {
            Some(v) => {
                self.data.push(v);
                self.validity.push(true);
            }
            None => {
                self.data.push(T::default());
                self.validity.push(false);
            }
        }
        self.size = self.data.len();
    }

    /// C++ `ColumnVector::AppendValue` with the reference's capacity rules: a
    /// constant vector holds exactly one value.
    pub fn append_value(&mut self, value: Option<T>) -> Result<(), String> {
        if self.vector_type == ColumnVectorType::Constant {
            if self.size > 0 {
                return Err("constant vector already holds its value".to_string());
            }
            self.constant = Some(value.as_ref().cloned().unwrap_or_default());
            self.validity.push(value.is_some());
            self.size = 1;
            return Ok(());
        }
        self.push(value);
        Ok(())
    }

    /// C++ `ColumnVector::SetValue(index, value)`: the index must be inside
    /// the written region.
    pub fn set_value(&mut self, row: usize, value: Option<T>) -> Result<(), String> {
        if self.vector_type == ColumnVectorType::Constant {
            // The reference writes the single constant value at index 0 even
            // before `Finalize` fixes the row count.
            if row != 0 {
                return Err("index out of range".to_string());
            }
            let valid = value.is_some();
            self.constant = value;
            if self.validity.is_empty() {
                self.validity.push(valid);
            } else {
                self.validity[0] = valid;
            }
            return Ok(());
        }
        if row >= self.size() {
            return Err("index out of range".to_string());
        }
        match value {
            Some(v) => {
                self.data[row] = v;
                self.validity[row] = true;
            }
            None => {
                self.data[row] = T::default();
                self.validity[row] = false;
            }
        }
        Ok(())
    }

    /// C++ `ColumnVector::SetValue`: grows the flat vector as needed (used by
    /// the block decoder).
    pub fn set(&mut self, row: usize, value: Option<T>) {
        if row >= self.data.len() {
            self.data.resize_with(row + 1, T::default);
            self.validity.resize(row + 1, false);
        }
        match value {
            Some(v) => {
                self.data[row] = v;
                self.validity[row] = true;
            }
            None => {
                self.data[row] = T::default();
                self.validity[row] = false;
            }
        }
        self.size = self.data.len();
    }
}

impl<T: Clone + Default> ColumnVector<T> {
    /// C++ `ColumnVector::AppendWith(T, count)`.
    pub fn extend_value(&mut self, value: T, count: usize) {
        self.data.extend(std::iter::repeat_n(value, count));
        self.validity.extend(std::iter::repeat_n(true, count));
        self.size = self.data.len();
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    Int(ColumnVector<i64>),
    Float(ColumnVector<f64>),
    Bool(ColumnVector<bool>),
    Str(ColumnVector<String>),
    Bytes(ColumnVector<Vec<u8>>),
    TinyInt(ColumnVector<i8>),
    SmallInt(ColumnVector<i16>),
    Int32(ColumnVector<i32>),
    HugeInt(ColumnVector<i128>),
    Float32(ColumnVector<f32>),
    Decimal(ColumnVector<::common::DecimalT>),
    Date(ColumnVector<::common::DateT>),
    Time(ColumnVector<::common::TimeT>),
    DateTime(ColumnVector<::common::DateTimeT>),
    Timestamp(ColumnVector<::common::TimestampT>),
    Interval(ColumnVector<::common::IntervalT>),
    Uuid(ColumnVector<[u8; 16]>),
    Embedding(ColumnVector<Vec<f32>>),
    Array(ColumnVector<Vec<i64>>),
    Mixed(ColumnVector<::common::MixedT>),
    Json(ColumnVector<::common::json::Json>),
    RowId(ColumnVector<RowIdT>),
}

impl Column {
    /// The C++ logical type this column stores.
    pub fn logical_type(&self) -> LogicalType {
        match self {
            Column::Int(_) => LogicalType::BigInt,
            Column::Float(_) => LogicalType::Double,
            Column::Bool(_) => LogicalType::Boolean,
            Column::Str(_) => LogicalType::Varchar,
            Column::Bytes(_) => LogicalType::Varchar,
            Column::TinyInt(_) => LogicalType::TinyInt,
            Column::SmallInt(_) => LogicalType::SmallInt,
            Column::Int32(_) => LogicalType::Integer,
            Column::HugeInt(_) => LogicalType::HugeInt,
            Column::Float32(_) => LogicalType::Float,
            Column::Decimal(_) => LogicalType::Decimal,
            Column::Date(_) => LogicalType::Date,
            Column::Time(_) => LogicalType::Time,
            Column::DateTime(_) => LogicalType::DateTime,
            Column::Timestamp(_) => LogicalType::Timestamp,
            Column::Interval(_) => LogicalType::Interval,
            Column::Uuid(_) => LogicalType::Uuid,
            Column::Embedding(_) => LogicalType::Embedding(0),
            Column::Array(_) => LogicalType::Array,
            Column::Mixed(_) => LogicalType::Mixed,
            Column::Json(_) => LogicalType::Json,
            Column::RowId(_) => LogicalType::RowID,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Column::Int(c) => c.len(),
            Column::Float(c) => c.len(),
            Column::Bool(c) => c.len(),
            Column::Str(c) => c.len(),
            Column::Bytes(c) => c.len(),
            Column::TinyInt(c) => c.len(),
            Column::SmallInt(c) => c.len(),
            Column::Int32(c) => c.len(),
            Column::HugeInt(c) => c.len(),
            Column::Float32(c) => c.len(),
            Column::Decimal(c) => c.len(),
            Column::Date(c) => c.len(),
            Column::Time(c) => c.len(),
            Column::DateTime(c) => c.len(),
            Column::Timestamp(c) => c.len(),
            Column::Interval(c) => c.len(),
            Column::Uuid(c) => c.len(),
            Column::Embedding(c) => c.len(),
            Column::Array(c) => c.len(),
            Column::Mixed(c) => c.len(),
            Column::Json(c) => c.len(),
            Column::RowId(c) => c.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn null_count(&self) -> usize {
        match self {
            Column::Int(c) => c.null_count(),
            Column::Float(c) => c.null_count(),
            Column::Bool(c) => c.null_count(),
            Column::Str(c) => c.null_count(),
            Column::Bytes(c) => c.null_count(),
            Column::TinyInt(c) => c.null_count(),
            Column::SmallInt(c) => c.null_count(),
            Column::Int32(c) => c.null_count(),
            Column::HugeInt(c) => c.null_count(),
            Column::Float32(c) => c.null_count(),
            Column::Decimal(c) => c.null_count(),
            Column::Date(c) => c.null_count(),
            Column::Time(c) => c.null_count(),
            Column::DateTime(c) => c.null_count(),
            Column::Timestamp(c) => c.null_count(),
            Column::Interval(c) => c.null_count(),
            Column::Uuid(c) => c.null_count(),
            Column::Embedding(c) => c.null_count(),
            Column::Array(c) => c.null_count(),
            Column::Mixed(c) => c.null_count(),
            Column::Json(c) => c.null_count(),
            Column::RowId(c) => c.null_count(),
        }
    }

    pub fn clear(&mut self) {
        match self {
            Column::Int(c) => c.clear(),
            Column::Float(c) => c.clear(),
            Column::Bool(c) => c.clear(),
            Column::Str(c) => c.clear(),
            Column::Bytes(c) => c.clear(),
            Column::TinyInt(c) => c.clear(),
            Column::SmallInt(c) => c.clear(),
            Column::Int32(c) => c.clear(),
            Column::HugeInt(c) => c.clear(),
            Column::Float32(c) => c.clear(),
            Column::Decimal(c) => c.clear(),
            Column::Date(c) => c.clear(),
            Column::Time(c) => c.clear(),
            Column::DateTime(c) => c.clear(),
            Column::Timestamp(c) => c.clear(),
            Column::Interval(c) => c.clear(),
            Column::Uuid(c) => c.clear(),
            Column::Embedding(c) => c.clear(),
            Column::Array(c) => c.clear(),
            Column::Mixed(c) => c.clear(),
            Column::Json(c) => c.clear(),
            Column::RowId(c) => c.clear(),
        }
    }

    /// C++ `ColumnVectorType` of the underlying vector.
    pub fn vector_type(&self) -> ColumnVectorType {
        match self {
            Column::Int(c) => c.vector_type(),
            Column::Float(c) => c.vector_type(),
            Column::Bool(c) => c.vector_type(),
            Column::Str(c) => c.vector_type(),
            Column::Bytes(c) => c.vector_type(),
            Column::TinyInt(c) => c.vector_type(),
            Column::SmallInt(c) => c.vector_type(),
            Column::Int32(c) => c.vector_type(),
            Column::HugeInt(c) => c.vector_type(),
            Column::Float32(c) => c.vector_type(),
            Column::Decimal(c) => c.vector_type(),
            Column::Date(c) => c.vector_type(),
            Column::Time(c) => c.vector_type(),
            Column::DateTime(c) => c.vector_type(),
            Column::Timestamp(c) => c.vector_type(),
            Column::Interval(c) => c.vector_type(),
            Column::Uuid(c) => c.vector_type(),
            Column::Embedding(c) => c.vector_type(),
            Column::Array(c) => c.vector_type(),
            Column::Mixed(c) => c.vector_type(),
            Column::Json(c) => c.vector_type(),
            Column::RowId(c) => c.vector_type(),
        }
    }

    /// C++ `ColumnVector::Size()`: the number of rows.
    pub fn size(&self) -> usize {
        match self {
            Column::Int(c) => c.size(),
            Column::Float(c) => c.size(),
            Column::Bool(c) => c.size(),
            Column::Str(c) => c.size(),
            Column::Bytes(c) => c.size(),
            Column::TinyInt(c) => c.size(),
            Column::SmallInt(c) => c.size(),
            Column::Int32(c) => c.size(),
            Column::HugeInt(c) => c.size(),
            Column::Float32(c) => c.size(),
            Column::Decimal(c) => c.size(),
            Column::Date(c) => c.size(),
            Column::Time(c) => c.size(),
            Column::DateTime(c) => c.size(),
            Column::Timestamp(c) => c.size(),
            Column::Interval(c) => c.size(),
            Column::Uuid(c) => c.size(),
            Column::Embedding(c) => c.size(),
            Column::Array(c) => c.size(),
            Column::Mixed(c) => c.size(),
            Column::Json(c) => c.size(),
            Column::RowId(c) => c.size(),
        }
    }

    /// C++ `ColumnVector::capacity()`.
    pub fn capacity(&self) -> usize {
        match self {
            Column::Int(c) => c.capacity(),
            Column::Float(c) => c.capacity(),
            Column::Bool(c) => c.capacity(),
            Column::Str(c) => c.capacity(),
            Column::Bytes(c) => c.capacity(),
            Column::TinyInt(c) => c.capacity(),
            Column::SmallInt(c) => c.capacity(),
            Column::Int32(c) => c.capacity(),
            Column::HugeInt(c) => c.capacity(),
            Column::Float32(c) => c.capacity(),
            Column::Decimal(c) => c.capacity(),
            Column::Date(c) => c.capacity(),
            Column::Time(c) => c.capacity(),
            Column::DateTime(c) => c.capacity(),
            Column::Timestamp(c) => c.capacity(),
            Column::Interval(c) => c.capacity(),
            Column::Uuid(c) => c.capacity(),
            Column::Embedding(c) => c.capacity(),
            Column::Array(c) => c.capacity(),
            Column::Mixed(c) => c.capacity(),
            Column::Json(c) => c.capacity(),
            Column::RowId(c) => c.capacity(),
        }
    }

    /// C++ `ColumnVector::Initialize(vector_type, capacity)`.
    pub fn initialize(&mut self, vector_type: ColumnVectorType, capacity: usize) {
        match self {
            Column::Int(c) => c.initialize(vector_type, capacity),
            Column::Float(c) => c.initialize(vector_type, capacity),
            Column::Bool(c) => c.initialize(vector_type, capacity),
            Column::Str(c) => c.initialize(vector_type, capacity),
            Column::Bytes(c) => c.initialize(vector_type, capacity),
            Column::TinyInt(c) => c.initialize(vector_type, capacity),
            Column::SmallInt(c) => c.initialize(vector_type, capacity),
            Column::Int32(c) => c.initialize(vector_type, capacity),
            Column::HugeInt(c) => c.initialize(vector_type, capacity),
            Column::Float32(c) => c.initialize(vector_type, capacity),
            Column::Decimal(c) => c.initialize(vector_type, capacity),
            Column::Date(c) => c.initialize(vector_type, capacity),
            Column::Time(c) => c.initialize(vector_type, capacity),
            Column::DateTime(c) => c.initialize(vector_type, capacity),
            Column::Timestamp(c) => c.initialize(vector_type, capacity),
            Column::Interval(c) => c.initialize(vector_type, capacity),
            Column::Uuid(c) => c.initialize(vector_type, capacity),
            Column::Embedding(c) => c.initialize(vector_type, capacity),
            Column::Array(c) => c.initialize(vector_type, capacity),
            Column::Mixed(c) => c.initialize(vector_type, capacity),
            Column::Json(c) => c.initialize(vector_type, capacity),
            Column::RowId(c) => c.initialize(vector_type, capacity),
        }
    }

    /// C++ `ColumnVector::Reset`.
    pub fn reset(&mut self) {
        match self {
            Column::Int(c) => c.reset(),
            Column::Float(c) => c.reset(),
            Column::Bool(c) => c.reset(),
            Column::Str(c) => c.reset(),
            Column::Bytes(c) => c.reset(),
            Column::TinyInt(c) => c.reset(),
            Column::SmallInt(c) => c.reset(),
            Column::Int32(c) => c.reset(),
            Column::HugeInt(c) => c.reset(),
            Column::Float32(c) => c.reset(),
            Column::Decimal(c) => c.reset(),
            Column::Date(c) => c.reset(),
            Column::Time(c) => c.reset(),
            Column::DateTime(c) => c.reset(),
            Column::Timestamp(c) => c.reset(),
            Column::Interval(c) => c.reset(),
            Column::Uuid(c) => c.reset(),
            Column::Embedding(c) => c.reset(),
            Column::Array(c) => c.reset(),
            Column::Mixed(c) => c.reset(),
            Column::Json(c) => c.reset(),
            Column::RowId(c) => c.reset(),
        }
    }

    /// C++ `ColumnVector::Make(DataType)`: an uninitialized column of the
    /// given logical type (`None` for types without a typed column here).
    pub fn new(logical_type: LogicalType) -> Option<Self> {
        Some(match logical_type {
            LogicalType::Boolean => Column::Bool(ColumnVector::new()),
            LogicalType::TinyInt => Column::TinyInt(ColumnVector::new()),
            LogicalType::SmallInt => Column::SmallInt(ColumnVector::new()),
            LogicalType::Integer => Column::Int32(ColumnVector::new()),
            LogicalType::BigInt => Column::Int(ColumnVector::new()),
            LogicalType::HugeInt => Column::HugeInt(ColumnVector::new()),
            LogicalType::Float => Column::Float32(ColumnVector::new()),
            LogicalType::Double => Column::Float(ColumnVector::new()),
            LogicalType::Decimal => Column::Decimal(ColumnVector::new()),
            LogicalType::Varchar => Column::Str(ColumnVector::new()),
            LogicalType::Date => Column::Date(ColumnVector::new()),
            LogicalType::Time => Column::Time(ColumnVector::new()),
            LogicalType::DateTime => Column::DateTime(ColumnVector::new()),
            LogicalType::Timestamp => Column::Timestamp(ColumnVector::new()),
            LogicalType::Interval => Column::Interval(ColumnVector::new()),
            LogicalType::Uuid => Column::Uuid(ColumnVector::new()),
            LogicalType::Array => Column::Array(ColumnVector::new()),
            LogicalType::Embedding(_) => Column::Embedding(ColumnVector::new()),
            LogicalType::Mixed => Column::Mixed(ColumnVector::new()),
            LogicalType::Json => Column::Json(ColumnVector::new()),
            LogicalType::RowID => Column::RowId(ColumnVector::new()),
            _ => return None,
        })
    }

    /// The rendered text of a slot (`None` for NULL).
    pub fn value_text(&self, row: usize) -> Option<String> {
        match self {
            Column::Int(c) => c.get(row).map(|v| v.to_string()),
            Column::Float(c) => c.get(row).map(|v| v.to_string()),
            Column::Bool(c) => c.get(row).map(|v| v.to_string()),
            Column::Str(c) => c.get(row).cloned(),
            Column::Bytes(c) => c.get(row).map(|v| String::from_utf8_lossy(v).into_owned()),
            Column::TinyInt(c) => c.get(row).map(|v| v.to_string()),
            Column::SmallInt(c) => c.get(row).map(|v| v.to_string()),
            Column::Int32(c) => c.get(row).map(|v| v.to_string()),
            Column::HugeInt(c) => c.get(row).map(|v| v.to_string()),
            Column::Float32(c) => c.get(row).map(|v| v.to_string()),
            Column::Decimal(c) => c.get(row).map(|v| format!("{}e-{}", v.value, v.scale)),
            Column::Date(c) => c.get(row).map(|v| v.value.to_string()),
            Column::Time(c) => c.get(row).map(|v| v.value.to_string()),
            Column::DateTime(c) => c.get(row).map(|v| format!("{} {}", v.date, v.time)),
            Column::Timestamp(c) => c.get(row).map(|v| format!("{} {}", v.date, v.time)),
            Column::Interval(c) => c.get(row).map(|v| v.value.to_string()),
            Column::Uuid(c) => c
                .get(row)
                .map(|v| v.iter().map(|b| format!("{b:02x}")).collect::<String>()),
            Column::Embedding(c) => c.get(row).map(|v| {
                format!(
                    "[{}]",
                    v.iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }),
            Column::Array(c) => c.get(row).map(|v| {
                format!(
                    "[{}]",
                    v.iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }),
            Column::Mixed(c) => c.get(row).map(|v| v.text()),
            Column::Json(c) => c.get(row).map(|v| v.compact()),
            Column::RowId(c) => c
                .get(row)
                .map(|v| format!("{},{}", v.segment_id, v.segment_offset)),
        }
    }

    /// Approximate heap bytes held by this column.
    pub fn mem_used(&self) -> usize {
        match self {
            Column::Int(v) => v.values().len() * 8 + v.validity().len(),
            Column::Float(v) => v.values().len() * 8 + v.validity().len(),
            Column::Bool(v) => v.values().len() + v.validity().len(),
            Column::Str(v) => {
                v.values().iter().map(|s| s.len() + 24).sum::<usize>() + v.validity().len()
            }
            Column::Bytes(v) => {
                v.values().iter().map(|s| s.len() + 24).sum::<usize>() + v.validity().len()
            }
            Column::TinyInt(v) => v.values().len() + v.validity().len(),
            Column::SmallInt(v) => v.values().len() * 2 + v.validity().len(),
            Column::Int32(v) => v.values().len() * 4 + v.validity().len(),
            Column::HugeInt(v) => v.values().len() * 16 + v.validity().len(),
            Column::Float32(v) => v.values().len() * 4 + v.validity().len(),
            Column::Decimal(v) => v.values().len() * 16 + v.validity().len(),
            Column::Date(v) => v.values().len() * 4 + v.validity().len(),
            Column::Time(v) => v.values().len() * 4 + v.validity().len(),
            Column::DateTime(v) => v.values().len() * 8 + v.validity().len(),
            Column::Timestamp(v) => v.values().len() * 8 + v.validity().len(),
            Column::Interval(v) => v.values().len() * 4 + v.validity().len(),
            Column::Uuid(v) => v.values().len() * 16 + v.validity().len(),
            Column::Embedding(v) => {
                v.values().iter().map(|x| x.len() * 4 + 24).sum::<usize>() + v.validity().len()
            }
            Column::Array(v) => {
                v.values().iter().map(|x| x.len() * 8 + 24).sum::<usize>() + v.validity().len()
            }
            Column::Mixed(v) => {
                v.values().iter().map(|x| x.heap_len() + 24).sum::<usize>() + v.validity().len()
            }
            Column::Json(v) => {
                v.values()
                    .iter()
                    .map(|x| x.compact().len() + 24)
                    .sum::<usize>()
                    + v.validity().len()
            }
            Column::RowId(v) => v.values().len() * 8 + v.validity().len(),
        }
    }

    /// Parses one text slot (the block/decoder path). A slot whose text does
    /// not parse becomes NULL, as in the reference decoder.
    pub fn push_text(&mut self, text: Option<&str>) {
        // Bytes and Mixed keep their own text handling: `Bytes` is a byte
        // string (not UTF-8 typed) and `Mixed` stores the text itself.
        match self {
            Column::Bytes(c) => {
                c.push(text.map(|t| t.as_bytes().to_vec()));
                return;
            }
            Column::Mixed(c) => {
                c.push(text.map(::common::MixedT::new));
                return;
            }
            _ => {}
        }
        let value = text
            .and_then(|t| BlockValue::parse_text(t, self.logical_type()))
            .unwrap_or(BlockValue::Null);
        let _ = self.push_block_value(value);
    }

    /// Appends one typed slot (`BlockValue::Null` appends a NULL).
    pub fn push_block_value(&mut self, value: BlockValue) -> Result<(), String> {
        if value == BlockValue::Null {
            match self {
                Column::Bool(c) => c.push(None),
                Column::TinyInt(c) => c.push(None),
                Column::SmallInt(c) => c.push(None),
                Column::Int(c) => c.push(None),
                Column::Int32(c) => c.push(None),
                Column::HugeInt(c) => c.push(None),
                Column::Float32(c) => c.push(None),
                Column::Float(c) => c.push(None),
                Column::Decimal(c) => c.push(None),
                Column::Str(c) => c.push(None),
                Column::Date(c) => c.push(None),
                Column::Time(c) => c.push(None),
                Column::DateTime(c) => c.push(None),
                Column::Timestamp(c) => c.push(None),
                Column::Interval(c) => c.push(None),
                Column::Uuid(c) => c.push(None),
                Column::Embedding(c) => c.push(None),
                Column::Array(c) => c.push(None),
                Column::Mixed(c) => c.push(None),
                Column::Json(c) => c.push(None),
                Column::Bytes(c) => c.push(None),
                Column::RowId(c) => c.push(None),
            }
            return Ok(());
        }
        match (self, value) {
            (Column::Bool(c), BlockValue::Bool(v)) => c.push(Some(v)),
            (Column::TinyInt(c), BlockValue::TinyInt(v)) => c.push(Some(v)),
            (Column::SmallInt(c), BlockValue::SmallInt(v)) => c.push(Some(v)),
            (Column::Int(c), BlockValue::Int(v)) => c.push(Some(v)),
            (Column::Int32(c), BlockValue::Int32(v)) => c.push(Some(v)),
            (Column::HugeInt(c), BlockValue::HugeInt(v)) => c.push(Some(v)),
            (Column::Float32(c), BlockValue::Float(v)) => c.push(Some(v)),
            (Column::Float(c), BlockValue::Double(v)) => c.push(Some(v)),
            (Column::Decimal(c), BlockValue::Decimal(v)) => c.push(Some(v)),
            (Column::Str(c), BlockValue::Str(v)) => c.push(Some(v)),
            (Column::Date(c), BlockValue::Date(v)) => c.push(Some(v)),
            (Column::Time(c), BlockValue::Time(v)) => c.push(Some(v)),
            (Column::DateTime(c), BlockValue::DateTime(v)) => c.push(Some(v)),
            (Column::Timestamp(c), BlockValue::Timestamp(v)) => c.push(Some(v)),
            (Column::Interval(c), BlockValue::Interval(v)) => c.push(Some(v)),
            (Column::Uuid(c), BlockValue::Uuid(v)) => c.push(Some(v)),
            (Column::Embedding(c), BlockValue::Embedding(v)) => c.push(Some(v)),
            (Column::Array(c), BlockValue::Array(v)) => c.push(Some(v)),
            (Column::Mixed(c), BlockValue::Mixed(v)) => c.push(Some(v)),
            (Column::Json(c), BlockValue::Json(v)) => c.push(Some(v)),
            (Column::RowId(c), BlockValue::RowId(v)) => c.push(Some(v)),
            _ => return Err("value type does not match column".to_string()),
        }
        Ok(())
    }

    /// C++ `ColumnVector::SetValueByIndex`: overwrites an already-appended
    /// slot. The row must be inside the written region.
    pub fn set_value(&mut self, row: usize, value: BlockValue) -> Result<(), String> {
        macro_rules! set {
            ($vector:expr, $slot:expr) => {
                $vector.set_value(row, $slot)
            };
        }
        if value == BlockValue::Null {
            return match self {
                Column::Bool(c) => set!(c, None),
                Column::TinyInt(c) => set!(c, None),
                Column::SmallInt(c) => set!(c, None),
                Column::Int(c) => set!(c, None),
                Column::Int32(c) => set!(c, None),
                Column::HugeInt(c) => set!(c, None),
                Column::Float32(c) => set!(c, None),
                Column::Float(c) => set!(c, None),
                Column::Decimal(c) => set!(c, None),
                Column::Str(c) => set!(c, None),
                Column::Date(c) => set!(c, None),
                Column::Time(c) => set!(c, None),
                Column::DateTime(c) => set!(c, None),
                Column::Timestamp(c) => set!(c, None),
                Column::Interval(c) => set!(c, None),
                Column::Uuid(c) => set!(c, None),
                Column::Embedding(c) => set!(c, None),
                Column::Array(c) => set!(c, None),
                Column::Mixed(c) => set!(c, None),
                Column::Json(c) => set!(c, None),
                Column::Bytes(c) => set!(c, None),
                Column::RowId(c) => set!(c, None),
            };
        }
        match (self, value) {
            (Column::Bool(c), BlockValue::Bool(v)) => set!(c, Some(v)),
            (Column::TinyInt(c), BlockValue::TinyInt(v)) => set!(c, Some(v)),
            (Column::SmallInt(c), BlockValue::SmallInt(v)) => set!(c, Some(v)),
            (Column::Int(c), BlockValue::Int(v)) => set!(c, Some(v)),
            (Column::Int32(c), BlockValue::Int32(v)) => set!(c, Some(v)),
            (Column::HugeInt(c), BlockValue::HugeInt(v)) => set!(c, Some(v)),
            (Column::Float32(c), BlockValue::Float(v)) => set!(c, Some(v)),
            (Column::Float(c), BlockValue::Double(v)) => set!(c, Some(v)),
            (Column::Decimal(c), BlockValue::Decimal(v)) => set!(c, Some(v)),
            (Column::Str(c), BlockValue::Str(v)) => set!(c, Some(v)),
            (Column::Date(c), BlockValue::Date(v)) => set!(c, Some(v)),
            (Column::Time(c), BlockValue::Time(v)) => set!(c, Some(v)),
            (Column::DateTime(c), BlockValue::DateTime(v)) => set!(c, Some(v)),
            (Column::Timestamp(c), BlockValue::Timestamp(v)) => set!(c, Some(v)),
            (Column::Interval(c), BlockValue::Interval(v)) => set!(c, Some(v)),
            (Column::Uuid(c), BlockValue::Uuid(v)) => set!(c, Some(v)),
            (Column::Embedding(c), BlockValue::Embedding(v)) => set!(c, Some(v)),
            (Column::Array(c), BlockValue::Array(v)) => set!(c, Some(v)),
            (Column::Mixed(c), BlockValue::Mixed(v)) => set!(c, Some(v)),
            (Column::Json(c), BlockValue::Json(v)) => set!(c, Some(v)),
            (Column::RowId(c), BlockValue::RowId(v)) => set!(c, Some(v)),
            _ => Err("value type does not match column".to_string()),
        }
    }

    /// C++ `ColumnVector::GetValueByIndex`: the typed slot (`None` for NULL).
    pub fn get_value_by_index(&self, row: usize) -> Option<BlockValue> {
        match self {
            Column::Bool(c) => c.get(row).copied().map(BlockValue::Bool),
            Column::TinyInt(c) => c.get(row).copied().map(BlockValue::TinyInt),
            Column::SmallInt(c) => c.get(row).copied().map(BlockValue::SmallInt),
            Column::Int(c) => c.get(row).copied().map(BlockValue::Int),
            Column::Int32(c) => c.get(row).copied().map(BlockValue::Int32),
            Column::HugeInt(c) => c.get(row).copied().map(BlockValue::HugeInt),
            Column::Float32(c) => c.get(row).copied().map(BlockValue::Float),
            Column::Float(c) => c.get(row).copied().map(BlockValue::Double),
            Column::Decimal(c) => c.get(row).copied().map(BlockValue::Decimal),
            Column::Str(c) => c.get(row).cloned().map(BlockValue::Str),
            Column::RowId(c) => c.get(row).copied().map(BlockValue::RowId),
            Column::Date(c) => c.get(row).copied().map(BlockValue::Date),
            Column::Time(c) => c.get(row).copied().map(BlockValue::Time),
            Column::DateTime(c) => c.get(row).copied().map(BlockValue::DateTime),
            Column::Timestamp(c) => c.get(row).copied().map(BlockValue::Timestamp),
            Column::Interval(c) => c.get(row).copied().map(BlockValue::Interval),
            Column::Uuid(c) => c.get(row).copied().map(BlockValue::Uuid),
            Column::Embedding(c) => c.get(row).cloned().map(BlockValue::Embedding),
            Column::Array(c) => c.get(row).cloned().map(BlockValue::Array),
            Column::Mixed(c) => c.get(row).cloned().map(BlockValue::Mixed),
            Column::Json(c) => c.get(row).cloned().map(BlockValue::Json),
            Column::Bytes(c) => c
                .get(row)
                .cloned()
                .map(|v| BlockValue::Str(String::from_utf8_lossy(&v).into_owned())),
        }
    }

    /// The `u8` discriminator used by [`Self::write_adv`].
    fn tag(&self) -> u8 {
        match self {
            Column::Bool(_) => 1,
            Column::TinyInt(_) => 2,
            Column::SmallInt(_) => 3,
            Column::Int32(_) => 4,
            Column::Int(_) => 5,
            Column::Float32(_) => 6,
            Column::Float(_) => 7,
            Column::Str(_) => 8,
            Column::Decimal(_) => 9,
            Column::Date(_) => 10,
            Column::Time(_) => 11,
            Column::DateTime(_) => 12,
            Column::Timestamp(_) => 13,
            Column::Interval(_) => 14,
            Column::Uuid(_) => 15,
            Column::RowId(_) => 16,
            Column::HugeInt(_) => 17,
            Column::Bytes(_) => 18,
            Column::Embedding(_) => 19,
            Column::Array(_) => 20,
            Column::Mixed(_) => 21,
            Column::Json(_) => 22,
        }
    }

    /// C++ `ColumnVector::GetSizeInBytes`: the exact byte count
    /// [`Self::write_adv`] emits.
    ///
    /// The reference's byte layout (its `DataType`/`VectorBuffer`/`Bitmask`
    /// encodings) is not reproduced; this is the storage layer's own
    /// self-describing frame, registered as a design change.
    pub fn get_size_in_bytes(&self) -> Result<usize, String> {
        self.check_serializable()?;
        let rows = self.size();
        let constant = self.vector_type() == ColumnVectorType::Constant;
        let value_rows = if constant { 1 } else { rows };
        let payload = match self {
            Column::Bool(_) | Column::TinyInt(_) => value_rows,
            Column::SmallInt(_) => value_rows * 2,
            Column::Int32(_) | Column::Float32(_) | Column::Date(_) | Column::Time(_) => {
                value_rows * 4
            }
            Column::Int(_)
            | Column::Float(_)
            | Column::DateTime(_)
            | Column::Timestamp(_)
            | Column::RowId(_) => value_rows * 8,
            Column::Interval(_) => value_rows * 5,
            Column::Uuid(_) => value_rows * 16,
            Column::Decimal(_) => value_rows * 20,
            Column::Str(c) => {
                if constant {
                    c.get(0).map_or(4, |v| v.len() + 4)
                } else {
                    c.values().iter().map(|v| v.len() + 4).sum()
                }
            }
            Column::Bytes(c) => {
                if constant {
                    c.get(0).map_or(4, |v| v.len() + 4)
                } else {
                    c.values().iter().map(|v| v.len() + 4).sum()
                }
            }
            Column::Json(c) => {
                if constant {
                    c.get(0).map_or(4, |v| v.compact().len() + 4)
                } else {
                    c.values().iter().map(|v| v.compact().len() + 4).sum()
                }
            }
            Column::HugeInt(_) | Column::Embedding(_) | Column::Array(_) | Column::Mixed(_) => {
                unreachable!("rejected by check_serializable")
            }
        };
        Ok(1 + 1 + 4 + rows.div_ceil(8) + payload)
    }

    fn check_serializable(&self) -> Result<(), String> {
        if !matches!(
            self.vector_type(),
            ColumnVectorType::Flat | ColumnVectorType::Constant
        ) {
            return Err(format!(
                "Not supported vector_type {:?}",
                self.vector_type()
            ));
        }
        if matches!(self, Column::HugeInt(_)) {
            // Same restriction as the reference `WriteAdv`.
            return Err("Attempt to serialize huge integer type".to_string());
        }
        if matches!(
            self,
            Column::Embedding(_) | Column::Array(_) | Column::Mixed(_)
        ) {
            return Err("Attempt to serialize a column with a variable-size payload".to_string());
        }
        Ok(())
    }

    /// Whether the row holds a value (the C++ null bitmap bit).
    fn row_is_valid(&self, row: usize) -> bool {
        match self {
            Column::Bool(c) => c.get(row).is_some(),
            Column::TinyInt(c) => c.get(row).is_some(),
            Column::SmallInt(c) => c.get(row).is_some(),
            Column::Int32(c) => c.get(row).is_some(),
            Column::Int(c) => c.get(row).is_some(),
            Column::HugeInt(c) => c.get(row).is_some(),
            Column::Float32(c) => c.get(row).is_some(),
            Column::Float(c) => c.get(row).is_some(),
            Column::Decimal(c) => c.get(row).is_some(),
            Column::Str(c) => c.get(row).is_some(),
            Column::Bytes(c) => c.get(row).is_some(),
            Column::Date(c) => c.get(row).is_some(),
            Column::Time(c) => c.get(row).is_some(),
            Column::DateTime(c) => c.get(row).is_some(),
            Column::Timestamp(c) => c.get(row).is_some(),
            Column::Interval(c) => c.get(row).is_some(),
            Column::Uuid(c) => c.get(row).is_some(),
            Column::Embedding(c) => c.get(row).is_some(),
            Column::Array(c) => c.get(row).is_some(),
            Column::Mixed(c) => c.get(row).is_some(),
            Column::Json(c) => c.get(row).is_some(),
            Column::RowId(c) => c.get(row).is_some(),
        }
    }

    /// C++ `ColumnVector::WriteAdv`: appends the frame to `out`.
    pub fn write_adv(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.check_serializable()?;
        let start = out.len();
        let rows = self.size();
        let constant = self.vector_type() == ColumnVectorType::Constant;
        let value_rows = if constant { 1 } else { rows };
        // Reserve a sensible size up front: the branches below append row by
        // row, and without this a 5000-row batch grows the buffer through many
        // reallocations (each copying everything written so far). A dense
        // fixed-width column is the common case; strings reserve only their
        // slot array and let the heap grow.
        let fixed_width = match self {
            Column::Bool(_) | Column::TinyInt(_) => 1,
            Column::SmallInt(_) => 2,
            Column::Int32(_) | Column::Float32(_) | Column::Date(_) | Column::Time(_) => 4,
            Column::Int(_) | Column::Float(_) | Column::Decimal(_) => 8,
            Column::DateTime(_) | Column::Timestamp(_) | Column::RowId(_) => 8,
            Column::Interval(_) => 5,
            Column::Uuid(_) => 16,
            Column::Str(_) | Column::Bytes(_) | Column::Json(_) => 8,
            Column::HugeInt(_) | Column::Embedding(_) | Column::Array(_) | Column::Mixed(_) => 8,
        };
        out.reserve(9 + rows.div_ceil(8) + value_rows * fixed_width);
        out.push(self.tag());
        out.push(u8::from(constant));
        out.extend_from_slice(&(rows as u32).to_le_bytes());
        // Build the validity bitmap in place instead of in a scratch `Vec`.
        let bitmap_at = out.len();
        out.resize(bitmap_at + rows.div_ceil(8), 0);
        for row in 0..rows {
            if self.row_is_valid(row) {
                out[bitmap_at + row / 8] |= 1 << (row % 8);
            }
        }

        macro_rules! write_pod {
            ($c:expr, $conv:expr, $w:expr) => {{
                // Fixed-width: write one contiguous block instead of one
                // `extend_from_slice` per row.
                let at = out.len();
                out.resize(at + value_rows * $w, 0);
                for row in 0..value_rows {
                    let bytes = $conv(value_at($c, row));
                    out[at + row * $w..at + (row + 1) * $w].copy_from_slice(&bytes);
                }
            }};
        }
        match self {
            Column::Bool(c) => write_pod!(c, |v: bool| [u8::from(v)], 1),
            Column::TinyInt(c) => write_pod!(c, |v: i8| v.to_le_bytes(), 1),
            Column::SmallInt(c) => write_pod!(c, |v: i16| v.to_le_bytes(), 2),
            Column::Int32(c) => write_pod!(c, |v: i32| v.to_le_bytes(), 4),
            Column::Int(c) => write_pod!(c, |v: i64| v.to_le_bytes(), 8),
            Column::Float32(c) => write_pod!(c, |v: f32| v.to_bits().to_le_bytes(), 4),
            Column::Float(c) => write_pod!(c, |v: f64| v.to_bits().to_le_bytes(), 8),
            Column::Str(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    // One grown-by-exactly reservation per value instead of two
                    // `extend_from_slice` calls: the second used to re-check
                    // (and possibly realloc) capacity for every row.
                    let bytes = value.as_bytes();
                    let at = out.len();
                    out.resize(at + 4 + bytes.len(), 0);
                    out[at..at + 4].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
                    out[at + 4..].copy_from_slice(bytes);
                }
            }
            Column::Bytes(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    let at = out.len();
                    out.resize(at + 4 + value.len(), 0);
                    out[at..at + 4].copy_from_slice(&(value.len() as u32).to_le_bytes());
                    out[at + 4..].copy_from_slice(&value);
                }
            }
            Column::Json(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row).compact();
                    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
                    out.extend_from_slice(value.as_bytes());
                }
            }
            Column::Decimal(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    out.extend_from_slice(&value.value.to_le_bytes());
                    out.extend_from_slice(&value.scale.to_le_bytes());
                }
            }
            Column::Date(c) => write_pod!(c, |v: ::common::DateT| v.value.to_le_bytes(), 4),
            Column::Time(c) => write_pod!(c, |v: ::common::TimeT| v.value.to_le_bytes(), 4),
            Column::DateTime(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    out.extend_from_slice(&value.date.to_le_bytes());
                    out.extend_from_slice(&value.time.to_le_bytes());
                }
            }
            Column::Timestamp(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    out.extend_from_slice(&value.date.to_le_bytes());
                    out.extend_from_slice(&value.time.to_le_bytes());
                }
            }
            Column::Interval(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    out.extend_from_slice(&value.value.to_le_bytes());
                    out.push(value.unit as u8);
                }
            }
            Column::Uuid(c) => {
                for row in 0..value_rows {
                    out.extend_from_slice(&value_at(c, row));
                }
            }
            Column::RowId(c) => {
                for row in 0..value_rows {
                    let value = value_at(c, row);
                    out.extend_from_slice(&value.segment_id.to_le_bytes());
                    out.extend_from_slice(&value.segment_offset.to_le_bytes());
                }
            }
            Column::HugeInt(_) | Column::Embedding(_) | Column::Array(_) | Column::Mixed(_) => {
                unreachable!("rejected by check_serializable")
            }
        }
        debug_assert_eq!(out.len() - start, self.get_size_in_bytes()?);
        Ok(())
    }

    /// C++ `ColumnVector::ReadAdv`: parses one frame written by
    /// [`Self::write_adv`]; returns the column and the consumed byte count.
    pub fn read_adv(input: &[u8]) -> Option<(Column, usize)> {
        let mut cursor = Cursor { buf: input, pos: 0 };
        let tag = cursor.u8()?;
        let constant = match cursor.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let rows = cursor.u32()? as usize;
        let bitmap = cursor.take(rows.div_ceil(8))?.to_vec();
        let valid = |row: usize| {
            bitmap
                .get(row / 8)
                .is_some_and(|byte| byte & (1 << (row % 8)) != 0)
        };
        let mut column = match tag {
            1 => Column::Bool(ColumnVector::new()),
            2 => Column::TinyInt(ColumnVector::new()),
            3 => Column::SmallInt(ColumnVector::new()),
            4 => Column::Int32(ColumnVector::new()),
            5 => Column::Int(ColumnVector::new()),
            6 => Column::Float32(ColumnVector::new()),
            7 => Column::Float(ColumnVector::new()),
            8 => Column::Str(ColumnVector::new()),
            9 => Column::Decimal(ColumnVector::new()),
            10 => Column::Date(ColumnVector::new()),
            11 => Column::Time(ColumnVector::new()),
            12 => Column::DateTime(ColumnVector::new()),
            13 => Column::Timestamp(ColumnVector::new()),
            14 => Column::Interval(ColumnVector::new()),
            15 => Column::Uuid(ColumnVector::new()),
            16 => Column::RowId(ColumnVector::new()),
            18 => Column::Bytes(ColumnVector::new()),
            22 => Column::Json(ColumnVector::new()),
            _ => return None,
        };
        column.initialize(
            if constant {
                ColumnVectorType::Constant
            } else {
                ColumnVectorType::Flat
            },
            DEFAULT_VECTOR_SIZE,
        );
        let value_rows = if constant { 1 } else { rows };
        macro_rules! read_pod {
            ($c:expr, $t:ty) => {
                for row in 0..value_rows {
                    let bytes = cursor.take(std::mem::size_of::<$t>())?;
                    let value = <$t>::from_le_bytes(bytes.try_into().ok()?);
                    $c.push(valid(row).then_some(value));
                }
            };
        }
        match &mut column {
            Column::Bool(c) => {
                for row in 0..value_rows {
                    let value = cursor.u8()? != 0;
                    c.push(valid(row).then_some(value));
                }
            }
            Column::TinyInt(c) => read_pod!(c, i8),
            Column::SmallInt(c) => read_pod!(c, i16),
            Column::Int32(c) => read_pod!(c, i32),
            Column::Int(c) => read_pod!(c, i64),
            Column::Float32(c) => {
                for row in 0..value_rows {
                    let bits = u32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(f32::from_bits(bits)));
                }
            }
            Column::Float(c) => {
                for row in 0..value_rows {
                    let bits = u64::from_le_bytes(cursor.take(8)?.try_into().ok()?);
                    c.push(valid(row).then_some(f64::from_bits(bits)));
                }
            }
            Column::Str(c) => {
                for row in 0..value_rows {
                    let len = cursor.u32()? as usize;
                    let text = String::from_utf8(cursor.take(len)?.to_vec()).ok()?;
                    c.push(valid(row).then_some(text));
                }
            }
            Column::Bytes(c) => {
                for row in 0..value_rows {
                    let len = cursor.u32()? as usize;
                    c.push(valid(row).then_some(cursor.take(len)?.to_vec()));
                }
            }
            Column::Json(c) => {
                for row in 0..value_rows {
                    let len = cursor.u32()? as usize;
                    let text = std::str::from_utf8(cursor.take(len)?).ok()?;
                    let value = ::common::json::parse(text)?;
                    c.push(valid(row).then_some(value));
                }
            }
            Column::Decimal(c) => {
                for row in 0..value_rows {
                    let value = i128::from_le_bytes(cursor.take(16)?.try_into().ok()?);
                    let scale = u32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(::common::DecimalT::new(value, scale)));
                }
            }
            Column::Date(c) => {
                for row in 0..value_rows {
                    let value = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(::common::DateT::new(value)));
                }
            }
            Column::Time(c) => {
                for row in 0..value_rows {
                    let value = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(::common::TimeT::new(value)));
                }
            }
            Column::DateTime(c) => {
                for row in 0..value_rows {
                    let date = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    let time = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(::common::DateTimeT::new(date, time)));
                }
            }
            Column::Timestamp(c) => {
                for row in 0..value_rows {
                    let date = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    let time = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(::common::TimestampT::new(date, time)));
                }
            }
            Column::Interval(c) => {
                for row in 0..value_rows {
                    let value = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    let unit = match cursor.u8()? {
                        1 => ::common::TimeUnit::Year,
                        2 => ::common::TimeUnit::Month,
                        3 => ::common::TimeUnit::Day,
                        4 => ::common::TimeUnit::Hour,
                        5 => ::common::TimeUnit::Minute,
                        6 => ::common::TimeUnit::Second,
                        _ => ::common::TimeUnit::Invalid,
                    };
                    c.push(valid(row).then_some(::common::IntervalT::with_unit(value, unit)));
                }
            }
            Column::Uuid(c) => {
                for row in 0..value_rows {
                    let mut value = [0u8; 16];
                    value.copy_from_slice(cursor.take(16)?);
                    c.push(valid(row).then_some(value));
                }
            }
            Column::RowId(c) => {
                for row in 0..value_rows {
                    let segment_id = u32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    let segment_offset = u32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
                    c.push(valid(row).then_some(RowIdT::new(segment_id, segment_offset)));
                }
            }
            Column::HugeInt(_) | Column::Embedding(_) | Column::Array(_) | Column::Mixed(_) => {
                return None
            }
        }
        if constant {
            // `push` fills a flat tail; rebuild the constant vector from its
            // single stored row.
            macro_rules! to_constant {
                ($c:expr) => {{
                    let value = $c.values().first().cloned().filter(|_| valid(0));
                    $c.clear();
                    $c.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
                    $c.set_value(0, value).ok()?;
                    $c.finalize(rows);
                }};
            }
            match &mut column {
                Column::Bool(c) => to_constant!(c),
                Column::TinyInt(c) => to_constant!(c),
                Column::SmallInt(c) => to_constant!(c),
                Column::Int32(c) => to_constant!(c),
                Column::Int(c) => to_constant!(c),
                Column::Float32(c) => to_constant!(c),
                Column::Float(c) => to_constant!(c),
                Column::Str(c) => to_constant!(c),
                Column::Bytes(c) => to_constant!(c),
                Column::Decimal(c) => to_constant!(c),
                Column::Date(c) => to_constant!(c),
                Column::Time(c) => to_constant!(c),
                Column::DateTime(c) => to_constant!(c),
                Column::Timestamp(c) => to_constant!(c),
                Column::Interval(c) => to_constant!(c),
                Column::Uuid(c) => to_constant!(c),
                Column::Json(c) => to_constant!(c),
                Column::RowId(c) => to_constant!(c),
                Column::HugeInt(_) | Column::Embedding(_) | Column::Array(_) | Column::Mixed(_) => {
                    return None
                }
            }
        }
        Some((column, cursor.pos))
    }
}

/// The value at `row`, or the placeholder written for a NULL slot.
fn value_at<T: Clone + Default>(c: &ColumnVector<T>, row: usize) -> T {
    c.get(row).cloned().unwrap_or_default()
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn u8(&mut self) -> Option<u8> {
        let value = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(value)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
}

/// One typed slot value, the Rust counterpart of the reference's `Value` at
/// the `DataBlock` boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockValue {
    Bool(bool),
    TinyInt(i8),
    SmallInt(i16),
    Int(i64),
    Int32(i32),
    HugeInt(i128),
    Float(f32),
    Double(f64),
    Decimal(::common::DecimalT),
    Str(String),
    Date(::common::DateT),
    Time(::common::TimeT),
    DateTime(::common::DateTimeT),
    Timestamp(::common::TimestampT),
    Interval(::common::IntervalT),
    Uuid([u8; 16]),
    Embedding(Vec<f32>),
    Array(Vec<i64>),
    Mixed(::common::MixedT),
    /// A parsed JSON document (C++ `Value` of `LogicalType::kJson`).
    Json(::common::json::Json),
    RowId(RowIdT),
    Null,
}

impl BlockValue {
    /// C++ `Value::StringToValue`: parses one text slot into the declared
    /// logical type. `None` for text that does not parse or for types without
    /// a text form here.
    pub fn parse_text(text: &str, logical_type: LogicalType) -> Option<BlockValue> {
        Some(match logical_type {
            LogicalType::Boolean => BlockValue::Bool(match text.trim() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return None,
            }),
            LogicalType::TinyInt => BlockValue::TinyInt(text.trim().parse().ok()?),
            LogicalType::SmallInt => BlockValue::SmallInt(text.trim().parse().ok()?),
            LogicalType::Integer => BlockValue::Int32(text.trim().parse().ok()?),
            LogicalType::BigInt => BlockValue::Int(text.trim().parse().ok()?),
            LogicalType::HugeInt => BlockValue::HugeInt(text.trim().parse().ok()?),
            LogicalType::Float => BlockValue::Float(text.trim().parse().ok()?),
            LogicalType::Double => BlockValue::Double(text.trim().parse().ok()?),
            LogicalType::Varchar => BlockValue::Str(text.to_string()),
            LogicalType::Json => BlockValue::Json(::common::json::parse(text)?),
            LogicalType::Date => {
                let mut date = ::common::DateT::default();
                date.from_string(text).ok()?;
                BlockValue::Date(date)
            }
            LogicalType::Time => BlockValue::Time(parse_time_text(text)?),
            LogicalType::DateTime => BlockValue::DateTime(parse_datetime_text(text)?),
            LogicalType::Timestamp => BlockValue::Timestamp(parse_timestamp_text(text)?),
            _ => return None,
        })
    }
}

/// C++ `TimeType::ConvertFromString` (`HH:MM:SS`): seconds since midnight.
fn parse_time_text(text: &str) -> Option<::common::TimeT> {
    let mut parts = text.trim().split(':');
    let hour: i32 = parts.next()?.trim().parse().ok()?;
    let minute: i32 = parts.next()?.trim().parse().ok()?;
    let second: i32 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    if !(0..=59).contains(&second) {
        return None;
    }
    Some(::common::TimeT::new(hour * 3600 + minute * 60 + second))
}

/// C++ `DateTimeType::FromString`: `YYYY-MM-DD HH:MM:SS`, with the time part
/// optional and defaulting to midnight.
fn parse_datetime_text(text: &str) -> Option<::common::DateTimeT> {
    let (date_text, time_text) = split_datetime_text(text)?;
    let mut date = ::common::DateT::default();
    date.from_string(date_text).ok()?;
    let time = match time_text {
        Some(t) => parse_time_text(t)?,
        None => ::common::TimeT::new(0),
    };
    Some(::common::DateTimeT::new(date.value, time.value))
}

/// C++ `TimestampType::FromString`: the same `YYYY-MM-DD HH:MM:SS` layout.
fn parse_timestamp_text(text: &str) -> Option<::common::TimestampT> {
    let (date_text, time_text) = split_datetime_text(text)?;
    let mut date = ::common::DateT::default();
    date.from_string(date_text).ok()?;
    let time = match time_text {
        Some(t) => parse_time_text(t)?,
        None => ::common::TimeT::new(0),
    };
    Some(::common::TimestampT::new(date.value, time.value))
}

fn split_datetime_text(text: &str) -> Option<(&str, Option<&str>)> {
    let text = text.trim();
    match text.find(' ') {
        Some(idx) => {
            let rest = text[idx + 1..].trim();
            Some((text[..idx].trim(), (!rest.is_empty()).then_some(rest)))
        }
        None => Some((text, None)),
    }
}

/// C++ `DataBlock`: a row-aligned set of typed columns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DataBlock {
    columns: Vec<Column>,
    row_count: usize,
    capacity: usize,
    /// C++ `finalized`: set by `Finalize`, cleared by any append/reset.
    finalized: bool,
}

impl DataBlock {
    /// C++ `DataBlock::Make(column_defs, capacity)`. The column vectors start
    /// empty; rows are appended with [`DataBlock::push_row`]. As in
    /// `DataBlock::Init`, uninitialized column vectors are made flat with the
    /// block capacity.
    pub fn new(mut columns: Vec<Column>, capacity: usize) -> Self {
        for column in &mut columns {
            if column.vector_type() == ColumnVectorType::Invalid {
                column.initialize(ColumnVectorType::Flat, capacity);
            }
        }
        Self {
            columns,
            row_count: 0,
            capacity,
            finalized: false,
        }
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// C++: `DataBlock::AppendColumns` — appends the selected columns of
    /// `other`. The two blocks must hold the same number of rows.
    pub fn append_columns(&mut self, other: &DataBlock, indexes: &[usize]) -> bool {
        if self.row_count != other.row_count {
            return false;
        }
        let mut added = Vec::with_capacity(indexes.len());
        for &idx in indexes {
            match other.columns.get(idx) {
                Some(column) => added.push(column.clone()),
                None => return false,
            }
        }
        self.columns.extend(added);
        true
    }

    pub fn column(&self, index: usize) -> Option<&Column> {
        self.columns.get(index)
    }

    /// C++ `DataBlock::row_count()`.
    pub fn row_count(&self) -> usize {
        self.row_count
    }

    /// C++ `DataBlock::capacity()`.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_full(&self) -> bool {
        self.row_count >= self.capacity
    }

    /// C++ `DataBlock::Finalized()`.
    pub fn is_finalized(&self) -> bool {
        self.finalized
    }

    /// C++ `DataBlock::AppendValue`/`AppendRow` for one slot. Every column must
    /// receive a value (or NULL) per row, as in the reference.
    pub fn push_slot(&mut self, column: usize, text: Option<&str>) {
        let Some(col) = self.columns.get_mut(column) else {
            return;
        };
        col.push_text(text);
        self.finalized = false;
    }

    /// C++ `DataBlock::Finalize`: all columns have the same length.
    pub fn finalize(&mut self) {
        self.row_count = self.columns.iter().map(Column::len).max().unwrap_or(0);
        if self.capacity == 0 {
            self.capacity = self.row_count;
        }
        self.finalized = true;
    }

    /// C++ `DataBlock::GetValue(column, row)`, rendered as text.
    pub fn value_text(&self, column: usize, row: usize) -> Option<String> {
        self.columns.get(column)?.value_text(row)
    }

    /// C++ `DataBlock::Reset`.
    pub fn reset(&mut self) {
        for column in &mut self.columns {
            column.clear();
        }
        self.row_count = 0;
        self.finalized = false;
    }

    /// C++ `DataBlock::AppendValue(column, value)`: the column index must be
    /// valid and the column vector must still have capacity (the reference
    /// raises `UnrecoverableError` for both).
    pub fn append_value(&mut self, column: usize, value: BlockValue) -> Result<(), String> {
        if column >= self.columns.len() {
            return Err(format!(
                "Attempt to access invalid column index: {column} in column count: {}",
                self.columns.len()
            ));
        }
        let len = self.columns[column].len();
        if len >= self.capacity {
            return Err(format!(
                "Exceed the column vector capacity.({len}/{})",
                self.capacity
            ));
        }
        self.columns[column]
            .push_block_value(value)
            .map_err(|_| format!("value type does not match column {column}"))?;
        self.finalized = false;
        Ok(())
    }

    /// C++ `DataBlock::SetValue(column, row, value)`: an invalid column or a
    /// row outside the already-appended region is an error.
    pub fn set_value(
        &mut self,
        column: usize,
        row: usize,
        value: BlockValue,
    ) -> Result<(), String> {
        if column >= self.columns.len() {
            return Err(format!(
                "Attempt to access invalid column index: {column} in column count: {}",
                self.columns.len()
            ));
        }
        self.columns[column].set_value(row, value)
    }

    /// C++ `DataBlock::GetValue(column, row)`.
    pub fn get_value(&self, column: usize, row: usize) -> Option<BlockValue> {
        self.columns.get(column)?.get_value_by_index(row)
    }

    /// Approximate heap bytes, for the buffer-manager budget.
    pub fn mem_used(&self) -> usize {
        self.columns.iter().map(Column::mem_used).sum()
    }

    /// C++ `DataBlock::FillRowIDVector` (`data_block_impl.cpp:254`): appends one
    /// `(INVALID_SEGMENT_ID, block_id * DEFAULT_BLOCK_CAPACITY + offset)` id per
    /// row. The intermediate table uses these ids for its order-by result.
    pub fn fill_row_id_vector(&self, row_ids: &mut Vec<RowIdT>, block_id: u32) {
        let start = block_id * crate::format::DEFAULT_BLOCK_CAPACITY as u32;
        for offset in 0..self.row_count as u32 {
            row_ids.push(RowIdT::new(u32::MAX, start + offset));
        }
    }

    /// C++ `DataBlock::GetSizeInBytes`: the `i32` column count followed by each
    /// column vector's frame.
    pub fn get_size_in_bytes(&self) -> Result<usize, String> {
        let mut size = std::mem::size_of::<i32>();
        for column in &self.columns {
            size += column.get_size_in_bytes()?;
        }
        Ok(size)
    }

    /// C++ `DataBlock::WriteAdv`: appends the `i32` column count and every
    /// column's frame to `out`.
    pub fn write_adv(&self, out: &mut Vec<u8>) -> Result<(), String> {
        out.extend_from_slice(&(self.columns.len() as i32).to_le_bytes());
        for column in &self.columns {
            column.write_adv(out)?;
        }
        Ok(())
    }

    /// C++ `DataBlock::ReadAdv`: reads a block written by [`Self::write_adv`]
    /// and returns it with the number of bytes consumed.
    pub fn read_adv(input: &[u8]) -> Option<(DataBlock, usize)> {
        if input.len() < std::mem::size_of::<i32>() {
            return None;
        }
        let column_count = i32::from_le_bytes(input[..4].try_into().ok()?) as usize;
        let mut offset = 4;
        let mut columns = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            let (column, consumed) = Column::read_adv(&input[offset..])?;
            offset += consumed;
            columns.push(column);
        }
        let mut block = DataBlock::new(columns, 0);
        block.finalize();
        Some((block, offset))
    }
}

/// C++: `DataBlockTest.test1` (`storage/definition/data_block_ut.cpp`):
/// every supported column type appends and reads back in one row block. The
/// geo columns of the reference test are excluded by scope.
#[cfg(test)]
#[path = "data_block_data_block_reference_suite_ut.rs"]
mod data_block_reference_suite;

#[cfg(test)]
#[path = "data_block_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[path = "data_block_reference_suite_ut.rs"]
mod reference_suite;
