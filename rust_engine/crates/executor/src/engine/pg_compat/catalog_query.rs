// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::cmp::Ordering;

use expression::Value;
use parser::postgres::ast;
use planner::postgres::{column_position, relation_name, Relation};

use super::catalog::{reserve_row, CatalogRelation, CatalogRows, CatalogSnapshot};
use super::exists::validate_subqueries;
use super::lower::{ordinary_select, select_limits};
use super::materialization::limit_error;
use super::scalar::{compare_typed, Scalars};
use super::{QueryError, ResultColumn, Type};
use crate::{Batch, QueryResult};

pub(super) fn select_catalog(
    query: &ast::Query,
    scalars: &Scalars<'_>,
    description: Vec<ResultColumn>,
    snapshot: &CatalogSnapshot<'_>,
) -> Result<QueryResult, QueryError> {
    let sources = Sources::load(snapshot, scalars, scalars.relations.len())?;
    select_sources(query, scalars, description, &sources)
}

pub(super) fn select_sources(
    query: &ast::Query,
    scalars: &Scalars<'_>,
    description: Vec<ResultColumn>,
    sources: &Sources,
) -> Result<QueryResult, QueryError> {
    select_with_outer(query, scalars, description, sources, &[])
}

pub(super) fn select_with_outer(
    query: &ast::Query,
    scalars: &Scalars<'_>,
    description: Vec<ResultColumn>,
    sources: &Sources,
    outer_values: &[&[Value]],
) -> Result<QueryResult, QueryError> {
    let select = validate_catalog_select(query, scalars)?;
    let order = order_keys(query, scalars)?;
    let (limit, offset) = select_limits(query, scalars)?;
    let count = is_count_projection(&select.projection);
    let joins = select_joins(select)?;
    let joined = sources.joined_rows(joins, scalars, outer_values)?;
    let (mut selected, matches) =
        collect_catalog_rows(select, count, order, sources, scalars, outer_values, joined)?;
    sort_selected_rows(order, &mut selected);
    let offset = page_offset(offset);
    let limit = page_limit(limit);
    if count {
        return Ok(count_query_result(description, matches, offset, limit));
    }
    project_catalog_rows(
        &select.projection,
        selected,
        offset,
        limit,
        description,
        sources,
        scalars,
        outer_values,
    )
}

fn validate_catalog_select<'a>(
    query: &'a ast::Query,
    scalars: &Scalars<'_>,
) -> Result<&'a ast::Select, QueryError> {
    let select = ordinary_select(query)?;
    if !matches!(&select.distinct, None | Some(ast::Distinct::All)) {
        return Err(QueryError::new(
            "0A000",
            "unsupported PostgreSQL catalog DISTINCT",
        ));
    }
    if let Some(where_clause) = &select.selection {
        validate_predicate(scalars, where_clause, "WHERE")?;
    }
    validate_subqueries(&select.projection, scalars)?;
    Ok(select)
}

fn order_keys<'a>(
    query: &'a ast::Query,
    scalars: &Scalars<'_>,
) -> Result<&'a [ast::OrderByExpr], QueryError> {
    let expressions = match query.order_by.as_ref().map(|order| &order.kind) {
        None => return Ok(&[]),
        Some(ast::OrderByKind::Expressions(expressions)) => expressions,
        _ => return Err(QueryError::new("0A000", "unsupported PostgreSQL ORDER BY")),
    };
    for key in expressions {
        scalars.describe(&key.expr)?;
        validate_subqueries(&key.expr, scalars)?;
    }
    Ok(expressions)
}

fn is_count_projection(projection: &[ast::SelectItem]) -> bool {
    match projection {
        [ast::SelectItem::UnnamedExpr(ast::Expr::Function(function))]
        | [ast::SelectItem::ExprWithAlias {
            expr: ast::Expr::Function(function),
            ..
        }] => planner::postgres::is_count_star(function),
        _ => false,
    }
}

fn select_joins(select: &ast::Select) -> Result<&[ast::Join], QueryError> {
    match select.from.as_slice() {
        [] => Ok(&[]),
        [from] => Ok(&from.joins),
        _ => Err(QueryError::new(
            "0A000",
            "unsupported PostgreSQL catalog FROM clause",
        )),
    }
}

