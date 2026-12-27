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

//! Column pruning, binding remapping and lazy-load column collection.
//!
//! C++ operates on `ColumnBinding(table_idx, column_idx)` pairs and rewrites
//! every `ColumnExpression` into a `ReferenceExpression` over the operator's
//! output. This planner addresses columns by their position in the concatenated
//! input schema, so a `ColumnBinding` collapses to its position: pruning
//! produces an old-position → new-position map and remapping applies it to
//! every expression in the plan.

use std::collections::BTreeSet;

use common::{Error, Result};
use expression::{Expr, Value};
use parser::AggFunc;

use crate::optimize::OptimizerRule;
use crate::{output_width, LogicalPlan};

/// Old output position → new output position (`None` when pruned).
pub type ColumnMap = Vec<Option<usize>>;

/// Every input column referenced by `expr`.
pub fn collect_expr_columns(expr: &Expr, out: &mut BTreeSet<usize>) {
    match expr {
        Expr::Column(i) => {
            out.insert(*i);
        }
        Expr::Literal(_) => {}
        Expr::Cmp(a, _, b) | Expr::And(a, b) | Expr::Or(a, b) | Expr::Binary(a, _, b) => {
            collect_expr_columns(a, out);
            collect_expr_columns(b, out);
        }
        Expr::Not(a) | Expr::IsNull(a, _) => collect_expr_columns(a, out),
        Expr::Like(a, b, _, _) => {
            collect_expr_columns(a, out);
            collect_expr_columns(b, out);
        }
        Expr::In(a, vals, _) => {
            collect_expr_columns(a, out);
            for v in vals {
                collect_expr_columns(v, out);
            }
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_expr_columns(a, out);
            }
        }
        Expr::FullText(i, _, _) => {
            out.insert(*i);
        }
        Expr::Regex(i, pat) => {
            out.insert(*i);
            collect_expr_columns(pat, out);
        }
    }
}

/// Replaces every column reference through `map` (C++ `BindingRemapper`).
pub fn remap_expr(expr: &Expr, map: &[Option<usize>]) -> Result<Expr> {
    Ok(match expr {
        Expr::Column(i) => Expr::Column(remap_column(*i, map)?),
        Expr::Literal(v) => Expr::Literal(v.clone()),
        other => remap_compound(other, map)?,
    })
}

fn remap_column(index: usize, map: &[Option<usize>]) -> Result<usize> {
    map.get(index).copied().flatten().ok_or_else(|| {
        Error::Unexpected(format!(
            "column {index} is not present in the remapping table"
        ))
    })
}

fn remap_child(expr: &Expr, map: &[Option<usize>]) -> Result<Box<Expr>> {
    Ok(Box::new(remap_expr(expr, map)?))
}

fn remap_pair(a: &Expr, b: &Expr, map: &[Option<usize>]) -> Result<(Box<Expr>, Box<Expr>)> {
    Ok((remap_child(a, map)?, remap_child(b, map)?))
}

fn remap_expr_list(exprs: &[Expr], map: &[Option<usize>]) -> Result<Vec<Expr>> {
    exprs.iter().map(|e| remap_expr(e, map)).collect()
}

fn remap_compound(expr: &Expr, map: &[Option<usize>]) -> Result<Expr> {
    match expr {
        Expr::Cmp(..) | Expr::And(..) | Expr::Or(..) | Expr::Binary(..) => {
            remap_binary_compound(expr, map)
        }
        Expr::Not(a) => Ok(Expr::Not(remap_child(a, map)?)),
        Expr::IsNull(a, neg) => Ok(Expr::IsNull(remap_child(a, map)?, *neg)),
        other => remap_other_compound(other, map),
    }
}

