// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{ops::ControlFlow, rc::Rc};

use expression::Value;
use parser::postgres::ast;
use planner::postgres::{describe_projection_with, Relation};

use super::catalog::{reserve_row, CatalogSnapshot};
use super::catalog_query::{
    eval, join_on, join_scope, select_with_outer, validate_predicate, Sources,
};
use super::lower::{ordinary_select, select_limits};
use super::scalar::Scalars;
use super::{QueryError, ResultColumn};
use crate::QueryResult;

pub(super) struct SubqueryPlan {
    relations: Vec<Relation>,
    local_count: usize,
    columns: Vec<ResultColumn>,
}

fn bind(
    query: &ast::Query,
    parent: &Scalars<'_>,
    snapshot: &CatalogSnapshot<'_>,
) -> Result<Rc<SubqueryPlan>, QueryError> {
    let key = std::ptr::from_ref(query);
    if let Some(plan) = snapshot.subqueries.borrow().get(&key) {
        return Ok(Rc::clone(plan));
    }
    let select = ordinary_select(query)?;
    require_no_distinct(select)?;
    let (mut relations, local_count) = bind_local_relations(select, parent, snapshot)?;
    append_outer_relations(parent, &mut relations)?;
    let scoped = Scalars {
        relations: &relations,
        row: None,
        ..*parent
    };
    let columns = describe_projection_with(&select.projection, &relations, |expr| {
        scoped.describe_checked(expr).map_err(Into::into)
    })?;
    validate_subqueries(&select.projection, &scoped)?;
    if let Some(expr) = &select.selection {
        validate_predicate(&scoped, expr, "WHERE")?;
    }
    validate_join_conditions(select, &relations, local_count, &scoped)?;
    validate_order_by(query.order_by.as_ref(), &scoped)?;
    let plan = Rc::new(SubqueryPlan {
        relations,
        local_count,
        columns,
    });
    snapshot
        .subqueries
        .borrow_mut()
        .insert(key, Rc::clone(&plan));
    Ok(plan)
}

fn require_no_distinct(select: &ast::Select) -> Result<(), QueryError> {
    if matches!(select.distinct, None | Some(ast::Distinct::All)) {
        return Ok(());
    }
    Err(QueryError::new(
        "0A000",
        "unsupported PostgreSQL EXISTS DISTINCT",
    ))
}

fn bind_local_relations(
    select: &ast::Select,
    parent: &Scalars<'_>,
    snapshot: &CatalogSnapshot<'_>,
) -> Result<(Vec<Relation>, usize), QueryError> {
    let mut relations = Vec::new();
    let Some(first) = select.from.first() else {
        return Ok((relations, 0));
    };
    if select.from.len() > 1 {
        return Err(QueryError::new(
            "0A000",
            "unsupported PostgreSQL subquery FROM clause",
        ));
    }
    relations.push(snapshot.bind_factor(&first.relation, parent.connection)?);
    for join in &first.joins {
        let (_, left_outer) = join_on(join)?;
        let mut relation = snapshot.bind_factor(&join.relation, parent.connection)?;
        if relations
            .iter()
            .any(|existing| existing.name == relation.name)
        {
            return Err(QueryError::new(
                "42712",
                format!("duplicate relation name {}", relation.name.join(".")),
            ));
        }
        if left_outer {
            for column in &mut relation.columns {
                column.nullable = true;
            }
        }
        relations.push(relation);
    }
    let local_count = relations.len();
    Ok((relations, local_count))
}

fn append_outer_relations(
    parent: &Scalars<'_>,
    relations: &mut Vec<Relation>,
) -> Result<(), QueryError> {
    for relation in parent.relations {
        reserve_row(
            &mut parent.materialization.borrow_mut(),
            relation.columns.len(),
            0,
        )?;
        let mut outer = relation.clone();
        outer.scope_depth += 1;
        relations.push(outer);
    }
    Ok(())
}

fn validate_join_conditions(
    select: &ast::Select,
    relations: &[Relation],
    local_count: usize,
    scoped: &Scalars<'_>,
) -> Result<(), QueryError> {
    let Some(first) = select.from.first() else {
        return Ok(());
    };
    for (index, join) in first.joins.iter().enumerate() {
        let visible = join_scope(relations, index + 1, local_count);
        let on_scope = Scalars {
            relations: &visible,
            ..*scoped
        };
        validate_predicate(&on_scope, join_on(join)?.0, "JOIN ON")?;
    }
    Ok(())
}

