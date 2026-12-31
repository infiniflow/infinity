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

use super::*;
use crate::engine::pg_compat::materialization;

enum SelectColumnOut {
    Column { pos: usize, label: String },
    Expr { expr: Expr, label: String },
}

const COLUMNAR_TYPES: &[&str] = &[
    "BOOL",
    "BOOLEAN",
    "TINYINT",
    "SMALLINT",
    "INT",
    "INTEGER",
    "BIGINT",
    "UINT8",
    "UINT16",
    "UINT32",
    "UINT64",
    "FLOAT",
    "FLOAT32",
    "DOUBLE",
    "FLOAT64",
    "FLOAT16",
    "BFLOAT16",
    "VARCHAR",
    "CHAR",
    "TEXT",
    "STRING",
    "JSON",
    "DATE",
    "TIME",
    "DATETIME",
    "TIMESTAMP",
];

struct SelectColumnsPlan {
    table: String,
    schema_len: usize,
    projection: Vec<SelectColumnOut>,
    predicate: Option<Expr>,
    keys: Vec<(Expr, bool)>,
    needed: Vec<usize>,
    indexed_rows: Option<Vec<u64>>,
    scan_bounds: Option<crate::blocks::ColumnBounds>,
    page_end: Option<usize>,
    filter_columns: Vec<usize>,
    limit: Option<u64>,
    offset: Option<u64>,
}

enum DropIndexTarget {
    Table(String),
    NotExisted,
}

struct InPlaceUpdate {
    cells: Vec<(u64, u64, Value)>,
    column_ids: Vec<u64>,
    changed_names: Vec<String>,
    patch_block: Vec<storage::wal::block::BlockColumn>,
}

struct PreparedUpdate {
    table: String,
    schema: Vec<String>,
    types: Vec<String>,
    canonical_wal: bool,
    asg: Vec<(usize, Expr)>,
    to_del: Vec<usize>,
    matched: Vec<(usize, Vec<Value>)>,
    located: bool,
    txn: Txn,
}

struct CreateIndexEffect {
    table: String,
    column: String,
    name: String,
    index_type: String,
    effective_type: String,
    opts: Vec<(String, String)>,
    functional: Option<(String, String)>,
    returns: Option<String>,
}

fn select_has_subquery(stmt: &Statement) -> bool {
    let Statement::Select {
        items,
        where_pred,
        group_by,
        having,
        order_by,
        search,
        ..
    } = stmt
    else {
        return false;
    };
    items.iter().any(SelectItem::contains_subquery)
        || where_pred
            .as_ref()
            .is_some_and(Predicate::contains_subquery)
        || group_by.iter().any(ExprAst::contains_subquery)
        || having.as_ref().is_some_and(|h| h.contains_subquery())
        || order_by
            .iter()
            .any(|k| k.expr.as_ref().is_some_and(ExprAst::contains_subquery))
        || search.as_ref().is_some_and(|s| search_has_subquery(s))
}

fn qualified_table_name(db: &str, table: &str) -> String {
    // Identifiers are case-insensitive: the catalog keeps lower-case names,
    // so every table reference is normalised before it reaches it.
    let t = table.to_ascii_lowercase();
    if t.is_empty() || t.contains('.') {
        t
    } else {
        format!("{db}.{t}")
    }
}

fn validate_create_table_columns(columns: &[ColumnDef]) -> Result<()> {
    for c in columns {
        let _ = multivector_storage_codec(&c.type_text)?;
    }
    for c in columns {
        validate_sparse_column_type(c)?;
    }
    for c in columns {
        Engine::validate_declared_dimension(&c.name, &c.type_text)?;
    }
    Ok(())
}

fn validate_sparse_column_type(c: &ColumnDef) -> Result<()> {
    let up = c.type_text.to_ascii_uppercase();
    if !up.starts_with("SPARSE(") {
        return Ok(());
    }
    let inner = c.type_text[c.type_text.find('(').unwrap() + 1..].trim_end_matches(')');
    let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
    // Two spellings reach us: `SPARSE(elem, dim)` (the
    // reference DDL) and `Sparse(elem, index_type, dim)` (the
    // REST physical type). The three-part form's index type
    // must be an integer width.
    let (idx_ty, dim_part) = if parts.len() >= 3 {
        (Some(parts[1]), parts[2])
    } else {
        (None, parts[1])
    };
    if let Some(idx_ty) = idx_ty {
        validate_sparse_index_type(idx_ty, &c.name)?;
    }
    if parts.len() >= 2 {
        validate_sparse_dimension(dim_part, parts.len(), &c.name)?;
    }
    Ok(())
}

fn validate_sparse_index_type(idx_ty: &str, name: &str) -> Result<()> {
    let t = idx_ty.to_ascii_lowercase();
    let int_like = [
        "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "tinyint",
        "smallint", "int", "bigint",
    ]
    .contains(&t.as_str());
    if !int_like {
        return Err(Error::Invalid(format!(
            "invalid sparse index type '{idx_ty}' for column '{name}'"
        )));
    }
    Ok(())
}

fn validate_sparse_dimension(dim_part: &str, parts_len: usize, name: &str) -> Result<()> {
    let dim: i64 = dim_part.parse().unwrap_or(0);
    // The reference rejects a zero bound at DDL time, but
    // the SDK's `sparse,0,…` column type (physical type
    // dimension 0) is accepted.
    let allow_zero = ALLOW_ZERO_SPARSE
        .try_with(|allowed| *allowed)
        .unwrap_or(false)
        // the REST physical-type spelling declares an
        // unknown bound as 0
        || parts_len >= 3;
    if dim < 0 || (dim == 0 && !allow_zero) {
        return Err(Error::Invalid(format!(
            "invalid sparse dimension {dim} for column '{name}'"
        )));
    }
    Ok(())
}

fn create_table_bloom_cmd(
    batch: &[(Vec<u8>, Option<Vec<u8>>)],
    cmd_name: &str,
    bloom: &[bool],
) -> Option<storage::WalCmd> {
    let (db, bare) = split_table_name(cmd_name);
    let cmd = crate::wal_bridge::create_table_command_from_batch(batch, &db, &bare)?;
    match cmd {
        storage::WalCmd::CreateTable {
            db_name,
            db_id,
            table_id,
            mut table_def,
        } => {
            for (i, column) in table_def.columns.iter_mut().enumerate() {
                column.build_bloom_filter = bloom.get(i).copied().unwrap_or(false);
            }
            Some(storage::WalCmd::CreateTable {
                db_name,
                db_id,
                table_id,
                table_def,
            })
        }
        other => Some(other),
    }
}

fn parse_single_select(sql: &str, message: &str) -> Result<Option<Statement>> {
    let Some(stmt) = parse(sql)?.into_iter().next() else {
        return Ok(None);
    };
    if !matches!(stmt, Statement::Select { .. }) {
        return Err(Error::Invalid(message.into()));
    }
    Ok(Some(stmt))
}

struct ColumnSpecArrays {
    names: Vec<String>,
    defaults: Vec<Option<String>>,
    not_nulls: Vec<bool>,
    types: Vec<String>,
    comments: Vec<Option<String>>,
}

fn column_spec_arrays(
    columns: &[ColumnDef],
    default_text: impl Fn(&ColumnDef, &Literal) -> String,
) -> ColumnSpecArrays {
    ColumnSpecArrays {
        names: columns.iter().map(|c| c.name.clone()).collect(),
        defaults: columns
            .iter()
            .map(|c| c.default.as_ref().map(|l| default_text(c, l)))
            .collect(),
        not_nulls: columns.iter().map(|c| c.not_null).collect(),
        types: columns.iter().map(|c| c.type_text.clone()).collect(),
        comments: columns.iter().map(|c| c.comment.clone()).collect(),
    }
}

fn row_matches(row: &[Value], pred: &Option<Expr>) -> bool {
    match pred {
        Some(e) => e.eval_predicate(row),
        None => true,
    }
}

fn matching_delete_seqs(rows: Vec<(usize, Vec<Value>)>, pred: &Option<Expr>) -> Vec<usize> {
    let mut to_del = Vec::new();
    for (seq, row) in rows {
        if row_matches(&row, pred) {
            to_del.push(seq);
        }
    }
    to_del
}

fn validate_added_columns(existing: &[String], columns: &[ColumnDef]) -> Result<()> {
    let mut seen: Vec<String> = existing.to_vec();
    for c in columns {
        if seen.iter().any(|n| n.eq_ignore_ascii_case(&c.name)) {
            return Err(Error::Invalid(format!("duplicate column: '{}'", c.name)));
        }
        Engine::validate_declared_dimension(&c.name, &c.type_text)?;
        let _ = multivector_storage_codec(&c.type_text)?;
        seen.push(c.name.clone());
    }
    // `ADD COLUMN … NOT NULL` requires a default for existing rows.
    for c in columns {
        if c.not_null && c.default.is_none() {
            return Err(Error::Invalid(format!(
                "column '{}' is NOT NULL but has no default",
                c.name
            )));
        }
    }
    Ok(())
}

fn added_column_cells(defaults: &[Option<String>]) -> Vec<Value> {
    (0..defaults.len())
        .map(|k| match defaults.get(k) {
            Some(Some(d)) => Value::from_literal(&default_literal(d)),
            _ => Value::Null,
        })
        .collect()
}

fn indexed_scan_positions(
    plan: &LogicalPlan,
    source_columns: Option<&[String]>,
    has_candidate: bool,
) -> Option<Vec<usize>> {
    if !has_candidate {
        return None;
    }
    scan_index_positions(plan, source_columns)
}

fn scan_index_positions(
    plan: &LogicalPlan,
    source_columns: Option<&[String]>,
) -> Option<Vec<usize>> {
    let full = source_columns?;
    plan_scan_of(plan).map(|(_, columns)| {
        columns
            .iter()
            .map(|column| {
                full.iter()
                    .position(|name| name == column)
                    .unwrap_or(usize::MAX)
            })
            .collect()
    })
}

fn plan_fulltext_index_columns(
    plan: &LogicalPlan,
    candidate: Option<&planner::index_scan::IndexScanCandidate>,
) -> Vec<(usize, String, Option<String>)> {
    candidate
        .map(|candidate| {
            let scan_columns = plan_scan_of(plan)
                .map(|(_, columns)| columns)
                .unwrap_or_default();
            candidate
                .evaluator
                .fulltext_selections()
                .into_iter()
                .filter_map(|(i, index)| scan_columns.get(i).cloned().map(|name| (i, name, index)))
                .collect()
        })
        .unwrap_or_default()
}

fn optimize_search_plan(
    plan: LogicalPlan,
    catalog: Option<planner::index_scan::IndexCatalog>,
    rough_filter_done: bool,
    has_search: bool,
) -> Result<LogicalPlan> {
    let optimizer = match (catalog, rough_filter_done) {
        (_, true) => planner::optimize::Optimizer::after_rough_filter(),
        (Some(catalog), false) => planner::optimize::Optimizer::with_catalog(catalog, None),
        (None, false) => planner::optimize::Optimizer::with_default_rules(),
    };
    let plan = optimizer.optimize(plan)?;
    // SEARCH already applied its WHERE predicate through the exact
    // index-aware row mask. Leaving the planner's Filter in place
    // re-evaluates full-text leaves with the raw tokenizer fallback.
    if has_search {
        Ok(strip_search_where_filter(plan))
    } else {
        Ok(plan)
    }
}

fn direct_projection_allowed(
    bounded: bool,
    cacheable: bool,
    has_candidate: bool,
    unmatchable: bool,
    fulltext_substring: bool,
) -> bool {
    !bounded && !cacheable && !has_candidate && !unmatchable && !fulltext_substring
}