fn remap_binary_compound(expr: &Expr, map: &[Option<usize>]) -> Result<Expr> {
    Ok(match expr {
        Expr::Cmp(a, op, b) => {
            let (a, b) = remap_pair(a, b, map)?;
            Expr::Cmp(a, *op, b)
        }
        Expr::And(a, b) => {
            let (a, b) = remap_pair(a, b, map)?;
            Expr::And(a, b)
        }
        Expr::Or(a, b) => {
            let (a, b) = remap_pair(a, b, map)?;
            Expr::Or(a, b)
        }
        Expr::Binary(a, op, b) => {
            let (a, b) = remap_pair(a, b, map)?;
            Expr::Binary(a, *op, b)
        }
        other => other.clone(),
    })
}

fn remap_other_compound(expr: &Expr, map: &[Option<usize>]) -> Result<Expr> {
    Ok(match expr {
        Expr::Like(a, b, esc, neg) => {
            let (a, b) = remap_pair(a, b, map)?;
            Expr::Like(a, b, *esc, *neg)
        }
        Expr::In(a, vals, neg) => Expr::In(remap_child(a, map)?, remap_expr_list(vals, map)?, *neg),
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: remap_expr_list(args, map)?,
        },
        Expr::FullText(i, q, opts) => {
            Expr::FullText(remap_column(*i, map)?, q.clone(), opts.clone())
        }
        Expr::Regex(i, pat) => Expr::Regex(remap_column(*i, map)?, remap_child(pat, map)?),
        other => other.clone(),
    })
}

fn required_refs(exprs: impl IntoIterator<Item = Expr>) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    for expr in exprs {
        collect_expr_columns(&expr, &mut out);
    }
    out
}

fn indices(required: &BTreeSet<usize>) -> Vec<usize> {
    required.iter().copied().collect()
}

/// The highest column position any expression in `plan` reads.
fn max_position(plan: &LogicalPlan) -> Option<usize> {
    let mut max = None;
    max_position_walk(plan, &mut max);
    max
}

fn bump_max(max: &mut Option<usize>, value: Option<usize>) {
    if let Some(last) = value {
        *max = Some(max.map_or(last, |m| m.max(last)));
    }
}

fn max_of_exprs(exprs: &[Expr], max: &mut Option<usize>) {
    let mut cols = BTreeSet::new();
    for expr in exprs {
        collect_expr_columns(expr, &mut cols);
    }
    bump_max(max, cols.last().copied());
}

fn max_position_walk(plan: &LogicalPlan, max: &mut Option<usize>) {
    match plan {
        LogicalPlan::CrossProduct { .. } => {
            bump_max(max, output_width(plan).checked_sub(1));
        }
        LogicalPlan::Values { columns, .. }
        | LogicalPlan::Scan { columns, .. }
        | LogicalPlan::IndexScan { columns, .. } => {
            bump_max(max, columns.len().checked_sub(1));
        }
        LogicalPlan::Projection { input, exprs, .. } => {
            max_of_exprs(exprs, max);
            max_position_walk(input, max);
        }
        LogicalPlan::Filter { input, predicate } => {
            max_of_exprs(std::slice::from_ref(predicate), max);
            max_position_walk(input, max);
        }
        LogicalPlan::Sort { input, keys } => {
            let exprs: Vec<Expr> = keys.iter().map(|(e, _)| e.clone()).collect();
            max_of_exprs(&exprs, max);
            max_position_walk(input, max);
        }
        LogicalPlan::Aggregate {
            input,
            group_keys,
            aggs,
            ..
        } => {
            max_of_exprs(group_keys, max);
            for (_, args, _, _) in aggs {
                bump_max(max, args.iter().max().copied());
            }
            max_position_walk(input, max);
        }
        LogicalPlan::Limit { input, .. } | LogicalPlan::Offset { input, .. } => {
            max_position_walk(input, max);
        }
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => {
            let pos = left_width + right_key;
            bump_max(max, Some(pos.max(*left_key)));
            max_position_walk(left, max);
            max_position_walk(right, max);
        }
    }
}

