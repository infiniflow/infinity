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

//! The chunk the physical operators exchange.
//!
//! Mirrors the reference `DataBlock` (`src/storage/data_block.cppm`): a
//! column-major batch of at most [`DEFAULT_VECTOR_SIZE`] rows that is filled by
//! one operator and consumed by the next.
//!
//! The cells live in typed column buffers ([`ColumnData`]), not in `Value`
//! rows: a scan decodes a block once, an operator that needs a row (filter,
//! sort, aggregate) materialises the cells it reads, and a fragment's output is
//! the concatenation of its chunks into a [`crate::columnar::Batch`] - no step
//! builds a `Value` per cell the query does not look at.

use ::common::{Error, Result};
use expression::Value;

use crate::columnar::{column_for_rows, Batch, ColumnData};
use crate::engine::pg_compat::materialization;

/// `DEFAULT_BLOCK_CAPACITY` / `DEFAULT_VECTOR_SIZE`
/// (`src/common/default_values.cppm:58`): the row count of one chunk.
pub use storage::data_block::DEFAULT_VECTOR_SIZE;

/// A column-major batch of rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataChunk {
    /// One typed buffer per column, each with `row_count` cells.
    columns: Vec<ColumnData>,
    capacity: usize,
    row_count: usize,
}

impl DataChunk {
    /// An empty chunk with `column_count` columns, sized for
    /// [`DEFAULT_VECTOR_SIZE`] rows.
    pub fn new(column_count: usize) -> Self {
        Self::with_capacity(column_count, DEFAULT_VECTOR_SIZE)
    }

    /// An empty chunk with `column_count` columns that can hold `capacity` rows.
    ///
    /// The buffers start as `i64` and widen as rows arrive (see
    /// [`ColumnData::push_value`]); [`DataChunk::from_rows`] picks the types up
    /// front when the rows are already known.
    pub fn with_capacity(column_count: usize, capacity: usize) -> Self {
        Self {
            columns: (0..column_count).map(|_| ColumnData::empty()).collect(),
            capacity,
            row_count: 0,
        }
    }

    /// Number of columns.
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// The column buffers (C++ `DataBlock::column_vectors_`).
    pub fn columns(&self) -> &[ColumnData] {
        &self.columns
    }

    /// Number of rows currently in the chunk.
    pub fn row_count(&self) -> usize {
        self.row_count
    }

    /// Maximum row count (C++ `capacity_`).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Rows that can still be appended before [`DataChunk::is_full`].
    pub fn available_capacity(&self) -> usize {
        self.capacity - self.row_count
    }

    /// Whether the chunk holds [`DataChunk::capacity`] rows.
    pub fn is_full(&self) -> bool {
        self.row_count >= self.capacity
    }

    /// Appends one row. Fails when the chunk is full or the row's width does not
    /// match the chunk's column count.
    pub fn push_row(&mut self, row: &[Value]) -> Result<()> {
        if row.len() != self.columns.len() {
            return Err(Error::Invalid(format!(
                "data chunk has {} columns, row has {}",
                self.columns.len(),
                row.len()
            )));
        }
        if self.is_full() {
            return Err(Error::Invalid(format!(
                "data chunk is full ({} rows)",
                self.capacity
            )));
        }
        materialization::reserve_row(row)?;
        for (column, value) in self.columns.iter_mut().zip(row) {
            column.push_value(value);
        }
        self.row_count += 1;
        Ok(())
    }

    /// Appends `count` rows of `other`, starting at row `offset`
    /// (C++ `DataBlock::AppendWith`). The count is clamped to what `other` still
    /// has and what this chunk can still hold.
    pub fn append_with(&mut self, other: &DataChunk, offset: usize, count: usize) -> Result<()> {
        if offset >= other.row_count {
            return Ok(());
        }
        let count = count
            .min(other.row_count - offset)
            .min(self.available_capacity());
        if count == 0 {
            return Ok(());
        }
        other.reserve_row_copy(offset, count)?;
        let order: Vec<usize> = (offset..offset + count).collect();
        for (dst, src) in self.columns.iter_mut().zip(&other.columns) {
            let part = src.permute(&order);
            dst.append(&part);
        }
        self.row_count += count;
        Ok(())
    }

