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

//! `infinity-planner`: builds a logical plan from a parsed `SELECT`.
//! Operators are deliberately simple (M2); the Tokio executor consumes this tree.

#![forbid(unsafe_code)]

pub mod bind_context;
pub mod binder;
pub mod column;
pub mod column_binding;
pub mod index_scan;
pub mod optimizer;
pub mod postgres;
pub use optimizer as optimize;
pub mod cached_node;
pub mod subquery;
pub use cached_node::result_cache;
pub use optimizer::regex_index_rewrite as regex_rewrite;

pub use bind_context::{
    BindContext, Binding, BindingType, ColumnIdentifier, CommonTableExpressionInfo, ResolvedColumn,
};
pub use column_binding::ColumnBinding;

use std::collections::HashMap;

use common::{Error, Result};
use expression::{Expr, Value};
use parser::{AggFunc, BoolOp, ExprAst, JoinClause, Literal, OrderKey, Predicate, SelectItem};

/// The hidden columns a `SEARCH` scan appends after the table's own, in output
/// order.
///
/// The reference puts the row id **last**: `BindingRemapper` maps `ROW_ID` to
/// `column_cnt_ - 1` and the score/similarity/distance family to
/// `column_cnt_ - 2` (`column_remapper_impl.cpp`), and `LogicalMatch`'s output
/// names end `…, SCORE, ROW_ID`. The order here has to match, because a caller
/// that reads the row by position (`row.last()` for the score, the last-but-one
/// for the id) assumes it.
pub const SEARCH_HIDDEN_NAMES: [&str; 4] = ["#_similarity", "#_distance", "#_score", "#_row_id"];

/// The column names produced by `plan`.
pub fn output_schema(plan: &LogicalPlan) -> Vec<String> {
    match plan {
        LogicalPlan::CrossProduct { tables } => tables
            .iter()
            .flat_map(|(_, cols)| cols.iter().cloned())
            .collect(),
        LogicalPlan::Values { columns, .. } => columns.clone(),
        LogicalPlan::Scan { columns, .. } | LogicalPlan::IndexScan { columns, .. } => {
            columns.clone()
        }
        LogicalPlan::Join {
            left,
            right,
            left_width,
            ..
        } => {
            let mut names = output_schema(left);
            names.truncate(*left_width);
            names.extend(output_schema(right));
            names
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. } => output_schema(input),
        LogicalPlan::Projection { names, .. } => names.clone(),
        LogicalPlan::Aggregate {
            group_names, aggs, ..
        } => {
            let mut names = group_names.clone();
            names.extend(aggs.iter().map(|(_, _, _, label)| label.clone()));
            names
        }
    }
}

/// The number of columns produced by `plan`.
pub fn output_width(plan: &LogicalPlan) -> usize {
    match plan {
        LogicalPlan::CrossProduct { tables } => tables.iter().map(|(_, cols)| cols.len()).sum(),
        LogicalPlan::Values { columns, .. } => columns.len(),
        LogicalPlan::Scan { columns, .. } | LogicalPlan::IndexScan { columns, .. } => columns.len(),
        LogicalPlan::Join {
            left_width, right, ..
        } => left_width + output_width(right),
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. } => output_width(input),
        LogicalPlan::Projection { exprs, .. } => exprs.len(),
        LogicalPlan::Aggregate {
            group_keys, aggs, ..
        } => group_keys.len() + aggs.len(),
    }
}

/// A simple logical plan.
#[derive(Debug, Clone, PartialEq)]
pub enum LogicalPlan {
    /// A constant relation (`SELECT 1, 'a'`).
    Values {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// Full scan of a table with the given schema.
    Scan {
        table: String,
        columns: Vec<String>,
    },
    /// A scan answered by an index (`IndexScanBuilder`): the reference's
    /// `LogicalIndexScan`. It owns the filter evaluator, and the residual
    /// predicate (if any) sits in a `Filter` above it.
    IndexScan {
        table: String,
        columns: Vec<String>,
        candidate: std::sync::Arc<crate::index_scan::IndexScanCandidate>,
    },
    /// The ordered inputs of a comma-separated FROM clause.
    CrossProduct {
        tables: Vec<(String, Vec<String>)>,
    },
    /// Cross product of two inputs, kept only where `left_key == right_key`.
    Join {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        left_key: usize,
        right_key: usize,
        /// number of columns produced by the left input (to offset right keys)
        left_width: usize,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: Expr,
    },
    Projection {
        input: Box<LogicalPlan>,
        exprs: Vec<Expr>,
        names: Vec<String>,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        /// group-key expressions, evaluated per input row
        group_keys: Vec<Expr>,
        group_names: Vec<String>,
        aggs: Vec<(AggFunc, Vec<usize>, bool, String)>,
    },
    Sort {
        input: Box<LogicalPlan>,
        /// sort keys in priority order, each `(key expression, ascending)`
        keys: Vec<(Expr, bool)>,
    },
    Limit {
        input: Box<LogicalPlan>,
        n: u64,
    },
    Offset {
        input: Box<LogicalPlan>,
        n: u64,
    },
}

/// Concatenated schema of all tables in a FROM/JOIN.
pub fn combined_schema(tables: &[(String, Vec<String>)]) -> Vec<String> {
    tables
        .iter()
        .flat_map(|(_, cols)| cols.iter().cloned())
        .collect()
}

/// Resolves a column name in `schema`; ambiguous names are rejected.
pub fn resolve_column(schema: &[String], name: &str) -> Result<usize> {
    let mut hits = schema
        .iter()
        .enumerate()
        .filter(|(_, c)| c.as_str() == name);
    match (hits.next(), hits.next()) {
        (Some((i, _)), None) => Ok(i),
        (Some(_), Some(_)) => Err(Error::Invalid(format!("ambiguous column '{name}'"))),
        _ => Err(Error::Invalid(format!("unknown column '{name}'"))),
    }
}

/// Column resolution for one `FROM` clause: the flat schema plus the
/// [`BindContext`] that produced it.
///
/// C++ `ExpressionBinder` carries the `BindContext` and binds a
/// `ColumnIdentifier` through `BindContext::ResolveColumnId`. The Rust
/// expression compiler speaks positions, so a resolved binding is mapped onto
/// its position in the flat `FROM` tuple (`combined_schema`).
pub(crate) struct ColumnScope<'a> {
    names: &'a [String],
    ctx: Option<&'a BindContext>,
    /// table index -> position of that table's first column in `names`.
    offsets: HashMap<usize, usize>,
}

impl<'a> ColumnScope<'a> {
    /// A schema without a bind context: names resolve positionally, as they did
    /// before `BindContext` existed (DML paths, projection output schemas).
    fn plain(names: &'a [String]) -> Self {
        Self {
            names,
            ctx: None,
            offsets: HashMap::new(),
        }
    }

    fn bound(names: &'a [String], ctx: &'a BindContext) -> Self {
        Self {
            names,
            ctx: Some(ctx),
            offsets: ctx.flat_offsets(),
        }
    }

    /// The position of a column reference and the column's own name. A
    /// qualified reference (`table.column`) binds through its table.
    fn resolve(&self, name: &str) -> Result<(usize, String)> {
        let Some(ctx) = self.ctx else {
            return Ok((resolve_column(self.names, name)?, name.to_string()));
        };
        // `_row_id` is the SQL name of the hidden `#_row_id` scan column the
        // executor appends for `ROW_ID()`.
        let name = match self.hidden_row_id() {
            Some(hidden) if name.eq_ignore_ascii_case("_row_id") => hidden,
            _ => name,
        };
        let identifier = ColumnIdentifier::parse(name);
        match ctx.resolve_column_id(&identifier, 0)? {
            Some(column) => {
                let offset = self.offsets.get(&column.table_index).copied().unwrap_or(0);
                Ok((offset + column.column_index, column.column_name))
            }
            None => match self.position(name) {
                // A hidden scan column is not a binding but is in the schema.
                Some(position) => Ok((position, identifier.column_name)),
                None => Err(Error::Invalid(format!("{identifier} doesn't exist."))),
            },
        }
    }

    /// Whether the statement may use the distance pseudo-columns: true under a
    /// `MATCH VECTOR`, and only for a metric that measures a distance.
    fn allow_distance(&self) -> bool {
        self.ctx.is_some_and(|c| c.allow_distance)
    }

    /// Likewise for `SIMILARITY` (an inner-product style metric).
    fn allow_similarity(&self) -> bool {
        self.ctx.is_some_and(|c| c.allow_similarity)
    }

    /// `SCORE` needs a fusion, a `MATCH TEXT` or a `MATCH TENSOR`.
    fn allow_score(&self) -> bool {
        self.ctx.is_some_and(|c| c.allow_score)
    }