/// Prunes the columns produced/consumed by `plan`.
///
/// `prune_projections` is on for `ColumnPruner` and off for `LazyLoad`, whose
/// `CleanScan` only drops base-table columns; both share the reference
/// collection and the remapping pass.
fn prune_node(
    plan: LogicalPlan,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    match plan {
        LogicalPlan::CrossProduct { tables } => prune_cross_product(tables, required),
        LogicalPlan::Values { columns, rows } => prune_values(columns, rows, required),
        LogicalPlan::Scan { table, columns } => prune_scan(table, columns, required),
        // C++ `ColumnPruner`: `case LogicalNodeType::kIndexScan: // do not
        // visit node expression`. The candidate's evaluator addresses columns
        // by position, so narrowing the scan under it would mis-bind them.
        plan @ LogicalPlan::IndexScan { .. } => prune_index_scan(plan),
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => prune_projection(*input, exprs, names, required, prune_projections),
        LogicalPlan::Aggregate {
            input,
            group_keys,
            group_names,
            aggs,
        } => prune_aggregate(
            *input,
            group_keys,
            group_names,
            aggs,
            required,
            prune_projections,
        ),
        LogicalPlan::Filter { input, predicate } => {
            prune_filter(*input, predicate, required, prune_projections)
        }
        LogicalPlan::Sort { input, keys } => prune_sort(*input, keys, required, prune_projections),
        LogicalPlan::Limit { input, n } => {
            prune_passthrough(*input, required, prune_projections, |input| {
                LogicalPlan::Limit { input, n }
            })
        }
        LogicalPlan::Offset { input, n } => {
            prune_passthrough(*input, required, prune_projections, |input| {
                LogicalPlan::Offset { input, n }
            })
        }
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => prune_join(
            *left,
            *right,
            left_key,
            right_key,
            left_width,
            required,
            prune_projections,
        ),
    }
}

fn prune_cross_product(
    tables: Vec<(String, Vec<String>)>,
    required: &BTreeSet<usize>,
) -> Result<(LogicalPlan, ColumnMap)> {
    let width = tables.iter().map(|(_, cols)| cols.len()).sum();
    let mut offset = 0;
    let tables = tables
        .into_iter()
        .map(|(name, columns)| {
            let base = offset;
            offset += columns.len();
            let kept = columns
                .into_iter()
                .enumerate()
                .filter_map(|(i, c)| required.contains(&(base + i)).then_some(c))
                .collect();
            (name, kept)
        })
        .collect();
    Ok((
        LogicalPlan::CrossProduct { tables },
        map_for(&indices(required), width),
    ))
}

fn projection(
    columns: &[String],
    required: &BTreeSet<usize>,
) -> (Vec<usize>, Vec<String>, ColumnMap) {
    let keep = indices(required);
    let kept_columns = keep.iter().map(|i| columns[*i].clone()).collect();
    let map = map_for(&keep, columns.len());
    (keep, kept_columns, map)
}

fn prune_values(
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    required: &BTreeSet<usize>,
) -> Result<(LogicalPlan, ColumnMap)> {
    let (keep, kept_columns, map) = projection(&columns, required);
    let kept_rows = rows
        .into_iter()
        .map(|row| keep.iter().map(|i| row[*i].clone()).collect())
        .collect();
    Ok((
        LogicalPlan::Values {
            columns: kept_columns,
            rows: kept_rows,
        },
        map,
    ))
}

fn prune_scan(
    table: String,
    columns: Vec<String>,
    required: &BTreeSet<usize>,
) -> Result<(LogicalPlan, ColumnMap)> {
    let (_, kept_columns, map) = projection(&columns, required);
    Ok((
        LogicalPlan::Scan {
            table,
            columns: kept_columns,
        },
        map,
    ))
}

fn prune_index_scan(plan: LogicalPlan) -> Result<(LogicalPlan, ColumnMap)> {
    let width = output_width(&plan);
    Ok((plan, map_for(&(0..width).collect::<Vec<_>>(), width)))
}