type SelectedCatalogRows = (Vec<(JoinedRow, Vec<Value>)>, i64);

fn collect_catalog_rows(
    select: &ast::Select,
    count: bool,
    order: &[ast::OrderByExpr],
    sources: &Sources,
    scalars: &Scalars<'_>,
    outer_values: &[&[Value]],
    joined: Vec<JoinedRow>,
) -> Result<SelectedCatalogRows, QueryError> {
    let mut selected = Vec::new();
    let mut matches = 0_i64;
    for row in joined {
        let mut values = sources.bind_row(&row);
        values.extend_from_slice(outer_values);
        let scoped = Scalars {
            row: Some(&values),
            ..*scalars
        };
        if let Some(expr) = &select.selection {
            if !matches!(eval(&scoped, expr)?, Value::Bool(true)) {
                continue;
            }
        }
        if count {
            matches += 1;
            continue;
        }
        reserve_row(&mut scalars.materialization.borrow_mut(), order.len(), 0)?;
        let sort_values = order
            .iter()
            .map(|key| eval(&scoped, &key.expr))
            .collect::<Result<Vec<_>, _>>()?;
        selected.push((row, sort_values));
    }
    Ok((selected, matches))
}

fn sort_selected_rows(order: &[ast::OrderByExpr], selected: &mut [(JoinedRow, Vec<Value>)]) {
    if order.is_empty() {
        return;
    }
    selected.sort_by(|(_, left), (_, right)| {
        order
            .iter()
            .zip(left.iter().zip(right))
            .map(|(key, (left, right))| {
                let asc = key.options.asc.unwrap_or(true);
                let nulls_first = key.options.nulls_first.unwrap_or(!asc);
                order_values(left, right, asc, nulls_first)
            })
            .find(|order| !order.is_eq())
            .unwrap_or(Ordering::Equal)
    });
}

fn page_offset(offset: Option<u64>) -> usize {
    offset
        .and_then(|offset| usize::try_from(offset).ok())
        .unwrap_or(0)
}

fn page_limit(limit: Option<u64>) -> usize {
    limit
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(usize::MAX)
}

