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

//! `PhysicalProject` (`physical_project_impl.cpp:53`): evaluates one expression
//! per output column, emitting one row per input row.

use ::common::Result;
use expression::{Expr, Value};

use super::{OperatorContext, OperatorStates, PhysicalOperator, PhysicalOperatorType};
use crate::chunk::DataChunk;

#[cfg(test)]
thread_local! {
    static PROJECTED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Rows evaluated by projections, so a test can show that LIMIT stops the work
/// early.
#[cfg(test)]
pub fn projected_rows() -> usize {
    PROJECTED_ROWS.with(|rows| rows.get())
}

/// A projection operator.
#[derive(Debug, Clone)]
pub struct Projection {
    exprs: Vec<Expr>,
    names: Vec<String>,
}

impl Projection {
    pub fn new(exprs: Vec<Expr>, names: Vec<String>) -> Self {
        Self { exprs, names }
    }

    /// Whether this is a positional `SELECT *` over an equally wide input: the
    /// chunks can then be handed on untouched instead of copied cell by cell.
    fn is_identity(&self, block: &DataChunk) -> bool {
        self.exprs.len() == block.column_count()
            && self
                .exprs
                .iter()
                .enumerate()
                .all(|(i, expr)| matches!(expr, Expr::Column(j) if *j == i))
    }

    fn project(&self, block: DataChunk) -> Result<DataChunk> {
        if self.is_identity(&block) {
            return Ok(block);
        }
        #[cfg(test)]
        PROJECTED_ROWS.with(|rows| rows.set(rows.get() + block.row_count()));
        let mut out = DataChunk::with_capacity(self.exprs.len(), block.capacity());
        for row in 0..block.row_count() {
            let input: Vec<_> = (0..block.column_count())
                .map(|column| block.get(row, column).unwrap_or(Value::Null))
                .collect();
            let projected: Vec<_> = self.exprs.iter().map(|expr| expr.eval(&input)).collect();
            out.push_row(&projected)?;
        }
        out.finalize();
        Ok(out)
    }
}

impl PhysicalOperator for Projection {
    fn operator_type(&self) -> PhysicalOperatorType {
        PhysicalOperatorType::Projection
    }

    /// Row-local and stateless, so a tasklet can run its own copy.
    fn fork(&self) -> Option<Box<dyn PhysicalOperator>> {
        Some(Box::new(self.clone()))
    }

    fn output_width(&self, _input: usize) -> usize {
        self.exprs.len()
    }

    fn output_names(&self) -> Vec<String> {
        self.names.clone()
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

        let mut output = Vec::with_capacity(blocks.len().max(1));
        if empty_source {
            // The reference appends one default block so the output schema
            // survives an empty relation (`physical_project_impl.cpp:56`).
            let mut block = DataChunk::new(self.exprs.len());
            block.finalize();
            output.push(block);
        } else {
            for block in blocks {
                output.push(self.project(block)?);
            }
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
#[path = "project_tests_ut.rs"]
mod tests;
