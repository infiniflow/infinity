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

//! Physical `EXPLAIN` for `SEARCH MATCH …` plans (plan §6 Gate A).
//!
//! Reproduces the C++ `ExplainPhysicalPlan` printers for the search operators:
//! `MATCH`, `KNN SCAN`, `MatchTensorScan`, `MatchSparseScan`, `FUSION` and an
//! optional `LIMIT`, under a final `PROJECT`.
//!
//! The suite's validator (`sqllogictest-rs`'s default normalizer) collapses
//! whitespace, so only the token stream — node names, attributes and their
//! order — matters.

use std::{collections::HashMap, fmt};

use parser::{ExprAst, Literal, MatchClause, Predicate, SearchClause, SelectItem};

use crate::engine::pg_compat::materialization;
use crate::explain::{
    add_col, attr, explain_format, expr_cols, header, render_expr, JoinPlanParts,
};

/// A `SELECT … SEARCH MATCH …` reduced to what the printer needs.
pub struct SearchPlan<'a> {
    pub items: &'a [SelectItem],
    /// Qualified table name, e.g. `default_db.t`.
    pub table: &'a str,
    pub search: &'a SearchClause,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub where_pred: Option<&'a Predicate>,
    /// Column names in schema order.
    pub schema: &'a [String],
    /// Declared type text per column (schema order).
    pub types: &'a [String],
    /// Columns that have any index (used to split index/leftover filters).
    pub indexed: &'a [String],
    /// The table was written in more than one batch, so the scan is planned as
    /// several segments behind a `MERGE` operator.
    pub multi: bool,
}

/// Numeric literals write into the plan formatter without retaining a string
/// for each component. Sparse values have six decimal places.
struct VectorText<'a> {
    values: &'a [String],
    sparse: bool,
}

impl fmt::Display for VectorText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (at, value) in self.values.iter().enumerate() {
            if at > 0 {
                f.write_str(",")?;
            }
            if self.sparse {
                if let Some((index, value)) = value.split_once(':') {
                    match value.trim().parse::<f64>() {
                        Ok(number) => write!(f, "{index}:{number:.6}")?,
                        Err(_) => write!(f, "{index}:{value}")?,
                    }
                } else {
                    f.write_str(value)?;
                }
            } else {
                match value.trim().parse::<f64>() {
                    Ok(number) => write!(f, "{number}")?,
                    Err(_) => f.write_str(value)?,
                }
            }
        }
        f.write_str("]")
    }
}

/// The lower-case element name of a `SPARSE(<elem>,<dim>)` type (`float`).
fn sparse_elem(type_text: &str) -> String {
    type_text
        .to_ascii_uppercase()
        .strip_prefix("SPARSE(")
        .and_then(|inner| inner.split(',').next())
        .map(|e| e.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "float".to_string())
}

struct TensorText<'a>(&'a [String], usize);

impl fmt::Display for TensorText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(items, dim) = *self;
        if dim == 0 || !items.len().is_multiple_of(dim) {
            return VectorText {
                values: items,
                sparse: false,
            }
            .fmt(f);
        }
        f.write_str("[")?;
        for (at, row) in items.chunks(dim).enumerate() {
            if at > 0 {
                f.write_str(",")?;
            }
            VectorText {
                values: row,
                sparse: false,
            }
            .fmt(f)?;
        }
        f.write_str("]")
    }
}

fn tensor_expression(
    col: &str,
    values: &[String],
    dim: usize,
    opts: &str,
    filter: Option<&Predicate>,
) -> String {
    let tail = if let Some(filter) = filter {
        explain_format!(", WHERE ({})", render_pred_plain(filter))
    } else if !opts.is_empty() {
        explain_format!(", '{opts}'")
    } else {
        String::new()
    };
    explain_format!(
        "MATCH TENSOR ({col}, {}, MAX_SIM{tail})",
        TensorText(values, dim)
    )
}

fn element_type(t: &str) -> &'static str {
    match t.to_ascii_lowercase().as_str() {
        "float" | "float32" | "f32" => "FLOAT32",
        "float16" | "fp16" | "f16" => "FLOAT16",
        "bfloat16" | "bf16" => "BFLOAT16",
        "int8" | "i8" => "INT8",
        "uint8" | "u8" => "UINT8",
        "int16" | "i16" => "INT16",
        "int32" | "i32" => "INT32",
        "int64" | "i64" => "INT64",
        "bit" => "BIT",
        _ => "FLOAT32",
    }
}

