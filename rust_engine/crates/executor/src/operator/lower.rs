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

//! Lowers a [`LogicalPlan`] into the physical operator chain and the source it
//! reads from.
//!
//! The reference builds this chain in `PhysicalPlanner` and the fragment context
//! wires one state per operator (`fragment_context_impl.cpp:494`). `lower` is
//! total: every `LogicalPlan` node maps onto an operator or onto the fragment's
//! source.

use ::common::Result;
use expression::Value;
use planner::LogicalPlan;

use super::aggregate::Aggregate;
use super::filter::Filter;
use super::limit::Limit;
use super::project::Projection;
use super::sort::Sort;
use super::top::Top;
use super::PhysicalOperator;

/// The relation under the operator chain, in the shape the source operator
/// needs. The plan-time scan parameters (index candidate, override rows, …)
/// stay with the caller, which owns them.
#[derive(Debug, Clone)]
pub enum SourceKind {
    Values {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Table {
        table: String,
        columns: Vec<String>,
    },
    CrossProduct {
        columns: Vec<String>,
        tables: Vec<(String, Vec<String>)>,
    },
    Join {
        columns: Vec<String>,
        left: String,
        right: String,
        /// Columns each side's scan produces after pruning, used to line the
        /// fetched rows up with the pruned scan (C++ `BindingRemapper`).
        left_columns: Vec<String>,
        right_columns: Vec<String>,
        left_key: usize,
        right_key: usize,
        left_width: usize,
    },
}

impl SourceKind {
    /// The columns the source emits.
    pub fn columns(&self) -> &[String] {
        match self {
            SourceKind::Values { columns, .. }
            | SourceKind::Table { columns, .. }
            | SourceKind::CrossProduct { columns, .. }
            | SourceKind::Join { columns, .. } => columns,
        }
    }
}

/// A lowered plan: the operator chain in execution order (scan first), the
/// names of the columns it produces, and the source it reads from.
pub struct Lowered {
    pub operators: Vec<Box<dyn PhysicalOperator>>,
    pub names: Vec<String>,
    pub source: SourceKind,
}

/// The operator chain for `plan`.
pub fn lower(plan: &LogicalPlan) -> Result<Lowered> {
    // Built root-first while walking the plan downwards, then reversed.
    let mut operators: Vec<Box<dyn PhysicalOperator>> = Vec::new();
    // The output names are the ones of the projection nearest the root.
    let mut names: Option<Vec<String>> = None;
    let mut cursor = plan;
    loop {
        match cursor {
            LogicalPlan::Projection {
                input,
                exprs,
                names: projection_names,
            } => {
                if names.is_none() {
                    names = Some(projection_names.clone());
                }
                operators.push(Box::new(Projection::new(
                    exprs.clone(),
                    projection_names.clone(),
                )));
                cursor = input;
            }
            LogicalPlan::Filter { input, predicate } => {
                operators.push(Box::new(Filter::new(predicate.clone())));
                cursor = input;
            }
            LogicalPlan::Aggregate {
                input,
                group_keys,
                group_names,
                aggs,
            } => {
                let aggregate =
                    Aggregate::new(group_keys.clone(), group_names.clone(), aggs.clone());
                if names.is_none() {
                    names = Some(aggregate.output_names());
                }
                operators.push(Box::new(aggregate));
                cursor = input;
            }
            LogicalPlan::Limit { .. } | LogicalPlan::Offset { .. } => {
                let (operator, input) =
                    lower_page(cursor, crate::engine::state::total_hits_enabled());
                operators.push(operator);
                cursor = input;
            }
            LogicalPlan::Sort { input, keys } => {
                // A sort that is not fused into a `Top`.
                operators.push(Box::new(Sort::new(keys.clone())));
                cursor = input;
            }
            LogicalPlan::Scan { table, columns }
            | LogicalPlan::IndexScan { table, columns, .. } => {
                operators.reverse();
                let names = names.unwrap_or_else(|| columns.clone());
                return Ok(Lowered {
                    operators,
                    names,
                    source: SourceKind::Table {
                        table: table.clone(),
                        columns: columns.clone(),
                    },
                });
            }
            LogicalPlan::Values { columns, rows } => {
                operators.reverse();
                let names = names.unwrap_or_else(|| columns.clone());
                return Ok(Lowered {
                    operators,
                    names,
                    source: SourceKind::Values {
                        columns: columns.clone(),
                        rows: rows.clone(),
                    },
                });
            }
            LogicalPlan::CrossProduct { tables } => {
                let columns = planner::output_schema(cursor);
                operators.reverse();
                return Ok(Lowered {
                    operators,
                    names: names.unwrap_or_else(|| columns.clone()),
                    source: SourceKind::CrossProduct {
                        columns,
                        tables: tables.clone(),
                    },
                });
            }
            LogicalPlan::Join {
                left,
                right,
                left_key,
                right_key,
                left_width,
            } => {
                let (left_table, left_columns) = leaf_scan(left);
                let (right_table, right_columns) = leaf_scan(right);
                let mut columns = left_columns.clone();
                columns.extend(right_columns.clone());
                operators.reverse();
                let names = names.unwrap_or_else(|| columns.clone());
                return Ok(Lowered {
                    operators,
                    names,
                    source: SourceKind::Join {
                        columns,
                        left: left_table,
                        right: right_table,
                        left_columns,
                        right_columns,
                        left_key: *left_key,
                        right_key: *right_key,
                        left_width: *left_width,
                    },
                });
            }
        }
    }
}

/// A counting operator must see every row before both OFFSET and LIMIT.
/// For ordinary unsorted scans preserve separate operators and early stop.
fn lower_page(plan: &LogicalPlan, counting: bool) -> (Box<dyn PhysicalOperator>, &LogicalPlan) {
    let (limit, offset, input) = match plan {
        LogicalPlan::Limit { input, n } => (*n, 0, input.as_ref()),
        LogicalPlan::Offset { input, n } => (u64::MAX, *n, input.as_ref()),
        _ => unreachable!("expected LIMIT or OFFSET"),
    };
    let (take, skip, rest) = match (plan, input) {
        (LogicalPlan::Limit { .. }, LogicalPlan::Offset { input, n }) => {
            (limit, *n, input.as_ref())
        }
        (LogicalPlan::Offset { .. }, LogicalPlan::Limit { input, n }) => {
            (*n, offset, input.as_ref())
        }
        _ => (limit, offset, input),
    };
    if let LogicalPlan::Sort { input, keys } = rest {
        let top = if counting {
            Top::counting_hits(keys.clone(), take, skip)
        } else {
            Top::new(keys.clone(), take, skip)
        };
        return (Box::new(top), input);
    }
    if counting {
        (Box::new(Limit::counting_hits(skip, take)), rest)
    } else {
        (Box::new(Limit::new(offset, limit)), input)
    }
}

/// A join side's table and columns. A side that is not a bare scan has no
/// columns here, which is how the reference treats it too.
fn leaf_scan(plan: &LogicalPlan) -> (String, Vec<String>) {
    match plan {
        LogicalPlan::Scan { table, columns } | LogicalPlan::IndexScan { table, columns, .. } => {
            (table.clone(), columns.clone())
        }
        _ => (String::new(), Vec::new()),
    }
}

#[cfg(test)]
#[path = "lower_tests_ut.rs"]
mod tests;
