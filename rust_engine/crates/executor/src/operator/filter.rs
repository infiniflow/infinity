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

//! `PhysicalFilter` (`physical_filter_impl.cpp:55`): keeps the rows whose
//! predicate holds, leaving the column layout untouched.

use ::common::Result;
use expression::{Expr, Value};

use super::{OperatorContext, OperatorStates, PhysicalOperator, PhysicalOperatorType};
use crate::chunk::DataChunk;

/// A filter operator.
#[derive(Debug, Clone)]
pub struct Filter {
    predicate: Expr,
}

impl Filter {
    pub fn new(predicate: Expr) -> Self {
        Self { predicate }
    }

    fn filter(&self, block: &DataChunk) -> Result<DataChunk> {
        let mut out = DataChunk::with_capacity(block.column_count(), block.capacity());
        for row in 0..block.row_count() {
            let cells: Vec<Value> = (0..block.column_count())
                .map(|column| block.get(row, column).unwrap_or(Value::Null))
                .collect();
            if self.predicate.eval_predicate(&cells) {
                out.push_row(&cells)?;
            }
        }
        out.finalize();
        Ok(out)
    }
}

impl PhysicalOperator for Filter {
    fn operator_type(&self) -> PhysicalOperatorType {
        PhysicalOperatorType::Filter
    }

    /// Row-local and stateless, so a tasklet can run its own copy.
    fn fork(&self) -> Option<Box<dyn PhysicalOperator>> {
        Some(Box::new(self.clone()))
    }

    fn output_names(&self) -> Vec<String> {
        // A filter does not rename anything; the names come from the operator
        // below (C++ delegates `GetOutputNames` to `left_`).
        Vec::new()
    }

    fn execute(
        &self,
        _ctx: &mut OperatorContext,
        states: &mut OperatorStates,
        id: usize,
    ) -> Result<bool> {
        let prev_complete = states.prev_complete(id);
        let empty_source = states.prev_empty_source(id);
        let blocks = states.take_prev(id);

        let mut output = Vec::with_capacity(blocks.len());
        for block in &blocks {
            output.push(self.filter(block)?);
        }

        let state = states.state_mut(id);
        state.empty_source = empty_source;
        state.data_blocks.extend(output);
        if prev_complete {
            state.set_complete();
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "filter_tests_ut.rs"]
mod tests;