fn distance_type(t: &str) -> &'static str {
    match t.to_ascii_lowercase().as_str() {
        "l2" | "l2sq" => "L2",
        "ip" | "inner_product" => "IP",
        "cosine" => "COSINE",
        "hamming" => "HAMMING",
        _ => "L2",
    }
}

/// A predicate rendered with `CAST(col AS BigInt)` operands and a caller-supplied
/// column-id annotation. Used for the `index filter` / `leftover filter` lines.
fn render_pred_ids(p: &Predicate, annotate: &dyn Fn(&str) -> String) -> String {
    let operand = |e: &ExprAst| -> String {
        match e {
            ExprAst::Column(c) => explain_format!("CAST({} AS BigInt)", annotate(c)),
            other => render_expr(other, &HashMap::new()),
        }
    };
    match p {
        Predicate::Cmp(a, op, b) => explain_format!(
            "{} {} {}",
            operand(a),
            crate::explain::cmp_text(*op),
            operand(b)
        ),
        Predicate::Bool(a, op, b) => explain_format!(
            "({}) {} ({})",
            render_pred_ids(a, annotate),
            crate::explain::bool_text(*op),
            render_pred_ids(b, annotate)
        ),
        Predicate::Not(a) => explain_format!("NOT ({})", render_pred_ids(a, annotate)),
        Predicate::IsNull(e, neg) => explain_format!(
            "{} IS {}NULL",
            render_expr(e, &HashMap::new()),
            if *neg { "NOT " } else { "" }
        ),
        Predicate::IsTrue(ExprAst::Func { name, args })
            if name.eq_ignore_ascii_case("regex") && args.len() == 2 =>
        {
            let col = match &args[0] {
                ExprAst::Column(c) => annotate(c),
                other => render_expr(other, &HashMap::new()),
            };
            let pat = match &args[1] {
                ExprAst::Literal(Literal::Str(s)) => explain_format!("{s}"),
                other => render_expr(other, &HashMap::new()),
            };
            explain_format!("{col} regex {pat}")
        }
        Predicate::IsTrue(e) => render_expr(e, &HashMap::new()),
        Predicate::Like(a, b, _, neg) => explain_format!(
            "{} {}LIKE {}",
            render_expr(a, &HashMap::new()),
            if *neg { "NOT " } else { "" },
            render_expr(b, &HashMap::new())
        ),
        Predicate::In(a, list, neg) => {
            let items: Vec<String> = list
                .iter()
                .map(|e| render_expr(e, &HashMap::new()))
                .collect();
            explain_format!(
                "{} {}IN ({})",
                render_expr(a, &HashMap::new()),
                if *neg { "NOT " } else { "" },
                items.join_plan_parts(", ")
            )
        }
    }
}

/// A predicate rendered verbatim (no `CAST`), used inside a `MATCH … WHERE (…)`.
fn render_pred_plain(p: &Predicate) -> String {
    match p {
        Predicate::Cmp(a, op, b) => explain_format!(
            "{} {} {}",
            render_expr(a, &HashMap::new()),
            crate::explain::cmp_text(*op),
            render_expr(b, &HashMap::new())
        ),
        Predicate::Bool(a, op, b) => explain_format!(
            "{} {} {}",
            render_pred_plain(a),
            crate::explain::bool_text(*op),
            render_pred_plain(b)
        ),
        Predicate::Not(a) => explain_format!("NOT {}", render_pred_plain(a)),
        other => render_pred_ids(other, &|c| c.to_string()),
    }
}

fn str_arg(e: &ExprAst) -> Option<&str> {
    match e {
        ExprAst::Literal(Literal::Str(s)) => Some(s),
        _ => None,
    }
}

fn arr_arg(e: &ExprAst) -> Vec<String> {
    match e {
        ExprAst::Literal(Literal::Array(items)) => items.clone(),
        ExprAst::Literal(Literal::Vector(items)) => items
            .iter()
            .map(|x| crate::engine::state::fmt_float_literal(*x))
            .collect(),
        _ => Vec::new(),
    }
}

fn top_n_of(opts: &str) -> u64 {
    for part in opts.split([';', ',']) {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("topn=") {
            if let Ok(n) = rest.trim().parse::<u64>() {
                return n;
            }
        }
    }
    10
}