fn reserve_bounded_rows(rows: &[Vec<Value>], bounded: bool) -> Result<()> {
    if bounded {
        for row in rows {
            crate::engine::pg_compat::materialization::reserve_row(row)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_null_usage(
    expr: &Expr,
    isnull: &mut std::collections::BTreeSet<usize>,
    value: &mut std::collections::BTreeSet<usize>,
) {
    match expr {
        Expr::Column(i) => {
            value.insert(*i);
        }
        Expr::Literal(_) => {}
        Expr::IsNull(inner, _) => match inner.as_ref() {
            Expr::Column(i) => {
                isnull.insert(*i);
            }
            other => collect_null_usage(other, isnull, value),
        },
        Expr::Cmp(a, _, b) | Expr::And(a, b) | Expr::Or(a, b) | Expr::Binary(a, _, b) => {
            collect_null_usage(a, isnull, value);
            collect_null_usage(b, isnull, value);
        }
        Expr::Not(a) => collect_null_usage(a, isnull, value),
        Expr::Like(a, b, _, _) => {
            collect_null_usage(a, isnull, value);
            collect_null_usage(b, isnull, value);
        }
        Expr::In(a, vals, _) => {
            collect_null_usage(a, isnull, value);
            for v in vals {
                collect_null_usage(v, isnull, value);
            }
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_null_usage(a, isnull, value);
            }
        }
        Expr::FullText(i, _, _) => {
            value.insert(*i);
        }
        Expr::Regex(i, pat) => {
            value.insert(*i);
            collect_null_usage(pat, isnull, value);
        }
    }
}

fn plan_null_usage(
    plan: &LogicalPlan,
    isnull: &mut std::collections::BTreeSet<usize>,
    value: &mut std::collections::BTreeSet<usize>,
    has_consumer: bool,
) -> Option<()> {
    match plan {
        LogicalPlan::Limit { input, .. } | LogicalPlan::Offset { input, .. } => {
            plan_null_usage(input, isnull, value, has_consumer)
        }
        LogicalPlan::Projection { input, exprs, .. } => {
            if !matches!(input.as_ref(), LogicalPlan::Aggregate { .. }) {
                for e in exprs {
                    collect_null_usage(e, isnull, value);
                }
            }
            plan_null_usage(input, isnull, value, true)
        }
        LogicalPlan::Aggregate {
            input,
            group_keys,
            aggs,
            ..
        } => {
            for key in group_keys {
                collect_null_usage(key, isnull, value);
            }
            for (_, args, _, _) in aggs {
                value.extend(args.iter().copied());
            }
            plan_null_usage(input, isnull, value, true)
        }
        LogicalPlan::Filter { input, predicate } => {
            if matches!(input.as_ref(), LogicalPlan::Aggregate { .. }) {
                return None;
            }
            collect_null_usage(predicate, isnull, value);
            plan_null_usage(input, isnull, value, has_consumer)
        }
        // Without a Projection or Aggregate above it the scan's rows are the
        // result, so a column's value is observable even if the predicate only
        // tests it for NULL; only `IS NULL` predicates below a Projection or
        // Aggregate can be answered from the validity bitmap alone.
        LogicalPlan::Scan { .. } => {
            if has_consumer {
                Some(())
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) static NULL_PROBE_SCANS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Scan output positions whose only consumer is an `IS [NOT] NULL` test.
fn null_only_scan_positions(plan: &LogicalPlan) -> std::collections::BTreeSet<usize> {
    let mut isnull = std::collections::BTreeSet::new();
    let mut value = std::collections::BTreeSet::new();
    if plan_null_usage(plan, &mut isnull, &mut value, false).is_none() {
        return Default::default();
    }
    isnull.difference(&value).copied().collect()
}

#[allow(clippy::too_many_arguments)]
fn table_scan_spec(
    plan: &LogicalPlan,
    table: String,
    columns: Vec<String>,
    schema: &[String],
    source_columns: Option<Vec<String>>,
    override_rows: Option<Vec<Vec<Value>>>,
    candidate: Option<planner::index_scan::IndexScanCandidate>,
    index_positions: Option<Vec<usize>>,
    fulltext_index_columns: Vec<(usize, String, Option<String>)>,
    fulltext_substring: bool,
) -> crate::operator::scan::SourceSpec {
    // The block prefilter answers the predicate's range/equality
    // comparisons: they are what a min/max record can refute.
    let prune = scan_predicate_of(plan)
        .map(|pred| prune_conditions(&pred, &columns))
        .unwrap_or_default();
    // The index filter names `columns[i]` for the evaluator's
    // `column_id`, exactly the layout `index_positions` maps.
    let index_columns = Some(columns.clone());
    let null_probe: Vec<usize> = null_only_scan_positions(plan)
        .into_iter()
        .filter_map(|pos| columns.get(pos))
        .filter_map(|name| schema.iter().position(|c| c == name))
        .collect();
    #[cfg(test)]
    if !null_probe.is_empty() {
        NULL_PROBE_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    crate::operator::scan::SourceSpec::Table(Box::new(crate::operator::scan::TableScan {
        table,
        columns,
        source_columns,
        override_rows,
        candidate,
        index_positions,
        index_columns,
        fulltext_index_columns,
        fulltext_substring,
        prune,
        null_probe,
    }))
}

impl Engine {
    /// Runs a derived-table subquery (`FROM (SELECT …)`), returning its columns
    /// and rows so the outer query can scan them.
    ///
    /// **Synchronous on purpose.** This used to be `async fn` calling
    /// `self.execute(sql).await`, which made the caller - `run_select_with_ctes`,
    /// a 600-line synchronous recursion - bridge it with `block_on`. That put a
    /// whole statement chain (parse, qualify, result cache, retry loop) behind a
    /// park/unpark loop running on a blocking-pool thread, and it was the only
    /// `block_on` anywhere in the SELECT path.
    ///
    /// The statement is a SELECT (the caller checks the prefix), so this takes
    /// the same steps `execute` does that matter for a read and none that do
    /// not:
    ///
    /// * `ensure_statement_id` - already taken by the enclosing statement, and
    ///   the id lives in a thread-local that is idempotent (`txn/src/lib.rs`),
    ///   so the subquery shares it either way;
    /// * `qualify_tables` - **kept**: `run_select_with_ctes` qualifies only CTE
    ///   references, so without this `FROM (SELECT * FROM t)` would resolve `t`
    ///   in whatever database the parser left, not the session's;
    /// * the result cache and the conflict retry loop - skipped: a read cannot
    ///   conflict, and a cache miss runs the same `run_select`.
    pub(crate) async fn derived_table(&self, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let Some(stmt) = parse_single_select(sql, "a derived table must be a SELECT")? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let qualified = self.qualify_tables(&stmt);
        // A derived table is an inner query: `total_hits_count` belongs to the
        // outermost SELECT, so its LIMIT keeps its early stop.
        let (columns, rows, _total_hits_count) =
            crate::engine::state::with_total_hits(false, self.run_select(&qualified)).await?;
        Ok((columns, rows.rows()))
    }

    /// Runs a scalar/`EXISTS` subquery, returning typed rows. The SQL text is
    /// re-parsed here exactly like a derived table, but the typed
    /// [`Self::run_select`] path is used so values are not round-tripped
    /// through their `.slt` text. `ctes` are the bindings already visible in
    /// the enclosing query.
    pub(crate) async fn run_subquery(
        &self,
        sql: &str,
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let Some(stmt) = parse_single_select(sql, "subquery must be a SELECT")? else {
            return Ok((Vec::new(), Vec::new()));
        };
        // A correlated subquery is executed by the dependent join
        // (`dependent.rs`), which substitutes the outer values and caches the
        // inner rows per key. Reaching this point with an outer reference left
        // would silently resolve the name against the inner table instead, so
        // it is an error rather than a wrong answer.
        if self.correlated_sql_columns(sql, outer, ctes)?.is_some() {
            return Err(Error::Invalid(
                "correlated subquery is not supported here (only a single table's WHERE, HAVING or projection)".into(),
            ));
        }
        let visible: Vec<String> = ctes.keys().cloned().collect();
        let stmt = self.qualify_tables_in(&stmt, &visible);
        // Inner query: its LIMIT is not the statement's total-hits limit, so
        // it keeps its early stop.
        let (columns, rows, _total_hits_count) =
            crate::engine::state::with_total_hits(false, self.run_select_with_ctes(&stmt, ctes))
                .await?;
        Ok((columns, rows.rows()))
    }

    /// C++ `QueryBinder::BindSubquery` + `CorrelatedExpressionsDetector`: the
    /// outer columns `sql` reads, as `(column name, outer schema index)`.
    ///
    /// `None` when the nested query is uncorrelated, or when it is not a
    /// single-table base-table query (a CTE alias, a missing table, a shape the
    /// binder cannot represent) — those stay on the constant-folding path.
    pub(crate) fn correlated_sql_columns(
        &self,
        sql: &str,
        outer: &[String],
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
    ) -> Result<Option<Vec<(String, usize)>>> {
        if outer.is_empty() {
            return Ok(None);
        }
        let Ok(mut statements) = parse(sql) else {
            return Ok(None);
        };
        let Some(Statement::Select {
            items,
            from,
            where_pred,
            ctes: local_ctes,
            ..
        }) = statements.pop()
        else {
            return Ok(None);
        };
        let Some(table) = from else {
            return Ok(None);
        };
        // A CTE alias in FROM is not a base table: binding it against the
        // catalog would read the shadowed table's schema and invent a
        // correlation.
        if ctes.contains_key(&table.to_ascii_lowercase())
            || local_ctes
                .iter()
                .any(|c| c.alias.eq_ignore_ascii_case(&table))
        {
            return Ok(None);
        }
        // The catalog keys tables by `db.table`; an unqualified name in the
        // subquery's FROM has to be resolved the same way.
        let Ok(columns) = self.table_schema(&self.table_key(&table)) else {
            return Ok(None);
        };
        let Ok(bound) = planner::binder::QueryBinder::new().bind_subquery(
            planner::subquery::SubqueryType::Scalar,
            Some(&table),
            &columns,
            &items,
            where_pred.as_ref(),
            outer,
        ) else {
            return Ok(None);
        };
        if bound.correlated_columns.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            bound
                .correlated_columns
                .iter()
                .filter_map(|c| {
                    outer
                        .get(c.binding.column_idx)
                        .map(|name| (name.clone(), c.binding.column_idx))
                })
                .collect(),
        ))
    }

    pub(crate) async fn scalar_subquery_value(
        &self,
        sql: &str,
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<Value> {
        let (columns, rows) = self.run_subquery(sql, ctes, outer).await?;
        if columns.len() > 1 {
            return Err(Error::Invalid(format!(
                "scalar subquery must return only one column, got {}",
                columns.len()
            )));
        }
        if rows.len() > 1 {
            return Err(Error::Invalid(format!(
                "scalar subquery returned more than one row ({} rows)",
                rows.len()
            )));
        }
        Ok(rows
            .into_iter()
            .next()
            .and_then(|mut r| {
                if r.is_empty() {
                    None
                } else {
                    Some(r.remove(0))
                }
            })
            .unwrap_or(Value::Null))
    }

    /// `EXISTS (SELECT …)`: true when the subquery produces at least one row.
    pub(crate) async fn subquery_exists(
        &self,
        sql: &str,
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<bool> {
        Ok(!self.run_subquery(sql, ctes, outer).await?.1.is_empty())
    }

    /// Rewrites the parser's `SUBQUERY`/`EXISTS` pseudo-functions into
    /// constants that the planner can evaluate. A scalar subquery becomes a
    /// literal (NULL when empty); `EXISTS` becomes a boolean comparison, which
    /// keeps `NOT EXISTS` working through `Predicate::Not`.
    pub(crate) fn resolve_subquery_expr<'a>(
        &'a self,
        e: &'a ExprAst,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExprAst>> + Send + 'a>> {
        // Boxing the recursion: the rewrite walks an expression tree, so the
        // future's type would otherwise contain itself.
        Box::pin(async move { self.resolve_subquery_expr_inner(e, ctes, outer).await })
    }

    async fn resolve_subquery_expr_inner<'a>(
        &'a self,
        e: &'a ExprAst,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<ExprAst> {
        if let ExprAst::Func { name, args } = e {
            return self.resolve_subquery_func(name, args, ctes, outer).await;
        }
        if let Some(result) = self.resolve_subquery_pair_op(e, ctes, outer).await? {
            return Ok(result);
        }
        match e {
            ExprAst::Not(a) => Ok(ExprAst::Not(Box::new(
                self.resolve_subquery_expr(a, ctes, outer).await?,
            ))),
            other => Ok(other.clone()),
        }
    }

    async fn resolve_subquery_func<'a>(
        &'a self,
        name: &'a str,
        args: &'a [ExprAst],
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<ExprAst> {
        if name.eq_ignore_ascii_case("SUBQUERY") {
            let sql = subquery_sql_arg(args)?;
            return Ok(ExprAst::Literal(value_to_literal(
                self.scalar_subquery_value(sql, ctes, outer).await?,
            )));
        }
        if name.eq_ignore_ascii_case("EXISTS") {
            let sql = exists_subquery_sql(args)?;
            return Ok(boolean_expr(self.subquery_exists(sql, ctes, outer).await?));
        }
        let resolved = self.resolve_subquery_expr_list(args, ctes, outer).await?;
        Ok(ExprAst::Func {
            name: name.to_string(),
            args: resolved,
        })
    }

    async fn resolve_subquery_pair_op<'a>(
        &'a self,
        e: &'a ExprAst,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<Option<ExprAst>> {
        Ok(match e {
            ExprAst::Binary(a, op, b) => {
                let (ra, rb) = self.resolve_subquery_pair(a, b, ctes, outer).await?;
                Some(ExprAst::Binary(Box::new(ra), *op, Box::new(rb)))
            }
            ExprAst::Cmp(a, op, b) => {
                let (ra, rb) = self.resolve_subquery_pair(a, b, ctes, outer).await?;
                Some(ExprAst::Cmp(Box::new(ra), *op, Box::new(rb)))
            }
            ExprAst::And(a, b) => {
                let (ra, rb) = self.resolve_subquery_pair(a, b, ctes, outer).await?;
                Some(ExprAst::And(Box::new(ra), Box::new(rb)))
            }
            ExprAst::Or(a, b) => {
                let (ra, rb) = self.resolve_subquery_pair(a, b, ctes, outer).await?;
                Some(ExprAst::Or(Box::new(ra), Box::new(rb)))
            }
            _ => None,
        })
    }

    async fn resolve_subquery_pair<'a>(
        &'a self,
        a: &'a ExprAst,
        b: &'a ExprAst,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<(ExprAst, ExprAst)> {
        let ra = self.resolve_subquery_expr(a, ctes, outer).await?;
        let rb = self.resolve_subquery_expr(b, ctes, outer).await?;
        Ok((ra, rb))
    }

    async fn resolve_subquery_expr_list<'a>(
        &'a self,
        exprs: &'a [ExprAst],
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<Vec<ExprAst>> {
        let mut resolved = Vec::with_capacity(exprs.len());
        for expr in exprs {
            resolved.push(self.resolve_subquery_expr(expr, ctes, outer).await?);
        }
        Ok(resolved)
    }

    pub(crate) fn resolve_subquery_pred<'a>(
        &'a self,
        p: &'a Predicate,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Predicate>> + Send + 'a>> {
        Box::pin(async move { self.resolve_subquery_pred_inner(p, ctes, outer).await })
    }

    async fn resolve_subquery_pred_inner<'a>(
        &'a self,
        p: &'a Predicate,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<Predicate> {
        // The parser wraps `EXISTS` as `IsTrue(EXISTS(SUBQUERY))`.
        // Rewrite the whole predicate (not the inner expression) so the
        // result is a comparison, which `validate_where_predicate`
        // accepts.
        if let Predicate::IsTrue(ExprAst::Func { name, args }) = p {
            if name.eq_ignore_ascii_case("EXISTS") {
                let sql = exists_subquery_sql(args)?;
                return Ok(Predicate::Cmp(
                    ExprAst::Literal(Literal::Int(1)),
                    CmpOp::Eq,
                    ExprAst::Literal(Literal::Int(i64::from(
                        self.subquery_exists(sql, ctes, outer).await?,
                    ))),
                ));
            }
        }
        match p {
            Predicate::Bool(a, op, b) => {
                let ra = self.resolve_subquery_pred(a, ctes, outer).await?;
                let rb = self.resolve_subquery_pred(b, ctes, outer).await?;
                Ok(Predicate::Bool(Box::new(ra), *op, Box::new(rb)))
            }
            Predicate::Not(a) => Ok(Predicate::Not(Box::new(
                self.resolve_subquery_pred(a, ctes, outer).await?,
            ))),
            leaf => self.resolve_subquery_pred_leaf(leaf, ctes, outer).await,
        }
    }

    async fn resolve_subquery_pred_leaf<'a>(
        &'a self,
        p: &'a Predicate,
        ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &'a [String],
    ) -> Result<Predicate> {
        Ok(match p {
            Predicate::Cmp(a, op, b) => {
                let ra = self.resolve_subquery_expr(a, ctes, outer).await?;
                let rb = self.resolve_subquery_expr(b, ctes, outer).await?;
                Predicate::Cmp(ra, *op, rb)
            }
            Predicate::IsTrue(e) => {
                Predicate::IsTrue(self.resolve_subquery_expr(e, ctes, outer).await?)
            }
            Predicate::IsNull(e, neg) => {
                Predicate::IsNull(self.resolve_subquery_expr(e, ctes, outer).await?, *neg)
            }
            Predicate::Like(a, pat, esc, neg) => {
                let ra = self.resolve_subquery_expr(a, ctes, outer).await?;
                let rb = self.resolve_subquery_expr(pat, ctes, outer).await?;
                Predicate::Like(ra, rb, *esc, *neg)
            }
            Predicate::In(a, vals, neg) => {
                let resolved = self.resolve_subquery_expr_list(vals, ctes, outer).await?;
                let left = self.resolve_subquery_expr(a, ctes, outer).await?;
                Predicate::In(left, resolved, *neg)
            }
            _ => return Err(Error::Invalid("unexpected predicate".into())),
        })
    }

    /// Resolves every subquery in a `SELECT`'s expressions. Returns `None`
    /// (without cloning the statement) when there is nothing to do.
    pub(crate) async fn resolve_stmt_subqueries(
        &self,
        stmt: &Statement,
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<Option<Statement>> {
        if !select_has_subquery(stmt) {
            return Ok(None);
        }
        let mut s = stmt.clone();
        let Statement::Select {
            items,
            where_pred,
            group_by,
            having,
            order_by,
            search,
            ..
        } = &mut s
        else {
            unreachable!()
        };
        self.resolve_select_items(items, ctes, outer).await?;
        if let Some(p) = where_pred {
            *p = self.resolve_subquery_pred(p, ctes, outer).await?;
        }
        self.resolve_expr_slice(group_by, ctes, outer).await?;
        if let Some(h) = having.as_mut() {
            **h = self.resolve_subquery_pred(h, ctes, outer).await?;
        }
        for k in order_by.iter_mut() {
            if let Some(e) = k.expr.as_mut() {
                *e = self.resolve_subquery_expr(e, ctes, outer).await?;
            }
        }
        self.resolve_select_search(search, ctes, outer).await?;
        Ok(Some(s))
    }

    async fn resolve_select_items(
        &self,
        items: &mut [SelectItem],
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<()> {
        for it in items.iter_mut() {
            match it {
                SelectItem::Func { args, .. } => {
                    for a in args.iter_mut() {
                        *a = self.resolve_subquery_expr(a, ctes, outer).await?;
                    }
                }
                SelectItem::Expr(e) => *e = self.resolve_subquery_expr(e, ctes, outer).await?,
                SelectItem::Aggregate(a) => {
                    for e in a.arg_exprs.iter_mut().flatten() {
                        *e = self.resolve_subquery_expr(e, ctes, outer).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn resolve_expr_slice(
        &self,
        exprs: &mut [ExprAst],
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<()> {
        for e in exprs {
            *e = self.resolve_subquery_expr(e, ctes, outer).await?;
        }
        Ok(())
    }

    async fn resolve_select_search(
        &self,
        search: &mut Option<Box<SearchClause>>,
        ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        outer: &[String],
    ) -> Result<()> {
        // `SEARCH MATCH (…) WHERE <filter>` is compiled directly by the search
        // path, so an unresolved subquery there would never reach the planner's
        // guard and would evaluate as an unknown function (NULL).
        if let Some(search) = search.as_mut() {
            for m in search.matches.iter_mut() {
                for a in m.args.iter_mut() {
                    *a = self.resolve_subquery_expr(a, ctes, outer).await?;
                }
                if let Some(f) = m.filter.as_mut() {
                    *f = self.resolve_subquery_pred(f, ctes, outer).await?;
                }
            }
        }
        Ok(())
    }

    /// Evaluates a constant `LIMIT`/`OFFSET` expression. A subquery is not a
    /// constant here: it is rejected rather than silently ignored.
    pub(crate) fn eval_limit_expr(&self, expr: &ExprAst) -> Result<u64> {
        if expr.contains_subquery() {
            return Err(Error::Invalid(
                "LIMIT/OFFSET must be a constant expression, not a subquery".into(),
            ));
        }
        let compiled = planner::compile_expr(expr, &[])?;
        match compiled.eval(&[]) {
            Value::Int(n) if n >= 0 => Ok(n as u64),
            _ => Err(Error::Invalid(
                "LIMIT/OFFSET must evaluate to a non-negative integer".into(),
            )),
        }
    }

    /// Runs `sql` on the caller's task.
    ///
    /// Every wait in the chain is an `.await` (WAL writer, row allocator,
    /// bottom half, commit-ts turn, fragment sink), and a genuinely blocking
    /// operation - CPU decode/encode/build, blocking file I/O - is dispatched
    /// through `scheduler().spawn_blocking`. An in-flight
    /// statement therefore holds a future, not a thread, which is what lets the
    /// server keep 100k connections open while their requests run.
    ///
    /// A caller without a runtime of its own enters one with `.await` (a
    /// `#[tokio::test]`) or, if it is a process entry point, drives it once
    /// through [`crate::scheduler::TaskScheduler::block_on_runtime`].
    /// `DROP TABLE` without the SQL round trip.
    ///
    /// The thrift `DropTable` RPC used to format `DROP TABLE <name>` and hand
    /// it to [`Self::execute`], so every drop paid a parse and a plan for a
    /// statement whose meaning the caller already had. The reference's
    /// `DropTable` handler goes straight to its executor; measured on a
    /// 1000-table directory that was 0.27 ms against the reference's 0.07.
    pub async fn drop_table_direct(&self, name: &str, if_exists: bool) -> Result<QueryResult> {
        // The reference rolls the transaction back on a failing DDL, and a
        // rollback spends no timestamp: reject before the DDL transaction is
        // opened.
        if !if_exists && self.table_meta_lookup(name)?.is_none() {
            return Err(Error::Invalid(format!("table '{name}' does not exist")));
        }
        let drop_cmd = self.drop_table_command(name)?;
        let dropped_name = name.to_owned();
        let dropped = self
            .ddl_commit_typed_then(
                TxnOp::DropTable {
                    db: split_table_name(name).0,
                    table: name.to_string(),
                },
                || {
                    let Some(meta) = self.table_meta_lookup(name)? else {
                        return Ok(None);
                    };
                    self.storage.catalog.drop_table_meta(name, Some(&meta))?;
                    Ok(Some(meta.id))
                },
                move |_batch| drop_cmd,
                move |engine, dropped| {
                    if let Some(id) = dropped {
                        engine.drop_index_storage(&dropped_name, DropScope::Table);
                        engine.forget_dropped_table(&dropped_name, *id);
                    }
                },
            )
            .await?;
        Ok(QueryResult::DroppedTable {
            name: name.to_string(),
            existed: dropped.is_some(),
        })
    }

    pub async fn execute(&self, sql: &str) -> Result<Vec<QueryResult>> {
        // The parse is part of the request: a panic in the lexer must answer
        // with an error too, not unwind the caller's task.
        let parsed = crate::panic_guard::guard(|| parse(sql))
            .unwrap_or_else(|payload| Err(crate::panic_guard::to_error(payload)))?;
        // Boxed: the statement chain is by far the largest future in the
        // engine, and every entry point that awaits it (a test on a 2 MiB test
        // thread, a protocol handler in a generated dispatch) would otherwise
        // have to hold it inline.
        Box::pin(self.execute_parsed(parsed, sql)).await
    }

    /// Runs statements the caller has **already parsed**.
    ///
    /// A front end that receives structured input (the REST handlers, the
    /// Thrift RPCs) builds the statement as an AST and calls this, so a value it
    /// holds never makes a round trip through SQL text. That round trip was
    /// where a client-supplied `filter` used to reach the parser verbatim: a
    /// `;` in it ran a second statement the request never mentioned.
    ///
    /// `text` is the display text `SHOW QUERIES` records; an empty string means
    /// "there is none" and the AST's own rendering is used.
    pub async fn execute_parsed(
        &self,
        stmts: Vec<Statement>,
        text: &str,
    ) -> Result<Vec<QueryResult>> {
        // The single choke point every front end goes through (SQL text or an
        // AST): a panic in the statement chain becomes this request's error
        // here, so a front end only ever sees `Err`. Whether the instance should
        // be restarted afterwards is the deployment's call, not the engine's.
        // Boxed for the same reason as [`Self::execute`]: the chain is the
        // biggest state machine in the engine, so it lives behind one pointer
        // rather than inside every caller's frame.
        crate::panic_guard::guard_async(Box::pin(self.execute_statements(stmts, text)))
            .await
            .unwrap_or_else(|payload| Err(crate::panic_guard::to_error(payload)))
    }

    /// [`Self::execute_parsed`] with the request's `total_hits_count` option.
    ///
    /// When `total_hits` is true the lowering builds counting `Limit`/`Top`
    /// operators (the reference's `total_hits_count_flag_`), and a `SELECT`
    /// reports the rows matched before `LIMIT`/`OFFSET` in
    /// [`QueryResult::Rows::total_hits_count`] from the same execution.
    pub async fn execute_parsed_with_total_hits(
        &self,
        stmts: Vec<Statement>,
        text: &str,
        total_hits: bool,
    ) -> Result<Vec<QueryResult>> {
        crate::engine::state::with_total_hits(total_hits, self.execute_parsed(stmts, text)).await
    }

    /// [`Self::execute_parsed`] without the panic boundary.
    async fn execute_statements(
        &self,
        stmts: Vec<Statement>,
        text: &str,
    ) -> Result<Vec<QueryResult>> {
        // Every front end reaches this method, so the statement scope belongs
        // here rather than only at the Thrift handler and the REST insert: the
        // REST `/query` route and the REST UPDATE/DELETE go straight to
        // `execute_parsed`, and `ensure_statement_id` below would take the id
        // through the thread-local fallback. A statement suspends on the WAL
        // and the allocator and resumes on another worker, where a thread-local
        // no longer holds the value — the write then spends a second id. The
        // scope keeps it on the task, so a caller that already opened one (the
        // Thrift handler, the REST insert) simply nests.
        Self::with_pending_txn(self.execute_statements_scoped(stmts, text)).await
    }

    async fn execute_statements_scoped(
        &self,
        stmts: Vec<Statement>,
        text: &str,
    ) -> Result<Vec<QueryResult>> {
        #[cfg(feature = "testing")]
        crate::panic_guard::inject_statement_panic(&self.armed_panic);
        let mut out = Vec::new();
        for s in stmts {
            crate::engine::pg_compat::cancellation::check()?;
            // `NewTxnManager::BeginTxnShared` runs once per statement, read-only
            // ones included; the id lands in the WAL frame of a write. An RPC
            // that already took one for its statement keeps it.
            self.txn.ensure_statement_id();
            self.context
                .query_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // `USE <db>` switches the session database for later statements.
            if let Statement::Use { name } = &s {
                self.switch_database(name)?;
                out.push(QueryResult::values(vec![], Vec::new()));
                self.txn.end_statement();
                continue;
            }
            let qualified = self.qualify_tables(&s);
            // Storage mode gate, before the statement can touch the engine.
            // Every write operator checks the mode in the reference, and this
            // covers INSERT/INSERT SELECT/DELETE/UPDATE, the DDL and snapshot
            // statements, and COPY FROM.
            //
            // `OPTIMIZE`/`COMPACT`/`CLEANUP`/`DUMP` are not covered: they have
            // no AST node, and the parser folds them into `Utility { text }`
            // while dropping the keyword, so the verb cannot be recovered
            // here. Nothing is bypassed today because the executor answers
            // every `Utility` with an empty result. `FLUSH` does have a node
            // now (`Statement::Flush`), and its own arm gates the storage mode
            // (`PhysicalFlush::Execute` does the same before its switch).
            if invalidates_result_cache(&qualified) {
                self.ensure_writable()?;
                // The memory admission for this statement is applied in
                // `execute_stmt`, before the logical plan is built - one gate
                // for every statement, rather than one here and another for the
                // paths that never reach this loop.
            }
            // Result cache: `SELECT` results are reused verbatim when the cache
            // is active; any data-modifying statement invalidates it.
            if matches!(qualified, Statement::Select { .. })
                && self.result_cache_active()
                && !crate::engine::pg_compat::materialization::active()
                && !select_reads_clock(&qualified)
            {
                let results = self.cached_select_results(&qualified, text).await?;
                out.extend(results);
                self.txn.end_statement();
                continue;
            }
            let mutating = invalidates_result_cache(&qualified);
            if mutating {
                self.result_cache.lock().unwrap().clear();
                self.plan_cache.clear();
            }
            // `end_statement` has to run even when the statement fails: a `?`
            // here returned before it, leaving the id in the slot, and the next
            // statement on the same task reused it instead of spending its own.
            // Two failed statements then two successful ones spent two ids for
            // four statements (RF-001's mechanism, via the fallback slot).
            let result = self.execute_stmt_retrying(&qualified, text).await;
            self.txn.end_statement();
            out.push(result?);
            // No per-statement durability step: the reference's commit appends
            // its frame with `ofs_.write` (userspace, no fsync,
            // `wal_manager_impl.cpp:311`) and writes the catalog with
            // `disableWAL` (`kv_store_impl.cpp:311`). What a crash keeps is
            // therefore decided by the checkpoint, not by the commit — see
            // `Engine::flush_storage`.
        }
        Ok(out)
    }

    fn switch_database(&self, name: &str) -> Result<()> {
        // The reference rejects `USE` of an unregistered database
        // instead of switching the session into it.
        if !self
            .storage
            .catalog
            .list_databases()?
            .iter()
            .any(|db| db.eq_ignore_ascii_case(name))
        {
            return Err(Error::NotFound(format!("database '{name}'")));
        }
        // Inside a session the switch is that session's, not the
        // process-wide default (§6.1).
        match crate::engine::statements::active_session() {
            Some(id) => {
                self.sessions.lock().unwrap().insert(id, name.to_string());
            }
            None => *self.current_db.lock().unwrap() = name.to_string(),
        }
        Ok(())
    }

    async fn cached_select_results(
        &self,
        qualified: &Statement,
        text: &str,
    ) -> Result<Vec<QueryResult>> {
        // Key on the statement, not the whole input: a multi-statement
        // string must not serve the first SELECT's rows for the second.
        // Include total_hits flag so cached results don't cross requests with/without counts.
        let key = format!(
            "{qualified:?}\u{0}total_hits={}",
            crate::engine::state::total_hits_enabled()
        );
        if let Some(hit) = self.result_cache.lock().unwrap().get(&key).cloned() {
            return Ok(hit);
        }
        let res = self.execute_stmt_retrying(qualified, text).await?;
        // Only small results are worth caching: retaining (and later
        // cloning on a hit) a whole-table `SELECT *` keeps hundreds of
        // megabytes to gigabytes alive.
        if cacheable_result(&res)
            && self.result_cache.lock().unwrap().len() < self.result_cache_capacity()
        {
            self.result_cache
                .lock()
                .unwrap()
                .insert(key, vec![res.clone()]);
        }
        Ok(vec![res])
    }

    /// The columnar fast path the thrift writer uses: a single-table `SELECT`
    /// whose items are columns, `*`, or scalar expressions, optionally with
    /// `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET`.
    ///
    /// `None` means "run it through `execute`": a join, an aggregate, `GROUP BY`,
    /// `DISTINCT`, a CTE, a search, a non-scalar column, or a stat function the
    /// scalar binder does not cover.
    pub fn select_columns(&self, sql: &str) -> Result<Option<Batch>> {
        let statements = parse(sql)?;
        if statements.len() != 1 {
            return Ok(None);
        }
        self.select_columns_of(&statements[0], sql)
    }

    /// [`Self::select_columns`] for a statement the caller already holds.
    /// `text` is the display text `SHOW QUERIES` records (empty means none).
    pub fn select_columns_of(&self, statement: &Statement, text: &str) -> Result<Option<Batch>> {
        self.select_columns_with_limit(statement, text, None)
    }

    pub(crate) fn select_columns_with_limit(
        &self,
        statement: &Statement,
        text: &str,
        materialization: Option<&mut crate::engine::pg_compat::materialization::Materialization>,
    ) -> Result<Option<Batch>> {
        self.select_columns_inner(statement, text, materialization)
            .map(|out| out.map(|(batch, _)| batch))
    }

    /// Unbounded [`Self::select_columns_of`] that also reports the rows matched
    /// before OFFSET/LIMIT, from the same columnar pass.
    pub fn select_columns_of_with_total_hits(
        &self,
        statement: &Statement,
        text: &str,
    ) -> Result<Option<(Batch, usize)>> {
        self.select_columns_inner(statement, text, None)
    }

    fn select_columns_inner(
        &self,
        statement: &Statement,
        text: &str,
        mut materialization: Option<
            &mut crate::engine::pg_compat::materialization::Materialization,
        >,
    ) -> Result<Option<(Batch, usize)>> {
        let bounded = materialization.is_some();
        let Some(plan) = self.prepare_select_columns(statement, bounded)? else {
            return Ok(None);
        };
        // The same statement prologue as `execute`: an id for the statement,
        // visibility at `current_ts + 1`, and the query registry entry.
        self.txn.ensure_statement_id();
        self.context
            .query_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _query = self.begin_query(statement, text);
        let (read_ts, _active_read) = self.begin_read_snapshot();
        let _read = ReadTsGuard::enter(read_ts);
        let page = plan.page_end.map(|end| crate::blocks::BoundedPage {
            end,
            predicate: plan.predicate.as_ref(),
            predicate_columns: &plan.filter_columns,
        });
        let batch = self.read_selected_batch(
            &plan.table,
            &plan.needed,
            &mut materialization,
            &plan.indexed_rows,
            plan.scan_bounds.as_ref(),
            page.as_ref(),
        );
        self.txn.end_statement();
        let Some(mut batch) = batch? else {
            return Ok(None);
        };
        use crate::engine::pg_compat::materialization::limit_error;
        let mut reserve = |bytes: usize| -> Result<()> {
            match materialization.as_deref_mut() {
                Some(limit) => limit.charge(bytes).ok_or_else(limit_error),
                None => Ok(()),
            }
        };
        let row_workspace = if bounded {
            batch.row_workspace_bytes()
        } else {
            0
        };
        reserve(row_workspace.saturating_mul(2))?;

        // One row buffer, filled from the decoded columns, for the predicate,
        // the sort keys and the projected expressions.
        let width = plan.schema_len;
        let mut scratch = vec![Value::Null; width];
        if let Some(pred) = plan.predicate.as_ref().filter(|_| page.is_none()) {
            Self::apply_select_predicate(
                pred,
                &mut batch,
                &plan.needed,
                &mut scratch,
                width,
                bounded,
                &mut reserve,
            )?;
        }
        Self::apply_select_order(
            &plan.keys,
            &mut batch,
            &plan.needed,
            &mut scratch,
            width,
            bounded,
            &mut reserve,
        )?;
        // For unbounded runs (`materialization` is `None`), `page` above was
        // `None`, so `batch` holds every matching row before OFFSET/LIMIT.
        let total_hits_count = batch.row_count;
        Self::apply_select_offset_limit(
            &mut batch,
            plan.limit,
            plan.offset,
            bounded,
            &mut reserve,
        )?;
        // Projection: hand over the decoded column, or evaluate the expression
        // per row into a new buffer.
        let Some(batch) = Self::project_select_batch(
            &plan.projection,
            &plan.needed,
            batch,
            &mut scratch,
            width,
            row_workspace,
            bounded,
            &mut reserve,
        )?
        else {
            return Ok(None);
        };
        Ok(Some((batch, total_hits_count)))
    }

    fn prepare_select_columns(
        &self,
        statement: &Statement,
        bounded: bool,
    ) -> Result<Option<SelectColumnsPlan>> {
        let Statement::Select {
            items,
            from: Some(from),
            join,
            where_pred,
            group_by,
            aliases,
            having,
            order_by,
            limit,
            offset,
            search,
            distinct,
            highlight,
            ctes,
            cross_tables,
            limit_expr,
            offset_expr,
        } = statement
        else {
            return Ok(None);
        };
        if !Self::select_columns_eligible(
            join,
            group_by,
            having,
            search,
            *distinct,
            highlight,
            ctes,
            cross_tables,
            limit_expr,
            offset_expr,
        ) {
            return Ok(None);
        }
        let table = self.qualified_table(from);
        let schema = self.table_schema(&table)?;
        let binder = planner::binder::QueryBinder::new();
        let Some(projection) =
            Self::select_plan_projection(items, aliases, &schema, bounded, &binder)?
        else {
            return Ok(None);
        };
        let Some(predicate) = Self::select_plan_predicate(where_pred.as_ref(), &schema)? else {
            return Ok(None);
        };
        let Some(keys) = Self::select_plan_keys(order_by, &schema, &binder)? else {
            return Ok(None);
        };
        let Some(needed) =
            Self::select_needed_columns(&projection, predicate.as_ref(), &keys, bounded)
        else {
            return Ok(None);
        };
        let Some(meta) = self.table_meta_lookup(&table)? else {
            return Ok(None);
        };
        if !Self::select_types_supported(&meta, &needed, bounded) {
            return Ok(None);
        }
        // A predicate the secondary index can answer already names its rows.
        let indexed_rows = self.select_indexed_rows(&table, &schema, predicate.as_ref(), bounded);
        // No index answered: the scan still narrows itself. A predicate on one
        // fixed-width column is checked against the block's bytes.
        let scan_bounds = match &indexed_rows {
            Some(_) => None,
            None => predicate
                .as_ref()
                .and_then(crate::blocks::ColumnBounds::from_expr),
        };
        let page_end = Self::select_page_end(bounded, order_by.is_empty(), *limit, *offset);
        let filter_columns = Self::select_filter_columns(page_end, predicate.as_ref());
        Ok(Some(SelectColumnsPlan {
            table,
            schema_len: schema.len(),
            projection,
            predicate,
            keys,
            needed,
            indexed_rows,
            scan_bounds,
            page_end,
            filter_columns,
            limit: *limit,
            offset: *offset,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn select_columns_eligible(
        join: &Option<parser::JoinClause>,
        group_by: &[parser::ExprAst],
        having: &Option<Box<parser::Predicate>>,
        search: &Option<Box<parser::SearchClause>>,
        distinct: bool,
        highlight: &[String],
        ctes: &[parser::Cte],
        cross_tables: &[String],
        limit_expr: &Option<parser::ExprAst>,
        offset_expr: &Option<parser::ExprAst>,
    ) -> bool {
        join.is_none()
            && group_by.is_empty()
            && having.is_none()
            && search.is_none()
            && !distinct
            && highlight.is_empty()
            && ctes.is_empty()
            && cross_tables.is_empty()
            && limit_expr.is_none()
            && offset_expr.is_none()
    }

    fn select_plan_projection(
        items: &[parser::SelectItem],
        aliases: &[Option<String>],
        schema: &[String],
        bounded: bool,
        binder: &planner::binder::QueryBinder,
    ) -> Result<Option<Vec<SelectColumnOut>>> {
        let mut projection: Vec<SelectColumnOut> = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let label = aliases.get(i).cloned().flatten();
            match item {
                parser::SelectItem::Star => {
                    for (pos, name) in schema.iter().enumerate() {
                        projection.push(SelectColumnOut::Column {
                            pos,
                            label: name.clone(),
                        });
                    }
                }
                parser::SelectItem::Column(name) => {
                    let base = name.rsplit('.').next().unwrap_or(name.as_str());
                    let Some(pos) = schema.iter().position(|c| c == base) else {
                        return Ok(None);
                    };
                    projection.push(SelectColumnOut::Column {
                        pos,
                        label: label.unwrap_or_else(|| base.to_string()),
                    });
                }
                parser::SelectItem::Expr(ast) => {
                    let expr = binder.bind_expression(ast, schema)?;
                    projection.push(SelectColumnOut::Expr {
                        expr,
                        label: label.unwrap_or_else(|| planner::item_label(item)),
                    });
                }
                parser::SelectItem::Literal(literal) if bounded => {
                    projection.push(SelectColumnOut::Expr {
                        expr: Expr::Literal(Value::from_literal(literal)),
                        label: label.unwrap_or_else(|| planner::item_label(item)),
                    });
                }
                _ => return Ok(None),
            }
        }
        if projection.is_empty() {
            return Ok(None);
        }
        Ok(Some(projection))
    }

    fn select_plan_predicate(
        where_pred: Option<&parser::Predicate>,
        schema: &[String],
    ) -> Result<Option<Option<Expr>>> {
        // `filter_text`/`filter_fulltext` are answered by a full-text index and
        // may carry an `@index` hint. The columnar path below evaluates the
        // predicate row by row against the column, which silently ignores the
        // hint, so hand these statements to the general path.
        let Some(pred) = where_pred else {
            return Ok(Some(None));
        };
        if has_fulltext_call(pred) {
            return Ok(None);
        }
        Ok(Some(Some(planner::predicate_expr(pred, schema)?)))
    }

    fn select_plan_keys(
        order_by: &[parser::OrderKey],
        schema: &[String],
        binder: &planner::binder::QueryBinder,
    ) -> Result<Option<Vec<(Expr, bool)>>> {
        let mut keys: Vec<(Expr, bool)> = Vec::with_capacity(order_by.len());
        for key in order_by {
            let expr = match &key.expr {
                Some(ast) => binder.bind_expression(ast, schema)?,
                None => {
                    let base = key.column.rsplit('.').next().unwrap_or(key.column.as_str());
                    let Some(pos) = schema.iter().position(|c| c == base) else {
                        return Ok(None);
                    };
                    Expr::Column(pos)
                }
            };
            keys.push((expr, key.asc));
        }
        Ok(Some(keys))
    }

    fn select_needed_columns(
        projection: &[SelectColumnOut],
        predicate: Option<&Expr>,
        keys: &[(Expr, bool)],
        bounded: bool,
    ) -> Option<Vec<usize>> {
        let mut needed: Vec<usize> = Vec::new();
        for out in projection {
            match out {
                SelectColumnOut::Column { pos, .. } => needed.push(*pos),
                // An expression reads columns the projection does not name.
                SelectColumnOut::Expr { expr, .. } => predicate_columns(expr, &mut needed),
            }
        }
        if let Some(pred) = predicate {
            predicate_columns(pred, &mut needed);
        }
        for (key, _) in keys {
            predicate_columns(key, &mut needed);
        }
        needed.sort_unstable();
        needed.dedup();
        if needed.is_empty() && !bounded {
            return None;
        }
        Some(needed)
    }

    fn select_types_supported(meta: &catalog::TableMeta, needed: &[usize], bounded: bool) -> bool {
        // Only scalar and text columns are packed from column buffers; an
        // embedding / tensor / sparse / array column has its own wire encoding.
        for pos in needed {
            let Some(declared) = meta.types.get(*pos) else {
                return false;
            };
            let up = declared.trim().to_ascii_uppercase();
            let base = up
                .split('(')
                .next()
                .unwrap_or("")
                .split(',')
                .next()
                .unwrap_or("")
                .trim();
            let known = COLUMNAR_TYPES.contains(&base);
            if !known && !(bounded && crate::blocks::column_type_of(declared).is_some()) {
                return false;
            }
        }
        true
    }

    fn select_indexed_rows(
        &self,
        table: &str,
        schema: &[String],
        predicate: Option<&Expr>,
        bounded: bool,
    ) -> Option<Vec<u64>> {
        if bounded {
            return None;
        }
        let expr = predicate?;
        self.indexed_predicate_rows(table, schema, expr)
    }

    fn select_page_end(
        bounded: bool,
        order_empty: bool,
        limit: Option<u64>,
        offset: Option<u64>,
    ) -> Option<usize> {
        if !bounded || !order_empty {
            return None;
        }
        limit.map(|limit| {
            if limit == 0 {
                0
            } else {
                (offset.unwrap_or(0) as usize).saturating_add(limit as usize)
            }
        })
    }

    fn select_filter_columns(page_end: Option<usize>, predicate: Option<&Expr>) -> Vec<usize> {
        let mut filter_columns = Vec::new();
        if page_end.is_none() {
            return filter_columns;
        }
        let Some(predicate) = predicate else {
            return filter_columns;
        };
        predicate_columns(predicate, &mut filter_columns);
        filter_columns.sort_unstable();
        filter_columns.dedup();
        filter_columns
    }

    #[allow(clippy::too_many_arguments)]
    fn read_selected_batch(
        &self,
        table: &str,
        needed: &[usize],
        materialization: &mut Option<
            &mut crate::engine::pg_compat::materialization::Materialization,
        >,
        indexed_rows: &Option<Vec<u64>>,
        scan_bounds: Option<&crate::blocks::ColumnBounds>,
        page: Option<&crate::blocks::BoundedPage<'_>>,
    ) -> Result<Option<Batch>> {
        match (materialization.as_deref_mut(), indexed_rows) {
            (Some(limit), _) => {
                self.read_columns_batch_bounded(table, needed, scan_bounds, limit, page)
            }
            (None, Some(ids)) => match self.read_columns_batch_for_rows(table, needed, ids)? {
                Some(batch) => Ok(Some(batch)),
                None => self.read_columns_batch(table, needed, scan_bounds),
            },
            (None, None) => self.read_columns_batch(table, needed, scan_bounds),
        }
    }

    fn fill_select_row(
        scratch: &mut [Value],
        batch: &Batch,
        needed: &[usize],
        r: usize,
        width: usize,
    ) {
        for (c, pos) in needed.iter().enumerate() {
            if *pos < width {
                scratch[*pos] = batch.data[c].value_at(r);
            }
        }
    }

    fn apply_select_predicate<R: FnMut(usize) -> Result<()>>(
        pred: &Expr,
        batch: &mut Batch,
        needed: &[usize],
        scratch: &mut [Value],
        width: usize,
        bounded: bool,
        reserve: &mut R,
    ) -> Result<()> {
        reserve(batch.row_count.saturating_mul(8))?;
        // Column-at-a-time first, including LIKE with a simple literal pattern.
        // Other LIKE patterns, IN, functions, and comparisons of two columns
        // fall back to the row path.
        let column_of = |pos: usize| needed.iter().position(|p| *p == pos);
        let mask = match crate::columnar_filter::select_predicate_mask(pred, batch, &column_of) {
            Some(mask) => crate::columnar_filter::matches(&mask),
            None => {
                let mut mask = Vec::with_capacity(batch.row_count);
                for r in 0..batch.row_count {
                    Self::fill_select_row(scratch, batch, needed, r, width);
                    mask.push(pred.eval_predicate(scratch));
                }
                mask
            }
        };
        if !mask.iter().any(|k| !k) {
            return Ok(());
        }
        if bounded {
            reserve(batch.allocated_bytes())?;
        }
        batch.retain(&mask);
        Ok(())
    }

    fn apply_select_order<R: FnMut(usize) -> Result<()>>(
        keys: &[(Expr, bool)],
        batch: &mut Batch,
        needed: &[usize],
        scratch: &mut [Value],
        width: usize,
        bounded: bool,
        reserve: &mut R,
    ) -> Result<()> {
        if keys.is_empty() || batch.row_count <= 1 {
            return Ok(());
        }
        reserve(batch.row_count.saturating_mul(size_of::<usize>() * 2))?;
        let mut order: Vec<usize> = (0..batch.row_count).collect();
        let column_of = |pos: usize| needed.iter().position(|p| *p == pos);
        // A key that is a plain column is read straight off its decoded buffer
        // (`crate::columnar_order`): no row materialisation, no `Value` clone,
        // and varchar keys are borrowed rather than copied per row.
        let sort_keys: Option<Vec<crate::columnar_order::SortKey>> = keys
            .iter()
            .map(|(key, _)| crate::columnar_order::sort_key(key, batch, &column_of))
            .collect();
        match sort_keys {
            Some(sort_keys) => {
                order.sort_by(|a, b| Self::compare_columnar_order(*a, *b, keys, &sort_keys));
            }
            None => {
                if bounded {
                    let keys_bytes = batch
                        .allocated_bytes()
                        .saturating_add(batch.row_count.saturating_mul(size_of::<Value>()));
                    reserve(keys_bytes.saturating_mul(keys.len()))?;
                }
                let values = Self::select_order_values(keys, batch, needed, scratch, width);
                order.sort_by(|a, b| Self::compare_value_order(*a, *b, keys, &values));
            }
        }
        if bounded {
            reserve(batch.allocated_bytes())?;
        }
        batch.permute(&order);
        Ok(())
    }

    fn compare_columnar_order(
        a: usize,
        b: usize,
        keys: &[(Expr, bool)],
        sort_keys: &[crate::columnar_order::SortKey],
    ) -> std::cmp::Ordering {
        for (k, (_, asc)) in keys.iter().enumerate() {
            // `compare` orders NULL before non-NULL, so the direction's
            // `reverse` below makes DESC NULLS LAST - the row path's rule.
            let ord = sort_keys[k].compare(a, b);
            if ord != std::cmp::Ordering::Equal {
                return if *asc { ord } else { ord.reverse() };
            }
        }
        a.cmp(&b)
    }

    fn select_order_values(
        keys: &[(Expr, bool)],
        batch: &Batch,
        needed: &[usize],
        scratch: &mut [Value],
        width: usize,
    ) -> Vec<Vec<Value>> {
        let mut values: Vec<Vec<Value>> = Vec::with_capacity(keys.len());
        for (key, _) in keys {
            let mut column = Vec::with_capacity(batch.row_count);
            for r in 0..batch.row_count {
                Self::fill_select_row(scratch, batch, needed, r, width);
                column.push(key.eval(scratch));
            }
            values.push(column);
        }
        values
    }

    fn compare_value_order(
        a: usize,
        b: usize,
        keys: &[(Expr, bool)],
        values: &[Vec<Value>],
    ) -> std::cmp::Ordering {
        for (k, (_, asc)) in keys.iter().enumerate() {
            let x = &values[k][a];
            let y = &values[k][b];
            // Row-path rule: NULL before non-NULL; incomparable pairs compare
            // as text.
            let ord = crate::engine::state::compare_values(x, y);
            if ord != std::cmp::Ordering::Equal {
                return if *asc { ord } else { ord.reverse() };
            }
        }
        a.cmp(&b)
    }

    fn apply_select_offset_limit<R: FnMut(usize) -> Result<()>>(
        batch: &mut Batch,
        limit: Option<u64>,
        offset: Option<u64>,
        bounded: bool,
        reserve: &mut R,
    ) -> Result<()> {
        let skip = offset.unwrap_or(0) as usize;
        let skip = skip.min(batch.row_count);
        let take = match limit {
            Some(n) => (n as usize).min(batch.row_count - skip),
            None => batch.row_count - skip,
        };
        if skip == 0 && take == batch.row_count {
            return Ok(());
        }
        if bounded {
            reserve(batch.allocated_bytes().saturating_add(batch.row_count))?;
        }
        let keep: Vec<bool> = (0..batch.row_count)
            .map(|r| r >= skip && r < skip + take)
            .collect();
        batch.retain(&keep);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn project_select_batch<R: FnMut(usize) -> Result<()>>(
        projection: &[SelectColumnOut],
        needed: &[usize],
        mut batch: Batch,
        scratch: &mut [Value],
        width: usize,
        row_workspace: usize,
        bounded: bool,
        reserve: &mut R,
    ) -> Result<Option<Batch>> {
        let mut data = Vec::with_capacity(projection.len());
        let mut labels = Vec::with_capacity(projection.len());
        let pure_projection = projection
            .iter()
            .all(|out| matches!(out, SelectColumnOut::Column { .. }));
        let mut uses = vec![0usize; batch.width()];
        if pure_projection {
            for out in projection {
                let SelectColumnOut::Column { pos, .. } = out else {
                    unreachable!()
                };
                let Some(index) = needed.iter().position(|p| p == pos) else {
                    return Ok(None);
                };
                uses[index] += 1;
            }
        }
        for out in projection {
            match out {
                SelectColumnOut::Column { pos, label } => {
                    let Some(c) = needed.iter().position(|p| p == pos) else {
                        return Ok(None);
                    };
                    if pure_projection && uses[c] == 1 {
                        data.push(std::mem::replace(&mut batch.data[c], ColumnData::empty()));
                    } else {
                        if bounded {
                            reserve(batch.data[c].allocated_bytes())?;
                        }
                        data.push(batch.data[c].clone());
                    }
                    if pure_projection {
                        uses[c] -= 1;
                    }
                    labels.push(label.clone());
                }
                SelectColumnOut::Expr { expr, label } => {
                    let column = Self::eval_select_expr_column(
                        expr,
                        &batch,
                        needed,
                        scratch,
                        width,
                        row_workspace,
                        bounded,
                        reserve,
                    )?;
                    data.push(column);
                    labels.push(label.clone());
                }
            }
        }
        let row_count = batch.row_count;
        Ok(Some(Batch::new(labels, data, row_count)))
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_select_expr_column<R: FnMut(usize) -> Result<()>>(
        expr: &Expr,
        batch: &Batch,
        needed: &[usize],
        scratch: &mut [Value],
        width: usize,
        row_workspace: usize,
        bounded: bool,
        reserve: &mut R,
    ) -> Result<ColumnData> {
        // The column's type is decided from **all** the values: a JSON number
        // can be an integer in one row and a float in the next.
        reserve(batch.row_count.saturating_mul(size_of::<Value>()))?;
        let mut values: Vec<Value> = Vec::with_capacity(batch.row_count);
        for r in 0..batch.row_count {
            Self::fill_select_row(scratch, batch, needed, r, width);
            reserve(match expr {
                Expr::Literal(Value::Str(value)) => value.len(),
                _ => row_workspace,
            })?;
            values.push(expr.eval(scratch));
        }
        if bounded {
            let bytes = values
                .iter()
                .map(|value| match value {
                    Value::Str(value) => value.len().saturating_mul(2).saturating_add(16),
                    _ => 16,
                })
                .fold(0usize, usize::saturating_add);
            reserve(bytes)?;
        }
        Ok(ColumnData::from_values(&values))
    }

    /// Resolves unqualified table names to `<current_db>.<name>`; a name that
    /// already contains a `.` is taken as fully qualified.
    pub(crate) fn qualify_tables(&self, stmt: &Statement) -> Statement {
        self.qualify_tables_in(stmt, &[])
    }

    /// [`Self::qualify_tables`] with the CTE aliases that are visible from an
    /// enclosing `WITH` clause. A CTE reference is a query-local name, not a
    /// catalog table, so it must never be qualified (or view-expanded).
    pub(crate) fn qualify_tables_in(&self, stmt: &Statement, outer_ctes: &[String]) -> Statement {
        let db = self.db();
        let mut s = stmt.clone();
        match &mut s {
            Statement::CreateTable { name, .. }
            | Statement::DropTable { name, .. }
            | Statement::DropView { name, .. }
            | Statement::CreateCollection { name, .. }
            | Statement::DropCollection { name, .. } => *name = qualified_table_name(&db, name),
            Statement::CreateTableAs { name, query, .. } => {
                *name = qualified_table_name(&db, name);
                **query = self.qualify_tables_in(query, outer_ctes);
            }
            Statement::CreateView { name, query, .. } => {
                *name = qualified_table_name(&db, name);
                **query = self.qualify_tables_in(query, outer_ctes);
            }
            Statement::Insert { table, .. }
            | Statement::Delete { table, .. }
            | Statement::Update { table, .. }
            | Statement::AlterTableAdd { table, .. }
            | Statement::AlterTableDropColumn { table, .. }
            | Statement::ShowTableColumns { table }
            | Statement::ShowTable { table }
            | Statement::ShowTableIndex { table, .. }
            | Statement::Describe { table }
            | Statement::Copy { table, .. }
            | Statement::CreateIndex { table, .. }
            | Statement::DropIndex {
                table: Some(table), ..
            }
            | Statement::CreateSnapshot { table, .. } => *table = qualified_table_name(&db, table),
            Statement::InsertSelect { table, query, .. } => {
                *table = qualified_table_name(&db, table);
                **query = self.qualify_tables_in(query, outer_ctes);
            }
            Statement::RenameTable { table, new_name } => {
                *table = qualified_table_name(&db, table);
                *new_name = qualified_table_name(&db, new_name);
            }
            Statement::Select {
                from,
                join,
                ctes,
                cross_tables,
                ..
            } => {
                self.qualify_select_targets(from, join, ctes, cross_tables, outer_ctes, &db);
            }
            Statement::Explain { inner, .. } => {
                let inner_q = self.qualify_tables_in(inner.as_ref(), outer_ctes);
                **inner = inner_q;
            }
            _ => {}
        }
        s
    }

    fn qualify_select_targets(
        &self,
        from: &mut Option<String>,
        join: &mut Option<JoinClause>,
        ctes: &mut [parser::Cte],
        cross_tables: &mut [String],
        outer_ctes: &[String],
        db: &str,
    ) {
        let cte_names: Vec<String> = ctes.iter().map(|c| c.alias.to_ascii_lowercase()).collect();
        let is_cte = |name: &str| {
            let name = name.to_ascii_lowercase();
            outer_ctes.contains(&name) || cte_names.contains(&name)
        };
        // A CTE query sees only the bindings that precede it.
        for i in 0..ctes.len() {
            let mut visible = outer_ctes.to_vec();
            visible.extend(cte_names[..i].iter().cloned());
            *ctes[i].query = self.qualify_tables_in(ctes[i].query.as_ref(), &visible);
        }
        if let Some(t) = from.as_mut() {
            // A derived table holds the subquery's SQL, not a table name.
            // (A table may legitimately be called `select3`, so require the
            // keyword and its trailing space.)
            if !t.trim_start().to_ascii_uppercase().starts_with("SELECT ") && !is_cte(t) {
                *t = qualified_table_name(db, t);
            }
        }
        for table in cross_tables {
            if !is_cte(table)
                && !table
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("SELECT ")
            {
                *table = qualified_table_name(db, table);
            }
        }
        if let Some(j) = join.as_mut() {
            if !is_cte(&j.table) {
                j.table = qualified_table_name(db, &j.table);
            }
        }
    }

    /// `QueryContext::QueryStatement`: a **retryable** conflict re-runs the
    /// whole statement against a fresh transaction
    /// (`query_context_impl.cpp:114-121`), and a non-retryable one goes back to
    /// the client (4005).
    ///
    /// The reference retries without a bound (the conflicting transaction
    /// finishes and the retry sees it, so the loop converges). The bound here
    /// only keeps a statement that conflicts with itself from spinning: the
    /// retry is given up after a thousand turns, and a turn that saw no commit
    /// at all yields the CPU first.
    pub(crate) async fn execute_stmt_retrying(
        &self,
        stmt: &Statement,
        sql: &str,
    ) -> Result<QueryResult> {
        let mut last = String::new();
        for _ in 0..RETRY_LIMIT {
            let before = self.txn.current_ts();
            match self.execute_stmt(stmt, sql).await {
                Err(Error::TxnConflict(reason)) if !txn::observed_wal_attempt() => {
                    last = reason;
                    // `QueryStatementInternal` begins a new transaction for the
                    // retry, so the statement spends another txn id.
                    self.txn.end_statement();
                    self.txn.ensure_statement_id();
                    // The conflicting transaction may still be committing: wait
                    // for its bottom half to publish instead of spinning, which
                    // on a current-thread runtime would starve that very commit.
                    self.txn.wait_bottom_progress(before).await;
                    continue;
                }
                Err(error @ Error::TxnConflictNoRetry(_)) => return Err(error),
                other => return other,
            }
        }
        Err(Error::TxnConflict(format!(
            "the statement kept conflicting for {RETRY_LIMIT} attempts (last: {last}; {})",
            self.txn.conflict_give_up_context()
        )))
    }

    /// Runs one statement with the query registry open around it (C++
    /// `QueryContext::QueryStatement`, `query_context_impl.cpp:180-205`): the
    /// statement is visible to `SHOW QUERIES` while it runs, and its wall-clock
    /// duration moves to the profile history when it returns — including on the
    /// error path, because the guard deregisters on drop.
    pub(crate) async fn execute_stmt(&self, stmt: &Statement, sql: &str) -> Result<QueryResult> {
        // Admission, before anything about the statement is planned or
        // allocated - `execute_stmt_inner` below is where the logical plan is
        // built, and by then the binder has already materialised column lists,
        // predicates and search parameters.
        //
        // This sits below `execute_statements` on purpose rather than being
        // repeated per statement arm: every statement reaches here (the SQL
        // path, the retrying wrapper, the internal builds that go through a
        // `Statement`), so the ceiling is checked once, at the point where a
        // refusal costs nothing.
        //
        // The class decides the gate: a write or a search reclaims and refuses
        // (`admit_statement`); a plain `SELECT` does not, because it is what an
        // operator reads the engine with while memory is already tight.
        if invalidates_result_cache(stmt) || is_search(stmt) {
            self.admit_statement().await?;
        }
        let _query = self.begin_query(stmt, sql);
        // `NewTxnManager::BeginTxnShared`: a statement reads the state as of the
        // clock when it started, so a commit that lands while it runs is not
        // half-visible (`NewTxn::BeginTS`, `new_txn_manager_impl.cpp:113`).
        //
        // A task-local scope, not a guard: the statement is resumed on whichever
        // runtime worker is free, so a thread-local set here would not be the
        // value the rest of the statement reads.
        // Sample and publish this statement's read timestamp atomically with
        // the checkpoint's fold cutoff selection: a patch committed after it
        // must stay an overlay until the statement is done.
        let (read_ts, _active_read) = self.begin_read_snapshot();
        // Boxed: `execute_stmt_inner` is the huge match, and inlining it here
        // leaves its whole state machine in the frame of every caller up the
        // chain - `execute` already boxes the two choke points above, and a
        // deep-JSON statement that recurses (the JSON depth test) then runs out
        // of a 2 MiB test thread's stack (AGENTS.md §7.7).
        let inner: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<QueryResult>> + Send + '_>,
        > = Box::pin(crate::engine::state::with_query_cache(
            self.execute_stmt_inner(stmt),
        ));
        let mut res = crate::engine::state::with_read_ts(read_ts, inner).await?;
        if let Statement::Select {
            highlight,
            search,
            from,
            ..
        } = stmt
        {
            if !highlight.is_empty() {
                self.apply_highlights(&mut res, highlight, search.as_deref(), from.as_deref())?;
            }
        }
        Ok(res)
    }

    pub(crate) async fn execute_stmt_inner(&self, stmt: &Statement) -> Result<QueryResult> {
        if let Some(result) = self.execute_stmt_schema_ddl(stmt).await {
            return result;
        }
        if let Some(result) = self.execute_stmt_snapshot(stmt).await {
            return result;
        }
        if let Some(result) = self.execute_stmt_data(stmt).await {
            return result;
        }
        if let Some(result) = self.execute_stmt_meta(stmt).await {
            return result;
        }
        Err(Error::Unrecoverable("Unknown statement type".to_string()))
    }

    async fn execute_stmt_schema_ddl(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        Some(match stmt {
            Statement::CreateTable { .. } => self.stmt_create_table(stmt).await,
            Statement::RenameTable { .. } => self.stmt_rename_table(stmt).await,
            Statement::AlterTableDropColumn { .. } => self.stmt_alter_table_drop_column(stmt).await,
            Statement::AlterTableAdd { .. } => self.stmt_alter_table_add(stmt).await,
            Statement::CreateDatabase {
                name,
                if_not_exists,
            } => self.stmt_create_database(name, *if_not_exists).await,
            Statement::DropDatabase { .. } => self.stmt_drop_database(stmt).await,
            // A collection is the legacy alias of a table: the reference's
            // `PhysicalCreateCollection`/`PhysicalDropCollection` only check
            // that the node is writable and acknowledge with `OK`.
            Statement::CreateCollection { .. } => {
                Ok(QueryResult::values(vec!["OK".to_string()], Vec::new()))
            }
            Statement::DropCollection { .. } => {
                Ok(QueryResult::values(vec!["OK".to_string()], Vec::new()))
            }
            Statement::DropTable { name, if_exists } => {
                self.drop_table_direct(name, *if_exists).await
            }
            Statement::CreateIndex { .. } => self.stmt_create_index(stmt).await,
            Statement::DropIndex {
                name,
                table,
                if_exists,
            } => {
                self.stmt_drop_index(name, table.as_deref(), *if_exists)
                    .await
            }
            // The reference has no `CREATE TABLE … AS SELECT`: the statement
            // reaches its binder as a table definition without columns and
            // fails there (`Status::NoColumnDefined`).
            Statement::CreateTableAs { name, .. } => {
                // `CreateTableInfo::table_name_`, not the qualified name.
                let table = name.rsplit('.').next().unwrap_or(name.as_str());
                Err(Error::NoColumnDefined(format!(
                    "Try to define Table {table} without any column."
                )))
            }
            // The reference has no view implementation: `PhysicalCreateView` is
            // an empty stub and the DDL dispatch does not know the statement,
            // so both statements die in
            // `UnrecoverableException("Unknown DDL type")`.
            Statement::CreateView { .. } | Statement::DropView { .. } => {
                Err(Error::Unrecoverable("Unknown DDL type".to_string()))
            }
            _ => return None,
        })
    }

    async fn execute_stmt_snapshot(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        Some(match stmt {
            Statement::CreateSnapshot { name, table } => {
                Self::snapshot_result(self.create_table_snapshot(&self.db(), table, name).await)
            }
            Statement::CreateDatabaseSnapshot { name, database } => {
                Self::snapshot_result(self.create_database_snapshot(name, database).await)
            }
            Statement::CreateSystemSnapshot { name } => {
                Self::snapshot_result(self.create_system_snapshot(name).await)
            }
            Statement::DropSnapshot { name } => Self::snapshot_result(self.drop_snapshot(name)),
            Statement::RestoreSnapshot { name } => {
                Self::snapshot_result(self.restore_table_snapshot(name).await)
            }
            Statement::RestoreDatabaseSnapshot { name } => {
                Self::snapshot_result(self.restore_database_snapshot(name).await)
            }
            Statement::RestoreSystemSnapshot { name } => {
                Self::snapshot_result(self.restore_system_snapshot(name).await)
            }
            _ => return None,
        })
    }

    fn snapshot_result(result: Result<()>) -> Result<QueryResult> {
        result.map(|()| QueryResult::values(vec![], Vec::new()))
    }

    async fn execute_stmt_data(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        Some(match stmt {
            Statement::InsertSelect {
                table,
                columns,
                query,
            } => {
                self.insert_from_select(table, columns.as_deref(), query)
                    .await
            }
            Statement::Insert {
                table,
                columns,
                rows,
            } => {
                self.insert_literals_inner(table, columns.as_deref(), rows.clone(), false)
                    .await
            }
            Statement::Delete { .. } => self.stmt_delete(stmt).await,
            Statement::Update { .. } => self.stmt_update(stmt).await,
            Statement::Select { .. } => self.stmt_select(stmt).await,
            // EXPLAIN only describes a plan; it must not execute the statement,
            // but binding the plan surfaces a missing relation.
            Statement::Explain { .. } => self.stmt_explain(stmt).await,
            Statement::Copy { .. } => self.stmt_copy(stmt).await,
            Statement::Describe { table } => self.describe_table(table).await,
            _ => return None,
        })
    }

    async fn execute_stmt_meta(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        Some(match stmt {
            // `USE` is handled by `execute`; reaching here is a no-op.
            Statement::Use { .. } => Ok(QueryResult::values(vec![], Vec::new())),
            Statement::Utility { .. } => Ok(QueryResult::values(vec![], Vec::new())),
            Statement::Show { .. } => self.stmt_show(stmt).await,
            Statement::ShowTableIndex { table, index } => self.stmt_show_table_index(table, index),
            Statement::ShowTableColumns { table } => self
                .table_column_display_rows(table)
                .await
                .map(|rows| QueryResult::values(vec![], rows)),
            // `SHOW TABLE <t>`: two columns (`name`, `value`) with the six
            // label/value rows from `physical_show_table_impl.cpp`.
            Statement::ShowTable { table } => self.stmt_show_table(table).await,
            Statement::ShowVariable { key } => self.stmt_show_variable(key),
            Statement::SetConfig { key, value } => self.stmt_set_config(key, value),
            // C++ `PhysicalFlush`: `DATA` runs a checkpoint, `CATALOG` the
            // catalog-store flush, and the other two are "not supported".
            Statement::Flush { kind } => self.stmt_flush(*kind).await,
            _ => return None,
        })
    }

    async fn stmt_create_database(&self, name: &str, if_not_exists: bool) -> Result<QueryResult> {
        let db_name = name.to_string();
        self.ddl_commit_typed(
            TxnOp::CreateDatabase {
                db: name.to_string(),
            },
            || self.storage.catalog.create_database(name, if_not_exists),
            move |batch| crate::wal_bridge::create_database_command_from_batch(batch, &db_name),
        )
        .await?;
        Ok(QueryResult::CreatedDatabase {
            name: name.to_string(),
        })
    }

    async fn stmt_drop_index(
        &self,
        name: &str,
        table: Option<&str>,
        if_exists: bool,
    ) -> Result<QueryResult> {
        let DropIndexTarget::Table(table) =
            self.drop_index_resolve_table(name, table, if_exists)?
        else {
            return Ok(QueryResult::DroppedIndex {
                name: name.to_string(),
                existed: false,
            });
        };
        let dropped = {
            let cmd_table = table.clone();
            let cmd_name = name.to_string();
            let drop_table = table.clone();
            self.ddl_commit_typed_then(
                TxnOp::DropIndex {
                    table: table.clone(),
                    index: name.to_string(),
                },
                || self.storage.catalog.drop_index(&table, name),
                move |batch| Self::drop_index_command(&cmd_table, &cmd_name, batch),
                move |engine: &Engine, dropped| {
                    if let Some(id) = dropped.and_then(|d| d.index_id) {
                        // Clear only the record actually marked under the table
                        // DDL lock: an index id is unique within the table.
                        engine.drop_index_storage(&drop_table, DropScope::Record(id));
                    }
                },
            )
            .await?
        };
        Ok(QueryResult::DroppedIndex {
            name: name.to_string(),
            existed: dropped.is_some(),
        })
    }

    fn drop_index_resolve_table(
        &self,
        name: &str,
        table: Option<&str>,
        if_exists: bool,
    ) -> Result<DropIndexTarget> {
        // `ON <table>` names the one index to drop. Without it (the reference
        // does not accept that spelling) the name must be unique: two tables
        // may each have an index of this name.
        let Some(target) = table else {
            return self.drop_index_owner_by_name(name, if_exists);
        };
        // `ON <table>`: the target must be a live table, whether or not the
        // index exists. This matches the reference, which reports
        // TABLE_NOT_EXIST before it honours `IF EXISTS`.
        if self.table_meta_lookup(target)?.is_none() {
            return Err(Error::Invalid(format!("table '{target}' does not exist")));
        }
        let exists = self
            .storage
            .catalog
            .indexes_of_table(target)?
            .iter()
            .any(|im| im.name == name);
        if !exists {
            return Self::drop_index_missing(name, if_exists);
        }
        Ok(DropIndexTarget::Table(target.to_string()))
    }

    fn drop_index_missing(name: &str, if_exists: bool) -> Result<DropIndexTarget> {
        if if_exists {
            return Ok(DropIndexTarget::NotExisted);
        }
        Err(Error::Invalid(format!("index '{name}' does not exist")))
    }

    fn drop_index_owner_by_name(&self, name: &str, if_exists: bool) -> Result<DropIndexTarget> {
        // No `ON <table>`: the name may be used by several tables, so look it
        // up once and prefer the session's active database before reporting a
        // cross-database ambiguity.
        let all_owners: Vec<String> = self
            .storage
            .catalog
            .list_indexes()?
            .into_iter()
            .filter(|im| im.name == name)
            .map(|im| im.table)
            .collect();
        let session_db = self.db().to_ascii_lowercase();
        let in_session_db: Vec<String> = all_owners
            .iter()
            .filter(|t| {
                t.split_once('.')
                    .is_some_and(|(db, _)| db.eq_ignore_ascii_case(&session_db))
            })
            .cloned()
            .collect();
        let owners = if in_session_db.is_empty() {
            all_owners
        } else {
            in_session_db
        };
        let Some(first) = owners.first().cloned() else {
            return Self::drop_index_missing(name, if_exists);
        };
        if owners.iter().any(|t| *t != first) {
            let tables: Vec<&str> = owners.iter().map(String::as_str).collect();
            return Err(Error::Invalid(format!(
                "index '{name}' exists on more than one table ({}); \
                 use DROP INDEX {name} ON <table>",
                tables.join(", ")
            )));
        }
        Ok(DropIndexTarget::Table(first))
    }

    fn stmt_show_table_index(&self, table: &str, index: &str) -> Result<QueryResult> {
        if self.storage.catalog.index_by_name(table, index)?.is_none() {
            return Err(Error::Invalid(format!(
                "index '{index}' does not exist on '{table}'"
            )));
        }
        Ok(QueryResult::values(vec![], Vec::new()))
    }

    async fn stmt_show_table(&self, table: &str) -> Result<QueryResult> {
        let meta = self.display_table_meta(table).await?;
        let (db, name) = table.split_once('.').unwrap_or(("default_db", table));
        Ok(QueryResult::values(
            vec!["name".to_string(), "value".to_string()],
            text_rows(vec![
                vec!["database_name".to_string(), db.to_string()],
                vec!["table_name".to_string(), name.to_string()],
                vec!["table_comment".to_string(), String::new()],
                vec!["storage_directory".to_string(), String::new()],
                vec!["column_count".to_string(), meta.columns.len().to_string()],
                vec!["segment_count".to_string(), "0".to_string()],
            ]),
        ))
    }

    fn stmt_show_variable(&self, key: &str) -> Result<QueryResult> {
        let cache_var = key.to_ascii_lowercase();
        if cache_var.starts_with("cache_result") && !self.result_cache_enabled() {
            return Err(Error::Invalid(format!(
                "variable '{key}' is unavailable while result_cache is off"
            )));
        }
        let v = if cache_var == "cache_result_num" {
            self.result_cache.lock().unwrap().len().to_string()
        } else {
            self.context
                .config
                .lock()
                .unwrap()
                .get(&key.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| "0".to_string())
        };
        Ok(QueryResult::values(vec![], vec![vec![Value::Str(v)]]))
    }

    fn stmt_set_config(&self, key: &str, value: &str) -> Result<QueryResult> {
        // a known key with an out-of-range/malformed value is rejected
        if let Some(msg) = invalid_config_value(key, value) {
            return Err(Error::Invalid(msg));
        }
        // cache knobs cannot be changed while the cache is off
        if key.to_ascii_lowercase().starts_with("cache_result")
            && value != "off"
            && !self.result_cache_enabled()
        {
            return Err(Error::Invalid(format!(
                "config '{key}' is unavailable while result_cache is off"
            )));
        }
        let key = key.to_ascii_lowercase();
        let bias = match key.as_str() {
            "time_zone_bias" => Some(value.trim().parse::<i32>().ok()),
            "time_zone" => Some(common::datetime::time_zone_bias_from_str(value)),
            _ => None,
        };
        let bias = bias
            .map(|hours| {
                hours
                    .filter(|h| (-12..=12).contains(h))
                    .ok_or_else(|| {
                        Error::Invalid(format!(
                            "invalid value '{value}' for {key} (expected a time zone bias from -12 to 12 hours)"
                        ))
                    })
            })
            .transpose()?;
        let clear_cache = key == "result_cache" && value.eq_ignore_ascii_case("clear");
        {
            let mut config = self.context.config.lock().unwrap();
            config.insert(key, value.to_string());
            if let Some(hours) = bias {
                // Apply the same validated value while the settings lock
                // serializes writes.
                common::datetime::set_time_zone_bias_hours(hours);
            }
        }
        // `SET CONFIG result_cache "clear"` empties the cache.
        if clear_cache {
            self.result_cache.lock().unwrap().clear();
            self.plan_cache.clear();
        }
        Ok(QueryResult::values(vec![], Vec::new()))
    }

    async fn stmt_flush(&self, kind: parser::ast::FlushKind) -> Result<QueryResult> {
        match kind {
            parser::ast::FlushKind::Data => self.flush().await?,
            parser::ast::FlushKind::Catalog => {
                self.ensure_writable()?;
                self.txn.flush().await?;
            }
            parser::ast::FlushKind::Log => return Err(Error::NotSupport("Flush log".into())),
            parser::ast::FlushKind::Buffer => return Err(Error::NotSupport("Flush buffer".into())),
        }
        Ok(QueryResult::values(vec![], Vec::new()))
    }

    /// Rejects a declared vector-like dimension the engine cannot store: a zero
    /// dimension and an embedding wider than 16384. A sparse column may declare
    /// zero and fail at search time instead.
    fn validate_declared_dimension(name: &str, type_text: &str) -> Result<()> {
        if !declares_dimension(type_text) {
            return Ok(());
        }
        let Some(d) = type_dim_deep(type_text) else {
            return Ok(());
        };
        let up = type_text.to_ascii_uppercase();
        if up.starts_with("SPARSE(") {
            return Ok(());
        }
        let embedding = up.contains("EMBEDDING") || up.contains("VECTOR");
        if d == 0 || (embedding && d > 16384) {
            return Err(Error::Invalid(format!(
                "invalid embedding dimension {d} for column '{name}'"
            )));
        }
        Ok(())
    }

    /// `Statement::CreateTable`; split out of `execute_stmt_inner`.
    async fn stmt_create_table(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::CreateTable {
            name,
            columns,
            opts,
            if_not_exists,
        } = stmt
        else {
            unreachable!("stmt_create_table is only called for CreateTable");
        };
        // `MULTIVECTOR(… ) WITH (STORAGE=…)` options are validated at DDL
        // time: a bad codec or an element type it cannot store is rejected
        // here, not at the first block write.
        validate_create_table_columns(columns)?;
        let ColumnSpecArrays {
            names,
            defaults,
            not_nulls,
            types,
            comments,
        } = column_spec_arrays(columns, |c, l| {
            normalize_default(&c.type_text, &l.to_slt_string())
        });
        let sparse_stores = sparse_store_hints(columns);
        // `WITH (bloom_filter_columns = '…')`: which columns ask for a
        // binary-fuse prefilter (`logical_planner_impl.cpp:690`).
        // The reference's message names the table without its schema
        // (`*table_def_ptr->table_name()`).
        let bloom = bloom_filter_flags(
            opts,
            &names,
            &types,
            name.rsplit('.').next().unwrap_or(name),
        )?;
        let cmd_name = name.to_string();
        let t = self
            .ddl_commit_typed_opts(
                TxnOp::CreateTable {
                    db: split_table_name(name).0,
                    table: name.clone(),
                },
                || {
                    self.create_table_clearing_orphans(
                        name,
                        &names,
                        &defaults,
                        &not_nulls,
                        &types,
                        &comments,
                        &sparse_stores,
                    )
                },
                // The reference puts the flag into the WAL command itself
                // (`TableDef::WriteAdv` -> `ColumnDef::WriteAdv`), not into
                // the catalog, whose `ColumnDef::ToJson` omits it.
                move |batch| create_table_bloom_cmd(batch, &cmd_name, &bloom),
                false,
            )
            .await;
        // `IF NOT EXISTS` / the front ends' `Ignore` conflict option:
        // the name already being taken is a successful no-op, decided
        // **here**, inside the DDL lock. Both front ends used to look
        // the name up before calling in, which raced a concurrent
        // create: 16 parallel `Ignore` creates answered 3017 when the
        // lookup missed a table another request was committing.
        match t {
            Ok(t) => Ok(QueryResult::CreatedTable {
                id: t.id,
                name: t.name,
            }),
            Err(Error::Catalog(message))
                if *if_not_exists && message.ends_with("already exists") =>
            {
                Ok(QueryResult::values(vec![], Vec::new()))
            }
            Err(e) => Err(e),
        }
    }

    /// `Statement::RenameTable`; split out of `execute_stmt_inner`.
    async fn stmt_rename_table(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::RenameTable { table, new_name } = stmt else {
            unreachable!("stmt_rename_table is only called for RenameTable");
        };
        let meta = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        if self.table_meta_lookup(new_name)?.is_some() {
            return Err(Error::Invalid(format!("table '{new_name}' already exists")));
        }
        let _ = meta;
        // `RenameTable` moves the catalog only: the row ids and the
        // segment ids stay the same (the reference's
        // `cleanup_and_rename_table` asserts the pre-rename segment id),
        // and so does the block directory, which is keyed by table id.
        // The block directory is keyed by table id, which a rename
        // keeps, so the files are already the renamed table's.
        // Move the per-table entry (allocator, registries) to the new
        // name; the row ids it describes did not change.
        let old_tkey = self.table_key(table);
        let new_tkey = self.table_key(new_name);
        let migrated = self.tables.lock().unwrap().remove(&old_tkey);
        if let Some(entry) = migrated {
            self.tables.lock().unwrap().insert(new_tkey.clone(), entry);
        }
        self.rename_table_row_revisions(table, new_name);
        // move the secondary-index declarations; the old table entry
        // (whose registries refer to the old row ids) is dropped and
        // rebuilt from the renamed rows below.
        // The indexes to rebuild after the rename, each under its own
        // catalog id: the registries are keyed by id, so the columns
        // come from the catalog list.
        let pairs: Vec<(String, u64)> = self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .filter(|i| is_secondary_kind(&i.index_type))
            .map(|i| (i.column, i.id))
            .collect();
        let rename_cmd = self.rename_table_command(table, new_name)?;
        self.ddl_commit_typed(
            TxnOp::RenameTable {
                db: split_table_name(table).0,
                old: table.to_string(),
                new: new_name.to_string(),
            },
            || {
                // The reference's rename writes the new name's record
                // and the old name's marker only: an index record is
                // keyed by the **table id**, which a rename keeps, so it
                // needs neither a drop nor a re-create (doing that
                // stamped it with a new ts and made the catalog differ).
                self.storage.catalog.rename_table(table, new_name)?;
                for (column, id) in &pairs {
                    let _ = self.build_index_of(new_name, column, *id);
                }
                Ok(())
            },
            move |_| rename_cmd,
        )
        .await?;
        if let Some(meta) = self.table_meta_lookup(new_name)? {
            self.register_table_ids(&meta);
        }
        Ok(QueryResult::values(vec![], Vec::new()))
    }

    /// `Statement::AlterTableDropColumn`; split out of `execute_stmt_inner`.
    async fn stmt_alter_table_drop_column(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::AlterTableDropColumn { table, column } = stmt else {
            unreachable!("stmt_alter_table_drop_column is only called for AlterTableDropColumn");
        };
        // Dropping a column that does not exist is `COLUMN_NOT_EXIST`.
        let schema = self.table_schema(table)?;
        if !schema.iter().any(|c| c == column) {
            return Err(Error::NotFound(format!("column '{column}'")));
        }
        // an index still referencing the column blocks the drop
        if self
            .storage
            .catalog
            .indexes_of_table(table)?
            .iter()
            .any(|im| im.column == *column)
        {
            return Err(Error::Invalid(format!(
                "column '{column}' is used by an index"
            )));
        }
        // The stored layout does not change at all: `DropColumnsData`
        // writes a marker per block and leaves every `{column_id}.col`
        // where it is (`Cleanup` removes it later), so the rows are not
        // re-encoded and the ids do not move.
        self.invalidate_block_mirror(table);
        let dc_cmd = self.drop_columns_command(table, column)?;
        // `GetBlockIDs1`: the blocks the column files live in. Read
        // before the DDL, because the marker set is part of its batch.
        // The column's **id** is read here too: after the DDL the
        // schema no longer has it, and the buffer is keyed by id (the
        // block files are named `{id}.col`), not by position.
        let drop_id = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .and_then(|m| {
                let at = m.columns.iter().position(|c| c == column)?;
                Some(m.ids[at])
            });
        let blocks: Vec<(u32, u16)> = self
            .visible_block_ids(table)
            .into_iter()
            .map(|b| (b.segment_id, b.block_id))
            .collect();
        let effect_table = table.to_string();
        let effect_column = column.to_string();
        self.ddl_commit_with_effects(
            None,
            TxnOp::DropColumn {
                table: table.to_string(),
                columns: vec![column.to_string()],
            },
            || {
                self.storage.catalog.drop_column(table, column, &blocks)?;
                if let Some(im) = self
                    .storage
                    .catalog
                    .indexes_of_table(table)?
                    .into_iter()
                    .find(|i| i.column == *column)
                {
                    let _ = self.storage.catalog.drop_index_on(&im.table, &im.name);
                }
                Ok(((), drop_id))
            },
            move |engine: &Engine, id, commit_ts| {
                let table = effect_table;
                let column = effect_column;
                Box::pin(engine.finish_drop_column_effects(table, column, id, commit_ts))
            },
            move |_engine: &Engine, _batch| dc_cmd,
        )
        .await?;
        Ok(QueryResult::CreatedTable {
            id: 0,
            name: table.clone(),
        })
    }

    async fn finish_drop_column_effects(
        &self,
        table: String,
        column: String,
        id: Option<u64>,
        commit_ts: u64,
    ) -> Result<()> {
        // A buffered row has no block file to leave alone. The
        // column is **retired by id**, not removed: its cells
        // stay until a checkpoint bounded at or after this
        // commit has written them, because a bound before the
        // DROP still has to write that column and the buffer is
        // the only copy of its unreached rows.
        //
        // The retirement is stamped with the DROP's own commit
        // ts, which is finite: `u64::MAX` was a value no
        // checkpoint bound ever reaches, so the cells stayed for
        // the life of the process and every later insert kept
        // writing a default for them.
        if let Some(id) = id {
            self.patch_buffered_drop_column(&table, id, commit_ts);
        }
        // Registry cleanup and index rebuilds are part of the
        // DROP's bottom work and stay inside the owned task until
        // publication.
        self.drop_index_storage(&table, DropScope::Column(&column));
        let remaining: Vec<(String, u64)> = self
            .storage
            .catalog
            .indexes_of_table(&table)?
            .into_iter()
            .filter(|i| is_secondary_kind(&i.index_type))
            .map(|i| (i.column, i.id))
            .collect();
        for (col, id) in remaining {
            self.build_secondary_index(table.clone(), col, id).await?;
        }
        Ok(())
    }

    /// `Statement::AlterTableAdd`; split out of `execute_stmt_inner`.
    async fn stmt_alter_table_add(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::AlterTableAdd { table, columns } = stmt else {
            unreachable!("stmt_alter_table_add is only called for AlterTableAdd");
        };
        // Rows cached before the new columns lack their defaults.
        self.invalidate_block_mirror(table);
        // A column may not be added twice (`DUPLICATE_COLUMN_NAME`).
        let existing = self.table_schema(table)?;
        validate_added_columns(&existing, columns)?;
        let ColumnSpecArrays {
            names,
            defaults,
            not_nulls,
            types,
            ..
        } = column_spec_arrays(columns, |_, l| l.to_slt_string());
        let sparse_stores = sparse_store_hints(columns);
        let bare = table.rsplit('.').next().unwrap_or(table).to_string();
        let base_index = self.table_schema(table)?.len() as u32;
        let ac_ident = self.table_ident(table)?;
        let ac_names = names.clone();
        // The blocks and their bitmap coverage, read **before** the DDL:
        // the coverage comes from the append journal, which is derived
        // from the block files under the current schema, and the added
        // column has no file yet.
        let ac_blocks = self.add_column_blocks(table);
        // The cells the new columns take in the rows that are still
        // buffered, and the block files they need: computed here,
        // applied only once the transaction has won its conflicts.
        let added = added_column_cells(&defaults);
        let effect_table = table.to_string();
        let typed_table = table.to_string();
        self.ddl_commit_with_effects(
            None,
            TxnOp::AddColumn {
                table: table.to_string(),
            },
            || {
                self.storage.catalog.add_columns_typed_with_sparse_stores(
                    table,
                    &names,
                    &defaults,
                    &not_nulls,
                    &types,
                    &vec![None; names.len()],
                    &sparse_stores,
                )?;
                Ok(((), ac_blocks))
            },
            move |engine: &Engine, blocks, _commit_ts| {
                let table = effect_table;
                let added = added;
                Box::pin(async move {
                    // Rows still in the append buffer have no block file
                    // yet (`AddColumnsData` walks the segments and would
                    // skip them): the reference's block *buffer* gains the
                    // column, so they get the default cell here.
                    //
                    // Keyed by the ids the DDL just handed out (the table's
                    // live id list from `base_index` on), so this is one new
                    // vector per column instead of a positional rewrite of
                    // every buffered row.
                    let added_ids: Vec<u64> = engine
                        .storage
                        .catalog
                        .get_table_by_name(&table)?
                        .map(|m| m.ids.iter().copied().skip(base_index as usize).collect())
                        .unwrap_or_default();
                    engine.patch_buffered_add_columns(&table, &added_ids, &added);
                    // And the blocks that already exist get one file for
                    // each new column, before the commit is visible.
                    // `add_column_files_async` awaits the table's bottom
                    // gate instead of bridging it with `block_on` on the
                    // worker that is running this statement.
                    engine
                        .add_column_files_async(&table, base_index as usize, &blocks)
                        .await
                })
            },
            move |_engine: &Engine, b| match &ac_ident {
                Some((db_id, table_id, table_key)) => {
                    let (db, _) = split_table_name(&typed_table);
                    crate::wal_bridge::add_columns_command_from_batch(
                        b, &db, db_id, table_id, &bare, table_key, base_index, &ac_names,
                    )
                }
                None => None,
            },
        )
        .await?;
        Ok(QueryResult::CreatedTable {
            id: 0,
            name: table.clone(),
        })
    }

    /// `Statement::DropDatabase`; split out of `execute_stmt_inner`.
    async fn stmt_drop_database(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::DropDatabase { name, if_exists } = stmt else {
            unreachable!("stmt_drop_database is only called for DropDatabase");
        };
        // The default database backs every session, so the C++ engine
        // refuses to drop it (3033 DROPPING_USING_DB).
        if name.eq_ignore_ascii_case("default_db") {
            // `IF EXISTS` tolerates it (a no-op); a plain drop is 3033.
            if *if_exists {
                return Ok(QueryResult::DroppedDatabase { name: name.clone() });
            }
            return Err(Error::Invalid(
                "dropping the current database is not allowed".into(),
            ));
        }
        let drop_db_cmd = self.drop_database_command(name)?;
        // The tables the database holds, read **before** the drop: the
        // marker hides the database, and with it every table it
        // contains.
        let held: Vec<String> = self
            .storage
            .catalog
            .tables_of_database(name)?
            .into_iter()
            .map(|t| t.name)
            .collect();
        // The registry cleanup runs **inside** the DDL commit, under
        // its lock, once the commit is applied: doing it after the call
        // returned would run with no lock, so a `db2` and `db2.t`
        // re-created in that window (plus a write that registered the
        // new table) could have their entry removed by this statement.
        let keys: Vec<String> = held.iter().map(|t| self.table_key(t)).collect();
        self.ddl_commit_typed_then(
            TxnOp::DropDatabase { db: name.clone() },
            // `DROP DATABASE` is a marker; its tables go with it in
            // `Cleanup` (`NewCatalog::CleanDB`), so the catalog write
            // is all this branch has to make.
            || self.storage.catalog.drop_database(name, *if_exists),
            move |_batch| drop_db_cmd,
            move |engine: &Engine, dropped: &bool| {
                if !*dropped {
                    return;
                }
                let mut tables = engine.tables.lock().unwrap();
                for key in &keys {
                    tables.remove(key);
                }
            },
        )
        .await?;
        Ok(QueryResult::DroppedDatabase { name: name.clone() })
    }

    /// `Statement::Show`; split out of `execute_stmt_inner`.
    async fn stmt_show(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::Show { text } = stmt else {
            unreachable!("stmt_show is only called for Show");
        };
        let mut words = text.split_ascii_whitespace();
        match words.next().map(str::to_ascii_lowercase).as_deref() {
            Some("databases") => self.show_databases().await,
            Some("tables") => {
                let db = match (words.next(), words.next()) {
                    (Some(kw), Some(db)) if kw.eq_ignore_ascii_case("from") => Some(db),
                    _ => None,
                };
                self.show_tables(db).await
            }
            // `SHOW SNAPSHOTS` lists every snapshot directory
            // (`physical_show_list_snapshots_impl.cpp`): name, scope,
            // creation time, commit ts and size.
            Some("snapshots") => self.show_snapshots_result().await,
            // `SHOW SNAPSHOT <name>` describes one
            // (`physical_show_snapshot_impl.cpp`).
            Some("snapshot") => {
                self.show_snapshot_result(words.next().unwrap_or_default())
                    .await
            }
            _ => Ok(QueryResult::values(vec![], Vec::new())),
        }
    }

    async fn show_snapshots_result(&self) -> Result<QueryResult> {
        let briefs = self.show_snapshot_briefs(None).await?;
        materialization::reserve_elements::<Vec<Value>>(briefs.len())?;
        let mut rows = Vec::with_capacity(briefs.len());
        for brief in briefs {
            materialization::reserve_elements::<Value>(5)?;
            materialization::reserve_elements::<u8>(brief.name.len().saturating_add(64))?;
            rows.push(vec![
                Value::Str(brief.name),
                Value::Str(brief.scope),
                Value::Str(brief.create_time),
                Value::Str(brief.commit_ts.to_string()),
                Value::Str(crate::snapshot::SnapshotBrief::format_size(brief.size)),
            ]);
        }
        Ok(QueryResult::values(
            vec![
                "name".into(),
                "scope".into(),
                "time".into(),
                "commit".into(),
                "size".into(),
            ],
            rows,
        ))
    }

    async fn show_snapshot_result(&self, name: &str) -> Result<QueryResult> {
        let brief = self
            .show_snapshot_briefs(Some(name))
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Unknown(format!("can't find snapshot: {name}")))?;
        materialization::reserve_elements::<(Vec<Value>, [Value; 2])>(5)?;
        materialization::reserve_elements::<u8>(brief.name.len().saturating_add(160))?;
        Ok(QueryResult::values(
            vec!["name".to_string(), "value".to_string()],
            text_rows(vec![
                vec!["snapshot_name".to_string(), brief.name],
                vec!["snapshot_scope".to_string(), brief.scope],
                vec!["create_time".to_string(), brief.create_time],
                vec!["commit_timestamp".to_string(), brief.commit_ts.to_string()],
                vec![
                    "snapshot_size".to_string(),
                    crate::snapshot::SnapshotBrief::format_size(brief.size),
                ],
            ]),
        ))
    }

    /// `Statement::Explain`; split out of `execute_stmt_inner`.
    async fn stmt_explain(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::Explain { kind, inner } = stmt else {
            unreachable!("stmt_explain is only called for Explain");
        };
        let kind = *kind;
        let logical = matches!(
            kind,
            parser::ExplainKind::Logical | parser::ExplainKind::UnOpt | parser::ExplainKind::Opt
        );
        // `EXPLAIN AST` prints the parsed statement, so it has no plan
        // to build (and must not bind the relation).
        let text = if matches!(kind, parser::ExplainKind::Ast) {
            Some(vec![materialization::format_output(format_args!(
                "{inner:?}"
            ))?])
        } else {
            self.explain_inner_text(kind, logical, inner).await?
        };
        materialization::check_active()?;
        let column = Self::explain_column(kind);
        match text {
            Some(mut lines) => {
                if matches!(kind, parser::ExplainKind::Fragment) {
                    if materialization::active() {
                        let bytes = lines
                            .iter()
                            .fold(128usize, |total, line| total.saturating_add(line.len()));
                        materialization::reserve_elements::<String>(lines.len().saturating_add(3))?;
                        materialization::reserve_elements::<u8>(bytes)?;
                    }
                    lines = fragment_text(lines);
                }
                if materialization::active() {
                    let bytes = lines
                        .iter()
                        .fold(0usize, |total, line| total.saturating_add(line.len()));
                    materialization::reserve_elements::<(Vec<Value>, Value)>(lines.len())?;
                    materialization::reserve_elements::<u8>(bytes)?;
                }
                Ok(QueryResult::values(
                    vec![column.to_string()],
                    lines.into_iter().map(|l| vec![Value::Str(l)]).collect(),
                ))
            }
            None => {
                if let Statement::Select { from: Some(t), .. } = inner.as_ref() {
                    self.table_schema(t)?;
                }
                Ok(QueryResult::values(vec![column.to_string()], Vec::new()))
            }
        }
    }

    fn explain_column(kind: parser::ExplainKind) -> &'static str {
        // The reference names the single output column after the plan kind
        // (`PhysicalExplain::Init`, `physical_explain_impl.cpp:57-90`).
        match kind {
            parser::ExplainKind::Ast => "Abstract Syntax Tree",
            parser::ExplainKind::UnOpt | parser::ExplainKind::Raw => "Unoptimized Logical Plan",
            parser::ExplainKind::Opt | parser::ExplainKind::Logical => "Optimized Logical Plan",
            parser::ExplainKind::Fragment => "Fragment",
            parser::ExplainKind::Pipeline | parser::ExplainKind::Analyze => "Pipeline",
            parser::ExplainKind::Physical => "Physical Plan",
        }
    }

    async fn explain_inner_text(
        &self,
        kind: parser::ExplainKind,
        logical: bool,
        inner: &Statement,
    ) -> Result<Option<Vec<String>>> {
        match inner {
            Statement::Select { .. } => self.explain_select_text(kind, logical, inner),
            Statement::Delete { table, where_pred } => {
                Ok(logical
                    .then(|| crate::explain::explain_logical_delete(table, where_pred.as_ref())))
            }
            Statement::Update { .. } => Ok(Some(self.explain_update_text(inner).await?)),
            Statement::CreateTable { name, columns, .. } => {
                Ok(Some(Self::explain_create_table_text(name, columns)))
            }
            _ => Ok(None),
        }
    }

    fn explain_select_text(
        &self,
        kind: parser::ExplainKind,
        logical: bool,
        stmt: &Statement,
    ) -> Result<Option<Vec<String>>> {
        let Statement::Select {
            from: Some(t),
            cross_tables,
            items,
            join,
            search,
            ..
        } = stmt
        else {
            return Ok(None);
        };
        if !cross_tables.is_empty() {
            return Ok(Some(self.explain_cross_tables(kind, stmt)?));
        }
        if join.is_some() {
            if logical && search.is_none() {
                let Statement::Select {
                    items,
                    from: Some(t),
                    join: Some(j),
                    where_pred,
                    ..
                } = stmt
                else {
                    unreachable!()
                };
                return Ok(Some(crate::explain::explain_logical_join(
                    items,
                    t,
                    &j.table,
                    j,
                    where_pred.as_ref(),
                )));
            }
            return Ok(None);
        }
        if search.is_some() {
            return self.explain_search_statement(kind, stmt);
        }
        if let Some(lines) = self.explain_select_aggregate(logical, stmt) {
            return Ok(Some(lines));
        }
        let _ = (t, items);
        self.explain_select_generic(logical, stmt)
    }

    fn explain_cross_tables(
        &self,
        kind: parser::ExplainKind,
        stmt: &Statement,
    ) -> Result<Vec<String>> {
        let Statement::Select {
            from: Some(first),
            cross_tables,
            items,
            join,
            where_pred,
            group_by,
            having,
            order_by,
            limit,
            offset,
            distinct,
            ..
        } = stmt
        else {
            unreachable!()
        };
        let tables = std::iter::once(first)
            .chain(cross_tables)
            .map(|name| Ok((name.clone(), self.table_schema(name)?)))
            .collect::<Result<Vec<_>>>()?;
        let plan = planner::plan_select(
            items,
            &tables,
            join.as_ref(),
            where_pred.as_ref(),
            group_by,
            having.as_deref(),
            order_by,
            *limit,
            *offset,
            *distinct,
        )?;
        let plan = if matches!(kind, parser::ExplainKind::UnOpt | parser::ExplainKind::Raw) {
            plan
        } else {
            planner::optimize::Optimizer::with_default_rules().optimize(plan)?
        };
        let text = materialization::format_output(format_args!("{plan:#?}"))?;
        materialization::reserve_elements::<u8>(text.len())?;
        materialization::reserve_elements::<String>(text.lines().count())?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    fn explain_search_statement(
        &self,
        kind: parser::ExplainKind,
        stmt: &Statement,
    ) -> Result<Option<Vec<String>>> {
        let Statement::Select {
            items,
            from: Some(t),
            search: Some(s),
            where_pred,
            limit,
            offset,
            ..
        } = stmt
        else {
            unreachable!()
        };
        let meta = self.table_meta(t)?;
        let indexed = self.indexed_columns(t)?;
        let plan = crate::explain_search::SearchPlan {
            items,
            table: t,
            search: s,
            limit: *limit,
            offset: *offset,
            where_pred: where_pred.as_ref(),
            schema: &meta.columns,
            types: &meta.types,
            indexed: &indexed,
            multi: self.multi_segment(t),
        };
        if matches!(kind, parser::ExplainKind::Fragment) {
            Ok(crate::explain_search::fragment_lines(&plan))
        } else {
            Ok(crate::explain_search::explain_search(&plan))
        }
    }

    fn explain_select_aggregate(&self, logical: bool, stmt: &Statement) -> Option<Vec<String>> {
        let Statement::Select {
            items,
            from: Some(t),
            group_by,
            having,
            order_by,
            ..
        } = stmt
        else {
            return None;
        };
        if logical && crate::explain::has_aggregate(items) {
            return crate::explain::explain_logical_agg(items, t, group_by);
        }
        if !logical && group_by.is_empty() && crate::explain::is_count_star_only(items) {
            let Statement::Select { where_pred, .. } = stmt else {
                unreachable!()
            };
            return Some(crate::explain::explain_count_star(
                t,
                where_pred.as_ref(),
                self.multi_segment(t),
            ));
        }
        if crate::explain::is_distinct_agg_plan(items, group_by) {
            return Some(crate::explain::explain_distinct_agg(
                &crate::explain::DistinctAggPlan {
                    items,
                    table: t,
                    group_by,
                    order_by,
                },
            ));
        }
        if !crate::explain::has_aggregate(items) {
            return None;
        }
        if !group_by.is_empty() && !crate::explain::has_distinct_aggregate(items) {
            return Some(crate::explain::explain_group_agg(
                &crate::explain::HashAggPlan {
                    items,
                    table: t,
                    group_by,
                    having: having.as_deref(),
                    order_by,
                },
            ));
        }
        if crate::explain::aggregates_renderable(items) {
            return Some(crate::explain::explain_hash_agg(
                &crate::explain::HashAggPlan {
                    items,
                    table: t,
                    group_by,
                    having: having.as_deref(),
                    order_by,
                },
            ));
        }
        None
    }

    fn explain_select_generic(
        &self,
        logical: bool,
        stmt: &Statement,
    ) -> Result<Option<Vec<String>>> {
        let Statement::Select {
            items,
            from: Some(t),
            where_pred,
            group_by,
            order_by,
            distinct,
            limit,
            ..
        } = stmt
        else {
            return Ok(None);
        };
        if !group_by.is_empty() || crate::explain::has_aggregate(items) {
            return Ok(None);
        }
        let meta = self.table_meta(t)?;
        let schema = &meta.columns;
        // Try to push the filter into an index scan first.
        if let Some(w) = where_pred {
            if !logical && !*distinct {
                let indexed = self.indexed_columns(t)?;
                let index_names = self.index_name_pairs(t)?;
                let sparsegram = self.sparsegram_index_params(t)?;
                if let Some(lines) =
                    crate::explain::explain_index_scan(&crate::explain::IndexScanPlan {
                        items,
                        table: t,
                        where_pred: w,
                        order_by,
                        limit: *limit,
                        schema,
                        types: &meta.types,
                        indexed: &indexed,
                        index_names: &index_names,
                        sparsegram: &sparsegram,
                    })
                {
                    return Ok(Some(lines));
                }
            }
        }
        Ok(Some(crate::explain::explain_select(
            &crate::explain::SelectPlan {
                items,
                table: t,
                where_pred: where_pred.as_ref(),
                order_by,
                distinct: *distinct,
                schema,
                logical,
                limit: *limit,
            },
        )))
    }

    async fn explain_update_text(&self, stmt: &Statement) -> Result<Vec<String>> {
        let Statement::Update {
            table,
            assignments,
            where_pred,
        } = stmt
        else {
            unreachable!()
        };
        let meta = self.table_meta(table)?;
        let mut changed: Vec<usize> = assignments
            .iter()
            .filter_map(|(c, _)| meta.columns.iter().position(|col| col == c))
            .collect();
        changed.sort_unstable();
        changed.dedup();
        let patched = self
            .explain_update_patched_columns(table, &meta, &changed, where_pred.as_ref())
            .await?;
        Ok(crate::explain::explain_update(
            table,
            assignments,
            where_pred.as_ref(),
            &patched,
        ))
    }

    async fn explain_update_patched_columns(
        &self,
        table: &str,
        meta: &catalog::TableMeta,
        changed: &[usize],
        where_pred: Option<&parser::Predicate>,
    ) -> Result<Vec<String>> {
        // The decision also depends on the target rows: a row still in the
        // append buffer cannot be patched. Evaluate the same static gate first,
        // then narrow to the rows this statement would target.
        if !self.patch_update_enabled()
            || self
                .patchable_columns_static(table, &meta.columns, &meta.types, changed)
                .is_none()
        {
            return Ok(Vec::new());
        }
        let Some(raw_pred) = where_pred else {
            return Ok(Vec::new());
        };
        let resolved = self
            .resolve_subquery_pred(raw_pred, &HashMap::new(), &[])
            .await?;
        let compiled = planner::predicate_expr(&resolved, &meta.columns)?;
        let matched: Vec<usize> = self
            .rows_for_predicate(table, Some(&resolved))
            .await?
            .into_iter()
            .filter(|(_, row)| compiled.eval_predicate(row))
            .map(|(seq, _)| seq)
            .collect();
        Ok(self
            .patch_update_columns(table, &meta.columns, &meta.types, changed, &matched)
            .map(|plan| {
                plan.into_iter()
                    .filter_map(|(pos, _)| meta.columns.get(pos).cloned())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn explain_create_table_text(name: &str, columns: &[parser::ColumnDef]) -> Vec<String> {
        let (db, tbl) = match name.split_once('.') {
            Some((d, t)) => (d.to_string(), t.to_string()),
            None => ("default_db".to_string(), name.to_string()),
        };
        let cols: Vec<(String, String, Option<String>)> = columns
            .iter()
            .map(|c| {
                (
                    c.name.clone(),
                    describe_type(&c.type_text),
                    c.default.as_ref().map(|l| l.to_slt_string()),
                )
            })
            .collect();
        crate::explain::explain_create_table(&db, &tbl, &cols)
    }

    /// `Statement::Copy`; split out of `execute_stmt_inner`.
    async fn stmt_copy(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::Copy {
            table,
            from,
            path,
            opts,
        } = stmt
        else {
            unreachable!("stmt_copy is only called for Copy");
        };
        if *from {
            self.copy_from(table, path, opts).await
        } else {
            self.copy_to(table, path, opts).await
        }
    }

    /// `Statement::CreateIndex`; split out of `execute_stmt_inner`.
    async fn stmt_create_index(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::CreateIndex {
            name,
            table,
            column,
            index_type,
            opts,
            if_not_exists,
        } = stmt
        else {
            unreachable!("stmt_create_index is only called for CreateIndex");
        };
        // A functional target (`lower(name)`) is the reference's
        // `kSecondaryFunctional` (`parser.y:586`): the expression is the
        // index's column in the catalog and its argument is the column the rows
        // come from.
        let functional = functional_parts(column);
        let (validate_column, effective_type, returns) =
            self.create_index_target(table, column, index_type, &functional)?;
        self.validate_index(table, &validate_column, &effective_type, opts)?;
        let existing = self.storage.catalog.find_index_for_table(table, name)?;
        if let Some(existing_column) = existing {
            if !*if_not_exists {
                return Err(Error::Invalid(format!("index '{name}' already exists")));
            }
            // `IF NOT EXISTS` on an index that is already there is a no-op: the
            // record stands and nothing is materialised again.
            return Ok(QueryResult::CreatedIndex {
                name: name.clone(),
                table: table.clone(),
                column: existing_column,
            });
        }
        // The command carries the bare table name; `table` is qualified.
        let table_name = table.rsplit('.').next().unwrap_or(table).to_string();
        let table_key = self.table_catalog_key(table)?;
        let index_opts = Self::create_index_options(opts, &functional, &returns);
        let cmd_table = table.to_string();
        let cmd_table_name = table_name.clone();
        let cmd_table_key = table_key.clone();
        let cmd_name = name.clone();
        let effect = CreateIndexEffect {
            table: table.clone(),
            column: column.clone(),
            name: name.clone(),
            index_type: index_type.clone(),
            effective_type: effective_type.clone(),
            opts: opts.clone(),
            functional: functional.clone(),
            returns: returns.clone(),
        };
        self.ddl_commit_with_effects(
            Some(table.as_str()),
            TxnOp::CreateIndex {
                table: table.clone(),
                index: name.clone(),
                columns: vec![column.clone()],
            },
            || {
                let meta = self.storage.catalog.create_index_typed(
                    name,
                    table,
                    column,
                    &effective_type,
                    &index_opts,
                )?;
                Ok((meta.clone(), meta))
            },
            move |engine: &Engine, created_meta, _commit_ts| {
                Box::pin(Self::apply_create_index_effect(
                    engine,
                    created_meta,
                    effect,
                ))
            },
            move |_engine, batch| {
                let (db, _) = split_table_name(&cmd_table);
                crate::wal_bridge::create_index_command_from_batch(
                    batch,
                    &db,
                    &cmd_table_name,
                    &cmd_table_key,
                    &cmd_name,
                )
            },
        )
        .await?;
        Ok(QueryResult::CreatedIndex {
            name: name.clone(),
            table: table.clone(),
            column: column.clone(),
        })
    }

    fn create_index_target(
        &self,
        table: &str,
        column: &str,
        index_type: &str,
        functional: &Option<(String, String)>,
    ) -> Result<(String, String, Option<String>)> {
        let Some((func, base)) = functional else {
            return Ok((column.to_string(), index_type.to_string(), None));
        };
        let base_type = self
            .table_schema(table)?
            .iter()
            .position(|c| c == base)
            .and_then(|i| self.column_types(table).ok()?.get(i).cloned())
            .ok_or_else(|| Error::Invalid(format!("unknown column '{base}'")))?;
        let returns = functional_return_type(func, &base_type).ok_or_else(|| {
            Error::Invalid(format!(
                "unsupported function '{func}' for a secondary functional index"
            ))
        })?;
        Ok((
            base.clone(),
            "SECONDARYFUNCTIONAL".to_string(),
            Some(returns.to_string()),
        ))
    }

    fn create_index_options(
        opts: &[(String, String)],
        functional: &Option<(String, String)>,
        returns: &Option<String>,
    ) -> Vec<(String, String)> {
        let mut out = opts.to_vec();
        if let Some((func, base)) = functional {
            // `IndexSecondaryFunctional`'s record carries the function info and
            // the return type next to the cardinality.
            out.push(("FUNC".to_string(), func.clone()));
            out.push(("FUNC_COLUMN".to_string(), base.clone()));
            out.push((
                "FUNC_RETURN".to_string(),
                returns.clone().unwrap_or_default(),
            ));
        }
        // The catalog record stores the `WITH (...)` text as written, and the
        // C++ engine reads `lsg_config` back with `LSGConfig::FromString`, which
        // only knows the spelling it writes itself (`sample_raito`).
        if let Some(pos) = out
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case("lsg_config"))
        {
            if let Some(config) = index::lsg::LsgConfig::parse(&out[pos].1) {
                out[pos].1 = config.to_string();
            }
        }
        out
    }

    async fn apply_create_index_effect(
        engine: &Engine,
        created_meta: catalog::IndexMeta,
        effect: CreateIndexEffect,
    ) -> Result<()> {
        // The next query reads the new record's analyzer back from the catalog,
        // as a restart reads it.
        engine.reload_analyzers(&effect.table);
        // A functional index is materialised from its base column; the
        // expression itself is not a column of the table.
        let has_rows = engine.catalog_table_has_column(
            &effect.table,
            &effect.column,
            effect.functional.as_ref(),
        )?;
        if let (Some((func, base)), true) = (&effect.functional, has_rows) {
            engine.register_functional_index(
                &effect.table,
                &effect.column,
                base,
                func,
                effect.returns.as_deref().unwrap_or_default(),
            );
        }
        if is_secondary_kind(&effect.effective_type) && has_rows {
            engine
                .build_secondary_index_under_gate(&effect.table, &effect.column, created_meta.id)
                .await?;
        }
        // C++ `IndexBuilder`: a full-text or HNSW index is materialised by
        // `CREATE INDEX`, not by the first query.
        if has_rows && effect.index_type.eq_ignore_ascii_case("FULLTEXT") {
            engine
                .build_fulltext_index_for_create(&effect.table, &effect.column, &created_meta)
                .await?;
        }
        engine
            .build_created_index_by_type(&created_meta, &effect, has_rows)
            .await?;
        engine
            .publish_chunks_after_create(&effect.table, &effect.name)
            .await?;
        Ok(())
    }

    async fn build_created_index_by_type(
        &self,
        created_meta: &catalog::IndexMeta,
        effect: &CreateIndexEffect,
        has_rows: bool,
    ) -> Result<()> {
        let created_index_id = Some(created_meta.id);
        if effect.index_type.eq_ignore_ascii_case("HNSW") {
            self.reset_hnsw_for_create(&effect.table, created_index_id);
            if has_rows {
                if let Some(id) = created_index_id {
                    self.build_hnsw_index_of(&effect.table, &effect.column, Some(id))
                        .await?;
                } else {
                    self.build_hnsw_index(&effect.table, &effect.column).await?;
                }
            }
        }
        // spann is materialised by `CREATE INDEX`, but **not** by building a
        // tree here: a chunk holds one segment's tree, so the publish below is
        // the only build.
        if effect.effective_type.eq_ignore_ascii_case("SPANN")
            && has_rows
            && created_index_id.is_some()
        {
            self.build_spann_for_create(&effect.table, &effect.name, effect.opts.as_slice())
                .await?;
        }
        // A multi-vector index is materialised when it is created, so queries
        // only read segment files.
        if effect.index_type.eq_ignore_ascii_case("EMVB")
            || effect.index_type.eq_ignore_ascii_case("PLAID")
            || effect.index_type.eq_ignore_ascii_case("SMVE")
        {
            self.build_multivector_for_create(&effect.table, &effect.column, created_index_id)
                .await;
        }
        // The sparse BMP index is materialised the same way.
        if effect.index_type.eq_ignore_ascii_case("BMP") {
            self.build_bmp_for_create(&effect.table, &effect.column, created_index_id);
        }
        if effect.index_type.eq_ignore_ascii_case("IVF") {
            self.build_ivf_for_create(&effect.table, &effect.name, created_index_id, has_rows)
                .await;
        }
        Ok(())
    }

    fn catalog_table_has_column(
        &self,
        table: &str,
        column: &str,
        functional: Option<&(String, String)>,
    ) -> Result<bool> {
        let target = match functional {
            Some((_, base)) => base.as_str(),
            None => column,
        };
        self.storage
            .catalog
            .with_cached_table(table, |meta| meta.columns.iter().any(|c| c == target))?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))
    }

    async fn build_secondary_index_under_gate(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
    ) -> Result<()> {
        // The build measures the row id its scan stops at and registers the tail
        // the write hook feeds. A writer's commit runs its hook and its block
        // append inside this gate.
        let gate = self.batch_gate(table);
        let _held = gate.lock().await;
        // Only the record this statement created: a column may already carry
        // another secondary index, and rebuilding that one would scan the rows
        // again.
        self.build_secondary_index(table.to_string(), column.to_string(), index_id)
            .await
    }

    async fn build_fulltext_index_for_create(
        &self,
        table: &str,
        column: &str,
        created_meta: &catalog::IndexMeta,
    ) -> Result<()> {
        // Built with the analyzer of the record just created, taken from the
        // record rather than from the table's analyzer maps.
        let analyzer = created_meta
            .options
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("ANALYZER"))
            .map_or("standard", |(_, value)| {
                value.trim().trim_matches(|c| c == '\'' || c == '"')
            });
        self.text_index_for_id(
            table,
            created_meta.id,
            column,
            TextTokenizer::from_analyzer_name(analyzer),
        )
        .await
        .map(|_| ())
    }

    fn reset_hnsw_for_create(&self, table: &str, index_id: Option<u64>) {
        // Clear the "already looked for an HNSW index" probe before building.
        // It is a one-shot flag (`hnsw_probed`): a table that saw an insert
        // before it had any HNSW index kept it set with an empty `hnsw_mem`,
        // and every later insert then skipped the tail.
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        entry.hnsw_topup = true;
        if let Some(index_id) = index_id {
            entry.hnsw_mem.retain(|(id, _), _| *id != index_id);
        }
    }

    async fn build_spann_for_create(
        &self,
        table: &str,
        name: &str,
        opts: &[(String, String)],
    ) -> Result<()> {
        // §18's open question resolved as *degrade*: below `min_rows` (1024 by
        // default) no tree is built.
        let options = crate::spann_mem::options_from(opts)?;
        let rows = self.row_count(table)? + self.buffered_row_count(table);
        if rows >= options.min_rows {
            // A failed publish leaves the rows uncovered: queries fall back to
            // the exact scan, so the statement that created the index has
            // nothing to undo.
            let _ = self.dump_index_transaction(table, name).await;
        }
        Ok(())
    }

    async fn build_multivector_for_create(
        &self,
        table: &str,
        column: &str,
        created_index_id: Option<u64>,
    ) {
        let dims = self
            .storage
            .catalog
            .with_cached_table(table, |meta| {
                meta.columns
                    .iter()
                    .position(|c| c == column)
                    .and_then(|i| meta.types.get(i))
                    .and_then(|ty| type_dim(ty))
            })
            .ok()
            .flatten()
            .flatten();
        if let (Some(dims), Some(index_id)) = (dims, created_index_id) {
            // The memory index belongs to **this** catalog record.
            let _ = self
                .multivector_index_by_id(table, column, index_id, dims)
                .await;
        }
    }

    fn build_bmp_for_create(&self, table: &str, column: &str, created_index_id: Option<u64>) {
        let width = self
            .storage
            .catalog
            .with_cached_table(table, |meta| {
                meta.columns
                    .iter()
                    .position(|c| c == column)
                    .and_then(|i| meta.types.get(i))
                    .map(|ty| sparse_idx_width(ty))
            })
            .ok()
            .flatten()
            .flatten();
        if let (Some(width), Some(index_id)) = (width, created_index_id) {
            let _ = self.sparse_index_by_id(table, column, index_id, width);
        }
    }

    async fn build_ivf_for_create(
        &self,
        table: &str,
        name: &str,
        created_index_id: Option<u64>,
        has_rows: bool,
    ) {
        // An IVF index materialises its **first** chunk here, exactly as HNSW
        // and full-text fill their memory index here.
        if let Some(index_id) = created_index_id {
            let tkey = self.table_key(table);
            self.tables
                .lock()
                .unwrap()
                .entry(tkey)
                .or_default()
                .ivf_mem
                .entry(index_id)
                .or_default();
        }
        if has_rows {
            let _ = self.write_ivf_index(table, name).await;
        }
    }

    async fn publish_chunks_after_create(&self, table: &str, name: &str) -> Result<()> {
        // `PrepareCommitCreateIndex` -> `PopulateIndex` over every segment the
        // table already has: the first chunk of a `CREATE INDEX` on a populated
        // table is built and published **inside the create-index transaction**.
        if self
            .block_segment_row_counts(&self.table_key(table))
            .is_empty()
        {
            return Ok(());
        }
        let Ok(Some(meta)) = self.table_meta_lookup(table) else {
            return Ok(());
        };
        let record = catalog::layout::index_record(
            self.storage.catalog.store().as_ref(),
            &self.database_id_of(table).to_string(),
            &meta.id.to_string(),
            name,
        );
        if let Ok(Some((_, create_ts))) = record {
            self.publish_index_chunks(table, meta.id, (name, create_ts))
                .await?;
        }
        Ok(())
    }

    /// `Statement::Delete`; split out of `execute_stmt_inner`.
    async fn stmt_delete(&self, stmt: &Statement) -> Result<QueryResult> {
        let Statement::Delete { table, where_pred } = stmt else {
            unreachable!("stmt_delete is only called for Delete");
        };
        // A WHERE clause must be a predicate: `DELETE FROM t WHERE c1` on
        // a non-boolean column is rejected by the reference.
        match where_pred.as_ref() {
            Some(p) => self.validate_where_predicate(table, p)?,
            // A gate is kept for good: none for a table that does not exist.
            None => drop(self.table_schema(table)?),
        }
        // A compaction gives the rows new ids, so none may run between reading
        // the ids and marking them. One that has finished but is not visible yet
        // conflicts at commit, because the transaction begins before the read.
        let deleting = self.delete_gate(table).read_owned().await;
        let txn = self.txn.begin_visible_snapshot();
        // A subquery in the filter is evaluated once, before the scan and on the
        // same snapshot.
        let where_pred = self
            .resolve_write_where(where_pred.as_ref(), txn.begin_ts)
            .await?;
        let schema = self.table_schema(table)?;
        let pred = match &where_pred {
            Some(p) => Some(planner::predicate_expr(p, &schema)?),
            None => None,
        };
        let rows = crate::engine::state::with_read_ts(txn.begin_ts, async {
            match crate::engine::pg_compat::locator::write_locator() {
                Some(locator) => self.rows_for_pg_locator(table, locator, txn.begin_ts).await,
                None => self.rows_for_predicate(table, where_pred.as_ref()).await,
            }
        })
        .await?;
        let to_del = matching_delete_seqs(rows, &pred);
        #[cfg(test)]
        crate::engine::statements::run_delete_hook(table, "read");
        let count = to_del.len();
        if count > 0 {
            let table = table.clone();
            // The commit's own task holds the gate: a cancelled statement must
            // not let a compaction in before the rows are marked.
            let ts = self
                .run_admitted(move |engine| {
                    Box::pin(async move {
                        let _deleting = deleting;
                        engine.commit_with_deletes(&table, &to_del, &[], txn).await
                    })
                })
                .await?;
            // An earlier bottom half may still hold the visibility clock
            // below this delete. Acknowledge it only once a new reader
            // can see its tombstones, after releasing the bottom gate.
            self.txn.wait_visible(ts).await;
        }
        Ok(QueryResult::Deleted { count })
    }

    /// `Statement::Update`; split out of `execute_stmt_inner`.
    async fn stmt_update(&self, stmt: &Statement) -> Result<QueryResult> {
        let update = self.prepare_update(stmt).await?;
        if update.to_del.is_empty() {
            return Ok(QueryResult::Updated { count: 0 });
        }
        // In-place update: when every changed column is patchable and every row
        // is already mirrored, rewrite only those cells in the patch journal.
        // A located UPDATE keeps delete+append semantics: the new sequence/xmin
        // is what makes an old PostgreSQL locator stale.
        if let Some(patch) = self.build_in_place_update(
            &update.table,
            &update.schema,
            &update.types,
            &update.asg,
            &update.matched,
            &update.to_del,
            update.located,
        )? {
            self.commit_patched_rows(
                &update.table,
                &update.to_del,
                patch.cells,
                &patch.column_ids,
                &patch.changed_names,
                patch.patch_block,
                update.txn,
            )
            .await?;
            return Ok(QueryResult::Updated {
                count: update.to_del.len(),
            });
        }
        let count = update.to_del.len();
        self.commit_update_rewrite(update).await?;
        Ok(QueryResult::Updated { count })
    }

    async fn prepare_update(&self, stmt: &Statement) -> Result<PreparedUpdate> {
        use crate::engine::pg_compat::validate_update_layout;
        let Statement::Update {
            table,
            assignments,
            where_pred,
        } = stmt
        else {
            unreachable!("stmt_update is only called for Update");
        };
        let (locator, t) = self.update_snapshot(table, where_pred).await?;
        let where_pred = self
            .resolve_write_where(where_pred.as_ref(), t.begin_ts)
            .await?;
        let schema = self.table_schema(table)?;
        let types = self.column_types(table)?;
        let canonical_wal = crate::engine::state::typed_wal_canonical_types(&types);
        validate_update_layout(&schema, &types)?;
        let not_nulls = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .map(|m| m.not_nulls)
            .unwrap_or_default();
        let asg = Self::build_update_assignments(assignments, &schema, &types, &not_nulls)?;
        let pred = Self::build_update_predicate(&where_pred, &schema)?;
        let (to_del, matched) = self
            .collect_update_rows(table, &locator, t.begin_ts, &where_pred, &pred)
            .await?;
        Ok(PreparedUpdate {
            table: table.to_string(),
            schema,
            types,
            canonical_wal,
            asg,
            to_del,
            matched,
            located: locator.is_some(),
            txn: t,
        })
    }

    async fn update_snapshot(
        &self,
        table: &str,
        where_pred: &Option<parser::Predicate>,
    ) -> Result<(Option<crate::engine::pg_compat::locator::RowLocator>, Txn)> {
        use crate::engine::pg_compat::has_update_binding;
        let located = crate::engine::pg_compat::locator::write_locator()
            .map(|locator| (locator, self.txn.begin_visible_snapshot()));
        // PG assignment positions were bound before native execution. Check
        // the layout after taking a snapshot so later DDL conflicts at commit.
        let pg_reader =
            (located.is_none() && has_update_binding()).then(|| self.txn.begin_visible_snapshot());
        // The reference requires a filter on UPDATE, and it has to be a
        // predicate (`WHERE c1` on a non-boolean column is rejected).
        if where_pred.is_none() && located.is_none() {
            return Err(Error::Invalid(
                "syntax: UPDATE requires a WHERE clause".into(),
            ));
        }
        if let Some(p) = where_pred.as_ref() {
            self.validate_where_predicate(table, p)?;
        }
        // Open the transaction before resolving subqueries or reading the
        // target rows: its `begin_ts` is what the commit's conflict matrix
        // compares against every commit that lands while this statement runs.
        match located {
            Some((locator, txn)) => Ok((Some(locator), txn)),
            None => Ok((
                None,
                pg_reader.unwrap_or_else(|| self.txn.begin_visible_snapshot()),
            )),
        }
    }

    async fn resolve_write_where(
        &self,
        where_pred: Option<&parser::Predicate>,
        begin_ts: u64,
    ) -> Result<Option<parser::Predicate>> {
        match where_pred {
            Some(p) => Ok(Some(
                crate::engine::state::with_read_ts(
                    begin_ts,
                    self.resolve_subquery_pred(p, &HashMap::new(), &[]),
                )
                .await?,
            )),
            None => Ok(None),
        }
    }

    async fn commit_update_rewrite(&self, update: PreparedUpdate) -> Result<()> {
        let PreparedUpdate {
            table,
            schema: _,
            types,
            canonical_wal,
            asg,
            to_del,
            matched,
            located: _,
            txn,
        } = update;
        let new_rows = Self::build_rewritten_rows(matched, &asg, &types, canonical_wal)?;
        let delete_ids = to_del.clone();
        // Older builds decode typed embedding columns through `f32` on replay;
        // per-column text keeps the exact values and NULL bitmap.
        let uses_text_wal = types
            .iter()
            .any(|ty| crate::blocks::embedding_shape(ty).is_some_and(|(_, elem)| elem != 6));
        let block = self.update_wal_block(&new_rows, &types, uses_text_wal);
        if (canonical_wal || uses_text_wal) && block.is_none() {
            return Err(Error::Invalid(format!(
                "typed WAL encoder cannot encode rewritten row(s) for table '{table}'"
            )));
        }
        let table_name = table.to_string();
        let table_ident = self.table_ident(&table)?;
        let index_table = table.to_string();
        let index_rows = new_rows.clone();
        self.commit_rewritten_rows(
            &table,
            &to_del,
            &new_rows,
            txn,
            move |engine, txn, range| {
                Self::update_prepare_commands(
                    engine,
                    txn,
                    range,
                    table_name,
                    table_ident,
                    delete_ids,
                    block,
                )
            },
            move |engine, allocation| {
                Box::pin(Self::update_indexes_after_rewrite(
                    engine,
                    index_table,
                    index_rows,
                    allocation,
                ))
            },
        )
        .await?;
        Ok(())
    }

    fn build_update_assignments(
        assignments: &[(String, parser::ExprAst)],
        schema: &[String],
        types: &[String],
        not_nulls: &[bool],
    ) -> Result<Vec<(usize, Expr)>> {
        let mut asg = Vec::new();
        for (c, e) in assignments {
            let idx = planner::resolve_column(schema, c)?;
            let ty = types
                .get(idx)
                .map(|t| t.to_ascii_uppercase())
                .unwrap_or_default();
            Self::validate_update_assignment(
                c,
                e,
                &ty,
                not_nulls.get(idx).copied().unwrap_or(false),
            )?;
            asg.push((idx, planner::compile_expr(e, schema)?));
        }
        Ok(asg)
    }

    fn validate_update_assignment(
        column: &str,
        expr: &parser::ExprAst,
        ty: &str,
        not_null: bool,
    ) -> Result<()> {
        // A boolean column only takes true/false, not 1/0.
        if ty.starts_with("BOOLEAN") || ty.starts_with("BOOL") {
            if let parser::ExprAst::Literal(l) = expr {
                use parser::Literal as L;
                if matches!(l, L::Int(_) | L::Float(_)) {
                    return Err(Error::Invalid(
                        "parser: Boolean type should be true or false".into(),
                    ));
                }
            }
        }
        // An array value cannot be stored in a scalar column. A numeric vector
        // literal is an array the same way a textual one is.
        if matches!(
            expr,
            parser::ExprAst::Literal(parser::Literal::Array(_) | parser::Literal::Vector(_))
        ) && !Self::update_type_structured(ty)
        {
            return Err(Error::Invalid(format!(
                "not supported type conversion: an array value cannot be stored in column '{column}'"
            )));
        }
        if not_null && matches!(expr, parser::ExprAst::Literal(parser::Literal::Null)) {
            return Err(Error::Invalid(format!(
                "null value in NOT NULL column '{column}'"
            )));
        }
        Ok(())
    }

    fn update_type_structured(ty: &str) -> bool {
        [
            "ARRAY",
            "VECTOR",
            "EMBEDDING",
            "TENSOR",
            "MULTIVECTOR",
            "SPARSE",
            "JSON",
            "VARCHAR",
            "TEXT",
        ]
        .iter()
        .any(|prefix| ty.starts_with(prefix))
    }

    fn build_update_predicate(
        where_pred: &Option<parser::Predicate>,
        schema: &[String],
    ) -> Result<Option<Expr>> {
        match where_pred {
            Some(p) => Ok(Some(planner::predicate_expr(p, schema)?)),
            None => Ok(None),
        }
    }

    async fn collect_update_rows(
        &self,
        table: &str,
        locator: &Option<crate::engine::pg_compat::locator::RowLocator>,
        begin_ts: u64,
        where_pred: &Option<parser::Predicate>,
        pred: &Option<Expr>,
    ) -> Result<(Vec<usize>, Vec<(usize, Vec<Value>)>)> {
        let rows = crate::engine::state::with_read_ts(begin_ts, async {
            match locator {
                Some(locator) => self.rows_for_pg_locator(table, *locator, begin_ts).await,
                None => self.rows_for_predicate(table, where_pred.as_ref()).await,
            }
        })
        .await?;
        if crate::engine::pg_compat::has_update_binding() {
            crate::engine::pg_compat::validate_update_layout(
                &self.table_schema(table)?,
                &self.column_types(table)?,
            )?;
        }
        let mut to_del = Vec::new();
        let mut matched: Vec<(usize, Vec<Value>)> = Vec::new();
        for (seq, row) in rows {
            if row_matches(&row, pred) {
                to_del.push(seq);
                matched.push((seq, row));
            }
        }
        Ok((to_del, matched))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_in_place_update(
        &self,
        table: &str,
        schema: &[String],
        types: &[String],
        asg: &[(usize, Expr)],
        matched: &[(usize, Vec<Value>)],
        to_del: &[usize],
        located: bool,
    ) -> Result<Option<InPlaceUpdate>> {
        if located {
            return Ok(None);
        }
        let mut changed_columns: Vec<usize> = asg.iter().map(|(idx, _)| *idx).collect();
        changed_columns.sort_unstable();
        changed_columns.dedup();
        let Some(plan) = self.patch_update_columns(table, schema, types, &changed_columns, to_del)
        else {
            return Ok(None);
        };
        // The append buffer coerces each cell to its column type when a row
        // enters it (`refresh_block_mirror_rows`); the in-place path skips that
        // buffer, so it coerces here.
        let plan_types: Vec<String> = plan
            .iter()
            .map(|(pos, _)| types.get(*pos).cloned().unwrap_or_default())
            .collect();
        let coercions: Vec<crate::blocks::engine::Coercion> = plan
            .iter()
            .map(|(pos, _)| {
                crate::blocks::engine::patch_coercion_of(
                    types.get(*pos).map(String::as_str).unwrap_or(""),
                )
            })
            .collect();
        let column_ids: Vec<u64> = plan.iter().map(|(_, id)| *id).collect();
        let changed_names: Vec<String> = plan
            .iter()
            .map(|(pos, _)| schema.get(*pos).cloned().unwrap_or_default())
            .collect();
        let plan_index: std::collections::HashMap<usize, usize> = plan
            .iter()
            .enumerate()
            .map(|(pi, (pos, _))| (*pos, pi))
            .collect();
        let mut literals: Vec<Vec<Literal>> = Vec::with_capacity(matched.len());
        let mut cells: Vec<(u64, u64, Value)> =
            Vec::with_capacity(matched.len().saturating_mul(plan.len()));
        for (seq, row) in matched {
            let row_literals = Self::build_patch_row_cells(
                *seq,
                row,
                &plan,
                &plan_index,
                asg,
                types,
                &coercions,
                &mut cells,
            )?;
            literals.push(row_literals);
        }
        let Some(patch_block) = typed_append_block(&literals, &plan_types) else {
            return Ok(None);
        };
        Ok(Some(InPlaceUpdate {
            cells,
            column_ids,
            changed_names,
            patch_block,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_patch_row_cells(
        seq: usize,
        row: &[Value],
        plan: &[(usize, u64)],
        plan_index: &std::collections::HashMap<usize, usize>,
        asg: &[(usize, Expr)],
        types: &[String],
        coercions: &[crate::blocks::engine::Coercion],
        cells: &mut Vec<(u64, u64, Value)>,
    ) -> Result<Vec<Literal>> {
        let mut values: Vec<Option<Value>> = vec![None; plan.len()];
        for (position, (idx, expr)) in asg.iter().enumerate() {
            let Some(pi) = plan_index.get(idx) else {
                continue;
            };
            if *idx >= row.len() {
                continue;
            }
            values[*pi] = Some(
                match crate::engine::pg_compat::update_assignment_value(position, row) {
                    Some(value) => value?,
                    None => expr.eval(row),
                },
            );
        }
        let mut row_literals = Vec::with_capacity(plan.len());
        for (pi, value) in values.into_iter().enumerate() {
            let (pos, column_id) = plan[pi];
            let value = value.unwrap_or_else(|| row.get(pos).cloned().unwrap_or(Value::Null));
            // Apply the same declaration conversion the append path uses for
            // rewritten rows, then the patch-only binary32 FLOAT rounding.
            let normalized =
                crate::engine::state::normalize_value_for_column(&value, types.get(pos))?;
            let coerced = crate::blocks::engine::coerce_cell(normalized, coercions[pi]);
            cells.push((seq as u64, column_id, coerced.clone()));
            row_literals.push(value_to_literal(coerced));
        }
        Ok(row_literals)
    }

    fn build_rewritten_rows(
        matched: Vec<(usize, Vec<Value>)>,
        asg: &[(usize, Expr)],
        types: &[String],
        canonical_wal: bool,
    ) -> Result<Vec<Vec<Value>>> {
        let mut new_rows = Vec::with_capacity(matched.len());
        for (_, row) in matched {
            let mut nr = row.clone();
            for (position, (idx, expr)) in asg.iter().enumerate() {
                if *idx >= nr.len() {
                    continue;
                }
                let raw = match crate::engine::pg_compat::update_assignment_value(position, &row) {
                    Some(value) => value?,
                    None => expr.eval(&row),
                };
                let ty = types.get(*idx);
                nr[*idx] = if canonical_wal || ty.is_some_and(|t| is_embedding_type(t)) {
                    crate::engine::state::normalize_value_for_column(&raw, ty)?
                } else {
                    raw
                };
            }
            new_rows.push(nr);
        }
        Ok(new_rows)
    }

    fn update_wal_block(
        &self,
        new_rows: &[Vec<Value>],
        types: &[String],
        uses_text_wal: bool,
    ) -> Option<Vec<storage::wal::block::BlockColumn>> {
        let block = if uses_text_wal {
            crate::engine::state::text_columns_wal_block(new_rows, types)
        } else {
            typed_append_block_values(new_rows, types)
        };
        #[cfg(test)]
        {
            if self
                .force_typed_wal_failure
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return None;
            }
        }
        block
    }

    #[allow(clippy::too_many_arguments)]
    fn update_prepare_commands(
        engine: &Engine,
        txn: &mut Txn,
        range: RowRange,
        table_name: String,
        table_ident: Option<(String, String, String)>,
        delete_ids: Vec<usize>,
        block: Option<Vec<storage::wal::block::BlockColumn>>,
    ) -> Result<()> {
        let Some((_, table_id, _)) = table_ident else {
            return Ok(());
        };
        let Some(block) = block else {
            return Ok(());
        };
        // The reference emits one frame holding the delete and then the append,
        // both typed (`NewTxn::Update` -> `DeleteRows` then `Append`).
        txn.set_typed_commands(vec![
            engine.delete_command(&table_name, &table_id, &delete_ids),
            engine.append_command(&table_name, &table_id, range.ranges(), block),
        ]);
        Ok(())
    }

    async fn update_indexes_after_rewrite(
        engine: &Engine,
        table: String,
        index_rows: Vec<Vec<Value>>,
        allocation: RowRange,
    ) -> Result<()> {
        // A table with no index has nothing to feed.
        if !(engine.has_index_declaration(&table) || engine.any_in_memory_index()) {
            return Ok(());
        }
        let schema = engine.table_schema(&table).unwrap_or_default();
        if !(engine.table_has_memory_index(&table) || engine.has_index_declaration(&table)) {
            return Ok(());
        }
        let gate = {
            let mut gates = engine.context.index_builder_gates.lock().unwrap();
            std::sync::Arc::clone(gates.entry(engine.table_key(&table)).or_default())
        };
        let _turn = gate.lock().await;
        let mut row_texts: Vec<(usize, Vec<String>)> = Vec::with_capacity(index_rows.len());
        for (k, nr) in index_rows.iter().enumerate() {
            let seq = allocation.seq_at(k);
            engine.update_indexes_on_insert_text(&table, seq, nr, &schema)?;
            let texts: Vec<String> = nr.iter().map(|v| v.to_slt_string()).collect();
            row_texts.push((seq, texts));
        }
        let batch: Vec<(usize, &[String])> = row_texts
            .iter()
            .map(|(seq, cells)| (*seq, cells.as_slice()))
            .collect();
        engine
            .update_text_indexes_batch_async(&table, &batch, &schema, None)
            .await;
        for (seq, texts) in &row_texts {
            engine.update_vector_caches(&table, *seq, texts).await;
        }
        Ok(())
    }

    /// `Statement::Select`; split out of `execute_stmt_inner`.
    async fn stmt_select(&self, stmt: &Statement) -> Result<QueryResult> {
        // The rows stay `Value`s: rendering every cell to text here only
        // for the protocol layer to parse it back was ~40% of a scan's
        // server time (`docs/SELECT_CHAIN.md`).
        //
        // The scan itself is a blocking unit (it waits on the scan
        // gate and drives the block fan-out), so the statement task
        // hands it to the blocking pool rather than occupying a runtime
        // worker - a worker that ran it would stop polling every other
        // task, including this scan's own fan-out, for the whole query.
        //
        // `run_select` waits for the gate with an `await` before it
        // reaches that point, so the pool thread only ever carries the
        // actual scan.
        //
        // **Boxed**: the SELECT chain is the largest future in the
        // engine (a 600-line recursive plan walk plus the operator
        // chain). Inlined into `execute`, it becomes part of the
        // generated front end's dispatch state machine - a ~1500-line
        // match that already earns the 8 MiB worker stack - and the
        // combination overflowed it. A box keeps the dispatch frame at
        // one pointer.
        let (columns, rows, total_hits_count) = Box::pin(self.run_select(stmt)).await?;
        Ok(QueryResult::Rows {
            columns,
            rows,
            total_hits_count,
        })
    }

    /// Runs an optimized plan.
    ///
    /// `source_columns` is the unpruned column list the caller materialised its
    /// rows from (C++ keeps that binding in the scan and remaps down to the
    /// pruned list); `candidate` is the index scan the planner selected for this
    /// scan, which the scan operator applies before handing rows to the chain.
    #[allow(clippy::too_many_arguments)] // one argument per planner hint the plan carries
    fn rewrite_result_cache_plan(
        &self,
        plan: LogicalPlan,
        cacheable: bool,
        begin_ts: u64,
    ) -> LogicalPlan {
        if cacheable {
            planner::result_cache::ResultCacheGetter::rewrite(
                plan,
                self.plan_cache.as_ref(),
                begin_ts,
            )
        } else {
            plan
        }
    }

    async fn run_plan_search(
        &self,
        plan: &LogicalPlan,
        clause: SearchClause,
        pred: Option<Expr>,
    ) -> Result<Vec<Vec<Value>>> {
        let (table, columns) = plan_scan_of(plan)
            .ok_or_else(|| common::Error::Invalid("SEARCH without a scan".into()))?;
        // The scan's list is the row's layout: the table columns the
        // projection kept, then the hidden columns it reads.
        let (rows, _hidden) = self
            .run_search(&table, &clause, pred.as_ref(), &columns)
            .await?;
        Ok(rows)
    }

    async fn direct_projection_result(
        &self,
        plan: &LogicalPlan,
        override_rows: &mut Option<Vec<Vec<Value>>>,
        override_block: Option<Batch>,
        source_columns: Option<&Vec<String>>,
    ) -> Result<Option<(Vec<String>, Batch, Option<usize>)>> {
        let mut rows = override_rows.take();
        let mut block = override_block;
        if let Some((columns, batch)) = self
            .direct_projection(plan, &mut rows, &mut block, source_columns)
            .await?
        {
            let total_hits_count =
                crate::engine::state::total_hits_enabled().then_some(batch.row_count);
            return Ok(Some((columns, batch, total_hits_count)));
        }
        *override_rows = rows;
        Ok(None)
    }

    async fn cross_product_spec(
        &self,
        columns: Vec<String>,
        tables: Vec<(String, Vec<String>)>,
        ctes: &std::collections::HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        override_rows: &mut Option<Vec<Vec<Value>>>,
        source_columns: &Option<Vec<String>>,
    ) -> Result<crate::operator::scan::SourceSpec> {
        let mut factors = Vec::with_capacity(tables.len());
        for (at, (table, kept)) in tables.into_iter().enumerate() {
            let factor = if at == 0 && override_rows.is_some() {
                crate::align_rows(
                    override_rows.take().unwrap_or_default(),
                    &kept,
                    source_columns.as_deref().unwrap_or(&kept),
                )
            } else if let Some((schema, rows)) = ctes.get(&table) {
                crate::align_rows(rows.clone(), &kept, schema)
            } else {
                let schema = self.table_schema(&table)?;
                let wanted = crate::operator::scan::schema_subset(&schema, &kept);
                let rows = self
                    .fetch_rows_pruned_wanted(&table, &[], wanted.as_deref())
                    .await?;
                crate::align_rows(rows, &kept, &schema)
            };
            let empty = factor.is_empty();
            factors.push(factor);
            if empty {
                break;
            }
        }
        Ok(crate::operator::scan::SourceSpec::CrossProduct { columns, factors })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_plan(
        &self,
        plan: LogicalPlan,
        ctes: &std::collections::HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
        mut override_rows: Option<Vec<Vec<Value>>>,
        override_block: Option<Batch>,
        source_columns: Option<Vec<String>>,
        candidate: Option<planner::index_scan::IndexScanCandidate>,
        unmatchable: bool,
        fulltext_substring: bool,
        catalog: Option<planner::index_scan::IndexCatalog>,
        rough_filter_done: bool,
        search: Option<(parser::SearchClause, Option<expression::Expr>)>,
    ) -> Result<(Vec<String>, Batch, Option<usize>)> {
        // The index filter was built over the scan layout that still contains
        // the pushed-down columns; remember how those map onto the row before
        // `LazyLoad` drops them (C++ keeps the column bound in the index scan).
        let index_positions =
            indexed_scan_positions(&plan, source_columns.as_deref(), candidate.is_some());
        // Every full-text column and effective index the index filter reads.
        let fulltext_index_columns = plan_fulltext_index_columns(&plan, candidate.as_ref());
        // The production optimizer: the C++ rule order (`optimizer_impl.cpp`).
        // The first two rules ran before the range lookup; the bound plan was
        // already re-stacked by the binder (`optimize::normalize`).
        // The first two rules ran before the index-scan range lookup (the
        // candidate has to exist there), so this pass starts at the pruner.
        // The optimizer is dropped before the first `await` below: its rule list
        // is `Vec<Box<dyn OptimizerRule>>`, and that trait is not `Send`, so
        // keeping it alive across a suspension point would make this whole
        // future non-`Send` (and a SELECT no longer runnable on a worker).
        let plan = optimize_search_plan(plan, catalog, rough_filter_done, search.is_some())?;
        // `ResultCacheGetter` is registered last in the reference's optimizer
        // list, so it keys the *rewritten* nodes the scan actually produces.
        let begin_ts = self.current_ts();
        let bounded = crate::engine::pg_compat::materialization::active();
        let cacheable = !bounded && self.result_cache_active();
        let plan = self.rewrite_result_cache_plan(plan, cacheable, begin_ts);
        #[cfg(test)]
        LAST_PLAN_DEBUG.with(|slot| *slot.borrow_mut() = Some(format!("{plan:?}")));
        // The optimizer has pruned the scan's column list. For a `SEARCH`, that
        // list is the shape the search must produce: the table columns the
        // projection kept, followed by the hidden ones. Running it here - after
        // the pruner, before the operators - means the search reads exactly the
        // rows the plan will use, and `SELECT ROW_ID()` keeps no table column
        // and never touches the blocks that hold them.
        if let Some((clause, pred)) = search {
            override_rows = Some(self.run_plan_search(&plan, clause, pred).await?);
        }
        // A projection over a plain scan is a column selection (plus, at most, a
        // row predicate): answer it here, where every row costs one `Value`
        // clone instead of a trip through the `DataChunk` machinery.
        // A cached plan goes through the operators: the cache node the
        // optimizer inserted is what answers the repeat, and it only runs in
        // the operator chain.
        if direct_projection_allowed(
            bounded,
            cacheable,
            candidate.is_some(),
            unmatchable,
            fulltext_substring,
        ) {
            if let Some(result) = self
                .direct_projection_result(
                    &plan,
                    &mut override_rows,
                    override_block,
                    source_columns.as_ref(),
                )
                .await?
            {
                return Ok(result);
            }
        }
        // Lower the plan to the operator chain and build the fragment's source.
        // `lower` is total: every `LogicalPlan` node has an operator.
        let crate::operator::lower::Lowered {
            operators,
            names,
            source,
        } = crate::operator::lower::lower(&plan)?;
        let spec = match source {
            crate::operator::lower::SourceKind::Values { columns, rows } => {
                crate::operator::scan::SourceSpec::Values { columns, rows }
            }
            crate::operator::lower::SourceKind::Table { table, columns } => {
                let schema = self.table_schema(&table).unwrap_or_default();
                table_scan_spec(
                    &plan,
                    table,
                    columns,
                    &schema,
                    source_columns,
                    override_rows,
                    candidate,
                    index_positions,
                    fulltext_index_columns,
                    fulltext_substring,
                )
            }
            crate::operator::lower::SourceKind::CrossProduct { columns, tables } => {
                self.cross_product_spec(columns, tables, ctes, &mut override_rows, &source_columns)
                    .await?
            }
            crate::operator::lower::SourceKind::Join {
                columns,
                left,
                right,
                left_columns,
                right_columns,
                left_key,
                right_key,
                left_width,
            } => {
                crate::operator::scan::SourceSpec::Join(Box::new(crate::operator::scan::JoinScan {
                    columns,
                    left,
                    right,
                    left_columns,
                    right_columns,
                    left_key,
                    right_key,
                    left_width,
                    left_rows: override_rows,
                    left_source_columns: source_columns,
                }))
            }
        };
        let mut source = crate::operator::scan::PhysicalSource::new(
            self,
            spec,
            crate::chunk::DEFAULT_VECTOR_SIZE,
        );
        source.set_unmatchable(unmatchable);
        // The operators exchange chunks and merge them into rows; the block the
        // result carries is built from those rows once, at the fragment's
        // boundary (an expression, a sort or an aggregate works on rows).
        let (names, rows, total_hits_count) =
            crate::operator::run_operators(operators, names, &mut source).await?;
        // No LIMIT/OFFSET in the chain means the result itself is the whole
        // matched set; a counting Limit/Top already reported the count before
        // its limit.
        let total_hits_count =
            total_hits_count.or(crate::engine::state::total_hits_enabled().then_some(rows.len()));
        reserve_bounded_rows(&rows, bounded)?;
        let mut block = Batch::from_rows(rows);
        block.columns = names.clone();
        Ok((names, block, total_hits_count))
    }
}

/// True when a `filter_text`/`filter_fulltext` call appears anywhere in the
/// predicate. Such a call is answered by a full-text index and may name one with
/// `column@index`; the columnar fast path evaluates the predicate row by row,
/// which drops the hint (and with it the chosen analyzer).
fn has_fulltext_call(p: &Predicate) -> bool {
    match p {
        Predicate::Not(inner) => has_fulltext_call(inner),
        Predicate::IsTrue(e) => expr_has_fulltext_call(e),
        Predicate::Cmp(l, _, r) => expr_has_fulltext_call(l) || expr_has_fulltext_call(r),
        Predicate::IsNull(e, _) => expr_has_fulltext_call(e),
        Predicate::Like(l, r, _, _) => expr_has_fulltext_call(l) || expr_has_fulltext_call(r),
        Predicate::In(e, list, _) => {
            expr_has_fulltext_call(e) || list.iter().any(expr_has_fulltext_call)
        }
        Predicate::Bool(l, _, r) => has_fulltext_call(l) || has_fulltext_call(r),
    }
}

fn expr_has_fulltext_call(e: &ExprAst) -> bool {
    match e {
        ExprAst::Func { name, args } => {
            name.eq_ignore_ascii_case("filter_text")
                || name.eq_ignore_ascii_case("filter_fulltext")
                || args.iter().any(expr_has_fulltext_call)
        }
        ExprAst::Binary(l, _, r) | ExprAst::Cmp(l, _, r) => {
            expr_has_fulltext_call(l) || expr_has_fulltext_call(r)
        }
        ExprAst::And(l, r) | ExprAst::Or(l, r) => {
            expr_has_fulltext_call(l) || expr_has_fulltext_call(r)
        }
        ExprAst::Not(x) => expr_has_fulltext_call(x),
        _ => false,
    }
}

/// Removes the planner's `WHERE` filter from a `SEARCH` plan: the search
/// executor already applied that predicate with index-aware full-text
/// semantics, so keeping the `Filter` would re-evaluate full-text leaves via
/// the raw tokenizer fallback. A `HAVING` filter (directly above `Aggregate`)
/// is preserved.
fn strip_search_where_filter(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { input, predicate } => {
            let input = strip_search_where_filter(*input);
            if matches!(input, LogicalPlan::Aggregate { .. }) {
                LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate,
                }
            } else {
                input
            }
        }
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => LogicalPlan::Projection {
            input: Box::new(strip_search_where_filter(*input)),
            exprs,
            names,
        },
        LogicalPlan::Aggregate {
            input,
            group_keys,
            group_names,
            aggs,
        } => LogicalPlan::Aggregate {
            input: Box::new(strip_search_where_filter(*input)),
            group_keys,
            group_names,
            aggs,
        },
        LogicalPlan::Sort { input, keys } => LogicalPlan::Sort {
            input: Box::new(strip_search_where_filter(*input)),
            keys,
        },
        LogicalPlan::Limit { input, n } => LogicalPlan::Limit {
            input: Box::new(strip_search_where_filter(*input)),
            n,
        },
        LogicalPlan::Offset { input, n } => LogicalPlan::Offset {
            input: Box::new(strip_search_where_filter(*input)),
            n,
        },
        LogicalPlan::Join {
            left,
            right,
            left_key,
            right_key,
            left_width,
        } => LogicalPlan::Join {
            left: Box::new(strip_search_where_filter(*left)),
            right: Box::new(strip_search_where_filter(*right)),
            left_key,
            right_key,
            left_width,
        },
        other => other,
    }
}
