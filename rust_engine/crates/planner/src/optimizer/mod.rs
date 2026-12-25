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

//! The logical-plan optimizer (plan §2.2 "optimizer" / M2).
//!
//! Two layers live here:
//!
//! * [`optimize`] — the built-in, catalog-free rewrites used since M2:
//!   1. **Limit push-down through Projection** — `Limit(Projection(x))` → `Projection(Limit(x))`
//!      (projection is 1:1).
//!   2. **Filter push-down below Sort** — `Filter(Sort(x))` → `Sort(Filter(x))`
//!      (filtering commutes with ordering).
//!   3. **Constant folding** — a statically-true predicate is removed.
//! * [`Optimizer`] — the C++ `Optimizer` rule list, run in the reference's
//!   registration order (`src/planner/optimizer_impl.cpp:40-46`):
//!   `ApplyFastRoughFilter`, `IndexScanBuilder`, `ColumnPruner`, `LazyLoad`,
//!   `ColumnRemapper`, `ResultCacheGetter`.

pub mod regex_index_rewrite;

use std::sync::Arc;

use common::Result;
use expression::Expr;
use parser::CmpOp;

use crate::column::{ColumnPruner, ColumnRemapper, LazyLoad};
use crate::index_scan::{ApplyFastRoughFilter, IndexCatalog};
use crate::regex_rewrite::RegexIndexCatalog;
use crate::result_cache::{ResultCache, ResultCacheGetter};
use crate::{output_schema, LogicalPlan};

/// C++ `OptimizerRule`: a result-preserving rewrite of a logical plan.
pub trait OptimizerRule {
    /// The rule's display name (`OptimizerRule::name`).
    fn name(&self) -> &'static str;

    /// Applies the rule to a plan (`OptimizerRule::ApplyToPlan`).
    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan>;
}

/// C++ `ApplyFastRoughFilter` as an optimizer rule.
///
/// The reference attaches a block-level evaluator to every `Filter(Scan)`. The
/// Rust plan has no block layer here, so the one result the rule can act on is
/// a filter that can never be true: such a scan produces no rows, and the
/// sub-plan is folded to an empty relation with the same schema.
#[derive(Default)]
pub struct FastRoughFilterRule {
    catalog: IndexCatalog,
}

impl FastRoughFilterRule {
    pub fn new(catalog: IndexCatalog) -> Self {
        Self { catalog }
    }
}

impl OptimizerRule for FastRoughFilterRule {
    fn name(&self) -> &'static str {
        "Apply Fast Rough Filter"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        Ok(fold_unmatchable(plan, &self.catalog))
    }
}

/// Replaces `Filter(Scan)` with an empty relation when the rough filter proves
/// no block can match (C++ marks the scan with `AlwaysFalse`).
fn fold_unmatchable(plan: LogicalPlan, catalog: &IndexCatalog) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { input, predicate } => {
            let input = fold_unmatchable(*input, catalog);
            let unmatchable = ApplyFastRoughFilter::build(
                &LogicalPlan::Filter {
                    input: Box::new(input.clone()),
                    predicate: predicate.clone(),
                },
                catalog,
            )
            .iter()
            .any(|binding| {
                binding.evaluator.tag() == crate::index_scan::FastRoughFilterTag::AlwaysFalse
            });
            if unmatchable {
                return LogicalPlan::Values {
                    columns: output_schema(&input),
                    rows: Vec::new(),
                };
            }
            LogicalPlan::Filter {
                input: Box::new(input),
                predicate,
            }
        }
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => LogicalPlan::Projection {
            input: Box::new(fold_unmatchable(*input, catalog)),
            exprs,
            names,
        },
        LogicalPlan::Aggregate {
            input,
            group_keys,
            group_names,
            aggs,
        } => LogicalPlan::Aggregate {
            input: Box::new(fold_unmatchable(*input, catalog)),
            group_keys,
            group_names,
            aggs,
        },
        LogicalPlan::Sort { input, keys } => LogicalPlan::Sort {
            input: Box::new(fold_unmatchable(*input, catalog)),
            keys,
        },
        LogicalPlan::Limit { input, n } => LogicalPlan::Limit {
            input: Box::new(fold_unmatchable(*input, catalog)),
            n,
        },
        LogicalPlan::Offset { input, n } => LogicalPlan::Offset {
            input: Box::new(fold_unmatchable(*input, catalog)),
            n,
        },
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => LogicalPlan::Join {
            left: Box::new(fold_unmatchable(*left, catalog)),
            right: Box::new(fold_unmatchable(*right, catalog)),
            left_key,
            right_key,
            left_width,
        },
        other => other,
    }
}