/// Renders one projection item of a search plan.
fn render_item(
    it: &SelectItem,
    ids: &HashMap<String, usize>,
    score_id: usize,
    rowid_id: usize,
) -> Option<String> {
    match it {
        SelectItem::Column(c) => Some(match ids.get(c) {
            Some(i) => explain_format!("{c} (#{i})"),
            None => c.clone(),
        }),
        SelectItem::Func { name, args } => {
            let up = name.to_ascii_uppercase();
            match up.as_str() {
                "DISTANCE" => Some(explain_format!("DISTANCE (#{score_id})")),
                "SCORE" => Some(explain_format!("SCORE (#{score_id})")),
                "ROW_ID" => Some(explain_format!("ROW_ID (#{rowid_id})")),
                "ROUND" => {
                    let inner = args
                        .first()
                        .map(|a| render_item_expr(a, score_id, rowid_id))
                        .unwrap_or_default();
                    let n = args
                        .get(1)
                        .map(|a| render_expr(a, &HashMap::new()))
                        .unwrap_or_default();
                    Some(explain_format!("{inner} round {n}"))
                }
                _ => {
                    let inner: Vec<String> = args
                        .iter()
                        .map(|a| render_item_expr(a, score_id, rowid_id))
                        .collect();
                    Some(explain_format!("{}({})", up, inner.join_plan_parts(", ")))
                }
            }
        }
        SelectItem::Expr(e) => Some(render_item_expr(e, score_id, rowid_id)),
        _ => None,
    }
}

fn render_item_expr(e: &ExprAst, score_id: usize, rowid_id: usize) -> String {
    match e {
        ExprAst::Func { name, args } => {
            let up = name.to_ascii_uppercase();
            match up.as_str() {
                "DISTANCE" => explain_format!("DISTANCE (#{score_id})"),
                "SCORE" => explain_format!("SCORE (#{score_id})"),
                "ROW_ID" => explain_format!("ROW_ID (#{rowid_id})"),
                _ => {
                    let inner: Vec<String> = args
                        .iter()
                        .map(|a| render_item_expr(a, score_id, rowid_id))
                        .collect();
                    explain_format!("{}({})", up, inner.join_plan_parts(", "))
                }
            }
        }
        other => render_expr(other, &HashMap::new()),
    }
}