fn prune_projection(
    input: LogicalPlan,
    exprs: Vec<Expr>,
    names: Vec<String>,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    let keep: Vec<usize> = if prune_projections {
        indices(required)
            .into_iter()
            .filter(|i| *i < exprs.len())
            .collect()
    } else {
        (0..exprs.len()).collect()
    };
    let kept_exprs: Vec<Expr> = keep.iter().map(|i| exprs[*i].clone()).collect();
    let kept_names: Vec<String> = keep.iter().map(|i| names[*i].clone()).collect();
    let input_required = required_refs(kept_exprs.clone());
    let (new_input, input_map) = prune_node(input, &input_required, prune_projections)?;
    let remapper = ColumnRemapper::new(input_map.clone());
    let exprs = kept_exprs
        .iter()
        .map(|e| remapper.remap_expr(e))
        .collect::<Result<Vec<_>>>()?;
    let map = map_for(&keep, names.len());
    Ok((
        LogicalPlan::Projection {
            input: Box::new(new_input),
            exprs,
            names: kept_names,
        },
        map,
    ))
}

fn prune_aggregate(
    input: LogicalPlan,
    group_keys: Vec<Expr>,
    group_names: Vec<String>,
    aggs: Vec<(AggFunc, Vec<usize>, bool, String)>,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    let group_len = group_keys.len();
    let old_agg_len = aggs.len();
    // Group keys define the groups and cannot be removed; aggregates
    // that nothing references are pruned (C++ `ClearUnusedExpressions`).
    let kept: Vec<(usize, _)> = aggs
        .iter()
        .enumerate()
        .filter(|(i, _)| required.contains(&(group_len + i)))
        .map(|(i, a)| (i, a.clone()))
        .collect();
    let kept_aggs: Vec<_> = kept.iter().map(|(_, a)| a.clone()).collect();
    let mut input_required = required_refs(group_keys.clone());
    for (_, args, _, _) in &kept_aggs {
        input_required.extend(args.iter().copied());
    }
    let (new_input, input_map) = prune_node(input, &input_required, prune_projections)?;
    let remapper = ColumnRemapper::new(input_map.clone());
    let group_keys = group_keys
        .iter()
        .map(|e| remapper.remap_expr(e))
        .collect::<Result<Vec<_>>>()?;
    let aggs = kept_aggs
        .into_iter()
        .map(|(f, args, distinct, label)| {
            Ok((f, remap_agg_args(args, &input_map)?, distinct, label))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut map = vec![None; group_len + old_agg_len];
    for (i, slot) in map.iter_mut().enumerate().take(group_len) {
        *slot = Some(i);
    }
    for (new_i, (old_i, _)) in kept.iter().enumerate() {
        map[group_len + old_i] = Some(group_len + new_i);
    }
    Ok((
        LogicalPlan::Aggregate {
            input: Box::new(new_input),
            group_keys,
            group_names,
            aggs,
        },
        map,
    ))
}

fn prune_filter(
    input: LogicalPlan,
    predicate: Expr,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    let mut input_required = required.clone();
    collect_expr_columns(&predicate, &mut input_required);
    let (new_input, input_map) = prune_node(input, &input_required, prune_projections)?;
    let remapper = ColumnRemapper::new(input_map.clone());
    Ok((
        LogicalPlan::Filter {
            input: Box::new(new_input),
            predicate: remapper.remap_expr(&predicate)?,
        },
        input_map,
    ))
}

fn prune_sort(
    input: LogicalPlan,
    keys: Vec<(Expr, bool)>,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    let mut input_required = required.clone();
    for (key, _) in &keys {
        collect_expr_columns(key, &mut input_required);
    }
    let (new_input, input_map) = prune_node(input, &input_required, prune_projections)?;
    let remapper = ColumnRemapper::new(input_map.clone());
    let keys = keys
        .iter()
        .map(|(key, asc)| Ok((remapper.remap_expr(key)?, *asc)))
        .collect::<Result<Vec<_>>>()?;
    Ok((
        LogicalPlan::Sort {
            input: Box::new(new_input),
            keys,
        },
        input_map,
    ))
}

fn prune_passthrough(
    input: LogicalPlan,
    required: &BTreeSet<usize>,
    prune_projections: bool,
    wrap: impl FnOnce(Box<LogicalPlan>) -> LogicalPlan,
) -> Result<(LogicalPlan, ColumnMap)> {
    let (new_input, input_map) = prune_node(input, required, prune_projections)?;
    Ok((wrap(Box::new(new_input)), input_map))
}

fn prune_join(
    left: LogicalPlan,
    right: LogicalPlan,
    left_key: usize,
    right_key: usize,
    left_width: usize,
    required: &BTreeSet<usize>,
    prune_projections: bool,
) -> Result<(LogicalPlan, ColumnMap)> {
    let old_right_width = output_width(&right);
    let mut left_required: BTreeSet<usize> = required
        .iter()
        .copied()
        .filter(|i| *i < left_width)
        .collect();
    left_required.insert(left_key);
    let mut right_required: BTreeSet<usize> = required
        .iter()
        .copied()
        .filter(|i| *i >= left_width)
        .map(|i| i - left_width)
        .collect();
    right_required.insert(right_key);
    let (new_left, left_map) = prune_node(left, &left_required, prune_projections)?;
    let (new_right, right_map) = prune_node(right, &right_required, prune_projections)?;
    let new_left_width = output_width(&new_left);
    let new_left_key = left_map
        .get(left_key)
        .copied()
        .flatten()
        .ok_or_else(|| Error::Unexpected("join left key was pruned".into()))?;
    let new_right_key = right_map
        .get(right_key)
        .copied()
        .flatten()
        .ok_or_else(|| Error::Unexpected("join right key was pruned".into()))?;
    let map = join_pruned_map(
        left_width,
        old_right_width,
        &left_map,
        &right_map,
        new_left_width,
    );
    Ok((
        LogicalPlan::Join {
            left: Box::new(new_left),
            right: Box::new(new_right),
            left_key: new_left_key,
            right_key: new_right_key,
            left_width: new_left_width,
        },
        map,
    ))
}

fn join_pruned_map(
    left_width: usize,
    old_right_width: usize,
    left_map: &ColumnMap,
    right_map: &ColumnMap,
    new_left_width: usize,
) -> ColumnMap {
    let mut map = vec![None; left_width + old_right_width];
    for (i, slot) in left_map.iter().enumerate() {
        if i < map.len() {
            map[i] = *slot;
        }
    }
    for (i, slot) in right_map.iter().enumerate() {
        if let Some(new_i) = slot {
            map[left_width + i] = Some(new_left_width + new_i);
        }
    }
    map
}

fn map_for(keep: &[usize], width: usize) -> ColumnMap {
    let mut map = vec![None; width];
    for (new_i, old_i) in keep.iter().enumerate() {
        if *old_i < width {
            map[*old_i] = Some(new_i);
        }
    }
    map
}

/// C++ `ColumnPruner`: removes columns and expressions nothing references.
///
/// The root operator's output is fully referenced (C++ constructs the visitor
/// with `is_root=true`), so `SELECT *` keeps every scan column.
pub struct ColumnPruner;

impl ColumnPruner {
    pub fn prune(plan: LogicalPlan) -> Result<LogicalPlan> {
        Ok(Self::prune_with_map(plan)?.0)
    }

    /// Prunes and also reports the old-position → new-position map, which is
    /// how a caller that materialised the unpruned row layout (the executor)
    /// keeps its row columns aligned with the pruned scan.
    pub fn prune_with_map(plan: LogicalPlan) -> Result<(LogicalPlan, ColumnMap)> {
        let width = output_width(&plan);
        let required: BTreeSet<usize> = (0..width).collect();
        prune_node(plan, &required, true)
    }
}

impl OptimizerRule for ColumnPruner {
    fn name(&self) -> &'static str {
        "Column Pruner"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        Self::prune(plan)
    }
}

/// C++ `ColumnRemapper` / `BindingRemapper`: rewrites expression bindings
/// through the position map a scanner/planner produced.
pub struct ColumnRemapper {
    map: ColumnMap,
}

impl ColumnRemapper {
    pub fn new(map: ColumnMap) -> Self {
        Self { map }
    }

    /// The identity map for `plan`: every referenced position keeps its
    /// position. Used by the optimizer's `ColumnRemapper` pass, whose binding
    /// work the pruner already performed.
    ///
    /// The map spans the widest position any expression reads, not the root's
    /// output width: a `Projection` over a join reads positions past its own
    /// output width (`SELECT a.x, b.y` reads position 2 but emits 2 columns).
    pub fn identity_for(plan: &LogicalPlan) -> Self {
        let width = max_position(plan).map_or(0, |i| i + 1);
        Self {
            map: (0..width).map(Some).collect(),
        }
    }

    pub fn remap(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        remap_plan(plan, &self.map)
    }

    /// Rewrites one expression through this remapper (C++
    /// `BindingRemapper::BindExpression`). `prune_node` funnels every
    /// expression it rewrites through here, so no pruning path can bypass the
    /// binder remap.
    pub fn remap_expr(&self, expr: &Expr) -> Result<Expr> {
        remap_expr(expr, &self.map)
    }

    /// The position map this remapper applies.
    pub fn map(&self) -> &ColumnMap {
        &self.map
    }
}

impl OptimizerRule for ColumnRemapper {
    fn name(&self) -> &'static str {
        "Column Remapper"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        self.remap(plan)
    }
}

