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

//! `PhysicalTop` (`physical_top_impl.cpp:437`): sort and limit fused.
//!
//! The reference accumulates every input block in the operator state and only
//! sorts when the input is complete (`execution_count_`, `TopSolver::Finalize`),
//! then drops the first `offset_` rows. Doing the same here means the sorted
//! result is materialised once instead of being copied out of a full sort by a
//! `Limit` above it.
//!
//! Ties keep insertion order: the sort below is the stable one the stage
//! pipeline uses, which is the C++ `CompareTwoRowAndPreferLeft` rule.

use ::common::Result;
use expression::Expr;

use super::{OperatorContext, OperatorStates, PhysicalOperator, PhysicalOperatorType};
use crate::chunk::DataChunk;

/// A sort + limit operator.
#[derive(Debug, Clone)]
pub struct Top {
    keys: Vec<(Expr, bool)>,
    limit: u64,
    offset: u64,
    /// `LIMIT` over `SEARCH`: count every input row (`physical_top_impl.cpp:462`).
    total_hits_count_flag: bool,
}

impl Top {
    pub fn new(keys: Vec<(Expr, bool)>, limit: u64, offset: u64) -> Self {
        Self {
            keys,
            limit,
            offset,
            total_hits_count_flag: false,
        }
    }

    /// A top that also counts its input rows.
    pub fn counting_hits(keys: Vec<(Expr, bool)>, limit: u64, offset: u64) -> Self {
        Self {
            total_hits_count_flag: true,
            ..Self::new(keys, limit, offset)
        }
    }
}

impl PhysicalOperator for Top {
    fn operator_type(&self) -> PhysicalOperatorType {
        PhysicalOperatorType::Top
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
        let hits: usize = input.iter().map(DataChunk::row_count).sum();
        let width = input
            .first()
            .map(DataChunk::column_count)
            .or_else(|| {
                states
                    .state_mut(id)
                    .data_blocks
                    .first()
                    .map(DataChunk::column_count)
            })
            .unwrap_or(0);

        let state = states.state_mut(id);
        state.data_blocks.extend(input);
        if self.total_hits_count_flag {
            state.total_hits_count_flag = true;
            state.total_hits_count += hits;
        }
        if !prev_complete {
            // Nothing to emit yet; the reference returns false until the last
            // input block has arrived.
            return Ok(false);
        }

        let mut rows = DataChunk::collect_rows(std::mem::take(&mut state.data_blocks))?;
        crate::sort_rows(&mut rows, &self.keys);
        let start = (self.offset as usize).min(rows.len());
        let end = self
            .offset
            .saturating_add(self.limit)
            .min(rows.len() as u64) as usize;
        let end = end.max(start);
        rows.truncate(end);
        rows.drain(..start);
        state.data_blocks = DataChunk::from_rows(width, rows)?;
        state.set_complete();
        Ok(true)
    }
}

#[cfg(test)]
#[path = "top_tests_ut.rs"]
mod tests;