/// Produces the physical `EXPLAIN` text for a `SEARCH MATCH` plan. Returns
/// `None` for shapes this printer does not yet model (fusion, merges, …).
pub fn explain_search(p: &SearchPlan) -> Option<Vec<String>> {
    if p.search.fusion.is_some() {
        return explain_fusion(p);
    }
    if p.search.matches.len() != 1 {
        return None;
    }
    let m = &p.search.matches[0];
    let kind = m.kind.to_ascii_uppercase();
    if !matches!(kind.as_str(), "TEXT" | "VECTOR" | "TENSOR" | "SPARSE") {
        return None;
    }
    if p.offset.is_some() {
        return None;
    }

    let alias = p.table.split('.').next_back().unwrap_or(p.table);
    let db = p
        .table
        .split_once('.')
        .map(|(d, _)| d)
        .unwrap_or("default_db");

    // A node-level `WHERE` (inside the match parens) takes precedence over the
    // statement's outer WHERE for the index/leftover filter split.
    let filter_src = m.filter.as_ref().or(p.where_pred);
    let mut filter_cols: Vec<String> = Vec::new();
    if let Some(w) = filter_src {
        pred_cols(w, &mut filter_cols);
    }
    // A `regex` predicate runs in the match's own filter slot (the leftover
    // filter), never as an index narrowing, so its column stays in the output.
    let is_regex = filter_src
        .map(|w| crate::explain::regex_pred(w).is_some())
        .unwrap_or(false);

    // Leaf output: non-indexed filter columns, then the selected columns, then
    // the synthetic `__score` / `__rowid`.
    let mut regular: Vec<String> = Vec::new();
    for c in &filter_cols {
        if !is_regex && p.indexed.iter().any(|x| x == c) {
            continue;
        }
        add_col(&mut regular, c);
    }
    for it in p.items {
        if let SelectItem::Column(c) = it {
            add_col(&mut regular, c);
        }
    }
    let mut leaf_out = regular.clone();
    leaf_out.push("__score".to_string());
    leaf_out.push("__rowid".to_string());
    let mut ids: HashMap<String, usize> = HashMap::new();
    for (i, c) in regular.iter().enumerate() {
        ids.insert(c.clone(), i);
    }
    let score_id = regular.len();
    let rowid_id = regular.len() + 1;

    let proj: Vec<String> = p
        .items
        .iter()
        .filter_map(|it| render_item(it, &ids, score_id, rowid_id))
        .collect();

    let has_limit = p.limit.is_some();
    let mut lines: Vec<String> = Vec::new();
    lines.push(header(0, "PROJECT", if has_limit { 4 } else { 3 }));
    lines.push(attr(0, "table index: #4"));
    lines.push(attr(
        0,
        &explain_format!("expressions: [{}]", proj.join_plan_parts(", ")),
    ));

    let leaf_d = if has_limit {
        lines.push(header(1, "LIMIT", 3));
        lines.push(attr(1, &explain_format!("limit: {}", p.limit.unwrap_or(0))));
        lines.push(attr(
            1,
            &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
        ));
        2
    } else {
        1
    };

    // index/leftover filter lines (shared by MATCH and MatchTensorScan).
    let idx_annotation = |c: &str| -> String {
        match p.schema.iter().position(|x| x == c) {
            Some(i) => explain_format!("{c} (#1.{i})"),
            None => c.to_string(),
        }
    };
    let leaf_annotation = |c: &str| -> String {
        match ids.get(c) {
            Some(i) => explain_format!("{c} (#{i})"),
            None => c.to_string(),
        }
    };
    let indexed_any = !is_regex && filter_cols.iter().any(|c| p.indexed.iter().any(|x| x == c));
    let index_filter: String = match filter_src {
        Some(w) if indexed_any => render_pred_ids(w, &idx_annotation),
        _ => "None".to_string(),
    };
    let leftover_filter: String = match filter_src {
        Some(w) if !indexed_any => render_pred_ids(w, &leaf_annotation),
        _ => "None".to_string(),
    };

    // A multi-segment table wraps the MatchTensorScan in a `MERGE MatchTensor`.
    if p.multi && kind == "TENSOR" {
        let col = m.column.clone();
        let vals = m.args.first().map(arr_arg).unwrap_or_default();
        let opts = m.args.get(3).and_then(str_arg).unwrap_or_default();
        let dim = p
            .schema
            .iter()
            .position(|c| c == &col)
            .and_then(|i| p.types.get(i))
            .and_then(|t| crate::type_dim_deep(t))
            .unwrap_or(vals.len());
        let expr = tensor_expression(&col, &vals, dim, opts, m.filter.as_ref());
        lines.push(header(leaf_d, "MERGE MatchTensor", 5));
        lines.push(attr(
            leaf_d,
            &explain_format!("table name: {alias}({db}.{alias})"),
        ));
        lines.push(attr(leaf_d, "table index: #1"));
        lines.push(attr(
            leaf_d,
            &explain_format!("MatchTensor expression: {expr}"),
        ));
        lines.push(attr(leaf_d, &explain_format!("Top N: {}", top_n_of(opts))));
        lines.push(attr(
            leaf_d,
            &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
        ));
    }

    // A multi-segment table wraps the MatchSparseScan in a `MERGE MatchSparse`.
    if p.multi && kind == "SPARSE" {
        let col = m.column.clone();
        let vals = m.args.first().map(arr_arg).unwrap_or_default();
        let metric = m.args.get(1).and_then(str_arg).unwrap_or_default();
        let topn = match m.args.get(2) {
            Some(ExprAst::Literal(Literal::Int(i))) => *i,
            _ => 3,
        };
        let dim = p
            .schema
            .iter()
            .position(|c| c == &col)
            .and_then(|i| p.types.get(i))
            .and_then(|t| crate::type_dim_deep(t))
            .unwrap_or(0);
        let elem = p
            .schema
            .iter()
            .position(|c| c == &col)
            .and_then(|i| p.types.get(i))
            .map(|t| sparse_elem(t))
            .unwrap_or_else(|| "float".to_string());
        let metric_name = match metric.to_ascii_lowercase().as_str() {
            "ip" | "inner_product" => "INNER_PRODUCT".to_string(),
            other => other.to_ascii_uppercase(),
        };
        let expr = explain_format!(
            "MATCH SPARSE ({col}, [Cast({} AS Sparse({elem},int8,{dim}))], {metric_name}, {topn}) WITH () USING INDEX ()",
            VectorText {
                values: &vals,
                sparse: true
            }
        );
        lines.push(header(leaf_d, "MERGE MatchSparse", 5));
        lines.push(attr(
            leaf_d,
            &explain_format!("table name: {alias}({db}.{alias})"),
        ));
        lines.push(attr(leaf_d, "table index: #1"));
        lines.push(attr(
            leaf_d,
            &explain_format!("MatchSparse expression: {expr}"),
        ));
        lines.push(attr(leaf_d, &explain_format!("Top N: {topn}")));
        lines.push(attr(
            leaf_d,
            &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
        ));
    }

    if !render_leaf(
        &mut lines,
        &kind,
        m,
        leaf_d,
        alias,
        db,
        &leaf_out,
        &index_filter,
        &leftover_filter,
        filter_src.map(|w| {
            if indexed_any {
                render_pred_ids(w, &idx_annotation)
            } else {
                render_pred_ids(w, &leaf_annotation)
            }
        }),
        p.schema,
        p.types,
        2,
    ) {
        return None;
    }

    Some(lines)
}