    fn hidden_row_id(&self) -> Option<&'a str> {
        self.names
            .iter()
            .find(|name| *name == "#_row_id")
            .map(String::as_str)
    }

    /// The position of a plain (unqualified) name, or `None`.
    fn position(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|column| column == name)
    }
}

/// Value of `index=<name>` in a `filter_fulltext` option string, if non-empty.
pub fn fulltext_index_option(options: &str) -> Option<&str> {
    options.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("index") {
            return None;
        }
        let value = value.trim();
        (!value.is_empty()).then_some(value)
    })
}

fn with_fulltext_index_option(options: &str, index: &str) -> String {
    let kept: Vec<&str> = options
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .filter(|part| {
            !part
                .split_once('=')
                .map(|(key, _)| key.trim().eq_ignore_ascii_case("index"))
                .unwrap_or(false)
        })
        .collect();
    let mut out = kept.join(";");
    if !out.is_empty() {
        out.push(';');
    }
    out.push_str("index=");
    out.push_str(index);
    out
}

fn with_fulltext_boost_option(options: &str, boost: f32) -> String {
    let kept: Vec<&str> = options
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .filter(|part| {
            !part
                .split_once('=')
                .map(|(key, _)| key.trim().eq_ignore_ascii_case("boost"))
                .unwrap_or(false)
        })
        .collect();
    let mut out = kept.join(";");
    if boost != 1.0 {
        if !out.is_empty() {
            out.push(';');
        }
        out.push_str("boost=");
        out.push_str(&boost.to_string());
    }
    out
}

fn fulltext_has_positive_threshold(options: &str) -> bool {
    options.split(';').any(|part| {
        let Some((key, value)) = part.split_once('=') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("threshold")
            && value
                .trim()
                .parse::<f32>()
                .is_ok_and(|threshold| threshold > 0.0)
    })
}