    /// The cell at `(row, column)`.
    pub fn get(&self, row: usize, column: usize) -> Option<Value> {
        if row >= self.row_count {
            return None;
        }
        self.columns.get(column).map(|c| c.value_at(row))
    }

    /// Row `row` as an owned slice, in column order.
    pub fn row(&self, row: usize) -> Option<Vec<Value>> {
        if row >= self.row_count {
            return None;
        }
        Some(self.columns.iter().map(|c| c.value_at(row)).collect())
    }

    /// Marks the chunk ready for consumption (C++ `DataBlock::Finalize`). The
    /// chunk is already consistent after every append, so this is a no-op kept
    /// for parity with the operator calls.
    pub fn finalize(&mut self) {}

    /// Drops every row, keeping the columns and their capacity.
    pub fn reset(&mut self) {
        for column in &mut self.columns {
            // Every variant, not just the one this buffer happens to hold: a
            // reused chunk hands out its old cells when a column keeps its
            // values, and a pending `Empty { nulls }` would count as a row.
            *column = column.same_shape_empty();
        }
        self.row_count = 0;
    }

    /// Row-major view of the chunk.
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        (0..self.row_count)
            .map(|r| self.columns.iter().map(|c| c.value_at(r)).collect())
            .collect()
    }

    pub(crate) fn into_rows_checked(self) -> Result<Vec<Vec<Value>>> {
        self.reserve_row_copy(0, self.row_count)?;
        Ok(self.into_rows())
    }

    pub(crate) fn collect_rows(blocks: impl IntoIterator<Item = Self>) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        for block in blocks {
            rows.extend(block.into_rows_checked()?);
        }
        Ok(rows)
    }

    pub(crate) fn reserve_row_copy(&self, offset: usize, count: usize) -> Result<()> {
        if !materialization::active() {
            return Ok(());
        }
        let slots = size_of::<Vec<Value>>()
            .saturating_add(self.columns.len().saturating_mul(size_of::<Value>()))
            .saturating_mul(count);
        let text_bytes = self
            .columns
            .iter()
            .filter_map(|column| match column {
                ColumnData::Utf8 { text, .. } => Some(text),
                _ => None,
            })
            .flat_map(|text| (offset..offset + count).map(|row| text.get(row).len()))
            .fold(0_usize, usize::saturating_add);
        materialization::reserve(slots.saturating_add(text_bytes).saturating_mul(2))
    }

    /// The chunk as a result block: the same columns, no copying.
    pub fn into_batch(self, columns: Vec<String>) -> Batch {
        Batch::new(columns, self.columns, self.row_count)
    }

    /// Splits `rows` into chunks of [`DEFAULT_VECTOR_SIZE`] rows. An empty input
    /// produces no chunk.
    pub fn from_rows(column_count: usize, rows: Vec<Vec<Value>>) -> Result<Vec<DataChunk>> {
        let mut chunks: Vec<DataChunk> = Vec::new();
        let mut current = Self::typed(column_count, &rows);
        for row in rows {
            if current.is_full() {
                current.finalize();
                chunks.push(std::mem::replace(
                    &mut current,
                    DataChunk::new(column_count),
                ));
            }
            // A row of the wrong width would silently desynchronise the chunk;
            // pad/truncate it instead (the source rows always come from one
            // materialised relation, so this is a defensive guard only).
            let mut row = row;
            row.resize(column_count, Value::Null);
            current.push_row(&row)?;
        }
        if current.row_count() > 0 {
            current.finalize();
            chunks.push(current);
        }
        Ok(chunks)
    }

    /// A chunk whose columns already carry the types the rows ask for, so the
    /// first `push_row` does not have to widen them.
    fn typed(column_count: usize, rows: &[Vec<Value>]) -> DataChunk {
        // Every column is typed from all the rows, not from the first one: a
        // leading NULL says nothing about the column, and a probe that saw only
        // NULL typed it `i64`, so later `true`s were stored as `1`.
        let columns = (0..column_count)
            .map(|c| ColumnData::empty_like(&column_for_rows(rows, c)))
            .collect();
        DataChunk {
            columns,
            capacity: DEFAULT_VECTOR_SIZE,
            row_count: 0,
        }
    }
}

#[cfg(test)]
#[path = "chunk_tests_ut.rs"]
mod tests;