fn remap_plan(plan: LogicalPlan, map: &[Option<usize>]) -> Result<LogicalPlan> {
    match plan {
        LogicalPlan::Values { columns, rows } => Ok(LogicalPlan::Values { columns, rows }),
        LogicalPlan::Scan { table, columns } => Ok(LogicalPlan::Scan { table, columns }),
        plan @ (LogicalPlan::IndexScan { .. } | LogicalPlan::CrossProduct { .. }) => Ok(plan),
        plan => remap_complex_plan(plan, map),
    }
}

fn remap_complex_plan(plan: LogicalPlan, map: &[Option<usize>]) -> Result<LogicalPlan> {
    match plan {
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => remap_projection(*input, exprs, names, map),
        LogicalPlan::Aggregate {
            input,
            group_keys,
            group_names,
            aggs,
        } => remap_aggregate(*input, group_keys, group_names, aggs, map),
        LogicalPlan::Filter { input, predicate } => remap_filter(*input, predicate, map),
        LogicalPlan::Sort { input, keys } => remap_sort(*input, keys, map),
        LogicalPlan::Limit { input, n } => Ok(LogicalPlan::Limit {
            input: remap_boxed_plan(*input, map)?,
            n,
        }),
        LogicalPlan::Offset { input, n } => Ok(LogicalPlan::Offset {
            input: remap_boxed_plan(*input, map)?,
            n,
        }),
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => remap_join(*left, *right, left_key, right_key, left_width, map),
        other => Ok(other),
    }
}

