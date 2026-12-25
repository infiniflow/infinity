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

//! `PhysicalLimit` (`physical_limit_impl.cpp:161`) and its `UnSyncCounter`.

use std::cell::Cell;

use ::common::Result;

use super::{OperatorContext, OperatorStates, PhysicalOperator, PhysicalOperatorType};
use crate::chunk::DataChunk;

/// `UnSyncCounter` (`physical_limit.cppm:71`, `physical_limit_impl.cpp:92`): the
/// offset/limit budget that is consumed block by block.
///
/// Keeping the reference's shape matters: `offset`/`limit` are *budgets* that
/// shrink as blocks arrive, which is what makes `OFFSET 10000` skip whole
/// blocks without touching their rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnSyncCounter {
    offset: i64,
    limit: i64,
    total_hits_count: usize,
}

impl UnSyncCounter {
    pub fn new(offset: u64, limit: u64) -> Self {
        Self {
            offset: offset.min(i64::MAX as u64) as i64,
            limit: limit.min(i64::MAX as u64) as i64,
            total_hits_count: 0,
        }
    }

    /// Rows to skip at the front of a `row_count`-row batch.
    pub fn offset(&mut self, row_count: usize) -> usize {
        if self.offset <= 0 {
            return 0;
        }
        let last_offset = self.offset - row_count as i64;
        if last_offset > 0 {
            self.offset = last_offset;
            row_count
        } else {
            let result = self.offset as usize;
            self.offset = 0;
            result
        }
    }

    /// Rows to keep at the back of a `row_count`-row batch.
    pub fn limit(&mut self, row_count: usize) -> usize {
        if self.limit <= 0 {
            return 0;
        }
        let last_limit = self.limit - row_count as i64;
        if last_limit > 0 {
            self.limit = last_limit;
            row_count
        } else {
            let result = self.limit as usize;
            self.limit = 0;
            result
        }
    }

    /// `UnSyncCounter::IsLimitOver`.
    pub fn is_limit_over(&self) -> bool {
        self.limit == 0
    }

    /// `LimitCounter::AddHitsCount`: every input row counts, kept or not.
    pub fn add_hits_count(&mut self, row_count: usize) {
        self.total_hits_count += row_count;
    }

    pub fn total_hits_count(&self) -> usize {
        self.total_hits_count
    }
}

/// A limit/offset operator.
#[derive(Debug)]
pub struct Limit {
    offset: u64,
    limit: u64,
    /// `LIMIT` over `SEARCH`: the counter has to see every input row to report
    /// the total hit count, so it must not stop early
    /// (`physical_limit_impl.cpp:209`).
    total_hits_count_flag: bool,
    counter: Cell<UnSyncCounter>,
}

impl Limit {
    pub fn new(offset: u64, limit: u64) -> Self {
        Self {
            offset,
            limit,
            total_hits_count_flag: false,
            counter: Cell::new(UnSyncCounter::new(offset, limit)),
        }
    }

    /// A limit that counts every input row instead of stopping at `limit`
    /// (C++ `total_hits_count_flag_`).
    pub fn counting_hits(offset: u64, limit: u64) -> Self {
        Self {
            total_hits_count_flag: true,
            ..Self::new(offset, limit)
        }
    }
}

impl PhysicalOperator for Limit {
    fn operator_type(&self) -> PhysicalOperatorType {
        PhysicalOperatorType::Limit
    }

    fn output_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn init(&mut self) -> Result<()> {
        // `PhysicalLimit::Init` rebuilds the counter from the offset/limit
        // expressions on every run.
        self.counter = Cell::new(UnSyncCounter::new(self.offset, self.limit));
        Ok(())
    }

    fn execute(
        &self,
        _ctx: &mut OperatorContext,
        states: &mut OperatorStates,
        id: usize,
    ) -> Result<bool> {
        let prev_complete = states.prev_complete(id);
        let input = states.take_prev(id);
        let input_row_count: usize = input.iter().map(DataChunk::row_count).sum();

        let mut counter = self.counter.get();
        // A counting limit reports every input row, including a whole batch
        // skipped by OFFSET (`LimitCounter::AddHitsCount`).
        if self.total_hits_count_flag {
            counter.add_hits_count(input_row_count);
        }
        let mut offset = counter.offset(input_row_count);
        let mut output = Vec::new();
        if offset < input_row_count {
            let mut limit = counter.limit(input_row_count - offset);
            // Skip whole blocks while the offset budget lasts
            // (`physical_limit_impl.cpp:180`).
            let mut block_start = input.len();
            for (index, block) in input.iter().enumerate() {
                if offset >= block.row_count() {
                    offset -= block.row_count();
                } else {
                    block_start = index;
                    break;
                }
            }
            for block in &input[block_start..] {
                if block.row_count() == 0 {
                    continue;
                }
                let append_count = (block.row_count() - offset).min(limit);
                let mut chunk = DataChunk::with_capacity(block.column_count(), block.capacity());
                chunk.append_with(block, offset, append_count)?;
                chunk.finalize();
                output.push(chunk);
                offset = 0;
                limit -= append_count;
                if limit == 0 {
                    break;
                }
            }
        }
        self.counter.set(counter);

        let state = states.state_mut(id);
        state.data_blocks.extend(output);
        // `physical_limit_impl.cpp:209` completes as soon as the budget is
        // spent, but a `LIMIT` that has to report the total hit count must see
        // every input row first, so it only stops with the input.
        if prev_complete || (counter.is_limit_over() && !self.total_hits_count_flag) {
            if self.total_hits_count_flag {
                state.total_hits_count_flag = true;
                state.total_hits_count = counter.total_hits_count();
            }
            state.set_complete();
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "limit_tests_ut.rs"]
mod tests;
