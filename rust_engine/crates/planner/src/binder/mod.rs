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

//! Query binding: turns parsed statement fragments into a logical plan.
//!
//! C++ `QueryBinder` also binds INSERT/DELETE/UPDATE/COMPACT statements and
//! table refs. In the Rust engine those statements are executed directly by
//! `infinity-executor` (their bound forms are not represented as a
//! `LogicalPlan`), so the binder here covers the SELECT path: FROM/JOIN table
//! refs, the select list, predicates and the clause ordering. It is the public
//! entry point that `plan_select` itself is built on.

use common::{Error, Result};
use expression::{Expr, Value};
use parser::{BoolOp, ExprAst, JoinClause, Literal, OrderKey, Predicate, SelectItem};

use crate::bind_context::SearchExpr;
use crate::subquery::{
    BoundSubquery, CorrelatedExpressionsDetector, DepthColumn, SubqueryExpr, SubqueryPlan,
    SubqueryType,
};
use crate::{output_schema, resolve_column, BindContext, ColumnBinding, LogicalPlan};

/// C++ `BoundDeleteStatement`: the target table and the bound predicate.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundDeleteStatement {
    pub table: String,
    pub predicate: Option<Expr>,
}

/// C++ `BoundUpdateStatement`: table, bound `(column, value)` assignments and
/// the bound predicate.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundUpdateStatement {
    pub table: String,
    pub assignments: Vec<(usize, Expr)>,
    pub predicate: Option<Expr>,
}

/// C++ `BoundInsertStatement`: resolved target columns and literal rows.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundInsertStatement {
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// C++ `BoundSelectStatement`: the select plan plus its output names.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelectStatement {
    pub plan: LogicalPlan,
    pub output_names: Vec<String>,
}

impl BoundSelectStatement {
    fn new(plan: LogicalPlan) -> Self {
        Self {
            output_names: output_schema(&plan),
            plan,
        }
    }
}

pub struct SelectBindRequest<'a> {
    pub items: &'a [SelectItem],
    pub tables: &'a [(String, Vec<String>)],
    pub join: Option<&'a JoinClause>,
    pub where_pred: Option<&'a Predicate>,
    pub group_by: &'a [ExprAst],
    pub having: Option<&'a Predicate>,
    pub order_by: &'a [OrderKey],
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub distinct: bool,
}

/// C++ `QueryBinder`.
#[derive(Debug, Default, Clone, Copy)]
pub struct QueryBinder;

impl QueryBinder {
    pub fn new() -> Self {
        Self
    }