fn remap_boxed_plan(plan: LogicalPlan, map: &[Option<usize>]) -> Result<Box<LogicalPlan>> {
    Ok(Box::new(remap_plan(plan, map)?))
}

fn remap_projection(
    input: LogicalPlan,
    exprs: Vec<Expr>,
    names: Vec<String>,
    map: &[Option<usize>],
) -> Result<LogicalPlan> {
    Ok(LogicalPlan::Projection {
        input: remap_boxed_plan(input, map)?,
        exprs: remap_expr_list(&exprs, map)?,
        names,
    })
}

fn remap_aggregate(
    input: LogicalPlan,
    group_keys: Vec<Expr>,
    group_names: Vec<String>,
    aggs: Vec<(AggFunc, Vec<usize>, bool, String)>,
    map: &[Option<usize>],
) -> Result<LogicalPlan> {
    Ok(LogicalPlan::Aggregate {
        input: remap_boxed_plan(input, map)?,
        group_keys: remap_expr_list(&group_keys, map)?,
        group_names,
        aggs: aggs
            .into_iter()
            .map(|(f, args, distinct, label)| Ok((f, remap_agg_args(args, map)?, distinct, label)))
            .collect::<Result<Vec<_>>>()?,
    })
}

fn remap_filter(input: LogicalPlan, predicate: Expr, map: &[Option<usize>]) -> Result<LogicalPlan> {
    Ok(LogicalPlan::Filter {
        input: remap_boxed_plan(input, map)?,
        predicate: remap_expr(&predicate, map)?,
    })
}