/// Removes the planner-internal threshold-group marker from user-supplied
/// options. Only the expansion below may attach this marker; otherwise a
/// user could merge independently-thresholded fulltext predicates and alter
/// the query's semantics.
fn strip_fulltext_threshold_group_option(options: &str) -> String {
    options
        .split(';')
        .filter(|part| {
            part.split_once('=')
                .is_none_or(|(key, _)| !key.trim().eq_ignore_ascii_case("__threshold_group"))
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Marks leaves produced by one multi-field `filter_fulltext` expansion so
/// thresholding happens once over the summed field scores.
fn with_fulltext_threshold_group_option(options: &str, group: u64) -> String {
    let mut out = options.trim().to_string();
    if !out.is_empty() {
        out.push(';');
    }
    out.push_str("__threshold_group=");
    out.push_str(&group.to_string());
    out
}

fn fulltext_default_field(options: &str) -> Option<String> {
    options.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("default_field") {
            return None;
        }
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// Splits a `filter_fulltext` field list (`a, b@index^2`) into
/// `(column, index, boost)` entries.
fn fulltext_field_specs(fields: &str, options: &str) -> Vec<(String, Option<String>, f32)> {
    let mut specs = Vec::new();
    for raw in fields.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (name, boost) = match raw.split_once('^') {
            Some((name, boost)) => (name.trim(), boost.trim().parse::<f32>().unwrap_or(1.0)),
            None => (raw, 1.0),
        };
        let (column, index) = match name.split_once('@') {
            Some((column, index)) => {
                let index = index.trim();
                (
                    column.trim(),
                    (!index.is_empty()).then(|| index.to_string()),
                )
            }
            None => (name, None),
        };
        if column.is_empty() {
            continue;
        }
        let spec = (column.to_string(), index, boost);
        if !specs.contains(&spec) {
            specs.push(spec);
        }
    }
    if specs.is_empty() {
        if let Some(column) = fulltext_default_field(options) {
            specs.push((column, None, 1.0));
        }
    }
    specs
}

/// Compiles a parsed scalar expression against a table schema.
pub fn compile_expr(e: &ExprAst, schema: &[String]) -> Result<Expr> {
    compile_expr_in(e, &ColumnScope::plain(schema))
}

fn compile_expr_in(e: &ExprAst, scope: &ColumnScope<'_>) -> Result<Expr> {
    Ok(match e {
        ExprAst::Column(c) => Expr::Column(scope.resolve(c)?.0),
        ExprAst::Literal(l) => Expr::Literal(Value::from_literal(l)),
        ExprAst::Binary(a, op, b) => Expr::Binary(
            Box::new(compile_expr_in(a, scope)?),
            *op,
            Box::new(compile_expr_in(b, scope)?),
        ),
        ExprAst::Cmp(a, op, b) => Expr::Cmp(
            Box::new(compile_expr_in(a, scope)?),
            *op,
            Box::new(compile_expr_in(b, scope)?),
        ),
        ExprAst::Not(a) => Expr::Not(Box::new(compile_expr_in(a, scope)?)),
        ExprAst::And(a, b) => Expr::And(
            Box::new(compile_expr_in(a, scope)?),
            Box::new(compile_expr_in(b, scope)?),
        ),
        ExprAst::Or(a, b) => Expr::Or(
            Box::new(compile_expr_in(a, scope)?),
            Box::new(compile_expr_in(b, scope)?),
        ),
        // An aggregate is collected before compilation (`gather_agg`), so one
        // reaching here means the statement is not an aggregate query.
        ExprAst::Agg { .. } => {
            return Err(Error::Invalid(
                "an aggregate is not allowed in this expression".into(),
            ));
        }
        ExprAst::Func { name, args } => {
            // `filter_text(col, '…')` / `filter_fulltext(col, '…')` resolve the
            // column name at compile time.
            let up = name.to_ascii_uppercase();
            // a CAST between a scalar and a vector type is invalid
            if up == "CAST" {
                if let Some(ExprAst::Literal(Literal::Str(ty))) = args.get(1) {
                    let ty_up = ty.to_ascii_uppercase();
                    let vector_target = [
                        "VECTOR",
                        "TENSOR",
                        "TENSORARRAY",
                        "MULTIVECTOR",
                        "SPARSE",
                        "EMBEDDING",
                    ]
                    .iter()
                    .any(|k| ty_up.starts_with(k));
                    match args.first() {
                        Some(ExprAst::Literal(Literal::Array(_) | Literal::Vector(_)))
                            if !vector_target =>
                        {
                            return Err(Error::Invalid(format!("cannot cast an array to '{ty}'")))
                        }
                        Some(ExprAst::Literal(_)) if vector_target => {
                            return Err(Error::Invalid(format!("cannot cast a scalar to '{ty}'")))
                        }
                        _ => {}
                    }
                }
            }
            if up == "FILTER_TEXT" || up == "FILTER_FULLTEXT" {
                if let (Some(ExprAst::Literal(Literal::Str(fields))), Some(q)) =
                    (args.first(), args.get(1))
                {
                    let opts = match args.get(2) {
                        Some(ExprAst::Literal(Literal::Str(o))) => {
                            strip_fulltext_threshold_group_option(o)
                        }
                        _ => String::new(),
                    };
                    if let ExprAst::Literal(Literal::Str(query)) = q {
                        let specs = fulltext_field_specs(fields, &opts);
                        let threshold_group = (specs.len() > 1
                            && fulltext_has_positive_threshold(&opts))
                        .then(|| {
                            static NEXT_GROUP: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(1);
                            NEXT_GROUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        });
                        let mut leaves = Vec::new();
                        for (name, index, boost) in specs {
                            let Some(i) = scope.position(&name) else {
                                return Err(Error::Invalid(format!("{name} doesn't exist.")));
                            };
                            let leaf_opts = match index {
                                Some(index) => with_fulltext_index_option(&opts, &index),
                                None => opts.clone(),
                            };
                            let leaf_opts = with_fulltext_boost_option(&leaf_opts, boost);
                            let leaf_opts = match threshold_group {
                                Some(group) => {
                                    with_fulltext_threshold_group_option(&leaf_opts, group)
                                }
                                None => leaf_opts,
                            };
                            leaves.push(Expr::FullText(i, query.clone(), leaf_opts));
                        }
                        if let Some(first) = leaves.first().cloned() {
                            let mut expr = first;
                            for leaf in leaves.into_iter().skip(1) {
                                expr = Expr::Or(Box::new(expr), Box::new(leaf));
                            }
                            return Ok(expr);
                        }
                    }
                }
            }
            // `regex(col, '…')` resolves the column at compile time.
            if up == "REGEX" {
                if let (Some(ExprAst::Column(col)), Some(pat)) = (args.first(), args.get(1)) {
                    if let Some(i) = scope.position(col) {
                        return Ok(Expr::Regex(i, Box::new(compile_expr_in(pat, scope)?)));
                    }
                }
            }
            // The reference's binder checks what a special function needs from
            // the statement before it binds it (`expression_binder_impl.cpp:1288-1310`):
            // a distance/similarity pseudo-column only exists under `MATCH
            // VECTOR` with the matching metric, and `SCORE` only under a fusion
            // or a `MATCH TEXT`/`MATCH TENSOR`. Without the check the port
            // answered `NULL` for a query the reference rejects.
            match up.as_str() {
                "DISTANCE" | "DISTANCE_FACTORS" if !scope.allow_distance() => {
                    return Err(Error::Invalid(
                        "DISTANCE() / DISTANCE_FACTORS() needs to be allowed only when there is \
                         only MATCH VECTOR with distance metrics, like L2"
                            .into(),
                    ));
                }
                "SIMILARITY" | "SIMILARITY_FACTORS" if !scope.allow_similarity() => {
                    return Err(Error::Invalid(
                        "SIMILARITY() / SIMILARITY_FACTORS() needs to be allowed only when there \
                         is only MATCH VECTOR with similarity metrics, like Inner product"
                            .into(),
                    ));
                }
                "SCORE" | "SCORE_FACTORS" if !scope.allow_score() => {
                    return Err(Error::Invalid(
                        "SCORE() / SCORE_FACTORS() requires Fusion or MATCH TEXT or MATCH TENSOR"
                            .into(),
                    ));
                }
                _ => {}
            }
            // SEARCH MATCH pseudo-columns are exposed as hidden scan columns,
            // and the two timestamps are hidden scan columns of every table.
            let hidden = match up.as_str() {
                "ROW_ID" => Some("#_row_id"),
                "SIMILARITY" => Some("#_similarity"),
                "DISTANCE" => Some("#_distance"),
                "SCORE" => Some("#_score"),
                "CREATE_TIMESTAMP" => Some("#_create_timestamp"),
                "DELETE_TIMESTAMP" => Some("#_delete_timestamp"),
                _ => None,
            };
            if let Some(h) = hidden {
                if let Some(i) = scope.position(h) {
                    return Ok(Expr::Column(i));
                }
            }
            // A scalar call is only built through the registry, so an unknown name
            // fails here (`unknown function '<name>'`) rather than evaluating to
            // NULL per row, as the reference binder does.
            let compiled: Vec<Expr> = args
                .iter()
                .map(|a| compile_expr_in(a, scope))
                .collect::<Result<Vec<_>>>()?;
            expression::registry::func(name, compiled).map_err(Error::Invalid)?
        }
    })
}

/// Compiles a parsed boolean predicate against a table schema.
pub fn predicate_expr(pred: &Predicate, schema: &[String]) -> Result<Expr> {
    predicate_expr_in(pred, &ColumnScope::plain(schema))
}

fn predicate_expr_in(pred: &Predicate, scope: &ColumnScope<'_>) -> Result<Expr> {
    Ok(match pred {
        Predicate::Cmp(l, op, r) => Expr::Cmp(
            Box::new(compile_expr_in(l, scope)?),
            *op,
            Box::new(compile_expr_in(r, scope)?),
        ),
        // `TRUE`/`FALSE` are parsed as their text form (the literal enum has no
        // boolean), so a bare one has to become a real boolean here; otherwise
        // `WHERE TRUE` evaluates as a non-empty string and selects nothing.
        // NULL is UNKNOWN, which the evaluator already turns into "no match".
        Predicate::IsTrue(ExprAst::Literal(Literal::Str(s))) if s.eq_ignore_ascii_case("true") => {
            Expr::Literal(Value::Bool(true))
        }
        Predicate::IsTrue(ExprAst::Literal(Literal::Str(s))) if s.eq_ignore_ascii_case("false") => {
            Expr::Literal(Value::Bool(false))
        }
        Predicate::IsTrue(ExprAst::Literal(Literal::Null)) => Expr::Literal(Value::Null),
        Predicate::IsTrue(e) => compile_expr_in(e, scope)?,
        Predicate::IsNull(e, neg) => Expr::IsNull(Box::new(compile_expr_in(e, scope)?), *neg),
        Predicate::Like(a, pat, esc, neg) => Expr::Like(
            Box::new(compile_expr_in(a, scope)?),
            Box::new(compile_expr_in(pat, scope)?),
            *esc,
            *neg,
        ),
        Predicate::In(a, vals, neg) => Expr::In(
            Box::new(compile_expr_in(a, scope)?),
            vals.iter()
                .map(|v| compile_expr_in(v, scope))
                .collect::<Result<Vec<_>>>()?,
            *neg,
        ),
        Predicate::Bool(a, BoolOp::And, b) => Expr::And(
            Box::new(predicate_expr_in(a, scope)?),
            Box::new(predicate_expr_in(b, scope)?),
        ),
        Predicate::Bool(a, BoolOp::Or, b) => Expr::Or(
            Box::new(predicate_expr_in(a, scope)?),
            Box::new(predicate_expr_in(b, scope)?),
        ),
        Predicate::Not(p) => Expr::Not(Box::new(predicate_expr_in(p, scope)?)),
    })
}

fn agg_label(func: AggFunc, args: &[String]) -> String {
    // The SDK reads `count(*)` by the reference's `count(star)` key, and AVG is
    // reported as the `(sum(x) / count(x))` expression the reference plans.
    if args.is_empty() || args.iter().all(|a| a == "*") {
        return format!("{}(star)", func.as_str());
    }
    if func == AggFunc::Avg && args.len() == 1 {
        return format!("(sum({0}) / count({0}))", args[0]);
    }
    format!("{}({})", func.as_str(), args.join(","))
}

/// The registry key of one aggregate: its label plus DISTINCT. `sum(c1)` and
/// `sum(DISTINCT c1)` are different accumulators that share the label a client
/// sees, so the dedupe key has to carry the flag.
fn agg_key(func: AggFunc, args: &[String], distinct: bool) -> String {
    format!("{}|{distinct}", agg_label(func, args))
}

/// Registers the aggregates a HAVING predicate names, so a filter that is the
/// only place an aggregate appears (`HAVING COUNT(*) > 1`) can resolve it.
fn gather_having_aggs(
    p: &Predicate,
    scope: &ColumnScope<'_>,
    pre_pos: &std::collections::HashMap<String, usize>,
    base_cols: usize,
    aggs: &mut Vec<(AggFunc, Vec<usize>, bool, String)>,
    index: &mut std::collections::HashMap<String, usize>,
    base: usize,
) -> Result<()> {
    match p {
        Predicate::Cmp(a, _, b) => {
            gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_agg(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        Predicate::Bool(a, _, b) => {
            gather_having_aggs(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_having_aggs(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        Predicate::Not(a) => gather_having_aggs(a, scope, pre_pos, base_cols, aggs, index, base)?,
        Predicate::IsTrue(e) | Predicate::IsNull(e, _) => {
            gather_agg(e, scope, pre_pos, base_cols, aggs, index, base)?
        }
        Predicate::Like(a, b, _, _) => {
            gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_agg(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        Predicate::In(e, list, _) => {
            gather_agg(e, scope, pre_pos, base_cols, aggs, index, base)?;
            for v in list {
                gather_agg(v, scope, pre_pos, base_cols, aggs, index, base)?;
            }
        }
    }
    Ok(())
}

/// Records the computed arguments of every aggregate inside `e` so they can be
/// projected before the aggregate is evaluated.
fn collect_agg_pre_exprs(
    e: &ExprAst,
    pre_exprs: &mut Vec<ExprAst>,
    pre_pos: &mut std::collections::HashMap<String, usize>,
) {
    match e {
        ExprAst::Agg { args, .. } => {
            for a in args {
                if !matches!(a, ExprAst::Column(_)) {
                    let text = key_text(a);
                    pre_pos.entry(text).or_insert_with(|| {
                        let i = pre_exprs.len();
                        pre_exprs.push(a.clone());
                        i
                    });
                }
                collect_agg_pre_exprs(a, pre_exprs, pre_pos);
            }
        }
        ExprAst::Func { args, .. } => {
            for a in args {
                collect_agg_pre_exprs(a, pre_exprs, pre_pos);
            }
        }
        ExprAst::Binary(a, _, b)
        | ExprAst::Cmp(a, _, b)
        | ExprAst::And(a, b)
        | ExprAst::Or(a, b) => {
            collect_agg_pre_exprs(a, pre_exprs, pre_pos);
            collect_agg_pre_exprs(b, pre_exprs, pre_pos);
        }
        ExprAst::Not(a) => collect_agg_pre_exprs(a, pre_exprs, pre_pos),
        ExprAst::Column(_) | ExprAst::Literal(_) => {}
    }
}

/// Every leaf expression of a predicate, in source order.
fn predicate_exprs(p: &Predicate) -> Vec<&ExprAst> {
    let mut out = Vec::new();
    fn walk<'a>(p: &'a Predicate, out: &mut Vec<&'a ExprAst>) {
        match p {
            Predicate::Cmp(a, _, b) | Predicate::Like(a, b, _, _) => {
                out.push(a);
                out.push(b);
            }
            Predicate::IsTrue(e) | Predicate::IsNull(e, _) => out.push(e),
            Predicate::In(a, values, _) => {
                out.push(a);
                out.extend(values.iter());
            }
            Predicate::Bool(a, _, b) => {
                walk(a, out);
                walk(b, out);
            }
            Predicate::Not(a) => walk(a, out),
        }
    }
    walk(p, &mut out);
    out
}

/// True if `e` contains an aggregate call.
fn expr_has_agg(e: &ExprAst) -> bool {
    match e {
        // The parser keeps an aggregate as its own node once it is part of a
        // larger expression (`SUM(c) + 1`); a bare one is a `Func` whose name
        // is an aggregate.
        ExprAst::Agg { .. } => true,
        ExprAst::Func { name, args } => {
            AggFunc::from_name(name).is_some() || args.iter().any(expr_has_agg)
        }
        ExprAst::Binary(a, _, b) => expr_has_agg(a) || expr_has_agg(b),
        ExprAst::Cmp(a, _, b) => expr_has_agg(a) || expr_has_agg(b),
        ExprAst::Not(a) => expr_has_agg(a),
        ExprAst::And(a, b) | ExprAst::Or(a, b) => expr_has_agg(a) || expr_has_agg(b),
        _ => false,
    }
}

/// Registers every aggregate found in `e` (recursively) into `aggs`/`index`.
fn gather_agg(
    e: &ExprAst,
    scope: &ColumnScope<'_>,
    pre_pos: &std::collections::HashMap<String, usize>,
    base_cols: usize,
    aggs: &mut Vec<(AggFunc, Vec<usize>, bool, String)>,
    index: &mut std::collections::HashMap<String, usize>,
    base: usize,
) -> Result<()> {
    match e {
        // An aggregate node carries its own DISTINCT and argument expressions,
        // so `SUM(DISTINCT c1) + 0` registers the same aggregate as a bare
        // `SUM(DISTINCT c1)` — the flattening that used to happen here lost
        // both and made the two disagree.
        ExprAst::Agg {
            func,
            args,
            distinct,
            star,
        } => {
            if *star {
                let label = agg_label(*func, &[]);
                let key = agg_key(*func, &[], *distinct);
                if let std::collections::hash_map::Entry::Vacant(slot) = index.entry(key) {
                    slot.insert(base + aggs.len());
                    aggs.push((*func, Vec::new(), *distinct, label));
                }
                return Ok(());
            }
            let texts: Vec<String> = args.iter().map(key_text).collect();
            let label = agg_label(*func, &texts);
            let key = agg_key(*func, &texts, *distinct);
            if let std::collections::hash_map::Entry::Vacant(slot) = index.entry(key) {
                // A computed argument was projected as a trailing column by the
                // caller, so it resolves through `pre_pos`; a plain one is a
                // table column.
                let idxs: Vec<usize> = args
                    .iter()
                    .map(|a| match a {
                        ExprAst::Column(c) => scope.resolve(c).map(|(idx, _)| idx),
                        other => pre_pos
                            .get(&key_text(other))
                            .map(|i| base_cols + *i)
                            .ok_or_else(|| {
                                Error::Invalid(format!(
                                    "aggregate argument '{}' was not projected",
                                    key_text(other)
                                ))
                            }),
                    })
                    .collect::<Result<Vec<_>>>()?;
                slot.insert(base + aggs.len());
                aggs.push((*func, idxs, *distinct, label));
            }
        }
        ExprAst::Func { name, args } => {
            if let Some(f) = AggFunc::from_name(name) {
                let arg_vec: Vec<String> = args
                    .iter()
                    .filter_map(|a| match a {
                        ExprAst::Column(c) => Some(c.clone()),
                        _ => None,
                    })
                    .collect();
                let label = agg_label(f, &arg_vec);
                let key = agg_key(f, &arg_vec, false);
                if let std::collections::hash_map::Entry::Vacant(slot) = index.entry(key) {
                    let idxs: Vec<usize> = arg_vec
                        .iter()
                        .map(|c| scope.resolve(c).map(|(idx, _)| idx))
                        .collect::<Result<Vec<_>>>()?;
                    slot.insert(base + aggs.len());
                    aggs.push((f, idxs, false, label));
                }
            } else {
                for a in args {
                    gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
                }
            }
        }
        ExprAst::Binary(a, _, b) => {
            gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_agg(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        ExprAst::Cmp(a, _, b) => {
            gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_agg(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        ExprAst::Not(a) => gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?,
        ExprAst::And(a, b) | ExprAst::Or(a, b) => {
            gather_agg(a, scope, pre_pos, base_cols, aggs, index, base)?;
            gather_agg(b, scope, pre_pos, base_cols, aggs, index, base)?;
        }
        _ => {}
    }
    Ok(())
}

/// Compiles a HAVING predicate over the aggregate output schema.
fn compile_agg_predicate(
    pred: &Predicate,
    agg_index: &std::collections::HashMap<String, usize>,
    group_by: &[String],
) -> Result<Expr> {
    Ok(match pred {
        Predicate::Cmp(l, op, r) => Expr::Cmp(
            Box::new(compile_agg_expr(l, agg_index, group_by)?),
            *op,
            Box::new(compile_agg_expr(r, agg_index, group_by)?),
        ),
        Predicate::IsTrue(e) => compile_agg_expr(e, agg_index, group_by)?,
        Predicate::IsNull(e, neg) => {
            Expr::IsNull(Box::new(compile_agg_expr(e, agg_index, group_by)?), *neg)
        }
        Predicate::Like(a, b, esc, neg) => Expr::Like(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            Box::new(compile_agg_expr(b, agg_index, group_by)?),
            *esc,
            *neg,
        ),
        Predicate::In(a, vals, neg) => Expr::In(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            vals.iter()
                .map(|v| compile_agg_expr(v, agg_index, group_by))
                .collect::<Result<Vec<_>>>()?,
            *neg,
        ),
        Predicate::Bool(a, BoolOp::And, b) => Expr::And(
            Box::new(compile_agg_predicate(a, agg_index, group_by)?),
            Box::new(compile_agg_predicate(b, agg_index, group_by)?),
        ),
        Predicate::Bool(a, BoolOp::Or, b) => Expr::Or(
            Box::new(compile_agg_predicate(a, agg_index, group_by)?),
            Box::new(compile_agg_predicate(b, agg_index, group_by)?),
        ),
        Predicate::Not(a) => Expr::Not(Box::new(compile_agg_predicate(a, agg_index, group_by)?)),
    })
}

/// Compiles an expression over the *aggregate output* schema (group column then
/// aggregate results). Aggregate calls become column references.
fn compile_agg_expr(
    e: &ExprAst,
    agg_index: &std::collections::HashMap<String, usize>,
    group_by: &[String],
) -> Result<Expr> {
    // A select expression that matches a GROUP BY key resolves to that key's
    // output column.
    let text = key_text(e);
    if let Some(i) = group_by.iter().position(|g| *g == text) {
        return Ok(Expr::Column(i));
    }
    Ok(match e {
        ExprAst::Column(c) => {
            return Err(Error::Invalid(format!(
                "column '{c}' must appear in GROUP BY or inside an aggregate"
            )));
        }
        ExprAst::Literal(l) => Expr::Literal(Value::from_literal(l)),
        ExprAst::Binary(a, op, b) => Expr::Binary(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            *op,
            Box::new(compile_agg_expr(b, agg_index, group_by)?),
        ),
        ExprAst::Cmp(a, op, b) => Expr::Cmp(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            *op,
            Box::new(compile_agg_expr(b, agg_index, group_by)?),
        ),
        ExprAst::Not(a) => Expr::Not(Box::new(compile_agg_expr(a, agg_index, group_by)?)),
        ExprAst::And(a, b) => Expr::And(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            Box::new(compile_agg_expr(b, agg_index, group_by)?),
        ),
        ExprAst::Or(a, b) => Expr::Or(
            Box::new(compile_agg_expr(a, agg_index, group_by)?),
            Box::new(compile_agg_expr(b, agg_index, group_by)?),
        ),
        // An aggregate that is part of a larger expression
        // (`SUM(DISTINCT c1) + 1`) resolves through the same registry key
        // `gather_agg` recorded, so it keeps its DISTINCT flag.
        ExprAst::Agg {
            func,
            args,
            distinct,
            star,
        } => {
            let texts: Vec<String> = if *star {
                Vec::new()
            } else {
                args.iter().map(key_text).collect()
            };
            let label = agg_label(*func, &texts);
            let key = agg_key(*func, &texts, *distinct);
            let idx = *agg_index
                .get(&key)
                .ok_or_else(|| Error::Invalid(format!("aggregate '{label}' not collected")))?;
            Expr::Column(idx)
        }
        ExprAst::Func { name, args } => {
            if let Some(f) = AggFunc::from_name(name) {
                let arg_vec: Vec<String> = args
                    .iter()
                    .filter_map(|a| match a {
                        ExprAst::Column(c) => Some(c.clone()),
                        _ => None,
                    })
                    .collect();
                let label = agg_label(f, &arg_vec);
                let key = agg_key(f, &arg_vec, false);
                let idx = *agg_index
                    .get(&key)
                    .ok_or_else(|| Error::Invalid(format!("aggregate '{label}' not collected")))?;
                Expr::Column(idx)
            } else {
                // Same registry check as `compile_expr`: a scalar call that is not
                // a collected aggregate still has to name a known function.
                let compiled: Vec<Expr> = args
                    .iter()
                    .map(|a| compile_agg_expr(a, agg_index, group_by))
                    .collect::<Result<Vec<_>>>()?;
                expression::registry::func(name, compiled).map_err(Error::Invalid)?
            }
        }
    })
}

/// A canonical text for an expression, used to match select items against
/// GROUP BY keys (both are parsed from the same query text).
/// The C++ spelling of a cast target (`varchar` -> `Varchar`).
fn type_name(t: &str) -> String {
    match t.to_ascii_lowercase().as_str() {
        "varchar" => "Varchar".into(),
        "integer" | "int" | "int32" => "Integer".into(),
        "bigint" | "int64" => "BigInt".into(),
        "tinyint" | "int8" => "TinyInt".into(),
        "smallint" | "int16" => "SmallInt".into(),
        "float" | "float32" => "Float".into(),
        "double" | "float64" => "Double".into(),
        "boolean" | "bool" => "Boolean".into(),
        "date" => "Date".into(),
        "datetime" => "DateTime".into(),
        "time" => "Time".into(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        }
    }
}

/// A literal as the reference prints it in an expression name (`0.1`, not
/// `0.100000`).
fn name_literal(l: &parser::Literal) -> String {
    match l {
        parser::Literal::Float(f) => {
            let s = format!("{f}");
            if s.contains('.') || s.contains('e') {
                s
            } else {
                format!("{s}.0")
            }
        }
        other => other.to_slt_string(),
    }
}

fn key_text(e: &ExprAst) -> String {
    match e {
        ExprAst::Column(c) => c.clone(),
        ExprAst::Literal(l) => name_literal(l),
        // `CAST(x AS type)` prints as the reference's `Cast(x AS Type)`.
        ExprAst::Func { name, args } if name.eq_ignore_ascii_case("cast") && args.len() == 2 => {
            // `CAST(x AS T)` and the REST spelling `cast(x, T)` both print as
            // the reference's `Cast(x AS T)`.
            let ty = match &args[1] {
                ExprAst::Literal(parser::Literal::Str(s)) => type_name(s),
                ExprAst::Column(c) => type_name(c),
                _ => String::new(),
            };
            format!("Cast({} AS {ty})", key_text(&args[0]))
        }
        // An aggregate's key text is its registry label, so an aggregate that
        // is part of a larger expression matches the one `gather_agg` recorded.
        ExprAst::Agg {
            func,
            args,
            distinct: _,
            star,
        } => {
            if *star {
                agg_label(*func, &[])
            } else {
                let texts: Vec<String> = args.iter().map(key_text).collect();
                agg_label(*func, &texts)
            }
        }
        ExprAst::Func { name, args } => {
            // The search pseudo-columns are named by their bare upper-case name
            // (`SIMILARITY`, `DISTANCE`, `SCORE`, `ROW_ID`), as the SDK reads them.
            let pseudo = name.to_ascii_uppercase();
            if matches!(
                pseudo.as_str(),
                "SIMILARITY" | "DISTANCE" | "SCORE" | "ROW_ID"
            ) {
                return pseudo;
            }
            // The full-text filter functions print as `FILTER_FULLTEXT('col', 'q')`
            // in the reference; other scalar functions keep the lower-case name.
            let up = name.to_ascii_uppercase();
            if up == "FILTER_TEXT" || up == "FILTER_FULLTEXT" {
                let rendered = args
                    .iter()
                    .map(|a| match a {
                        ExprAst::Literal(parser::Literal::Str(s)) => format!("'{s}'"),
                        _ => key_text(a),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return format!("FILTER_FULLTEXT({rendered})");
            }
            format!(
                "{}({})",
                name.to_ascii_lowercase(),
                args.iter().map(key_text).collect::<Vec<_>>().join(", ")
            )
        }
        // Unary minus is parsed as `0 - x`; print it as `-x` (a function
        // operand keeps its parentheses and upper-case name, as the reference
        // prints `-(ABS(num))`).
        ExprAst::Binary(a, parser::BinOp::Sub, b)
            if matches!(**a, ExprAst::Literal(parser::Literal::Int(0))) =>
        {
            match b.as_ref() {
                ExprAst::Func { name, args } => format!(
                    "-({}({}))",
                    name.to_ascii_uppercase(),
                    args.iter().map(key_text).collect::<Vec<_>>().join(", ")
                ),
                other => format!("-{}", key_text(other)),
            }
        }
        ExprAst::Binary(a, op, b) => {
            let sym = match op {
                parser::BinOp::Add => "+",
                parser::BinOp::Sub => "-",
                parser::BinOp::Mul => "*",
                parser::BinOp::Div => "/",
                parser::BinOp::Mod => "%",
            };
            format!("({} {} {})", key_text(a), sym, key_text(b))
        }
        ExprAst::Cmp(a, op, b) => {
            format!("{} {} {}", key_text(a), op.as_str(), key_text(b))
        }
        ExprAst::Not(a) => format!("NOT ({})", key_text(a)),
        ExprAst::And(a, b) => format!("({} AND {})", key_operand(a), key_operand(b)),
        ExprAst::Or(a, b) => format!("({} OR {})", key_operand(a), key_operand(b)),
    }
}

/// A logical operator's operands are parenthesised when they are comparisons.
fn key_operand(e: &ExprAst) -> String {
    match e {
        ExprAst::Cmp(..) | ExprAst::And(..) | ExprAst::Or(..) => format!("({})", key_text(e)),
        _ => key_text(e),
    }
}

/// Builds the post-aggregate projection expression for one select item.
fn item_agg_expr(
    it: &SelectItem,
    agg_index: &std::collections::HashMap<String, usize>,
    group_by: &[String],
    _agg_names: &[String],
) -> Result<Expr> {
    match it {
        SelectItem::Aggregate(a) => {
            let label = agg_label(a.func, &a.args);
            let key = agg_key(a.func, &a.args, a.distinct);
            let idx = *agg_index
                .get(&key)
                .ok_or_else(|| Error::Invalid(format!("aggregate '{label}' not collected")))?;
            Ok(Expr::Column(idx))
        }
        SelectItem::Column(c) => match group_by.iter().position(|g| g == c) {
            Some(i) => Ok(Expr::Column(i)),
            None => Err(Error::Invalid(format!(
                "column '{c}' must appear in GROUP BY or inside an aggregate"
            ))),
        },
        SelectItem::Literal(l) => Ok(Expr::Literal(Value::from_literal(l))),
        SelectItem::Func { name, args } => {
            let e = ExprAst::Func {
                name: name.clone(),
                args: args.clone(),
            };
            compile_agg_expr(&e, agg_index, group_by)
        }
        SelectItem::Expr(e) => compile_agg_expr(e, agg_index, group_by),
        SelectItem::Star => Err(Error::Invalid("star not allowed with aggregation".into())),
    }
}

/// A display name for a select item (used for post-aggregate projection).
pub fn item_label(it: &SelectItem) -> String {
    match it {
        SelectItem::Aggregate(a) => agg_label(a.func, &a.args),
        // A qualified `table.column` is named after the column, as the bound
        // `ColumnExpression` is.
        SelectItem::Column(c) => ColumnIdentifier::parse(c).column_name,
        // The C++ engine names an un-aliased function column after the
        // expression text (`year(c1)`, `Cast(c3 AS Varchar)`), not the bare name.
        SelectItem::Func { name, args } => key_text(&ExprAst::Func {
            name: name.clone(),
            args: args.clone(),
        }),
        SelectItem::Literal(_) => "c0".to_string(),
        SelectItem::Expr(e) => key_text(e),
        SelectItem::Star => "*".to_string(),
    }
}

/// C++ `BuildFromClause`: one scan per table, joined on the clause keys.
///
/// A join key may be qualified (`a.id = b.id`), so it binds through `context`;
/// an unqualified key still searches only the side it belongs to, as the
/// reference's per-child bind contexts do.
pub(crate) fn build_source(
    context: &BindContext,
    tables: &[(String, Vec<String>)],
    join: Option<&JoinClause>,
) -> Result<LogicalPlan> {
    match (tables, join) {
        ([], _) => Err(Error::Invalid("no FROM".into())),
        ([(t, cols)], None) => Ok(LogicalPlan::Scan {
            table: t.clone(),
            columns: cols.clone(),
        }),
        ([(lt, lcols), (rt, rcols)], Some(j)) => {
            let left_key = join_key(context, lt, lcols, &j.left)?;
            let right_key = join_key(context, rt, rcols, &j.right)?;
            Ok(LogicalPlan::Join {
                left: Box::new(LogicalPlan::Scan {
                    table: lt.clone(),
                    columns: lcols.clone(),
                }),
                right: Box::new(LogicalPlan::Scan {
                    table: rt.clone(),
                    columns: rcols.clone(),
                }),
                left_key,
                right_key,
                left_width: lcols.len(),
            })
        }
        (_, None) => Ok(LogicalPlan::CrossProduct {
            tables: tables.to_vec(),
        }),
        _ => Err(Error::Invalid("unsupported FROM/JOIN combination".into())),
    }
}

/// One side of a join key: its position in that side's scan.
fn join_key(context: &BindContext, table: &str, columns: &[String], key: &str) -> Result<usize> {
    if !key.contains('.') {
        return resolve_column(columns, key);
    }
    let identifier = ColumnIdentifier::parse(key);
    let resolved = context
        .resolve_column_id(&identifier, 0)?
        .ok_or_else(|| Error::Invalid(format!("{identifier} doesn't exist.")))?;
    match context.table_name2table_index.get(table) {
        Some(&table_index) if table_index == resolved.table_index => Ok(resolved.column_index),
        _ => Err(Error::Invalid(format!("{identifier} doesn't exist."))),
    }
}

/// Plans a `SELECT`. `tables` is the list of `(table, columns)` in FROM/JOIN
/// order; pass an empty slice for a constant `SELECT` with no FROM.
#[allow(clippy::too_many_arguments)]
pub fn plan_select(
    items: &[SelectItem],
    tables: &[(String, Vec<String>)],
    join: Option<&JoinClause>,
    where_pred: Option<&Predicate>,
    group_by: &[ExprAst],
    having: Option<&Predicate>,
    order_by: &[OrderKey],
    limit: Option<u64>,
    offset: Option<u64>,
    distinct: bool,
) -> Result<LogicalPlan> {
    // C++ `BindSelect` opens a root bind context and registers one table
    // binding per FROM/JOIN entry before any expression is bound.
    let context = BindContext::from_tables(tables);
    plan_select_bound(
        &context, items, tables, join, where_pred, group_by, having, order_by, limit, offset,
        distinct,
    )
}

/// `plan_select` with the root bind context supplied by the caller.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_select_bound(
    context: &BindContext,
    items: &[SelectItem],
    tables: &[(String, Vec<String>)],
    join: Option<&JoinClause>,
    where_pred: Option<&Predicate>,
    group_by: &[ExprAst],
    having: Option<&Predicate>,
    order_by: &[OrderKey],
    limit: Option<u64>,
    offset: Option<u64>,
    distinct: bool,
) -> Result<LogicalPlan> {
    // Nested queries reach the planner as `EXISTS`/`SUBQUERY` pseudo-functions
    // carrying SQL text. The planner has no storage engine, so it cannot
    // evaluate them; compiling one would turn it into an unknown function,
    // which the expression layer evaluates as NULL (a silent false). Require
    // the caller to resolve subqueries first.
    if items.iter().any(SelectItem::contains_subquery)
        || where_pred.is_some_and(Predicate::contains_subquery)
        || having.is_some_and(Predicate::contains_subquery)
        || group_by.iter().any(ExprAst::contains_subquery)
        || order_by
            .iter()
            .filter_map(|k| k.expr.as_ref())
            .any(ExprAst::contains_subquery)
    {
        return Err(Error::Invalid(
            "subqueries must be resolved before planning".into(),
        ));
    }
    if tables.is_empty() {
        let mut row = Vec::new();
        for it in items {
            let e = match it {
                SelectItem::Literal(l) => Expr::Literal(Value::from_literal(l)),
                SelectItem::Func { name, args } => compile_expr(
                    &ExprAst::Func {
                        name: name.clone(),
                        args: args.clone(),
                    },
                    &[],
                )?,
                SelectItem::Expr(e) => compile_expr(e, &[])?,
                _ => {
                    return Err(Error::Invalid(
                        "SELECT without FROM may only contain constant expressions".into(),
                    ))
                }
            };
            row.push(e.eval(&[]));
        }
        let columns: Vec<String> = (0..row.len()).map(|i| format!("c{i}")).collect();
        return Ok(LogicalPlan::Values {
            columns,
            rows: vec![row],
        });
    }

    let schema = combined_schema(tables);
    // Every column reference of the select statement binds through the context,
    // so a qualified `table.column` and an ambiguous unqualified name resolve
    // (or fail) as the reference does.
    let scope = ColumnScope::bound(&schema, context);
    let mut plan = build_source(context, tables, join)?;
    let mut out_names = schema.clone();
    // (visible width, visible names) when ORDER BY needed a hidden column
    let mut hidden_order: Option<(usize, Vec<String>)> = None;
    let mut qualified_order = HashMap::new();

    if let Some(pred) = where_pred {
        plan = LogicalPlan::Filter {
            input: Box::new(plan),
            predicate: predicate_expr_in(pred, &scope)?,
        };
    }

    let has_agg = !group_by.is_empty()
        || items.iter().any(|i| match i {
            SelectItem::Aggregate(_) => true,
            SelectItem::Expr(e) => expr_has_agg(e),
            _ => false,
        });
    let is_star = matches!(items, [SelectItem::Star]);

    if has_agg {
        // Aggregate arguments that are computed expressions (e.g.
        // `COUNT(CAST(c3 AS INTEGER))`) are materialised as extra input columns.
        let mut pre_exprs: Vec<ExprAst> = Vec::new();
        let mut pre_pos: std::collections::HashMap<String, usize> = Default::default();
        for it in items {
            if let SelectItem::Aggregate(a) = it {
                for oe in a.arg_exprs.iter().flatten() {
                    pre_pos.entry(key_text(oe)).or_insert_with(|| {
                        let i = pre_exprs.len();
                        pre_exprs.push(oe.clone());
                        i
                    });
                }
            }
            // An aggregate nested in a larger expression (`SUM(c1 + 1) + 0`)
            // reaches the planner as `ExprAst::Agg`, so its computed arguments
            // have to be materialised the same way.
            if let SelectItem::Expr(e) = it {
                collect_agg_pre_exprs(e, &mut pre_exprs, &mut pre_pos);
            }
        }
        // `HAVING` can carry an aggregate the select list never mentions
        // (`HAVING SUM(b + 1) > 1`). Its computed argument has to be
        // materialised too, or the aggregate is compiled against an input
        // without that column ("aggregate argument '(b + 1)' was not
        // projected"). `gather_having_aggs` registers the aggregate itself a
        // few lines below and reads `pre_pos` for the argument index.
        if let Some(h) = having {
            for e in predicate_exprs(h) {
                collect_agg_pre_exprs(e, &mut pre_exprs, &mut pre_pos);
            }
        }
        let base_cols = schema.len();
        let mut agg_schema = schema.clone();
        agg_schema.extend(pre_exprs.iter().map(key_text));
        let agg_scope = ColumnScope::bound(&agg_schema, context);
        if !pre_exprs.is_empty() {
            let mut exprs: Vec<Expr> = (0..schema.len()).map(Expr::Column).collect();
            let mut names: Vec<String> = schema.clone();
            for e in &pre_exprs {
                exprs.push(compile_expr_in(e, &scope)?);
                names.push(key_text(e));
            }
            plan = LogicalPlan::Projection {
                input: Box::new(plan),
                exprs,
                names,
            };
        }
        // Group keys may be plain columns or arbitrary expressions; keep both a
        // canonical key text (for matching select items) and the compiled form.
        let group_texts: Vec<String> = group_by.iter().map(key_text).collect();
        let group_keys: Vec<Expr> = group_by
            .iter()
            .map(|e| compile_expr_in(e, &agg_scope))
            .collect::<Result<Vec<_>>>()?;
        let base = group_by.len();
        let mut aggs: Vec<(AggFunc, Vec<usize>, bool, String)> = Vec::new();
        let mut agg_index: std::collections::HashMap<String, usize> = Default::default();
        for it in items {
            match it {
                SelectItem::Aggregate(a) => {
                    let label = agg_label(a.func, &a.args);
                    let key = agg_key(a.func, &a.args, a.distinct);
                    if let std::collections::hash_map::Entry::Vacant(slot) = agg_index.entry(key) {
                        let idxs: Vec<usize> = a
                            .args
                            .iter()
                            .enumerate()
                            .map(|(j, c)| match a.arg_exprs.get(j).and_then(|o| o.as_ref()) {
                                Some(e) => Ok(base_cols + pre_pos[&key_text(e)]),
                                None => agg_scope.resolve(c).map(|(idx, _)| idx),
                            })
                            .collect::<Result<Vec<_>>>()?;
                        slot.insert(base + aggs.len());
                        aggs.push((a.func, idxs, a.distinct, label));
                    }
                }
                SelectItem::Expr(e) => {
                    gather_agg(
                        e,
                        &agg_scope,
                        &pre_pos,
                        base_cols,
                        &mut aggs,
                        &mut agg_index,
                        base,
                    )?;
                }
                SelectItem::Column(c) => {
                    if !group_texts.iter().any(|g| g == c) {
                        return Err(Error::Invalid(format!(
                            "column '{c}' must appear in GROUP BY or inside an aggregate"
                        )));
                    }
                }
                // scalar functions inside an aggregate query are tolerated but not
                // part of the aggregate output yet; skip them.
                SelectItem::Func { .. } => {}
                SelectItem::Star | SelectItem::Literal(_) => {
                    return Err(Error::Invalid(
                        "star/literal not allowed with aggregation".into(),
                    ));
                }
            }
        }
        // An aggregate that appears **only** in HAVING (`HAVING COUNT(*) > 1`)
        // still has to be evaluated, so it joins the aggregate node before the
        // predicate is compiled against the registry.
        if let Some(h) = having {
            gather_having_aggs(
                h,
                &agg_scope,
                &pre_pos,
                base_cols,
                &mut aggs,
                &mut agg_index,
                base,
            )?;
        }
        let mut agg_names: Vec<String> = group_texts.clone();
        agg_names.extend(aggs.iter().map(|(_, _, _, l)| l.clone()));
        plan = LogicalPlan::Aggregate {
            input: Box::new(plan),
            group_keys,
            group_names: group_texts.clone(),
            aggs,
        };
        out_names = agg_names.clone();
        // HAVING filters the aggregate output (group columns + aggregate results).
        // An aggregate that appears **only** in HAVING (`HAVING COUNT(*) > 1`)
        // still has to be evaluated, so it is registered here before the
        // predicate is compiled against the registry.
        if let Some(h) = having {
            let pred = compile_agg_predicate(h, &agg_index, &group_texts)?;
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: pred,
            };
        }
        // Always project the select list so duplicate aggregates and column
        // order are preserved one output column per select item.
        if !items.is_empty() {
            let mut exprs = Vec::new();
            let mut names = Vec::new();
            for it in items {
                exprs.push(item_agg_expr(it, &agg_index, &group_texts, &agg_names)?);
                names.push(item_label(it));
            }
            plan = LogicalPlan::Projection {
                input: Box::new(plan),
                exprs,
                names: names.clone(),
            };
            out_names = names;
        }
    } else if !is_star || schema.iter().any(|c| c.starts_with("#_")) {
        let mut exprs = Vec::new();
        let mut names = Vec::new();
        for it in items {
            match it {
                SelectItem::Column(name) => {
                    // The output column keeps the column's own name, even for a
                    // `table.column` reference (the bound `ColumnExpression`
                    // carries `column_name`, not the identifier text).
                    let (position, column_name) = scope.resolve(name)?;
                    // `#_row_id` is this port's internal name for the SQL
                    // `_row_id`; the reference exposes it without a marker, and
                    // clients read results by the name they wrote, so a
                    // resolved hidden column is labelled with the typed
                    // spelling instead of leaking the `#_` prefix.
                    let label = if column_name.starts_with("#_") {
                        ColumnIdentifier::parse(name).column_name
                    } else {
                        column_name
                    };
                    exprs.push(Expr::Column(position));
                    names.push(label);
                }
                SelectItem::Func { name, args } => {
                    let e = ExprAst::Func {
                        name: name.clone(),
                        args: args.clone(),
                    };
                    // Name the column after the expression, as the C++ engine
                    // does (`year(c1)`, `datepart(c4, c1)`) — the SDK reads
                    // results by that name.
                    names.push(item_label(it));
                    exprs.push(compile_expr_in(&e, &scope)?);
                }
                SelectItem::Literal(l) => {
                    names.push(format!("c{}", exprs.len()));
                    exprs.push(Expr::Literal(Value::from_literal(l)));
                }
                SelectItem::Expr(e) => {
                    names.push(key_text(e));
                    exprs.push(compile_expr_in(e, &scope)?);
                }
                SelectItem::Star => {
                    for (i, c) in schema.iter().enumerate() {
                        if c.starts_with("#_") {
                            continue;
                        }
                        exprs.push(Expr::Column(i));
                        names.push(c.clone());
                    }
                }
                _ => return Err(Error::Invalid("projection must reference columns".into())),
            }
        }
        // `ORDER BY` may name a column that is not projected. Carry it as a
        // hidden trailing column and drop it again after the sort.
        let visible = names.len();
        for ok in order_by {
            let col = match &ok.expr {
                Some(ExprAst::Column(c)) => c.clone(),
                Some(_) => continue,
                None => ok.column.clone(),
            };
            let Ok((idx, column_name)) = scope.resolve(&col) else {
                continue;
            };
            if col.contains('.') {
                let position = exprs
                    .iter()
                    .position(|e| matches!(e, Expr::Column(i) if *i == idx));
                qualified_order.insert(col, position.unwrap_or(exprs.len()));
                if position.is_some() {
                    continue;
                }
            } else if names.iter().any(|n| n == &column_name) {
                continue;
            }
            exprs.push(Expr::Column(idx));
            names.push(column_name);
        }
        if names.len() > visible {
            hidden_order = Some((visible, names[..visible].to_vec()));
        }
        plan = LogicalPlan::Projection {
            input: Box::new(plan),
            exprs,
            names: names.clone(),
        };
        out_names = names;
    }

    // `SELECT DISTINCT` is planned as the reference plans it -
    // `AGGREGATE(DISTINCT) -> SORT/TOP -> PROJECT`
    // (`bound_select_statement_impl.cpp:821-841`) - so the deduplication sits
    // **below** the sort, the offset and the limit, whatever the query shape:
    //
    // * with an `ORDER BY`, applying DISTINCT after the whole plan let
    //   `LIMIT 2` truncate before the duplicates were removed (`[1, 1, 2]`
    //   answered `1` instead of `1, 2`);
    // * the unordered form had the same defect through a different route: the
    //   executor deduplicated after the plan, so `LIMIT`/`OFFSET` had already
    //   discarded rows and `SELECT DISTINCT v … LIMIT 2` over `[1, 1, 2]`
    //   answered one row;
    // * a **grouped** query was skipped entirely (`!has_agg`), and the
    //   executor's own pass also skips an ordered query, so
    //   `SELECT DISTINCT a FROM g GROUP BY a, b ORDER BY a` returned `a` twice.
    //
    // The aggregate keeps the visible columns' identity, so the group keys are
    // the visible ones: a grouped query's output is already one row per group,
    // and DISTINCT over it has to merge the groups that agree on the visible
    // columns.
    if distinct {
        // Only the **visible** columns decide identity; an ORDER BY column
        // carried as a hidden trailing column must not split a group.
        //
        // `SELECT DISTINCT *` takes this branch too: `out_names` is the whole
        // schema in that case, so the group keys are every visible column. The
        // old `!is_star` guard skipped the aggregate for the star form and the
        // duplicates survived.
        let width = hidden_order.as_ref().map_or(out_names.len(), |(v, _)| *v);
        let keys: Vec<Expr> = (0..width).map(Expr::Column).collect();
        plan = LogicalPlan::Aggregate {
            input: Box::new(plan),
            group_keys: keys,
            group_names: out_names[..width].to_vec(),
            aggs: Vec::new(),
        };
        // The aggregate emits exactly the visible columns, so the hidden ORDER
        // BY column is gone; a later ORDER BY references only visible names.
        out_names.truncate(width);
    }

    if !order_by.is_empty() {
        let keys: Vec<(Expr, bool)> = order_by
            .iter()
            .map(|ok| {
                let projected = qualified_order
                    .get(&ok.column)
                    .copied()
                    .filter(|i| *i < out_names.len());
                let e = match (&ok.expr, projected) {
                    (Some(e), _) if !matches!(e, ExprAst::Column(_)) => {
                        compile_expr(e, &out_names)?
                    }
                    (_, Some(i)) => Expr::Column(i),
                    _ if is_star && !has_agg && ok.column.contains('.') => {
                        Expr::Column(scope.resolve(&ok.column)?.0)
                    }
                    _ => Expr::Column(resolve_column(&out_names, &ok.column)?),
                };
                Ok((e, ok.asc))
            })
            .collect::<Result<Vec<_>>>()?;
        plan = LogicalPlan::Sort {
            input: Box::new(plan),
            keys,
        };
    }

    if let Some((visible, names)) = hidden_order {
        plan = LogicalPlan::Projection {
            input: Box::new(plan),
            exprs: (0..visible).map(Expr::Column).collect(),
            names,
        };
    }

    if let Some(n) = offset {
        plan = LogicalPlan::Offset {
            input: Box::new(plan),
            n,
        };
    }
    if let Some(n) = limit {
        plan = LogicalPlan::Limit {
            input: Box::new(plan),
            n,
        };
    }
    // The reference's binder stacks `ORDER BY`/`LIMIT` below the final
    // projection; this one builds them above, so re-stack before pruning.
    let plan = crate::optimize::normalize(plan);
    // C++ runs `ColumnPruner` over the bound plan before execution: every
    // operator keeps only the columns some expression above it reads, and the
    // binding remap rewrites the surviving references. The root operator's
    // output is fully referenced, so the result schema is unchanged.
    let plan = column::ColumnPruner::prune(plan)?;
    // The pruner's post-condition is that a second pass finds nothing to do:
    // every remaining scan column is referenced.
    debug_assert_eq!(
        column::ColumnPruner::prune(plan.clone()).expect("pruning is total"),
        plan,
        "column pruning left unreferenced scan columns"
    );
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use parser::SelectAgg;

    fn tables() -> Vec<(String, Vec<String>)> {
        vec![("t".into(), vec!["id".into(), "name".into()])]
    }

    #[test]
    fn plan_scan_only() {
        let p = plan_select(
            &[SelectItem::Star],
            &tables(),
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            p,
            LogicalPlan::Scan {
                table: "t".into(),
                columns: vec!["id".into(), "name".into()]
            }
        );
    }

    /// A nested query must be resolved by the caller: the planner cannot run a
    /// `SELECT`, and an unresolved `EXISTS`/`SUBQUERY` would compile to an
    /// unknown function, which evaluates to `NULL` (a silent false).
    #[test]
    fn plan_select_rejects_unresolved_subqueries() {
        let exists = ExprAst::Func {
            name: "EXISTS".into(),
            args: vec![ExprAst::Func {
                name: "SUBQUERY".into(),
                args: vec![ExprAst::Literal(Literal::Str("SELECT id FROM t".into()))],
            }],
        };
        let err = plan_select(
            &[SelectItem::Star],
            &tables(),
            None,
            Some(&Predicate::IsTrue(exists)),
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("subqueries must be resolved"),
            "{err}"
        );
    }

    /// An unknown scalar function is a planning error, not a NULL column: the
    /// reference binder rejects it in `BuildFuncExpr`
    /// (`src/planner/expression_binder_impl.cpp:453`) through the catalog registry.
    #[test]
    fn unknown_scalar_function_is_rejected() {
        let call = |name: &str, arg: ExprAst| SelectItem::Func {
            name: name.into(),
            args: vec![arg],
        };
        let err = plan_select(
            &[call("foobar", ExprAst::Column("id".into()))],
            &tables(),
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown function 'foobar'"),
            "{err}"
        );

        // The same call inside WHERE fails the same way.
        let pred = Predicate::IsTrue(ExprAst::Func {
            name: "foobar".into(),
            args: vec![ExprAst::Column("id".into())],
        });
        let err = plan_select(
            &[SelectItem::Star],
            &tables(),
            None,
            Some(&pred),
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown function 'foobar'"),
            "{err}"
        );

        // And on the aggregate output (`compile_agg_expr`'s HAVING arm).
        let having = Predicate::IsTrue(ExprAst::Func {
            name: "foobar".into(),
            args: vec![ExprAst::Literal(Literal::Int(1))],
        });
        let err = plan_select(
            &[call("ABS", ExprAst::Literal(Literal::Int(1)))],
            &tables(),
            None,
            None,
            &[ExprAst::Column("id".into())],
            Some(&having),
            &[],
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown function 'foobar'"),
            "{err}"
        );
    }

    /// Functions the registry knows still plan, including the reference's
    /// case-insensitive spellings.
    #[test]
    fn known_scalar_functions_still_plan() {
        for name in ["ABS", "abs", "AbS", "char_length", "JSON_EXTRACT", "year"] {
            let p = plan_select(
                &[SelectItem::Func {
                    name: name.into(),
                    args: vec![ExprAst::Column("id".into())],
                }],
                &tables(),
                None,
                None,
                &[],
                None,
                &[],
                None,
                None,
                false,
            )
            .unwrap();
            let exprs = match p {
                LogicalPlan::Projection { exprs, .. } => exprs,
                other => panic!("expected a projection, got {other:?}"),
            };
            assert!(
                matches!(&exprs[0], Expr::Func { name: n, .. } if n == name),
                "{name} should compile to a scalar call, got {:?}",
                exprs[0]
            );
        }
    }

    #[test]
    fn plan_global_aggregate() {
        let items = vec![
            SelectItem::Aggregate(SelectAgg {
                func: AggFunc::Count,
                args: vec![],
                arg_exprs: vec![],
                distinct: false,
            }),
            SelectItem::Aggregate(SelectAgg {
                func: AggFunc::Sum,
                args: vec!["id".into()],
                arg_exprs: vec![],
                distinct: false,
            }),
        ];
        let p = plan_select(
            &items,
            &tables(),
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        // the select list is always projected over the aggregate output
        let inner = match p {
            LogicalPlan::Projection { input, .. } => *input,
            other => panic!("expected projection, got {other:?}"),
        };
        match inner {
            LogicalPlan::Aggregate {
                group_keys, aggs, ..
            } => {
                assert!(group_keys.is_empty());
                assert_eq!(aggs.len(), 2);
                assert_eq!(aggs[1].3, "sum(id)");
            }
            other => panic!("expected aggregate, got {other:?}"),
        }
    }

    #[test]
    fn plan_join() {
        let t = vec![
            ("a".to_string(), vec!["aid".to_string(), "an".to_string()]),
            ("b".to_string(), vec!["bid".to_string(), "bn".to_string()]),
        ];
        let j = JoinClause {
            table: "b".into(),
            left: "aid".into(),
            right: "bid".into(),
            kind: parser::JoinKind::Inner,
        };
        let p = plan_select(
            &[SelectItem::Star],
            &t,
            Some(&j),
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        match p {
            LogicalPlan::Join {
                left_key,
                right_key,
                left_width,
                ..
            } => {
                assert_eq!((left_key, right_key, left_width), (0, 0, 2));
            }
            other => panic!("expected join, got {other:?}"),
        }
    }

    /// `plan_select` finishes with `ColumnPruner` + `ColumnRemapper`: the scan
    /// keeps only the projected column, and the projection's binding is
    /// rewritten onto the compacted position.
    #[test]
    fn plan_select_prunes_unreferenced_scan_columns() {
        let tables = vec![(
            "t".to_string(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
        )];
        let p = plan_select(
            &[SelectItem::Column("b".into())],
            &tables,
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        match p {
            LogicalPlan::Projection {
                input,
                exprs,
                names,
            } => {
                assert_eq!(exprs, vec![Expr::Column(0)]);
                assert_eq!(names, vec!["b".to_string()]);
                assert!(matches!(*input, LogicalPlan::Scan { columns, .. } if columns == ["b"]));
            }
            other => panic!("expected projection, got {other:?}"),
        }
    }

    /// A column only the filter reads survives pruning, and its reference is
    /// remapped together with the projected one.
    #[test]
    fn plan_select_keeps_filter_columns() {
        let tables = vec![(
            "t".to_string(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
        )];
        let p = plan_select(
            &[SelectItem::Column("c".into())],
            &tables,
            None,
            Some(&Predicate::simple("b", parser::CmpOp::Gt, Literal::Int(1))),
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        match p {
            LogicalPlan::Projection { input, exprs, .. } => {
                assert_eq!(exprs, vec![Expr::Column(1)]);
                match *input {
                    LogicalPlan::Filter { input, predicate } => {
                        assert_eq!(
                            predicate,
                            Expr::Cmp(
                                Box::new(Expr::Column(0)),
                                parser::CmpOp::Gt,
                                Box::new(Expr::Literal(Value::Int(1)))
                            )
                        );
                        assert!(
                            matches!(*input, LogicalPlan::Scan { columns, .. } if columns == ["b", "c"])
                        );
                    }
                    other => panic!("expected filter, got {other:?}"),
                }
            }
            other => panic!("expected projection, got {other:?}"),
        }
    }

    #[test]
    fn unknown_and_ambiguous_columns() {
        assert!(plan_select(
            &[SelectItem::Column("nope".into())],
            &tables(),
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .is_err());
        let dup = vec![
            ("a".to_string(), vec!["k".to_string()]),
            ("b".to_string(), vec!["k".to_string()]),
        ];
        assert!(plan_select(
            &[SelectItem::Column("k".into())],
            &dup,
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            false,
        )
        .is_err());
    }
}
