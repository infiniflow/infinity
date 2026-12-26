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

//! Correlated-subquery detection, rewriting, dependent-join flattening and
//! unnesting.
//!
//! C++ binds a subquery into a logical plan whose `ColumnExpression`s carry a
//! correlation depth. The Rust `LogicalPlan` addresses columns positionally and
//! has no depth, so this module defines the depth-annotated bound subquery tree
//! (`SubqueryPlan` / `SubqueryExpr`) the four classes operate on. The executor
//! still evaluates subqueries row by row; this tree is the planner-side
//! representation used to detect, rewrite and flatten correlation.

use std::collections::HashMap;

use common::{Error, Result};
use expression::Value;
use parser::{BinOp, CmpOp};

// `SubqueryUnnest` resolves its table indexes through a `BindContext`, so this
// module re-exports the type its public API takes.
pub use crate::bind_context::BindContext;
use crate::bind_context::ResolvedColumn;
use crate::ColumnBinding;

/// C++ `ColumnExpression::depth`: `0` is local, `1` refers to the enclosing
/// query. Larger depths are rejected, as in the reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepthColumn {
    pub binding: ColumnBinding,
    pub depth: u32,
}

impl DepthColumn {
    pub fn local(binding: ColumnBinding) -> Self {
        Self { binding, depth: 0 }
    }

    pub fn outer(binding: ColumnBinding) -> Self {
        Self { binding, depth: 1 }
    }
}

/// A bound expression over a subquery's plan, including nested subqueries.
#[derive(Debug, Clone, PartialEq)]
pub enum SubqueryExpr {
    Column(DepthColumn),
    Literal(Value),
    Cmp(Box<SubqueryExpr>, CmpOp, Box<SubqueryExpr>),
    And(Box<SubqueryExpr>, Box<SubqueryExpr>),
    Or(Box<SubqueryExpr>, Box<SubqueryExpr>),
    Not(Box<SubqueryExpr>),
    /// `left [NOT] IN (values)` (C++ `InExpression`).
    In(Box<SubqueryExpr>, Vec<SubqueryExpr>, bool),
    Binary(Box<SubqueryExpr>, BinOp, Box<SubqueryExpr>),
    Func {
        name: String,
        args: Vec<SubqueryExpr>,
    },
    /// C++ `SubqueryExpression`.
    Subquery(Box<BoundSubquery>),
}

impl SubqueryExpr {
    pub fn col(binding: ColumnBinding, depth: u32) -> Self {
        SubqueryExpr::Column(DepthColumn { binding, depth })
    }

    pub fn eq(a: SubqueryExpr, b: SubqueryExpr) -> Self {
        SubqueryExpr::Cmp(Box::new(a), CmpOp::Eq, Box::new(b))
    }
}

/// C++ `SubqueryType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubqueryType {
    Scalar,
    Exists,
    NotExists,
    In,
    NotIn,
}

/// C++ `SubqueryExpression::bound_select_statement_ptr_` + correlated list.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSubquery {
    pub kind: SubqueryType,
    pub plan: SubqueryPlan,
    /// Left operand of `IN` (`expr_ptr->left_`).
    pub left: Option<SubqueryExpr>,
    pub correlated_columns: Vec<DepthColumn>,
}

impl BoundSubquery {
    pub fn new(kind: SubqueryType, plan: SubqueryPlan) -> Self {
        Self {
            kind,
            plan,
            left: None,
            correlated_columns: Vec::new(),
        }
    }

    pub fn with_correlated(mut self, columns: Vec<DepthColumn>) -> Self {
        self.correlated_columns = columns;
        self
    }
}