fn remap_sort(
    input: LogicalPlan,
    keys: Vec<(Expr, bool)>,
    map: &[Option<usize>],
) -> Result<LogicalPlan> {
    Ok(LogicalPlan::Sort {
        input: remap_boxed_plan(input, map)?,
        keys: keys
            .iter()
            .map(|(e, asc)| Ok((remap_expr(e, map)?, *asc)))
            .collect::<Result<Vec<_>>>()?,
    })
}

fn remap_join(
    left: LogicalPlan,
    right: LogicalPlan,
    left_key: usize,
    right_key: usize,
    left_width: usize,
    map: &[Option<usize>],
) -> Result<LogicalPlan> {
    let new_left_key = map
        .get(left_key)
        .copied()
        .flatten()
        .ok_or_else(|| Error::Unexpected("join left key was pruned".into()))?;
    let new_right_key = map
        .get(left_width + right_key)
        .copied()
        .flatten()
        .ok_or_else(|| Error::Unexpected("join right key was pruned".into()))?;
    let left_map: ColumnMap = (0..left_width)
        .map(|i| map.get(i).copied().flatten())
        .collect();
    let new_left = remap_plan(left, &left_map)?;
    let new_left_width = output_width(&new_left);
    let right_map: ColumnMap = map
        .iter()
        .skip(left_width)
        .map(|slot| slot.map(|v| v.saturating_sub(new_left_width)))
        .collect();
    Ok(LogicalPlan::Join {
        left: Box::new(new_left),
        right: Box::new(remap_plan(right, &right_map)?),
        left_key: new_left_key,
        right_key: new_right_key.saturating_sub(new_left_width),
        left_width: new_left_width,
    })
}

/// The columns one scan has to read (C++ `LoadMeta` / `ScanLoad`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanLoad {
    pub table: String,
    pub columns: Vec<String>,
    pub column_indices: Vec<usize>,
}

/// C++ `LazyLoad`: collects the columns each scan has to load and cleans the
/// scan column list down to them.
///
/// The Rust executor materialises a whole row, so there is no separate
/// deferred-load step; `collect` produces the same per-scan load set and
/// `clean_scan` is the `CleanScan` visitor that applies it.
pub struct LazyLoad;

impl LazyLoad {
    /// C++ `RefencecColumnCollection`: the referenced columns per base scan.
    pub fn collect(plan: &LogicalPlan) -> Vec<ScanLoad> {
        let width = output_width(plan);
        let required: BTreeSet<usize> = (0..width).collect();
        let mut out = Vec::new();
        collect_loads(plan, &required, &mut out);
        out
    }

    /// C++ `CleanScan`: removes unreferenced base-table columns.
    pub fn clean_scan(plan: LogicalPlan) -> Result<LogicalPlan> {
        let width = output_width(&plan);
        let required: BTreeSet<usize> = (0..width).collect();
        Ok(prune_node(plan, &required, false)?.0)
    }
}

impl OptimizerRule for LazyLoad {
    fn name(&self) -> &'static str {
        "Lazy Load"
    }

    fn apply(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        Self::clean_scan(plan)
    }
}

fn remap_agg_args(args: Vec<usize>, map: &[Option<usize>]) -> Result<Vec<usize>> {
    args.into_iter()
        .map(|i| {
            map.get(i).copied().flatten().ok_or_else(|| {
                Error::Unexpected(format!(
                    "aggregate argument {i} is not present in the remapping table"
                ))
            })
        })
        .collect()
}

fn push_scan_load(
    out: &mut Vec<ScanLoad>,
    table: &str,
    columns: &[String],
    column_indices: Vec<usize>,
) {
    out.push(ScanLoad {
        table: table.to_string(),
        columns: column_indices.iter().map(|i| columns[*i].clone()).collect(),
        column_indices,
    });
}