/// Appends the lines of one search-scan node (`MATCH`/`KNN SCAN`/
/// `MatchTensorScan`/`MatchSparseScan`). Returns `false` for an unknown kind.
#[allow(clippy::too_many_arguments)]
fn render_leaf(
    lines: &mut Vec<String>,
    kind: &str,
    m: &MatchClause,
    d: usize,
    alias: &str,
    db: &str,
    leaf_out: &[String],
    index_filter: &str,
    leftover_filter: &str,
    knn_filter: Option<String>,
    schema: &[String],
    types: &[String],
    id: u64,
) -> bool {
    match kind {
        "VECTOR" => {
            let col = m.column.clone();
            let vals = m.args.first().map(arr_arg).unwrap_or_default();
            let etype = m.args.get(1).and_then(str_arg).unwrap_or_default();
            let dist = m.args.get(2).and_then(str_arg).unwrap_or_default();
            lines.push(header(d, "KNN SCAN", id));
            lines.push(attr(
                d,
                &explain_format!("table name: {alias}({db}.{alias})"),
            ));
            lines.push(attr(d, "table index: #4"));
            lines.push(attr(d, &explain_format!("embedding info: {col}")));
            lines.push(attr(
                d,
                &explain_format!("element type: {}", element_type(etype)),
            ));
            lines.push(attr(d, &explain_format!("dimension: {}", vals.len())));
            lines.push(attr(
                d,
                &explain_format!("distance type: {}", distance_type(dist)),
            ));
            lines.push(attr(
                d,
                &explain_format!(
                    "query embedding: {}",
                    VectorText {
                        values: &vals,
                        sparse: false
                    }
                ),
            ));
            if let Some(f) = knn_filter {
                lines.push(attr(d, &explain_format!("filter: {f}")));
            }
            lines.push(attr(
                d,
                &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
            ));
        }
        "TENSOR" => {
            let col = m.column.clone();
            let vals = m.args.first().map(arr_arg).unwrap_or_default();
            let opts = m.args.get(3).and_then(str_arg).unwrap_or_default();
            let dim = schema
                .iter()
                .position(|c| c == &col)
                .and_then(|i| types.get(i))
                .and_then(|t| crate::type_dim_deep(t))
                .unwrap_or(vals.len());
            let expr = tensor_expression(&col, &vals, dim, opts, m.filter.as_ref());
            lines.push(header(d, "MatchTensorScan", id));
            lines.push(attr(
                d,
                &explain_format!("table name: {alias}({db}.{alias})"),
            ));
            lines.push(attr(d, "table index: #1"));
            lines.push(attr(d, &explain_format!("MatchTensor expression: {expr}")));
            lines.push(attr(d, &explain_format!("Top N: {}", top_n_of(opts))));
            lines.push(attr(d, &explain_format!("index filter: {index_filter}")));
            lines.push(attr(
                d,
                &explain_format!("leftover filter: {leftover_filter}"),
            ));
            lines.push(attr(
                d,
                &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
            ));
        }
        "SPARSE" => {
            lines.push(header(d, "MatchSparseScan", id));
            lines.push(attr(d, "table index: #1"));
            lines.push(attr(
                d,
                &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
            ));
        }
        "TEXT" => {
            let field = m.column.clone();
            let query = m.args.first().and_then(str_arg).unwrap_or_default();
            let opts = m.args.get(1).and_then(str_arg).unwrap_or_default();
            lines.push(header(d, "MATCH", id));
            lines.push(attr(
                d,
                &explain_format!("table name: {alias}({db}.{alias})"),
            ));
            lines.push(attr(d, "table index: #1"));
            lines.push(attr(
                d,
                &explain_format!("match expression: MATCH TEXT ('{field}', '{query}', '{opts}')"),
            ));
            lines.push(attr(d, &explain_format!("index filter: {index_filter}")));
            lines.push(attr(
                d,
                &explain_format!("leftover filter: {leftover_filter}"),
            ));
            lines.push(attr(
                d,
                &explain_format!("output columns: [{}]", leaf_out.join_plan_parts(", ")),
            ));
        }
        _ => return false,
    }
    true
}