fn validate_order_by(order: Option<&ast::OrderBy>, scoped: &Scalars<'_>) -> Result<(), QueryError> {
    let Some(order) = order else {
        return Ok(());
    };
    let ast::OrderByKind::Expressions(keys) = &order.kind else {
        return Err(QueryError::new(
            "0A000",
            "unsupported PostgreSQL subquery ORDER BY",
        ));
    };
    for key in keys {
        scoped.describe(&key.expr)?;
        validate_subqueries(&key.expr, scoped)?;
    }
    Ok(())
}

pub(super) fn describe_scalar(
    query: &ast::Query,
    parent: &Scalars<'_>,
) -> Result<ResultColumn, QueryError> {
    let (_, plan) = scalar_plan(query, parent)?;
    let mut column = plan.columns[0].clone();
    column.nullable = true;
    column.origin = None;
    Ok(column)
}

fn scalar_plan<'a>(
    query: &ast::Query,
    parent: &Scalars<'a>,
) -> Result<(&'a CatalogSnapshot<'a>, Rc<SubqueryPlan>), QueryError> {
    let snapshot = parent.catalog.ok_or_else(|| {
        QueryError::new("0A000", "scalar subquery needs PostgreSQL catalog context")
    })?;
    let plan = bind(query, parent, snapshot)?;
    if plan.columns.len() != 1
        || !matches!(
            &ordinary_select(query)?.projection[..],
            [ast::SelectItem::UnnamedExpr(_) | ast::SelectItem::ExprWithAlias { .. }]
        )
    {
        return Err(QueryError::new(
            "42601",
            "scalar subquery must return one column",
        ));
    }
    Ok((snapshot, plan))
}

pub(super) fn evaluate_scalar(
    query: &ast::Query,
    parent: &Scalars<'_>,
) -> Result<Value, QueryError> {
    let (snapshot, plan) = scalar_plan(query, parent)?;
    let scoped = Scalars {
        relations: &plan.relations,
        row: None,
        ..*parent
    };
    let sources = Sources::load(snapshot, &scoped, plan.local_count)?;
    let result = select_with_outer(
        query,
        &scoped,
        plan.columns.clone(),
        &sources,
        parent.row.unwrap_or(&[]),
    )?;
    match result {
        QueryResult::Rows { rows, .. } if rows.is_empty() => Ok(Value::Null),
        QueryResult::Rows { rows, .. } if rows.len() == 1 => Ok(rows.data[0].value_at(0)),
        _ => Err(QueryError::new(
            "21000",
            "more than one row returned by a scalar subquery",
        )),
    }
}

pub(super) fn evaluate(query: &ast::Query, parent: &Scalars<'_>) -> Result<bool, QueryError> {
    let snapshot = parent
        .catalog
        .ok_or_else(|| QueryError::new("0A000", "EXISTS needs PostgreSQL catalog context"))?;
    let plan = bind(query, parent, snapshot)?;
    let scoped = Scalars {
        relations: &plan.relations,
        row: None,
        ..*parent
    };
    let (limit, offset) = select_limits(query, &scoped)?;
    if limit == Some(0) {
        return Ok(false);
    }
    let mut skip = offset.unwrap_or_default();
    let outer_values = parent.row.unwrap_or(&[]);
    let sources = Sources::load(snapshot, &scoped, plan.local_count)?;
    let select = ordinary_select(query)?;
    let joins = select.from.first().map_or(&[][..], |from| &from.joins);
    for row in sources.joined_rows(joins, &scoped, outer_values)? {
        let mut values = sources.bind_row(&row);
        values.extend_from_slice(outer_values);
        let scoped = Scalars {
            row: Some(&values),
            ..scoped
        };
        if let Some(expr) = &select.selection {
            if eval(&scoped, expr)? != Value::Bool(true) {
                continue;
            }
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn validate_subqueries(
    nodes: &impl ast::Visit,
    scalars: &Scalars<'_>,
) -> Result<(), QueryError> {
    struct Subqueries<'a, 'scope> {
        scalars: &'a Scalars<'scope>,
        depth: usize,
    }
    impl ast::Visitor for Subqueries<'_, '_> {
        type Break = QueryError;
        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<Self::Break> {
            if let (0, ast::Expr::Subquery(query)) = (self.depth, expr) {
                if let Err(error) = describe_scalar(query, self.scalars) {
                    return ControlFlow::Break(error);
                }
            }
            if let (0, ast::Expr::Exists { subquery, .. }) = (self.depth, expr) {
                let Some(snapshot) = self.scalars.catalog else {
                    return ControlFlow::Break(QueryError::new(
                        "0A000",
                        "EXISTS needs PostgreSQL catalog context",
                    ));
                };
                if let Err(error) = bind(subquery, self.scalars, snapshot) {
                    return ControlFlow::Break(error);
                }
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<Self::Break> {
            self.depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<Self::Break> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
    }
    match nodes.visit(&mut Subqueries { scalars, depth: 0 }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}