/// C++ `ColumnRemapper` as an optimizer rule.
///
/// In the reference the pruner removes columns and this pass rewrites the
/// bindings; here the pruner applies the [`ColumnRemapper`] as it prunes, so by
/// the time this rule runs the plan already carries compacted positions and the
/// identity map is the correct binding. It stays in the pipeline so the pass
/// order matches the reference and a caller can feed a different map.
pub struct ColumnRemapRule;

impl OptimizerRule for ColumnRemapRule {
    fn name(&self) -> &'static str {
        "Column Remapper"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        ColumnRemapper::identity_for(&plan).remap(plan)
    }
}

/// C++ `ResultCacheGetter` as an optimizer rule (registered only when a result
/// cache exists, and after pruning/remapping as the reference comments).
pub struct ResultCacheGetterRule {
    cache: Arc<dyn ResultCache + Send + Sync>,
    begin_ts: u64,
}

impl ResultCacheGetterRule {
    pub fn new(cache: Arc<dyn ResultCache + Send + Sync>, begin_ts: u64) -> Self {
        Self { cache, begin_ts }
    }
}

impl OptimizerRule for ResultCacheGetterRule {
    fn name(&self) -> &'static str {
        "Result Cache Getter"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        Ok(ResultCacheGetter::rewrite(
            plan,
            self.cache.as_ref(),
            self.begin_ts,
        ))
    }
}

/// C++ `Optimizer`: an ordered list of rules, run in registration order.
///
/// C++ mutates the plan in place; the Rust rules return a new tree so the
/// executor keeps owning its plan by value.
#[derive(Default)]
pub struct Optimizer {
    rules: Vec<Box<dyn OptimizerRule>>,
}

impl Optimizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The C++ rule list (`optimizer_impl.cpp:40-46`) minus the two rules that
    /// need runtime state: `IndexScanBuilder` is [`crate::index_scan::IndexScanRule`]
    /// (the executor runs it with the rough filter, in the reference's order,
    /// because the range scan needs the candidate before lowering) and
    /// `ResultCacheGetter` is appended by [`Self::with_result_cache`].
    ///
    /// The default list is therefore fast-rough-filter, column pruning,
    /// lazy-load and the binder remap. Production uses [`Self::with_catalog`]
    /// so the rough filter sees the real indexes, and
    /// [`Self::after_rough_filter`] when the first two rules already ran.
    pub fn with_default_rules() -> Self {
        let mut optimizer = Self::new();
        optimizer.add_rule(Box::new(FastRoughFilterRule::default()));
        optimizer.add_rule(Box::new(ColumnPruner));
        optimizer.add_rule(Box::new(LazyLoad));
        optimizer.add_rule(Box::new(ColumnRemapRule));
        optimizer
    }

    /// The reference's list from `ColumnPruner` on: used when the caller has
    /// already run `ApplyFastRoughFilter` and `IndexScanBuilder` (the executor
    /// does, because the index candidate is needed before lowering).
    pub fn after_rough_filter() -> Self {
        let mut optimizer = Self::new();
        optimizer.add_rule(Box::new(ColumnPruner));
        optimizer.add_rule(Box::new(LazyLoad));
        optimizer.add_rule(Box::new(ColumnRemapRule));
        optimizer
    }

    /// The same list with the fast-rough-filter bound to a real catalog.
    pub fn with_catalog(catalog: IndexCatalog, _regex: Option<RegexIndexCatalog>) -> Self {
        let mut optimizer = Self::new();
        optimizer.add_rule(Box::new(FastRoughFilterRule::new(catalog)));
        optimizer.add_rule(Box::new(ColumnPruner));
        optimizer.add_rule(Box::new(LazyLoad));
        optimizer.add_rule(Box::new(ColumnRemapRule));
        optimizer
    }

    /// Appends the `ResultCacheGetter` rule (C++ registers it last).
    pub fn with_result_cache(
        mut self,
        cache: Arc<dyn ResultCache + Send + Sync>,
        begin_ts: u64,
    ) -> Self {
        self.add_rule(Box::new(ResultCacheGetterRule::new(cache, begin_ts)));
        self
    }

    /// C++ `AddRule`.
    pub fn add_rule(&mut self, rule: Box<dyn OptimizerRule>) {
        self.rules.push(rule);
    }

    /// C++ `optimize`: applies every rule once, in order.
    pub fn optimize(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        let mut plan = plan;
        for rule in &self.rules {
            plan = rule.apply(plan)?;
        }
        Ok(plan)
    }

    pub fn rule_names(&self) -> Vec<&'static str> {
        self.rules.iter().map(|rule| rule.name()).collect()
    }
}