/// The physical `EXPLAIN` text for a fused (`…, FUSION('…')`) search plan:
/// `PROJECT -> FUSION -> <child>, …`. The children output only the non-indexed
/// filter columns plus `__score`/`__rowid`; the projection re-derives the
/// selected columns.
fn explain_fusion(p: &SearchPlan) -> Option<Vec<String>> {
    if p.offset.is_some() || p.limit.is_some() {
        return None;
    }
    let matches = &p.search.matches;
    if matches.is_empty() {
        return None;
    }
    let alias = p.table.split('.').next_back().unwrap_or(p.table);
    let db = p
        .table
        .split_once('.')
        .map(|(d, _)| d)
        .unwrap_or("default_db");

    let mut filter_cols: Vec<String> = Vec::new();
    if let Some(w) = p.where_pred {
        pred_cols(w, &mut filter_cols);
    }
    let mut regular: Vec<String> = Vec::new();
    for c in &filter_cols {
        if p.indexed.iter().any(|x| x == c) {
            continue;
        }
        add_col(&mut regular, c);
    }
    for it in p.items {
        if let SelectItem::Column(c) = it {
            add_col(&mut regular, c);
        }
    }
    let mut child_out: Vec<String> = filter_cols
        .iter()
        .filter(|c| !p.indexed.iter().any(|x| x.as_str() == c.as_str()))
        .cloned()
        .collect();
    add_col(&mut child_out, "__score");
    add_col(&mut child_out, "__rowid");

    let mut ids: HashMap<String, usize> = HashMap::new();
    for (i, c) in regular.iter().enumerate() {
        ids.insert(c.clone(), i);
    }
    let score_id = regular.len();
    let rowid_id = regular.len() + 1;
    let proj: Vec<String> = p
        .items
        .iter()
        .filter_map(|it| render_item(it, &ids, score_id, rowid_id))
        .collect();

    let idx_annotation = |c: &str| -> String {
        match p.schema.iter().position(|x| x == c) {
            Some(i) => explain_format!("{c} (#1.{i})"),
            None => c.to_string(),
        }
    };
    let leaf_annotation = |c: &str| -> String {
        match ids.get(c) {
            Some(i) => explain_format!("{c} (#{i})"),
            None => c.to_string(),
        }
    };
    let indexed_any = filter_cols.iter().any(|c| p.indexed.iter().any(|x| x == c));
    let index_filter = match p.where_pred {
        Some(w) if indexed_any => render_pred_ids(w, &idx_annotation),
        _ => "None".to_string(),
    };
    let leftover_filter = match p.where_pred {
        Some(w) if !indexed_any => render_pred_ids(w, &leaf_annotation),
        _ => "None".to_string(),
    };
    let knn_filter = p.where_pred.map(|w| {
        if indexed_any {
            render_pred_ids(w, &idx_annotation)
        } else {
            render_pred_ids(w, &leaf_annotation)
        }
    });

    let fusion_name = p.search.fusion.as_deref().unwrap_or_default();
    let fusion_params = canonical_fusion_params(p.search.fusion_params.as_deref().unwrap_or(""));

    let mut lines = Vec::new();
    // Planner-assigned node ids: leaves are numbered 2, 3, … in creation
    // order; the FUSION sits above them and the PROJECT above that.
    let n = matches.len() as u64;
    lines.push(header(0, "PROJECT", 3 + n));
    lines.push(attr(0, "table index: #4"));
    lines.push(attr(
        0,
        &explain_format!("expressions: [{}]", proj.join_plan_parts(", ")),
    ));
    lines.push(header(1, "FUSION", 2 + n));
    lines.push(attr(
        1,
        &explain_format!("fusion: #FUSION('{fusion_name}', '{fusion_params}')"),
    ));
    lines.push(attr(
        1,
        &explain_format!("output columns: [{}]", child_out.join_plan_parts(", ")),
    ));
    for (i, m) in matches.iter().enumerate() {
        let kind = m.kind.to_ascii_uppercase();
        if !render_leaf(
            &mut lines,
            &kind,
            m,
            1,
            alias,
            db,
            &child_out,
            &index_filter,
            &leftover_filter,
            knn_filter.clone(),
            p.schema,
            p.types,
            2 + i as u64,
        ) {
            return None;
        }
    }
    Some(lines)
}