/// The depth-annotated logical plan of a bound subquery.
#[derive(Debug, Clone, PartialEq)]
pub enum SubqueryPlan {
    Scan {
        table: String,
        columns: Vec<String>,
        table_idx: usize,
    },
    Filter {
        input: Box<SubqueryPlan>,
        predicate: SubqueryExpr,
    },
    Projection {
        input: Box<SubqueryPlan>,
        exprs: Vec<SubqueryExpr>,
        names: Vec<String>,
        table_idx: usize,
    },
    Aggregate {
        input: Box<SubqueryPlan>,
        group_keys: Vec<SubqueryExpr>,
        aggs: Vec<SubqueryExpr>,
        table_idx: usize,
    },
    Join {
        left: Box<SubqueryPlan>,
        right: Box<SubqueryPlan>,
        conditions: Vec<SubqueryExpr>,
        mark: bool,
        table_idx: usize,
    },
    CrossProduct {
        left: Box<SubqueryPlan>,
        right: Box<SubqueryPlan>,
        table_idx: usize,
    },
    Limit {
        input: Box<SubqueryPlan>,
        n: u64,
    },
    Sort {
        input: Box<SubqueryPlan>,
        keys: Vec<(SubqueryExpr, bool)>,
    },
}

impl SubqueryPlan {
    pub fn scan(table: impl Into<String>, columns: Vec<&str>, table_idx: usize) -> Self {
        SubqueryPlan::Scan {
            table: table.into(),
            columns: columns.into_iter().map(str::to_string).collect(),
            table_idx,
        }
    }

    pub fn filter(input: SubqueryPlan, predicate: SubqueryExpr) -> Self {
        SubqueryPlan::Filter {
            input: Box::new(input),
            predicate,
        }
    }

    pub fn projection(
        input: SubqueryPlan,
        exprs: Vec<SubqueryExpr>,
        names: Vec<&str>,
        table_idx: usize,
    ) -> Self {
        SubqueryPlan::Projection {
            input: Box::new(input),
            exprs,
            names: names.into_iter().map(str::to_string).collect(),
            table_idx,
        }
    }

    pub fn aggregate(
        input: SubqueryPlan,
        group_keys: Vec<SubqueryExpr>,
        aggs: Vec<SubqueryExpr>,
        table_idx: usize,
    ) -> Self {
        SubqueryPlan::Aggregate {
            input: Box::new(input),
            group_keys,
            aggs,
            table_idx,
        }
    }

    pub fn cross(left: SubqueryPlan, right: SubqueryPlan, table_idx: usize) -> Self {
        SubqueryPlan::CrossProduct {
            left: Box::new(left),
            right: Box::new(right),
            table_idx,
        }
    }

    pub fn join(
        left: SubqueryPlan,
        right: SubqueryPlan,
        conditions: Vec<SubqueryExpr>,
        mark: bool,
        table_idx: usize,
    ) -> Self {
        SubqueryPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            conditions,
            mark,
            table_idx,
        }
    }

    pub fn limit(input: SubqueryPlan, n: u64) -> Self {
        SubqueryPlan::Limit {
            input: Box::new(input),
            n,
        }
    }

    /// The node's output width (C++ `GetOutputNames()->size()`).
    pub fn width(&self) -> usize {
        match self {
            SubqueryPlan::Scan { columns, .. } => columns.len(),
            SubqueryPlan::Filter { input, .. }
            | SubqueryPlan::Limit { input, .. }
            | SubqueryPlan::Sort { input, .. } => input.width(),
            SubqueryPlan::Projection { exprs, .. } => exprs.len(),
            SubqueryPlan::Aggregate {
                group_keys, aggs, ..
            } => group_keys.len() + aggs.len(),
            SubqueryPlan::Join { left, right, .. }
            | SubqueryPlan::CrossProduct { left, right, .. } => left.width() + right.width(),
        }
    }

    /// The operator's table index (used as the output binding's table part).
    pub fn table_idx(&self) -> usize {
        match self {
            SubqueryPlan::Scan { table_idx, .. }
            | SubqueryPlan::Projection { table_idx, .. }
            | SubqueryPlan::Aggregate { table_idx, .. }
            | SubqueryPlan::Join { table_idx, .. }
            | SubqueryPlan::CrossProduct { table_idx, .. } => *table_idx,
            SubqueryPlan::Filter { input, .. }
            | SubqueryPlan::Limit { input, .. }
            | SubqueryPlan::Sort { input, .. } => input.table_idx(),
        }
    }
}