fn count_query_result(
    description: Vec<ResultColumn>,
    matches: i64,
    offset: usize,
    limit: usize,
) -> QueryResult {
    let columns = description.into_iter().map(|column| column.name).collect();
    let rows = if limit == 0 || offset > 0 {
        Batch::empty(1)
    } else {
        Batch::from_rows(vec![vec![Value::Int(matches)]])
    };
    QueryResult::Rows {
        columns,
        rows,
        total_hits_count: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn project_catalog_rows(
    projection: &[ast::SelectItem],
    selected: Vec<(JoinedRow, Vec<Value>)>,
    offset: usize,
    limit: usize,
    description: Vec<ResultColumn>,
    sources: &Sources,
    scalars: &Scalars<'_>,
    outer_values: &[&[Value]],
) -> Result<QueryResult, QueryError> {
    let mut output = Vec::new();
    for (row, _) in selected.into_iter().skip(offset).take(limit) {
        reserve_row(
            &mut scalars.materialization.borrow_mut(),
            description.len(),
            0,
        )?;
        let mut values = sources.bind_row(&row);
        values.extend_from_slice(outer_values);
        let scoped = Scalars {
            row: Some(&values),
            ..*scalars
        };
        output.push(project_row(
            projection,
            &scoped,
            &values,
            description.len(),
        )?);
    }
    let columns: Vec<_> = description.into_iter().map(|column| column.name).collect();
    let rows = if output.is_empty() {
        Batch::empty(columns.len())
    } else {
        Batch::from_rows(output)
    };
    Ok(QueryResult::Rows {
        columns,
        rows,
        total_hits_count: None,
    })
}

pub(super) fn needs_catalog(query: &ast::Query, parameters: &[Type]) -> bool {
    use ast::Visit;
    use planner::postgres::{describe_type, scalar_function, Builtin};
    use std::ops::ControlFlow;

    struct CatalogExpression;
    impl ast::Visitor for CatalogExpression {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            let needs_catalog = match expr {
                ast::Expr::Exists { .. } | ast::Expr::Subquery(_) => true,
                ast::Expr::Cast { data_type, .. } => describe_type(data_type, "", false)
                    .is_ok_and(|column| column.data_type == Type::Regclass),
                ast::Expr::Function(function) => {
                    scalar_function(function).is_ok_and(|(builtin, _)| {
                        matches!(
                            builtin,
                            Builtin::ColDescription
                                | Builtin::ObjDescription
                                | Builtin::TableIsVisible
                        )
                    })
                }
                _ => false,
            };
            if needs_catalog {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    parameters.contains(&Type::Regclass) || query.visit(&mut CatalogExpression).is_break()
}

fn project_row(
    projection: &[ast::SelectItem],
    scalars: &Scalars<'_>,
    values: &[&[Value]],
    width: usize,
) -> Result<Vec<Value>, QueryError> {
    let mut projected = Vec::with_capacity(width);
    for item in projection {
        match item {
            ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
                projected.push(eval(scalars, expr)?);
            }
            ast::SelectItem::Wildcard(options) if plain_wildcard(options) => {
                project_values(
                    scalars,
                    values
                        .iter()
                        .zip(scalars.relations)
                        .flat_map(|(row, relation)| {
                            row.iter()
                                .zip(&relation.columns)
                                .filter_map(|(value, column)| {
                                    (!column.is_system_column()).then_some(value)
                                })
                        }),
                    &mut projected,
                )?;
            }
            ast::SelectItem::QualifiedWildcard(
                ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) if plain_wildcard(options) => {
                let path = relation_name(name)?;
                let relation = scalars
                    .relations
                    .iter()
                    .position(|relation| relation.name.ends_with(&path))
                    .ok_or_else(|| {
                        QueryError::new("42P01", format!("relation {name} is not in FROM"))
                    })?;
                let values = values[relation]
                    .iter()
                    .zip(&scalars.relations[relation].columns)
                    .filter_map(|(value, column)| (!column.is_system_column()).then_some(value));
                project_values(scalars, values, &mut projected)?;
            }
            _ => {
                return Err(QueryError::new(
                    "0A000",
                    "unsupported PostgreSQL catalog projection",
                ))
            }
        }
    }
    Ok(projected)
}

fn project_values<'a>(
    scalars: &Scalars<'_>,
    values: impl Iterator<Item = &'a Value>,
    output: &mut Vec<Value>,
) -> Result<(), QueryError> {
    for value in values {
        if let Value::Str(text) = value {
            reserve_row(&mut scalars.materialization.borrow_mut(), 0, text.len())?;
        }
        output.push(value.clone());
    }
    Ok(())
}

pub(super) type JoinedRow = Vec<Option<usize>>;

pub(super) struct Sources {
    data: Vec<CatalogRows>,
    missing: Vec<Vec<Value>>,
}

impl Sources {
    pub(super) fn single(rows: Vec<Vec<Value>>) -> Self {
        Self {
            data: vec![std::rc::Rc::new(rows)],
            missing: Vec::new(),
        }
    }

    pub(super) fn load(
        snapshot: &CatalogSnapshot<'_>,
        scalars: &Scalars<'_>,
        local_count: usize,
    ) -> Result<Self, QueryError> {
        let mut data = Vec::new();
        let mut missing = Vec::new();
        let mut budget = scalars.materialization.borrow_mut();
        for relation in &scalars.relations[..local_count] {
            let input = CatalogRelation::from_binding(relation)
                .ok_or_else(|| QueryError::new("0A000", "expected PostgreSQL catalog relation"))?;
            data.push(snapshot.rows(input, &mut budget)?);
            reserve_row(&mut budget, relation.columns.len(), 0)?;
            missing.push(vec![Value::Null; relation.columns.len()]);
        }
        Ok(Self { data, missing })
    }

    pub(super) fn bind_row(&self, row: &[Option<usize>]) -> Vec<&[Value]> {
        row.iter()
            .enumerate()
            .map(|(relation, index)| match index {
                Some(index) => self.data[relation][*index].as_slice(),
                None => self.missing[relation].as_slice(),
            })
            .collect()
    }

    pub(super) fn joined_rows(
        &self,
        joins: &[ast::Join],
        scalars: &Scalars<'_>,
        outer_values: &[&[Value]],
    ) -> Result<Vec<JoinedRow>, QueryError> {
        let mut result = initial_join_rows(&self.data, scalars)?;
        for (index, join) in joins.iter().enumerate() {
            result = self.join_one(result, index + 1, join, scalars, outer_values)?;
        }
        Ok(result)
    }

    fn join_one(
        &self,
        left_rows: Vec<JoinedRow>,
        relation: usize,
        join: &ast::Join,
        scalars: &Scalars<'_>,
        outer_values: &[&[Value]],
    ) -> Result<Vec<JoinedRow>, QueryError> {
        let (on, left_outer) = join_on(join)?;
        let visible = join_scope(scalars.relations, relation, self.data.len());
        let scoped = Scalars {
            relations: &visible,
            ..*scalars
        };
        validate_predicate(&scoped, on, "JOIN ON")?;
        // Apply equality predicates on the right relation once before
        // trying pairs. A correlated predicate then runs only against
        // candidates of the right kind, including in a LEFT JOIN.
        let mut filters = Vec::new();
        local_equalities(on, &scoped, relation, &mut filters)?;
        let candidates = self.join_candidates(relation, &filters, &scoped)?;
        join_pairs(
            self,
            left_rows,
            relation,
            on,
            left_outer,
            candidates.as_deref(),
            outer_values,
            &scoped,
        )
    }

    fn join_candidates(
        &self,
        relation: usize,
        filters: &[LocalEquality],
        scoped: &Scalars<'_>,
    ) -> Result<Option<Vec<usize>>, QueryError> {
        if filters.is_empty() {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        for (row_index, row) in self.data[relation].iter().enumerate() {
            if matches_all(row, filters)? {
                reserve_row(
                    &mut scoped.materialization.borrow_mut(),
                    0,
                    size_of::<usize>(),
                )?;
                candidates.push(row_index);
            }
        }
        Ok(Some(candidates))
    }
}

fn initial_join_rows(
    data: &[CatalogRows],
    scalars: &Scalars<'_>,
) -> Result<Vec<JoinedRow>, QueryError> {
    let mut result = Vec::new();
    if let Some(first) = data.first() {
        for index in 0..first.len() {
            reserve_row(&mut scalars.materialization.borrow_mut(), 1, 0)?;
            result.push(vec![Some(index)]);
        }
    } else {
        result.push(Vec::new());
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn join_pairs(
    sources: &Sources,
    left_rows: Vec<JoinedRow>,
    relation: usize,
    on: &ast::Expr,
    left_outer: bool,
    candidates: Option<&[usize]>,
    outer_values: &[&[Value]],
    scoped: &Scalars<'_>,
) -> Result<Vec<JoinedRow>, QueryError> {
    let candidate_count = candidates.map_or(sources.data[relation].len(), <[usize]>::len);
    let mut next = Vec::new();
    for left in left_rows {
        let start = next.len();
        let mut values = sources.bind_row(&left);
        values.push(&[]);
        values.extend_from_slice(outer_values);
        for position in 0..candidate_count {
            let right = candidates.map_or(position, |rows| rows[position]);
            // Count attempted pairs as well as the materialized matches.
            scoped
                .materialization
                .borrow_mut()
                .charge(64)
                .ok_or_else(limit_error)?;
            values[relation] = &sources.data[relation][right];
            let eval_scope = Scalars {
                row: Some(&values),
                ..*scoped
            };
            if matches!(eval(&eval_scope, on)?, Value::Bool(true)) {
                reserve_row(&mut scoped.materialization.borrow_mut(), relation + 1, 0)?;
                let mut matched = left.clone();
                matched.push(Some(right));
                next.push(matched);
            }
        }
        if left_outer && next.len() == start {
            reserve_row(&mut scoped.materialization.borrow_mut(), relation + 1, 0)?;
            let mut padded = left;
            padded.push(None);
            next.push(padded);
        }
    }
    Ok(next)
}

struct LocalEquality {
    position: usize,
    field_type: Type,
    value: Value,
    value_type: Type,
}

fn local_equalities(
    expr: &ast::Expr,
    scalars: &Scalars<'_>,
    source: usize,
    filters: &mut Vec<LocalEquality>,
) -> Result<(), QueryError> {
    use ast::{BinaryOperator as Op, Expr};

    match expr {
        Expr::Nested(inner) => local_equalities(inner, scalars, source, filters)?,
        Expr::BinaryOp {
            op: Op::And,
            left,
            right,
        } => {
            local_equalities(left, scalars, source, filters)?;
            local_equalities(right, scalars, source, filters)?;
        }
        Expr::BinaryOp {
            op: Op::Eq,
            left,
            right,
        } => {
            for (column, constant) in [(left, right), (right, left)] {
                let path = match column.as_ref() {
                    Expr::Identifier(name) => std::slice::from_ref(name),
                    Expr::CompoundIdentifier(path) => path,
                    _ => continue,
                };
                let (relation, position) = column_position(path, scalars.relations)?;
                if relation == source {
                    if let Some(value) = scalars.constant(constant)? {
                        filters.push(LocalEquality {
                            position,
                            field_type: scalars.relations[relation].columns[position].data_type,
                            value,
                            value_type: scalars.describe(constant)?.data_type,
                        });
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn matches_all(row: &[Value], filters: &[LocalEquality]) -> Result<bool, QueryError> {
    for filter in filters {
        if compare_typed(
            &row[filter.position],
            filter.field_type,
            &filter.value,
            filter.value_type,
            &ast::BinaryOperator::Eq,
        )? != Value::Bool(true)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn join_scope(
    relations: &[Relation],
    right: usize,
    local_count: usize,
) -> Vec<Relation> {
    let mut visible = relations[..=right].to_vec();
    visible.extend_from_slice(&relations[local_count..]);
    visible
}

pub(super) fn join_on(join: &ast::Join) -> common::Result<(&ast::Expr, bool)> {
    use ast::{JoinConstraint::On, JoinOperator};
    match &join.join_operator {
        JoinOperator::Join(On(expr)) | JoinOperator::Inner(On(expr)) => Ok((expr, false)),
        JoinOperator::Left(On(expr)) | JoinOperator::LeftOuter(On(expr)) => Ok((expr, true)),
        _ => Err(common::Error::NotSupport(
            "PostgreSQL catalog JOIN constraint".into(),
        )),
    }
}

pub(super) fn validate_predicate(
    scalars: &Scalars<'_>,
    expr: &ast::Expr,
    clause: &str,
) -> Result<(), QueryError> {
    if scalars.describe(expr)?.data_type != Type::Bool
        && !matches!(scalars.constant(expr)?, Some(Value::Null))
    {
        return Err(QueryError::new(
            "42804",
            format!("{clause} must have type boolean"),
        ));
    }
    validate_subqueries(expr, scalars)
}

fn plain_wildcard(options: &ast::WildcardAdditionalOptions) -> bool {
    options.opt_ilike.is_none()
        && options.opt_exclude.is_none()
        && options.opt_except.is_none()
        && options.opt_replace.is_none()
        && options.opt_rename.is_none()
        && options.opt_alias.is_none()
}

pub(super) fn eval(scalars: &Scalars<'_>, expr: &ast::Expr) -> Result<Value, QueryError> {
    scalars.constant(expr)?.ok_or_else(|| {
        QueryError::new("0A000", format!("unsupported PostgreSQL expression {expr}"))
    })
}

fn order_values(left: &Value, right: &Value, asc: bool, nulls_first: bool) -> Ordering {
    let ordering = match (left, right) {
        (Value::Null, Value::Null) => return Ordering::Equal,
        (Value::Null, _) => {
            return if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            return if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Value::Int(left), Value::Int(right)) => left.cmp(right),
        _ => left.partial_cmp_value(right).unwrap_or(Ordering::Equal),
    };
    if asc {
        ordering
    } else {
        ordering.reverse()
    }
}