/// Canonicalises a FUSION option string the way the C++ planner stores it: the
/// `k=v` pairs are kept in a sorted map, so `EXPLAIN` prints them ordered by key
/// and joined with commas (`a=1;b=2` -> `a=1,b=2`). A bare value (no `=`) is
/// passed through unchanged.
fn canonical_fusion_params(params: &str) -> String {
    if params.is_empty() {
        return String::new();
    }
    if materialization::active()
        && materialization::reserve_elements::<&str>(params.split(';').count()).is_err()
    {
        return String::new();
    }
    let mut parts: Vec<&str> = params
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.iter().all(|p| p.contains('=')) {
        parts.sort_by_key(|p| p.split_once('=').map(|(k, _)| k).unwrap_or(*p));
        parts.join_plan_parts(",")
    } else {
        explain_format!("{params}")
    }
}

/// Collects the column names referenced by a predicate (first-appearance order).
fn pred_cols(p: &Predicate, out: &mut Vec<String>) {
    match p {
        Predicate::Cmp(a, _, b) => {
            expr_cols(a, out);
            expr_cols(b, out);
        }
        Predicate::Bool(a, _, b) => {
            pred_cols(a, out);
            pred_cols(b, out);
        }
        Predicate::Not(a) => pred_cols(a, out),
        Predicate::IsNull(e, _) | Predicate::IsTrue(e) => expr_cols(e, out),
        Predicate::Like(a, b, ..) => {
            expr_cols(a, out);
            expr_cols(b, out);
        }
        Predicate::In(a, list, _) => {
            expr_cols(a, out);
            for e in list {
                expr_cols(e, out);
            }
        }
    }
}

