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

//! `PhysicalSort`: chunked runs plus a k-way merge.
//!
//! The stage pipeline sorted the whole relation with one `sort_by` over all
//! rows. This operator sorts one chunk at a time and merges the sorted runs,
//! which is the reference's shape (`PhysicalSort` materialises blocks and
//! `PhysicalMergeSort` merges them; ties go to the left/earlier run, exactly
//! like `CompareTwoRowAndPreferLeft`).
//!
//! Stability is what the ORDER BY ties depend on: each run is sorted with the
//! shared stable comparison (so rows inside a run keep their input order), and
//! the merge takes the earlier run on a full tie while the runs are the input
//! chunks in order. The merged result is therefore the same sequence a single
//! stable sort over the whole relation produces.
//!
//! A relation that fits in one chunk is sorted in place and never merged.

#[cfg(test)]
use std::cell::Cell;

use ::common::Result;
use expression::{Expr, Value};

use super::{OperatorContext, OperatorStates, PhysicalOperator, PhysicalOperatorType};
use crate::chunk::DataChunk;

#[cfg(test)]
thread_local! {
    static LAST_RUNS: Cell<usize> = const { Cell::new(0) };
}

/// How many sorted runs the last sort merged (1 when no merge was needed).
#[cfg(test)]
pub fn last_run_count() -> usize {
    LAST_RUNS.with(|runs| runs.get())
}

/// A sort operator.
#[derive(Debug, Clone)]
pub struct Sort {
    keys: Vec<(Expr, bool)>,
    /// Rows per run: the chunk the input arrives in, so a run never exceeds what
    /// one chunk holds.
    run_capacity: usize,
}

impl Sort {
    pub fn new(keys: Vec<(Expr, bool)>) -> Self {
        Self {
            keys,
            run_capacity: crate::chunk::DEFAULT_VECTOR_SIZE,
        }
    }

    /// Sorts every accumulated block, returns the merged blocks.
    fn sort_blocks(&self, blocks: Vec<DataChunk>, width: usize) -> Result<Vec<DataChunk>> {
        // One run per input chunk, sorted in place; the chunk is dropped as soon
        // as its rows have been converted.
        let mut runs: Vec<std::vec::IntoIter<Vec<Value>>> = blocks
            .into_iter()
            .filter(|block| block.row_count() > 0)
            .map(|block| {
                let mut rows = block.into_rows_checked()?;
                rows.sort_by(|a, b| crate::compare_rows(a, b, &self.keys));
                Ok(rows.into_iter())
            })
            .collect::<Result<_>>()?;
        #[cfg(test)]
        LAST_RUNS.with(|count| count.set(runs.len()));

        if runs.is_empty() {
            let mut block = DataChunk::new(width);
            block.finalize();
            return Ok(vec![block]);
        }
        if runs.len() == 1 {
            // Everything fit in one block: no merge needed.
            let rows: Vec<Vec<Value>> = runs.pop().expect("one run").collect();
            return DataChunk::from_rows(width, rows);
        }

        let mut merged: Vec<DataChunk> = Vec::new();
        let mut block = DataChunk::with_capacity(width, self.run_capacity);
        loop {
            // Pick the earliest run whose head is the smallest. Scanning the
            // heads keeps the tie rule obvious; the run count is the relation
            // size over the chunk size, so it stays small.
            let mut best: Option<usize> = None;
            for (index, run) in runs.iter().enumerate() {
                let Some(head) = run.as_slice().first() else {
                    continue;
                };
                best = match best {
                    None => Some(index),
                    Some(current) => {
                        let current_head = runs[current]
                            .as_slice()
                            .first()
                            .expect("chosen run still has a head");
                        // A tie keeps the earlier run, which preserves the
                        // global input order.
                        if crate::compare_rows(head, current_head, &self.keys)
                            == std::cmp::Ordering::Less
                        {
                            Some(index)
                        } else {
                            Some(current)
                        }
                    }
                };
            }
            let Some(index) = best else { break };
            let row = runs[index].next().expect("head exists");
            if block.is_full() {
                block.finalize();
                merged.push(std::mem::replace(
                    &mut block,
                    DataChunk::with_capacity(width, self.run_capacity),
                ));
            }
            block.push_row(&row)?;
        }
        if block.row_count() > 0 || merged.is_empty() {
            block.finalize();
            merged.push(block);
        }
        Ok(merged)
    }
}

impl PhysicalOperator for Sort {
    fn operator_type(&self) -> PhysicalOperatorType {
        PhysicalOperatorType::Sort
    }

    fn output_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn execute(
        &self,
        _ctx: &mut OperatorContext,
        states: &mut OperatorStates,
        id: usize,
    ) -> Result<bool> {
        let prev_complete = states.prev_complete(id);
        let input = states.take_prev(id);
        let state = states.state_mut(id);
        let width = input
            .first()
            .map(DataChunk::column_count)
            .or_else(|| state.data_blocks.first().map(DataChunk::column_count))
            .unwrap_or(0);
        state.data_blocks.extend(input);
        if !prev_complete {
            // Keep accumulating; nothing can be emitted before the last chunk.
            return Ok(false);
        }
        let blocks = std::mem::take(&mut state.data_blocks);
        state.data_blocks = self.sort_blocks(blocks, width)?;
        state.set_complete();
        Ok(true)
    }
}

#[cfg(test)]
#[path = "sort_tests_ut.rs"]
mod tests;