fn collect_loads(plan: &LogicalPlan, required: &BTreeSet<usize>, out: &mut Vec<ScanLoad>) {
    match plan {
        LogicalPlan::Scan { table, columns } | LogicalPlan::IndexScan { table, columns, .. } => {
            collect_scan_load(table, columns, required, out);
        }
        LogicalPlan::Projection { input, exprs, .. } => {
            collect_projection_loads(input, exprs, required, out);
        }
        LogicalPlan::Aggregate {
            input,
            group_keys,
            aggs,
            ..
        } => collect_aggregate_loads(input, group_keys, aggs, required, out),
        LogicalPlan::Filter { input, predicate } => {
            let mut req = required.clone();
            collect_expr_columns(predicate, &mut req);
            collect_loads(input, &req, out);
        }
        LogicalPlan::Sort { input, keys } => {
            let mut req = required.clone();
            for (key, _) in keys {
                collect_expr_columns(key, &mut req);
            }
            collect_loads(input, &req, out);
        }
        LogicalPlan::Limit { input, .. } | LogicalPlan::Offset { input, .. } => {
            collect_loads(input, required, out)
        }
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => collect_join_loads(
            left,
            right,
            *left_key,
            *right_key,
            *left_width,
            required,
            out,
        ),
        LogicalPlan::CrossProduct { tables } => {
            collect_cross_product_loads(tables, required, out);
        }
        LogicalPlan::Values { .. } => {}
    }
}

fn collect_scan_load(
    table: &str,
    columns: &[String],
    required: &BTreeSet<usize>,
    out: &mut Vec<ScanLoad>,
) {
    let column_indices: Vec<usize> = required
        .iter()
        .copied()
        .filter(|i| *i < columns.len())
        .collect();
    push_scan_load(out, table, columns, column_indices);
}

fn collect_projection_loads(
    input: &LogicalPlan,
    exprs: &[Expr],
    required: &BTreeSet<usize>,
    out: &mut Vec<ScanLoad>,
) {
    let mut req = BTreeSet::new();
    for i in required {
        if let Some(e) = exprs.get(*i) {
            collect_expr_columns(e, &mut req);
        }
    }
    collect_loads(input, &req, out);
}

fn collect_aggregate_loads(
    input: &LogicalPlan,
    group_keys: &[Expr],
    aggs: &[(AggFunc, Vec<usize>, bool, String)],
    required: &BTreeSet<usize>,
    out: &mut Vec<ScanLoad>,
) {
    let mut req = BTreeSet::new();
    for key in group_keys {
        collect_expr_columns(key, &mut req);
    }
    let group_len = group_keys.len();
    for (i, (_, args, _, _)) in aggs.iter().enumerate() {
        if required.contains(&(group_len + i)) {
            req.extend(args.iter().copied());
        }
    }
    collect_loads(input, &req, out);
}

fn collect_join_loads(
    left: &LogicalPlan,
    right: &LogicalPlan,
    left_key: usize,
    right_key: usize,
    left_width: usize,
    required: &BTreeSet<usize>,
    out: &mut Vec<ScanLoad>,
) {
    let mut left_req: BTreeSet<usize> = required
        .iter()
        .copied()
        .filter(|i| *i < left_width)
        .collect();
    left_req.insert(left_key);
    let mut right_req: BTreeSet<usize> = required
        .iter()
        .copied()
        .filter(|i| *i >= left_width)
        .map(|i| i - left_width)
        .collect();
    right_req.insert(right_key);
    collect_loads(left, &left_req, out);
    collect_loads(right, &right_req, out);
}

fn collect_cross_product_loads(
    tables: &[(String, Vec<String>)],
    required: &BTreeSet<usize>,
    out: &mut Vec<ScanLoad>,
) {
    let mut base = 0;
    for (table, columns) in tables {
        let column_indices: Vec<_> = (0..columns.len())
            .filter(|i| required.contains(&(base + i)))
            .collect();
        push_scan_load(out, table, columns, column_indices);
        base += columns.len();
    }
}

#[cfg(test)]
#[path = "column_tests_ut.rs"]
mod tests;