fn visit_plan_exprs<F>(plan: &SubqueryPlan, f: &mut F) -> Result<()>
where
    F: FnMut(&SubqueryExpr) -> Result<()>,
{
    match plan {
        SubqueryPlan::Scan { .. } => Ok(()),
        SubqueryPlan::Filter { input, predicate } => {
            visit_expr(predicate, f).and_then(|()| visit_plan_exprs(input, f))
        }
        SubqueryPlan::Projection { input, exprs, .. } => {
            visit_exprs(exprs, f).and_then(|()| visit_plan_exprs(input, f))
        }
        SubqueryPlan::Aggregate {
            input,
            group_keys,
            aggs,
            ..
        } => visit_exprs(group_keys, f)
            .and_then(|()| visit_exprs(aggs, f))
            .and_then(|()| visit_plan_exprs(input, f)),
        SubqueryPlan::Join {
            left,
            right,
            conditions,
            ..
        } => visit_exprs(conditions, f)
            .and_then(|()| visit_plan_exprs(left, f))
            .and_then(|()| visit_plan_exprs(right, f)),
        SubqueryPlan::CrossProduct { left, right, .. } => {
            visit_plan_exprs(left, f).and_then(|()| visit_plan_exprs(right, f))
        }
        SubqueryPlan::Limit { input, .. } => visit_plan_exprs(input, f),
        SubqueryPlan::Sort { input, keys } => {
            visit_keyed_exprs(keys, f).and_then(|()| visit_plan_exprs(input, f))
        }
    }
}

fn visit_expr<F>(expr: &SubqueryExpr, f: &mut F) -> Result<()>
where
    F: FnMut(&SubqueryExpr) -> Result<()>,
{
    f(expr)
}

fn visit_exprs<F>(exprs: &[SubqueryExpr], f: &mut F) -> Result<()>
where
    F: FnMut(&SubqueryExpr) -> Result<()>,
{
    for expr in exprs {
        f(expr)?;
    }
    Ok(())
}

fn visit_keyed_exprs<F>(keys: &[(SubqueryExpr, bool)], f: &mut F) -> Result<()>
where
    F: FnMut(&SubqueryExpr) -> Result<()>,
{
    for (expr, _) in keys {
        f(expr)?;
    }
    Ok(())
}

fn map_plan_exprs<F>(plan: &mut SubqueryPlan, f: &mut F) -> Result<()>
where
    F: FnMut(&mut SubqueryExpr) -> Result<()>,
{
    match plan {
        SubqueryPlan::Scan { .. } => Ok(()),
        SubqueryPlan::Filter { input, predicate } => {
            f(predicate).and_then(|()| map_plan_exprs(input, f))
        }
        SubqueryPlan::Projection { input, exprs, .. } => {
            map_exprs(exprs, f).and_then(|()| map_plan_exprs(input, f))
        }
        SubqueryPlan::Aggregate {
            input,
            group_keys,
            aggs,
            ..
        } => map_exprs(group_keys, f)
            .and_then(|()| map_exprs(aggs, f))
            .and_then(|()| map_plan_exprs(input, f)),
        SubqueryPlan::Join {
            left,
            right,
            conditions,
            ..
        } => map_exprs(conditions, f)
            .and_then(|()| map_plan_exprs(left, f))
            .and_then(|()| map_plan_exprs(right, f)),
        SubqueryPlan::CrossProduct { left, right, .. } => {
            map_plan_exprs(left, f).and_then(|()| map_plan_exprs(right, f))
        }
        SubqueryPlan::Limit { input, .. } => map_plan_exprs(input, f),
        SubqueryPlan::Sort { input, keys } => {
            map_keyed_exprs(keys, f).and_then(|()| map_plan_exprs(input, f))
        }
    }
}

fn map_exprs<F>(exprs: &mut [SubqueryExpr], f: &mut F) -> Result<()>
where
    F: FnMut(&mut SubqueryExpr) -> Result<()>,
{
    for expr in exprs {
        f(expr)?;
    }
    Ok(())
}