    /// C++ `BindSelect`: binds a parsed `SELECT`.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_select(
        &self,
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
    ) -> Result<BoundSelectStatement> {
        self.bind_select_with_search(
            &SelectBindRequest {
                items,
                tables,
                join,
                where_pred,
                group_by,
                having,
                order_by,
                limit,
                offset,
                distinct,
            },
            None,
        )
    }

    /// [`Self::bind_select`] for a statement that carries a `SEARCH` clause.
    ///
    /// The clause decides which pseudo-columns the plan may expose: `SCORE`
    /// needs a fusion or a text/tensor match, `DISTANCE`/`SIMILARITY` need a
    /// vector match with a matching metric (`BindContext::bound_search`, the
    /// port of C++ `BoundSearch`). Without this the flags stayed false and the
    /// planner rejected `SCORE()` even under a `MATCH TEXT` that justifies it.
    pub fn bind_select_with_search(
        &self,
        req: &SelectBindRequest<'_>,
        search: Option<&SearchExpr>,
    ) -> Result<BoundSelectStatement> {
        let SelectBindRequest {
            items,
            tables,
            join,
            where_pred,
            group_by,
            having,
            order_by,
            limit,
            offset,
            distinct,
        } = *req;
        // Step 1 of `BindSelect`: the root bind context, with one table binding
        // per FROM/JOIN entry. Every column of the statement is then resolved
        // through it, so a qualified `table.column` binds and an unqualified
        // name two tables produce is rejected as ambiguous.
        let mut context = BindContext::from_tables(tables);
        context.bound_search(search)?;
        let plan = crate::plan_select_bound(
            &context,
            &crate::SelectPlanArgs {
                items,
                tables,
                join,
                where_pred,
                group_by,
                having,
                order_by,
                limit,
                offset,
                distinct,
            },
        )?;
        Ok(BoundSelectStatement::new(plan))
    }

    /// C++ `BuildFromClause`: one scan per table, joined on the clause keys.
    pub fn bind_from(
        &self,
        tables: &[(String, Vec<String>)],
        join: Option<&JoinClause>,
    ) -> Result<LogicalPlan> {
        let context = BindContext::from_tables(tables);
        crate::build_source(&context, tables, join)
    }

    /// C++ `BindInsert`: resolves the target column list and checks every row.
    pub fn bind_insert(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: &[Vec<Literal>],
        schema: &[String],
    ) -> Result<BoundInsertStatement> {
        let columns: Vec<String> = match columns {
            Some(columns) => columns.to_vec(),
            None => schema.to_vec(),
        };
        for column in &columns {
            resolve_column(schema, column)?;
        }
        let mut bound_rows = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != columns.len() {
                return Err(Error::Invalid(format!(
                    "insert row has {} values but {} columns were named",
                    row.len(),
                    columns.len()
                )));
            }
            bound_rows.push(row.iter().map(Value::from_literal).collect());
        }
        Ok(BoundInsertStatement {
            table: table.to_string(),
            columns,
            rows: bound_rows,
        })
    }

    /// C++ `BindDelete`: binds the optional predicate against the table schema.
    pub fn bind_delete(
        &self,
        table: &str,
        where_pred: Option<&Predicate>,
        schema: &[String],
    ) -> Result<BoundDeleteStatement> {
        Ok(BoundDeleteStatement {
            table: table.to_string(),
            predicate: where_pred
                .map(|p| self.bind_predicate(p, schema))
                .transpose()?,
        })
    }

    /// C++ `BindUpdate`: resolves assignment targets and binds every expression.
    pub fn bind_update(
        &self,
        table: &str,
        assignments: &[(String, ExprAst)],
        where_pred: Option<&Predicate>,
        schema: &[String],
    ) -> Result<BoundUpdateStatement> {
        let mut bound = Vec::with_capacity(assignments.len());
        for (column, expr) in assignments {
            bound.push((
                resolve_column(schema, column)?,
                self.bind_expression(expr, schema)?,
            ));
        }
        Ok(BoundUpdateStatement {
            table: table.to_string(),
            assignments: bound,
            predicate: where_pred
                .map(|p| self.bind_predicate(p, schema))
                .transpose()?,
        })
    }

    /// C++ `BuildTable`: a base-table scan.
    pub fn bind_table(&self, table: &str, columns: Vec<String>) -> LogicalPlan {
        LogicalPlan::Scan {
            table: table.to_string(),
            columns,
        }
    }

    /// C++ `BindExpression`: resolves names against a bound schema.
    pub fn bind_expression(&self, expr: &ExprAst, schema: &[String]) -> Result<Expr> {
        crate::compile_expr(expr, schema)
    }

    /// C++ `BindPredicate`: resolves a WHERE/HAVING predicate.
    pub fn bind_predicate(&self, pred: &Predicate, schema: &[String]) -> Result<Expr> {
        crate::predicate_expr(pred, schema)
    }

    /// C++ `QueryBinder::BindSubquery` + `SubqueryUnnest` pre-pass: binds a
    /// subquery/derived-table `SELECT` into the depth-annotated
    /// [`SubqueryPlan`], then asks [`CorrelatedExpressionsDetector`] whether it
    /// reads the enclosing query.
    ///
    /// A name that resolves in the subquery's own schema binds at depth 0; one
    /// that only the enclosing query knows binds at depth 1, which is exactly
    /// how the reference marks a correlated column.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_subquery(
        &self,
        kind: SubqueryType,
        table: Option<&str>,
        local_columns: &[String],
        items: &[SelectItem],
        where_pred: Option<&Predicate>,
        outer_columns: &[String],
    ) -> Result<BoundSubquery> {
        let Some(table) = table else {
            return Err(Error::Invalid(
                "a subquery without FROM cannot be bound".into(),
            ));
        };
        let local_refs: Vec<&str> = local_columns.iter().map(String::as_str).collect();
        let mut plan = SubqueryPlan::scan(table, local_refs, 0);
        let mut correlated = Vec::new();
        if let Some(pred) = where_pred {
            let predicate = bind_subquery_predicate(
                pred,
                local_columns,
                table,
                outer_columns,
                &mut correlated,
            )?;
            plan = SubqueryPlan::filter(plan, predicate);
        }
        // Only plain column projections are represented; anything else keeps
        // the scan's own columns.
        let projected: Option<Vec<SubqueryExpr>> = items
            .iter()
            .map(|item| match item {
                SelectItem::Column(name) => Ok(Some(bind_subquery_column(
                    name,
                    local_columns,
                    table,
                    outer_columns,
                    &mut correlated,
                )?)),
                _ => Ok(None),
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .collect();
        if let Some(exprs) = projected {
            if !exprs.is_empty() {
                let names: Vec<String> = items
                    .iter()
                    .map(|item| match item {
                        SelectItem::Column(name) => name.clone(),
                        _ => String::new(),
                    })
                    .collect();
                let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
                plan = SubqueryPlan::projection(plan, exprs, name_refs, 0);
            }
        }
        let mut detector = CorrelatedExpressionsDetector::new(Vec::new());
        detector.visit_plan(&plan)?;
        let bound = BoundSubquery::new(kind, plan);
        Ok(if detector.is_correlated() {
            bound.with_correlated(correlated)
        } else {
            bound
        })
    }
}

/// Binds one column reference of a subquery, recording outer references.
fn bind_subquery_column(
    name: &str,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    let (qualifier, base) = match name.rsplit_once('.') {
        Some((q, b)) => (Some(q.rsplit('.').next().unwrap_or(q)), b),
        None => (None, name),
    };
    // A name qualified by a table other than the subquery's own FROM cannot
    // be local, even when the bare column exists locally: that is the
    // shadowed outer-reference case. Only unqualified names (or names
    // qualified with the local table) may bind to the local scan.
    let local_table = local_table.rsplit('.').next().unwrap_or(local_table);
    let qualified_elsewhere = qualifier.is_some_and(|q| !q.eq_ignore_ascii_case(local_table));
    if !qualified_elsewhere {
        if let Some(i) = local.iter().position(|c| c == base) {
            return Ok(SubqueryExpr::col(ColumnBinding::new(0, i), 0));
        }
    }
    let column = match outer.iter().position(|c| c == base || c == name) {
        Some(i) => DepthColumn::outer(ColumnBinding::new(0, i)),
        None => {
            return Err(Error::Invalid(format!("unknown column '{name}'")));
        }
    };
    if !correlated.iter().any(|c| c.binding == column.binding) {
        correlated.push(column.clone());
    }
    Ok(SubqueryExpr::Column(column))
}

fn bind_subquery_pair(
    a: &ExprAst,
    b: &ExprAst,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<(SubqueryExpr, SubqueryExpr)> {
    Ok((
        bind_subquery_expr(a, local, local_table, outer, correlated)?,
        bind_subquery_expr(b, local, local_table, outer, correlated)?,
    ))
}

fn bind_subquery_expr(
    expr: &ExprAst,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    Ok(match expr {
        ExprAst::Column(name) => bind_subquery_column(name, local, local_table, outer, correlated)?,
        ExprAst::Literal(value) => SubqueryExpr::Literal(Value::from_literal(value)),
        other => bind_subquery_compound(other, local, local_table, outer, correlated)?,
    })
}

fn bind_subquery_compound(
    expr: &ExprAst,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    match expr {
        ExprAst::Binary(..) | ExprAst::Cmp(..) | ExprAst::And(..) | ExprAst::Or(..) => {
            bind_subquery_operator(expr, local, local_table, outer, correlated)
        }
        ExprAst::Not(a) => Ok(SubqueryExpr::Not(Box::new(bind_subquery_expr(
            a,
            local,
            local_table,
            outer,
            correlated,
        )?))),
        ExprAst::Func { name, args } => {
            bind_subquery_args(name.clone(), args, local, local_table, outer, correlated)
        }
        // An aggregate keeps its own node; a subquery expression only needs the
        // aggregate's arguments bound (a correlated `SUM(t.c) + 1`).
        ExprAst::Agg { args, .. } => bind_subquery_args(
            "AGG".to_string(),
            args,
            local,
            local_table,
            outer,
            correlated,
        ),
        other => bind_subquery_expr(other, local, local_table, outer, correlated),
    }
}

fn bind_subquery_args(
    name: String,
    args: &[ExprAst],
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    let args = args
        .iter()
        .map(|a| bind_subquery_expr(a, local, local_table, outer, correlated))
        .collect::<Result<Vec<_>>>()?;
    Ok(SubqueryExpr::Func { name, args })
}

fn bind_subquery_operator(
    expr: &ExprAst,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    Ok(match expr {
        ExprAst::Binary(a, op, b) => {
            let (a, b) = bind_subquery_pair(a, b, local, local_table, outer, correlated)?;
            SubqueryExpr::Binary(Box::new(a), *op, Box::new(b))
        }
        ExprAst::Cmp(a, op, b) => {
            let (a, b) = bind_subquery_pair(a, b, local, local_table, outer, correlated)?;
            SubqueryExpr::Cmp(Box::new(a), *op, Box::new(b))
        }
        ExprAst::And(a, b) => {
            let (a, b) = bind_subquery_pair(a, b, local, local_table, outer, correlated)?;
            SubqueryExpr::And(Box::new(a), Box::new(b))
        }
        ExprAst::Or(a, b) => {
            let (a, b) = bind_subquery_pair(a, b, local, local_table, outer, correlated)?;
            SubqueryExpr::Or(Box::new(a), Box::new(b))
        }
        other => bind_subquery_expr(other, local, local_table, outer, correlated)?,
    })
}

fn bind_subquery_predicate(
    pred: &Predicate,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    Ok(match pred {
        Predicate::Cmp(a, op, b) => {
            let (a, b) = bind_subquery_pair(a, b, local, local_table, outer, correlated)?;
            SubqueryExpr::Cmp(Box::new(a), *op, Box::new(b))
        }
        Predicate::IsTrue(e) => bind_subquery_expr(e, local, local_table, outer, correlated)?,
        Predicate::IsNull(e, neg) => {
            bind_subquery_null(e, *neg, local, local_table, outer, correlated)?
        }
        Predicate::Bool(a, op, b) => {
            bind_subquery_bool(a, *op, b, local, local_table, outer, correlated)?
        }
        other => bind_subquery_predicate_other(other, local, local_table, outer, correlated)?,
    })
}

fn bind_subquery_null(
    e: &ExprAst,
    neg: bool,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    Ok(SubqueryExpr::Func {
        name: if neg { "is_not_null" } else { "is_null" }.into(),
        args: vec![bind_subquery_expr(
            e,
            local,
            local_table,
            outer,
            correlated,
        )?],
    })
}

fn bind_subquery_bool(
    a: &Predicate,
    op: BoolOp,
    b: &Predicate,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    let a = bind_subquery_predicate(a, local, local_table, outer, correlated)?;
    let b = bind_subquery_predicate(b, local, local_table, outer, correlated)?;
    Ok(match op {
        BoolOp::And => SubqueryExpr::And(Box::new(a), Box::new(b)),
        BoolOp::Or => SubqueryExpr::Or(Box::new(a), Box::new(b)),
    })
}

fn bind_subquery_predicate_other(
    pred: &Predicate,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    Ok(match pred {
        Predicate::Like(a, pat, _esc, neg) => {
            bind_subquery_like(a, pat, *neg, local, local_table, outer, correlated)?
        }
        Predicate::In(a, values, neg) => {
            bind_subquery_in(a, values, *neg, local, local_table, outer, correlated)?
        }
        Predicate::Not(a) => SubqueryExpr::Not(Box::new(bind_subquery_predicate(
            a,
            local,
            local_table,
            outer,
            correlated,
        )?)),
        other => bind_subquery_predicate(other, local, local_table, outer, correlated)?,
    })
}

fn bind_subquery_like(
    a: &ExprAst,
    pat: &ExprAst,
    neg: bool,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    let a = bind_subquery_expr(a, local, local_table, outer, correlated)?;
    let pat = bind_subquery_expr(pat, local, local_table, outer, correlated)?;
    Ok(SubqueryExpr::Func {
        name: if neg { "not_like" } else { "like" }.into(),
        args: vec![a, pat],
    })
}

#[allow(clippy::too_many_arguments)]
fn bind_subquery_in(
    a: &ExprAst,
    values: &[ExprAst],
    neg: bool,
    local: &[String],
    local_table: &str,
    outer: &[String],
    correlated: &mut Vec<DepthColumn>,
) -> Result<SubqueryExpr> {
    let a = bind_subquery_expr(a, local, local_table, outer, correlated)?;
    let values = values
        .iter()
        .map(|v| bind_subquery_expr(v, local, local_table, outer, correlated))
        .collect::<Result<Vec<_>>>()?;
    Ok(SubqueryExpr::In(Box::new(a), values, neg))
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