/// Normalizes a freshly bound plan to the shape the reference's binder
/// produces.
///
/// The reference builds `LIMIT`/`ORDER BY` **below** the final projection
/// (`bound_select_statement_impl.cpp:840-860`) and puts `WHERE` below
/// `ORDER BY`; this binder builds them above, so the tree is re-stacked here,
/// before `ColumnPruner` sees it. It runs in the binder, not as an optimizer
/// rule, so the optimizer's rule list is exactly `Optimizer::with_default_rules`.
pub fn normalize(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Limit { input, n } => {
            let input = normalize(*input);
            match input {
                LogicalPlan::Projection {
                    input,
                    exprs,
                    names,
                } => LogicalPlan::Projection {
                    input: Box::new(LogicalPlan::Limit { input, n }),
                    exprs,
                    names,
                },
                other => LogicalPlan::Limit {
                    input: Box::new(other),
                    n,
                },
            }
        }
        LogicalPlan::Filter { input, predicate } => {
            let input = normalize(*input);
            if matches!(const_bool(&predicate), Some(true)) {
                return input; // statically true -> drop the filter
            }
            match input {
                LogicalPlan::Offset { input, n } => LogicalPlan::Offset {
                    input: Box::new(normalize(*input)),
                    n,
                },
                LogicalPlan::Sort { input, keys } => LogicalPlan::Sort {
                    input: Box::new(LogicalPlan::Filter { input, predicate }),
                    keys,
                },
                other => LogicalPlan::Filter {
                    input: Box::new(other),
                    predicate,
                },
            }
        }
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => LogicalPlan::Projection {
            input: Box::new(normalize(*input)),
            exprs,
            names,
        },
        LogicalPlan::Aggregate {
            input,
            group_keys,
            group_names,
            aggs,
        } => LogicalPlan::Aggregate {
            input: Box::new(normalize(*input)),
            group_keys,
            group_names,
            aggs,
        },
        LogicalPlan::Offset { input, n } => LogicalPlan::Offset {
            input: Box::new(normalize(*input)),
            n,
        },
        LogicalPlan::Sort { input, keys } => LogicalPlan::Sort {
            input: Box::new(normalize(*input)),
            keys,
        },
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => LogicalPlan::Join {
            left: Box::new(normalize(*left)),
            right: Box::new(normalize(*right)),
            left_key,
            right_key,
            left_width,
        },
        other => other,
    }
}

/// Evaluates a comparison of two literals to a constant boolean, if possible.
fn const_bool(expr: &Expr) -> Option<bool> {
    let Expr::Cmp(a, op, b) = expr else {
        return None;
    };
    let (Expr::Literal(x), Expr::Literal(y)) = (&**a, &**b) else {
        return None;
    };
    let ord = x.partial_cmp_value(y)?;
    use std::cmp::Ordering::*;
    Some(match op {
        CmpOp::Eq => ord == Equal,
        CmpOp::Ne => ord != Equal,
        CmpOp::Lt => ord == Less,
        CmpOp::Le => ord != Greater,
        CmpOp::Gt => ord == Greater,
        CmpOp::Ge => ord != Less,
    })
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