fn map_keyed_exprs<F>(keys: &mut [(SubqueryExpr, bool)], f: &mut F) -> Result<()>
where
    F: FnMut(&mut SubqueryExpr) -> Result<()>,
{
    for (expr, _) in keys {
        f(expr)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CorrelatedExpressionsDetector
// ---------------------------------------------------------------------------

macro_rules! walk_subquery_children {
    ($this:ident, $expr:expr, $call:ident) => {
        match $expr {
            SubqueryExpr::Literal(_) => Ok(()),
            SubqueryExpr::Cmp(a, _, b)
            | SubqueryExpr::And(a, b)
            | SubqueryExpr::Or(a, b)
            | SubqueryExpr::Binary(a, _, b) => {
                $this.$call(a)?;
                $this.$call(b)
            }
            SubqueryExpr::Not(a) => $this.$call(a),
            SubqueryExpr::In(a, values, _) => {
                $this.$call(a)?;
                for value in values {
                    $this.$call(value)?;
                }
                Ok(())
            }
            SubqueryExpr::Func { args, .. } => {
                for a in args {
                    $this.$call(a)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    };
}

fn take_root_plan(root: &mut SubqueryPlan) -> SubqueryPlan {
    std::mem::replace(
        root,
        SubqueryPlan::Scan {
            table: String::new(),
            columns: Vec::new(),
            table_idx: 0,
        },
    )
}

/// C++ `CorrelatedExpressionsDetector`.
pub struct CorrelatedExpressionsDetector {
    pub correlated_column_exprs: Vec<ColumnBinding>,
    is_correlated: bool,
}

impl CorrelatedExpressionsDetector {
    pub fn new(correlated_column_exprs: Vec<ColumnBinding>) -> Self {
        Self {
            correlated_column_exprs,
            is_correlated: false,
        }
    }

    /// C++ `VisitNode`: checks the node's expressions and its children.
    pub fn visit_plan(&mut self, plan: &SubqueryPlan) -> Result<()> {
        visit_plan_exprs(plan, &mut |e| self.visit_expr(e))
    }

    /// C++ `VisitReplace(ColumnExpression)` / `(SubqueryExpression)`.
    pub fn visit_expr(&mut self, expr: &SubqueryExpr) -> Result<()> {
        match expr {
            SubqueryExpr::Column(column) => {
                if column.depth == 0 {
                    return Ok(());
                }
                if column.depth > 1 {
                    return Err(Error::Invalid(
                        "Column expression with depth > 1 is detected".into(),
                    ));
                }
                self.is_correlated = true;
                Ok(())
            }
            SubqueryExpr::Subquery(sub) => {
                if !sub.correlated_columns.is_empty() {
                    return Err(Error::Invalid(
                        "Not support nested correlated subquery in the subquery plan".into(),
                    ));
                }
                Ok(())
            }
            other => walk_subquery_children!(self, other, visit_expr),
        }
    }

    pub fn is_correlated(&self) -> bool {
        self.is_correlated
    }
}

// ---------------------------------------------------------------------------
// RewriteCorrelatedExpressions
// ---------------------------------------------------------------------------

/// C++ `RewriteCorrelatedExpressions`.
pub struct RewriteCorrelatedExpressions {
    pub correlated_column_map: HashMap<ColumnBinding, usize>,
    pub base_binding: ColumnBinding,
}

impl RewriteCorrelatedExpressions {
    pub fn new(
        correlated_column_map: HashMap<ColumnBinding, usize>,
        base_binding: ColumnBinding,
    ) -> Self {
        Self {
            correlated_column_map,
            base_binding,
        }
    }

    /// C++ `VisitNode`.
    pub fn rewrite_plan(&self, plan: &mut SubqueryPlan) -> Result<()> {
        map_plan_exprs(plan, &mut |e| self.rewrite_expr(e))
    }

    /// C++ `VisitReplace(ColumnExpression)` / `(SubqueryExpression)`.
    pub fn rewrite_expr(&self, expr: &mut SubqueryExpr) -> Result<()> {
        match expr {
            SubqueryExpr::Column(column) => {
                if column.depth == 0 {
                    return Ok(());
                }
                if column.depth > 1 {
                    return Err(Error::Invalid(
                        "Correlated depth > 1 is not supported now.".into(),
                    ));
                }
                let offset = self
                    .correlated_column_map
                    .get(&column.binding)
                    .ok_or_else(|| {
                        Error::Unexpected("Correlated expression isn't found.".into())
                    })?;
                column.binding = ColumnBinding::new(
                    self.base_binding.table_idx,
                    self.base_binding.column_idx + offset,
                );
                column.depth = 0;
                Ok(())
            }
            SubqueryExpr::Subquery(sub) => {
                if !sub.correlated_columns.is_empty() {
                    return Err(Error::Invalid(
                        "Not support rewrite nested correlated subquery in the subquery plan"
                            .into(),
                    ));
                }
                Ok(())
            }
            other => walk_subquery_children!(self, other, rewrite_expr),
        }
    }
}

fn plan_is_correlated(plan: &SubqueryPlan) -> Result<bool> {
    let mut detector = CorrelatedExpressionsDetector::new(Vec::new());
    detector.visit_plan(plan)?;
    Ok(detector.is_correlated())
}

// ---------------------------------------------------------------------------
// DependentJoinFlattener
// ---------------------------------------------------------------------------

/// C++ `DependentJoinFlattener`.
pub struct DependentJoinFlattener {
    pub correlated_column_exprs: Vec<DepthColumn>,
    pub correlated_column_map: HashMap<ColumnBinding, usize>,
    pub base_binding: ColumnBinding,
    pub correlated_expression_offset: usize,
    detected: bool,
}

impl DependentJoinFlattener {
    pub fn new(
        correlated_column_exprs: Vec<DepthColumn>,
        correlated_column_map: HashMap<ColumnBinding, usize>,
    ) -> Self {
        Self {
            correlated_column_exprs,
            correlated_column_map,
            base_binding: ColumnBinding::default(),
            correlated_expression_offset: 0,
            detected: false,
        }
    }

    /// C++ `DetectCorrelatedExpressions`.
    pub fn detect_correlated_expressions(&mut self, plan: &SubqueryPlan) -> Result<bool> {
        self.detected = true;
        plan_is_correlated(plan)
    }

    pub fn correlated_column_base_index(&self) -> usize {
        self.correlated_expression_offset
    }

    /// C++ `PushDependentJoin`.
    pub fn push_dependent_join(&mut self, plan: SubqueryPlan) -> Result<SubqueryPlan> {
        if !self.detected {
            return Err(Error::Invalid(
                "Logical node wasn't detected before.".into(),
            ));
        }
        self.push_internal(plan)
    }

    fn push_internal(&mut self, plan: SubqueryPlan) -> Result<SubqueryPlan> {
        if !plan_is_correlated(&plan)? {
            return self.build_no_correlated(plan);
        }
        match plan {
            SubqueryPlan::Aggregate {
                input,
                group_keys,
                aggs,
                table_idx,
            } => self.push_aggregate(*input, group_keys, aggs, table_idx),
            SubqueryPlan::Filter { input, predicate } => self.push_filter(*input, predicate),
            SubqueryPlan::Projection {
                input,
                exprs,
                names,
                table_idx,
            } => self.push_projection(*input, exprs, names, table_idx),
            SubqueryPlan::CrossProduct {
                left,
                right,
                table_idx,
            } => self.push_cross_product(*left, *right, table_idx),
            SubqueryPlan::Join { .. } => {
                Err(Error::Invalid("Can't push down through join node".into()))
            }
            SubqueryPlan::Limit { .. } => {
                Err(Error::Invalid("Can't push down through limit node".into()))
            }
            SubqueryPlan::Sort { .. } => Err(Error::Invalid(
                "Can't push down through order by node".into(),
            )),
            SubqueryPlan::Scan { .. } => Err(Error::Invalid(
                "Can't push down through table scan node".into(),
            )),
        }
    }

    fn push_aggregate(
        &mut self,
        input: SubqueryPlan,
        mut group_keys: Vec<SubqueryExpr>,
        aggs: Vec<SubqueryExpr>,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let pushed = self.push_internal(input)?;
        let mut node = SubqueryPlan::Aggregate {
            input: Box::new(pushed),
            group_keys: std::mem::take(&mut group_keys),
            aggs,
            table_idx,
        };
        self.rewrite_node_plan(&mut node)?;
        let SubqueryPlan::Aggregate {
            group_keys: ref mut groups,
            ..
        } = node
        else {
            unreachable!()
        };
        let appended = self.correlated_column_refs();
        groups.extend(appended);
        self.base_binding =
            ColumnBinding::new(table_idx, groups.len() - self.correlated_column_exprs.len());
        self.correlated_expression_offset = self.base_binding.column_idx;
        Ok(node)
    }

    fn push_filter(
        &mut self,
        input: SubqueryPlan,
        predicate: SubqueryExpr,
    ) -> Result<SubqueryPlan> {
        let pushed = self.push_internal(input)?;
        let mut node = SubqueryPlan::Filter {
            input: Box::new(pushed),
            predicate,
        };
        self.rewrite_node_plan(&mut node)?;
        Ok(node)
    }

    fn push_projection(
        &mut self,
        input: SubqueryPlan,
        exprs: Vec<SubqueryExpr>,
        names: Vec<String>,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let pushed = self.push_internal(input)?;
        let original_len = exprs.len();
        let mut node = SubqueryPlan::Projection {
            input: Box::new(pushed),
            exprs,
            names,
            table_idx,
        };
        self.rewrite_node_plan(&mut node)?;
        let SubqueryPlan::Projection { exprs, .. } = &mut node else {
            unreachable!()
        };
        exprs.extend(self.correlated_column_refs());
        self.base_binding = ColumnBinding::new(table_idx, original_len);
        self.correlated_expression_offset = original_len;
        Ok(node)
    }

    fn correlated_column_refs(&self) -> Vec<SubqueryExpr> {
        (0..self.correlated_column_exprs.len())
            .map(|idx| {
                SubqueryExpr::Column(DepthColumn {
                    binding: ColumnBinding::new(
                        self.base_binding.table_idx,
                        self.base_binding.column_idx + idx,
                    ),
                    depth: 0,
                })
            })
            .collect()
    }

    fn rewrite_node_plan(&self, node: &mut SubqueryPlan) -> Result<()> {
        RewriteCorrelatedExpressions::new(self.correlated_column_map.clone(), self.base_binding)
            .rewrite_plan(node)
    }

    fn push_cross_product(
        &mut self,
        left: SubqueryPlan,
        right: SubqueryPlan,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let left_correlated = plan_is_correlated(&left)?;
        let right_correlated = plan_is_correlated(&right)?;
        match (left_correlated, right_correlated) {
            (_, false) => self.push_cross_left(left, right, table_idx),
            (false, _) => self.push_cross_right(left, right, table_idx),
            (true, true) => self.push_cross_join(left, right, table_idx),
        }
    }

    fn push_cross_left(
        &mut self,
        left: SubqueryPlan,
        right: SubqueryPlan,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let pushed = self.push_internal(left)?;
        Ok(SubqueryPlan::CrossProduct {
            left: Box::new(pushed),
            right: Box::new(right),
            table_idx,
        })
    }

    fn push_cross_right(
        &mut self,
        left: SubqueryPlan,
        right: SubqueryPlan,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let pushed = self.push_internal(right)?;
        Ok(SubqueryPlan::CrossProduct {
            left: Box::new(left),
            right: Box::new(pushed),
            table_idx,
        })
    }

    fn push_cross_join(
        &mut self,
        left: SubqueryPlan,
        right: SubqueryPlan,
        table_idx: usize,
    ) -> Result<SubqueryPlan> {
        let left_pushed = self.push_internal(left)?;
        let left_binding = self.base_binding;
        let right_pushed = self.push_internal(right)?;
        let right_binding = self.base_binding;
        let conditions = (0..self.correlated_column_exprs.len())
            .map(|idx| {
                SubqueryExpr::eq(
                    SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(
                        left_binding.table_idx,
                        left_binding.column_idx + idx,
                    ))),
                    SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(
                        right_binding.table_idx,
                        right_binding.column_idx + idx,
                    ))),
                )
            })
            .collect();
        Ok(SubqueryPlan::Join {
            left: Box::new(left_pushed),
            right: Box::new(right_pushed),
            conditions,
            mark: false,
            table_idx,
        })
    }

    fn build_no_correlated(&mut self, plan: SubqueryPlan) -> Result<SubqueryPlan> {
        let first = self
            .correlated_column_exprs
            .first()
            .ok_or_else(|| Error::Invalid("No correlated column".into()))?;
        let table_idx = first.binding.table_idx;
        for correlated in &self.correlated_column_exprs[1..] {
            if correlated.binding.table_idx != table_idx {
                return Err(Error::Invalid(
                    "Correlated column are from different table.".into(),
                ));
            }
        }
        let columns: Vec<String> = self
            .correlated_column_exprs
            .iter()
            .map(|c| format!("c{}", c.binding.column_idx))
            .collect();
        let scan = SubqueryPlan::Scan {
            table: format!("correlated_{table_idx}"),
            columns,
            table_idx,
        };
        let offset = plan.width();
        let cross = SubqueryPlan::CrossProduct {
            left: Box::new(plan),
            right: Box::new(scan),
            table_idx,
        };
        self.base_binding = ColumnBinding::new(table_idx, 0);
        self.correlated_expression_offset = offset;
        Ok(cross)
    }
}

// ---------------------------------------------------------------------------
// SubqueryUnnest
// ---------------------------------------------------------------------------

/// C++ `SubqueryUnnest`.
pub struct SubqueryUnnest;

impl SubqueryUnnest {
    /// C++ `UnnestSubqueries`.
    pub fn unnest_subqueries(
        expr: &mut SubqueryExpr,
        root: &mut SubqueryPlan,
        context: &mut BindContext,
    ) -> Result<()> {
        if matches!(expr, SubqueryExpr::Subquery(_)) {
            let replaced = Self::unnest_subquery(expr, root, context)?;
            *expr = replaced;
        }
        Ok(())
    }

    /// C++ `UnnestSubquery`: builds the subplan and dispatches on correlation.
    pub fn unnest_subquery(
        expr: &mut SubqueryExpr,
        root: &mut SubqueryPlan,
        context: &mut BindContext,
    ) -> Result<SubqueryExpr> {
        let SubqueryExpr::Subquery(subquery) = expr else {
            return Ok(expr.clone());
        };
        let subquery = (**subquery).clone();
        if subquery.correlated_columns.is_empty() {
            Self::unnest_uncorrelated(&subquery, root, context)
        } else {
            Self::unnest_correlated(&subquery, root, context)
        }
    }

    /// C++ `UnnestUncorrelated`.
    pub fn unnest_uncorrelated(
        subquery: &BoundSubquery,
        root: &mut SubqueryPlan,
        context: &mut BindContext,
    ) -> Result<SubqueryExpr> {
        match subquery.kind {
            SubqueryType::Scalar => {
                let limited = SubqueryPlan::limit(subquery.plan.clone(), 1);
                let aggregate_index = context.generate_table_index();
                let aggregate = SubqueryPlan::aggregate(
                    limited,
                    Vec::new(),
                    vec![SubqueryExpr::Column(DepthColumn::local(
                        ColumnBinding::new(0, 0),
                    ))],
                    aggregate_index,
                );
                let cross_index = context.generate_table_index();
                *root = SubqueryPlan::cross(
                    std::mem::replace(
                        root,
                        SubqueryPlan::Scan {
                            table: String::new(),
                            columns: Vec::new(),
                            table_idx: 0,
                        },
                    ),
                    aggregate,
                    cross_index,
                );
                Ok(SubqueryExpr::Column(DepthColumn::local(
                    ColumnBinding::new(aggregate_index, 0),
                )))
            }
            SubqueryType::Exists | SubqueryType::NotExists => {
                Err(Error::Invalid("Plan EXISTS uncorrelated subquery".into()))
            }
            SubqueryType::In | SubqueryType::NotIn => {
                let left = subquery
                    .left
                    .clone()
                    .ok_or_else(|| Error::Invalid("IN subquery has no left operand".into()))?;
                let right = SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(
                    subquery.plan.table_idx(),
                    0,
                )));
                let condition = if subquery.kind == SubqueryType::NotIn {
                    SubqueryExpr::Cmp(Box::new(left), CmpOp::Ne, Box::new(right))
                } else {
                    SubqueryExpr::eq(left, right)
                };
                let mark_index = context.generate_table_index();
                let root_plan = take_root_plan(root);
                *root = SubqueryPlan::join(
                    root_plan,
                    subquery.plan.clone(),
                    vec![condition],
                    true,
                    mark_index,
                );
                Ok(SubqueryExpr::Column(DepthColumn::local(
                    ColumnBinding::new(mark_index, 0),
                )))
            }
        }
    }

    /// C++ `UnnestCorrelated`.
    pub fn unnest_correlated(
        subquery: &BoundSubquery,
        root: &mut SubqueryPlan,
        context: &mut BindContext,
    ) -> Result<SubqueryExpr> {
        if subquery.correlated_columns.is_empty() {
            return Err(Error::Invalid("No correlated column".into()));
        }
        let table_index = subquery.correlated_columns[0].binding.table_idx;
        for correlated in &subquery.correlated_columns[1..] {
            if correlated.binding.table_idx != table_index {
                return Err(Error::Invalid(
                    "Correlated columns can be only from one table, now.".into(),
                ));
            }
        }
        context.correlated_column_exprs.borrow_mut().clear();
        context.correlated_column_exprs.borrow_mut().extend(
            subquery
                .correlated_columns
                .iter()
                .map(|column| ResolvedColumn {
                    // The depth-annotated subquery tree carries no names;
                    // C++ takes them from the bound `ColumnExpression`.
                    table_name: String::new(),
                    table_index: column.binding.table_idx,
                    column_name: String::new(),
                    column_index: column.binding.column_idx,
                    depth: column.depth as usize,
                }),
        );
        *context.correlated_column_map.borrow_mut() = subquery
            .correlated_columns
            .iter()
            .enumerate()
            .map(|(index, column)| (column.binding, index))
            .collect();

        let mut flattener = DependentJoinFlattener::new(
            subquery.correlated_columns.clone(),
            context.correlated_column_map.borrow().clone(),
        );
        flattener.detect_correlated_expressions(&subquery.plan)?;
        let dependent = flattener.push_dependent_join(subquery.plan.clone())?;
        let base = flattener.correlated_column_base_index();
        let conditions = Self::generate_join_conditions(
            &subquery.correlated_columns,
            dependent.table_idx(),
            base,
        )?;
        let mut conditions = conditions;
        if matches!(subquery.kind, SubqueryType::In | SubqueryType::NotIn) {
            let left = subquery
                .left
                .clone()
                .ok_or_else(|| Error::Invalid("IN subquery has no left operand".into()))?;
            let right = SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(
                dependent.table_idx(),
                0,
            )));
            conditions.push(SubqueryExpr::In(
                Box::new(left),
                vec![right],
                subquery.kind == SubqueryType::NotIn,
            ));
        }
        let mark_index = context.generate_table_index();
        let root_plan = take_root_plan(root);
        match subquery.kind {
            SubqueryType::Exists
            | SubqueryType::NotExists
            | SubqueryType::In
            | SubqueryType::NotIn => {
                *root = SubqueryPlan::join(root_plan, dependent, conditions, true, mark_index);
                let mark =
                    SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(mark_index, 0)));
                if subquery.kind == SubqueryType::NotExists {
                    Ok(SubqueryExpr::Not(Box::new(mark)))
                } else {
                    Ok(mark)
                }
            }
            SubqueryType::Scalar => {
                *root = SubqueryPlan::join(root_plan, dependent, conditions, false, mark_index);
                Ok(SubqueryExpr::Column(DepthColumn::local(
                    ColumnBinding::new(mark_index, 0),
                )))
            }
        }
    }

    /// C++ `GenerateJoinConditions`: one equality per correlated column.
    fn generate_join_conditions(
        correlated_columns: &[DepthColumn],
        subplan_table_idx: usize,
        correlated_base_index: usize,
    ) -> Result<Vec<SubqueryExpr>> {
        let mut conditions = Vec::new();
        for (idx, left) in correlated_columns.iter().enumerate() {
            conditions.push(SubqueryExpr::eq(
                SubqueryExpr::Column(DepthColumn::local(left.binding)),
                SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(
                    subplan_table_idx,
                    correlated_base_index + idx,
                ))),
            ));
        }
        Ok(conditions)
    }
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