/// `EXPLAIN FRAGMENT` for a `SEARCH MATCH …` plan, reproducing
/// `ExplainFragment::Explain` + `FragmentBuilder`: the main fragment is a linear
/// chain (`SINK -> PROJECT -> [FUSION …] -> MATCH/MatchTensorScan -> SOURCE`),
/// and each search leaf becomes its own fragment behind a local queue.
///
/// Node ids follow the C++ planner: leaves are 2, 3, … in clause order, the
/// `FUSION` operators sit above them in application order, `PROJECT` above
/// them, and the sink/source are `PROJECT + 3` / `PROJECT + 4` (the planner
/// consumes two private nodes in between). Child fragments then take the next
/// two ids each.
pub fn fragment_lines(p: &SearchPlan) -> Option<Vec<String>> {
    let matches = &p.search.matches;
    if matches.is_empty() {
        return None;
    }
    let fusion_list: Vec<(String, String)> = if !p.search.fusions.is_empty() {
        p.search.fusions.clone()
    } else if let Some(f) = &p.search.fusion {
        vec![(
            f.clone(),
            p.search.fusion_params.clone().unwrap_or_default(),
        )]
    } else {
        Vec::new()
    };
    let fused = !fusion_list.is_empty();
    if !fused && matches.len() != 1 {
        return None;
    }
    for m in matches {
        let kind = m.kind.to_ascii_uppercase();
        if !matches!(kind.as_str(), "TEXT" | "VECTOR" | "TENSOR" | "SPARSE") {
            return None;
        }
    }

    let alias = p.table.split('.').next_back().unwrap_or(p.table);
    let db = p
        .table
        .split_once('.')
        .map(|(d, _)| d)
        .unwrap_or("default_db");

    let mut filter_cols: Vec<String> = Vec::new();
    if let Some(w) = p.where_pred {
        pred_cols(w, &mut filter_cols);
    }
    let mut regular: Vec<String> = Vec::new();
    for c in &filter_cols {
        if p.indexed.iter().any(|x| x == c) {
            continue;
        }
        add_col(&mut regular, c);
    }
    for it in p.items {
        if let SelectItem::Column(c) = it {
            add_col(&mut regular, c);
        }
    }
    let mut ids: HashMap<String, usize> = HashMap::new();
    for (i, c) in regular.iter().enumerate() {
        ids.insert(c.clone(), i);
    }
    let score_id = regular.len();
    let rowid_id = regular.len() + 1;
    let proj: Vec<String> = p
        .items
        .iter()
        .filter_map(|it| render_item(it, &ids, score_id, rowid_id))
        .collect();

    // Children of a fusion only expose the filter columns plus the score/rowid.
    let mut child_out: Vec<String> = if fused {
        filter_cols
            .iter()
            .filter(|c| !p.indexed.iter().any(|x| x.as_str() == c.as_str()))
            .cloned()
            .collect()
    } else {
        regular.clone()
    };
    add_col(&mut child_out, "__score");
    add_col(&mut child_out, "__rowid");

    let idx_annotation = |c: &str| -> String {
        match p.schema.iter().position(|x| x == c) {
            Some(i) => explain_format!("{c} (#1.{i})"),
            None => c.to_string(),
        }
    };
    let leaf_annotation = |c: &str| -> String {
        match ids.get(c) {
            Some(i) => explain_format!("{c} (#{i})"),
            None => c.to_string(),
        }
    };
    let indexed_any = filter_cols.iter().any(|c| p.indexed.iter().any(|x| x == c));
    let index_filter = match p.where_pred {
        Some(w) if indexed_any => render_pred_ids(w, &idx_annotation),
        _ => "None".to_string(),
    };
    let leftover_filter = match p.where_pred {
        Some(w) if !indexed_any => render_pred_ids(w, &leaf_annotation),
        _ => "None".to_string(),
    };
    let knn_filter = p.where_pred.map(|w| {
        if indexed_any {
            render_pred_ids(w, &idx_annotation)
        } else {
            render_pred_ids(w, &leaf_annotation)
        }
    });

    let has_limit = p.limit.is_some();
    let leaf_base = 2u64;
    let limit_id = if has_limit {
        Some(leaf_base + matches.len() as u64)
    } else {
        None
    };
    let fusion_base = leaf_base + matches.len() as u64 + u64::from(has_limit);
    let project_id = fusion_base + fusion_list.len() as u64;
    let sink_id = project_id + 3;
    let source_id = project_id + 4;
    let frag_type = "SerialMaterialize";

    let mut leaf_blocks: Vec<Vec<String>> = Vec::new();
    for (i, m) in matches.iter().enumerate() {
        let kind = m.kind.to_ascii_uppercase();
        let mut block = Vec::new();
        if !render_leaf(
            &mut block,
            &kind,
            m,
            1,
            alias,
            db,
            &child_out,
            &index_filter,
            &leftover_filter,
            knn_filter.clone(),
            p.schema,
            p.types,
            leaf_base + i as u64,
        ) {
            return None;
        }
        leaf_blocks.push(block);
    }

    let mut lines: Vec<String> = Vec::new();
    lines.push(explain_format!("FRAGMENT (1, {frag_type})"));
    lines.push(explain_format!("-> SINK ({sink_id}) Result"));
    lines.push(explain_format!("-> PROJECT ({project_id})"));
    lines.push("   - table index: #4".to_string());
    lines.push(explain_format!(
        "   - expressions: [{}]",
        proj.join_plan_parts(", ")
    ));
    if let Some(lid) = limit_id {
        lines.push(explain_format!("-> LIMIT ({lid})"));
        lines.push(explain_format!("   - limit: {}", p.limit.unwrap_or(0)));
        lines.push(explain_format!(
            "   - output columns: [{}]",
            child_out.join_plan_parts(", ")
        ));
    }
    for (i, (name, params)) in fusion_list.iter().enumerate().rev() {
        let id = fusion_base + i as u64;
        let params = canonical_fusion_params(params);
        lines.push(explain_format!("-> FUSION ({id})"));
        lines.push(explain_format!(
            "   - fusion: #FUSION('{name}', '{params}')"
        ));
        lines.push(explain_format!(
            "   - output columns: [{}]",
            child_out.join_plan_parts(", ")
        ));
    }
    // A fused plan keeps every search leaf in its own fragment, so the main
    // fragment only carries the projection and the fusion chain.
    if !fused {
        for block in &leaf_blocks {
            for l in block {
                lines.push(explain_format!("{}", l.strip_prefix(' ').unwrap_or(l)));
            }
        }
        lines.push(explain_format!("-> SOURCE ({source_id}) Table"));
        lines.push(String::new());
        return Some(lines);
    }
    let children: Vec<String> = (0..matches.len())
        .map(|i| explain_format!("FRAGMENT #{}, {frag_type}", 2 + i))
        .collect();
    lines.push(explain_format!(
        "-> SOURCE ({source_id}) LocalQueue: {}",
        children.join_plan_parts(", ")
    ));
    lines.push(String::new());
    let mut next = source_id + 1;
    for (i, block) in leaf_blocks.iter().enumerate() {
        lines.push(explain_format!("FRAGMENT ({}, {frag_type})", 2 + i));
        lines.push(explain_format!("-> SINK ({next}) LocalQueue"));
        next += 1;
        for l in block {
            lines.push(explain_format!("{}", l.strip_prefix(' ').unwrap_or(l)));
        }
        lines.push(explain_format!("-> SOURCE ({next}) Table"));
        next += 1;
        lines.push(String::new());
        lines.push(String::new());
    }
    Some(lines)
}
