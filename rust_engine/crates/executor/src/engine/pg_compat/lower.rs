// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::RefCell,
    ops::ControlFlow,
    sync::{Arc, Mutex},
};

use expression::Value;
use parser::postgres::{ast, identifier};
use parser::{BoolOp, CmpOp, ExprAst, Literal, OrderKey, Predicate, SelectItem, Statement};

use super::materialization::{self, Materialization, EXECUTION_BYTES};
use super::{
    catalog::{CatalogRelation, CatalogSnapshot},
    catalog_query::{needs_catalog, select_catalog, select_sources, Sources},
    describe::{physical_table_name, table_factor},
    scalar::Scalars,
    ConnectionInfo, PreparedStatement, QueryError,
};
use crate::{Batch, Engine, QueryResult};

/// Applies the PG read-only policy to the complete tree, including subqueries.
pub fn require_read_only(statement: &ast::Statement) -> Result<(), QueryError> {
    use ast::Visit;
    match statement.visit(&mut ReadOnly) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

struct ReadOnly;

fn write_forbidden() -> QueryError {
    QueryError::new(
        "25006",
        "cannot execute a write command on the read-only PG listener",
    )
}

impl ast::Visitor for ReadOnly {
    type Break = QueryError;

    fn pre_visit_statement(&mut self, statement: &ast::Statement) -> ControlFlow<Self::Break> {
        use ast::Statement::*;
        match super::session_command(statement) {
            Ok(Some(_)) => return ControlFlow::Continue(()),
            Err(error) => return ControlFlow::Break(error),
            Ok(None) => {}
        }
        match statement {
            Query(_)
            | Explain { .. }
            | ExplainTable { .. }
            | ShowVariable { .. }
            | ShowVariables { .. }
            | ShowColumns { .. }
            | ShowTables { .. }
            | ShowCreate { .. } => ControlFlow::Continue(()),
            Insert(_)
            | Update(_)
            | Delete(_)
            | Merge(_)
            | Truncate(_)
            | CreateTable(_)
            | CreateIndex(_)
            | CreateDatabase { .. }
            | Drop { .. }
            | AlterTable(_)
            | CreateView { .. }
            | Copy { .. }
            | Call(_) => ControlFlow::Break(write_forbidden()),
            _ => ControlFlow::Break(unsupported("PostgreSQL statement")),
        }
    }

    fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<Self::Break> {
        if query.locks.is_empty() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(write_forbidden())
        }
    }

    fn pre_visit_select(&mut self, select: &ast::Select) -> ControlFlow<Self::Break> {
        if select.into.is_some() {
            ControlFlow::Break(write_forbidden())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<Self::Break> {
        if let ast::Expr::Function(function) = expr {
            if let Some(name) = function.name.0.last().and_then(|part| part.as_ident()) {
                match identifier(name).as_str() {
                    "nextval" | "setval" | "set_config" | "pg_notify" | "lo_import"
                    | "lo_export" => return ControlFlow::Break(write_forbidden()),
                    _ => {}
                }
            }
        }
        ControlFlow::Continue(())
    }
}

impl Engine {
    /// Runs the validated read batch on the native engine with PG result limits.
    pub async fn execute_postgres_native_reads(
        self: &Arc<Self>,
        session_id: i64,
        statements: Vec<Statement>,
        text: &str,
    ) -> common::Result<Vec<QueryResult>> {
        self.execute_bounded_native_reads(
            session_id,
            statements,
            text,
            Materialization::new(EXECUTION_BYTES),
        )
        .await
    }

    async fn execute_bounded_native_reads(
        self: &Arc<Self>,
        session_id: i64,
        statements: Vec<Statement>,
        text: &str,
        budget: Materialization,
    ) -> common::Result<Vec<QueryResult>> {
        budget.check()?;
        let memory = Arc::new(Mutex::new(budget));
        let results = materialization::scope(
            Arc::clone(&memory),
            self.with_session_async(session_id, self.execute_parsed(statements, text)),
        )
        .await;
        memory.lock().unwrap().check()?;
        results
    }

    /// Executes a bound PostgreSQL read on the regular statement executor.
    /// The values already passed Bind conversion and never become SQL text.
    pub async fn execute_postgres(
        self: &Arc<Self>,
        session_id: i64,
        prepared: &PreparedStatement,
        values: &[Value],
        connection: Option<&ConnectionInfo>,
    ) -> Result<QueryResult, QueryError> {
        let statement = prepared
            .statement
            .as_deref()
            .ok_or_else(|| unsupported("empty statement execution"))?;
        require_read_only(statement)?;
        let ast::Statement::Query(query) = statement else {
            return Err(unsupported("PostgreSQL statement"));
        };
        if values.len() != prepared.parameters.len() {
            return Err(super::BindError::Count.into());
        }
        let database = self
            .session_db(session_id)
            .ok_or_else(|| QueryError::new("08003", "session is closed"))?;
        super::cancellation::check()?;
        if let Some(result) = execute_sleep(query, prepared, values, &database, connection).await? {
            return Ok(result);
        }
        let public_visible = connection.is_none_or(|connection| connection.public_visible());
        let relations = self
            .postgres_relations(session_id, statement, connection)
            .await?;
        let current_columns = self
            .describe_bound_postgres(
                session_id,
                statement,
                &relations,
                &prepared.parameters,
                connection,
            )
            .await?;
        let result_type = |column: &super::ResultColumn| (column.data_type, column.type_modifier);
        if !current_columns
            .iter()
            .flatten()
            .map(result_type)
            .eq(prepared.columns.iter().flatten().map(result_type))
        {
            return Err(QueryError::new(
                "0A000",
                "cached plan must not change result type",
            ));
        }
        if relations
            .first()
            .and_then(CatalogRelation::from_binding)
            .is_some()
            || (relations.is_empty() && needs_catalog(query, &prepared.parameters))
        {
            let engine = Arc::clone(self);
            let query = query.clone();
            let parameters = values.to_vec();
            let parameter_types = prepared.parameters.clone();
            let columns = prepared.columns.clone().unwrap_or_default();
            let connection = connection.cloned();
            return crate::scheduler()
                .spawn_blocking(move || {
                    let materialization = RefCell::new(Materialization::new(EXECUTION_BYTES));
                    let snapshot = CatalogSnapshot::open(
                        &engine.storage.catalog,
                        &database,
                        &mut materialization.borrow_mut(),
                    )?;
                    let scalars = Scalars {
                        relations: &relations,
                        row: None,
                        parameter_types: &parameter_types,
                        parameters: &parameters,
                        database: &database,
                        connection: connection.as_ref(),
                        catalog: Some(&snapshot),
                        materialization: &materialization,
                    };
                    select_catalog(&query, &scalars, columns, &snapshot)
                })
                .await;
        }
        if let [relation] = relations.as_slice() {
            if relation
                .columns
                .iter()
                .any(super::ResultColumn::is_system_column)
            {
                return Box::pin(self.execute_system_projection(
                    session_id,
                    query,
                    prepared,
                    values,
                    connection,
                    relation.clone(),
                ))
                .await;
            }
        }
        let (lowered, omit_row, mut materialization) = {
            let materialization = RefCell::new(Materialization::new(EXECUTION_BYTES));
            let scalars = Scalars {
                relations: &relations,
                row: None,
                parameter_types: &prepared.parameters,
                parameters: values,
                database: &database,
                connection,
                catalog: None,
                materialization: &materialization,
            };
            let (lowered, omit_row) = lower_select(query, &database, public_visible, &scalars)?;
            (lowered, omit_row, materialization.into_inner())
        };
        let lowered = if matches!(&lowered, Statement::Select { from: Some(_), .. }) {
            let engine = Arc::clone(self);
            let text = prepared.sql.clone();
            let (lowered, batch, remaining) = self
                .with_session_async(
                    session_id,
                    crate::scheduler().spawn_blocking(move || {
                        let batch = engine.select_columns_with_limit(
                            &lowered,
                            &text,
                            Some(&mut materialization),
                        );
                        (lowered, batch, materialization)
                    }),
                )
                .await;
            remaining.check()?;
            if let Some(batch) = batch? {
                return Ok(QueryResult::Rows {
                    columns: batch.columns.clone(),
                    rows: batch,
                    total_hits_count: None,
                });
            }
            materialization = remaining;
            lowered
        } else {
            lowered
        };
        let results = self
            .execute_bounded_native_reads(session_id, vec![lowered], &prepared.sql, materialization)
            .await?;
        let [QueryResult::Rows {
            columns,
            rows,
            total_hits_count,
        }] = <[QueryResult; 1]>::try_from(results)
            .map_err(|_| QueryError::new("XX000", "unexpected PostgreSQL result count"))?
        else {
            return Err(QueryError::new("XX000", "expected PostgreSQL query rows"));
        };
        Ok(QueryResult::Rows {
            rows: if omit_row {
                Batch::empty(columns.len())
            } else {
                rows
            },
            columns,
            total_hits_count,
        })
    }

    async fn execute_system_projection(
        self: &Arc<Self>,
        session_id: i64,
        query: &ast::Query,
        prepared: &PreparedStatement,
        values: &[Value],
        connection: Option<&ConnectionInfo>,
        relation: planner::postgres::Relation,
    ) -> Result<QueryResult, QueryError> {
        let select = ordinary_select(query)?;
        let [from] = select.from.as_slice() else {
            return Err(unsupported("system column source"));
        };
        let (name, _) = table_factor(&from.relation)?;
        let database = self
            .session_db(session_id)
            .ok_or_else(|| QueryError::new("08003", "session is closed"))?;
        let table = physical_table_name(
            &database,
            name,
            connection.is_none_or(ConnectionInfo::public_visible),
        )?;
        if table.contains('.') || table != table.to_ascii_lowercase() {
            return Err(unsupported("PostgreSQL physical relation name"));
        }
        let table = format!("{database}.{table}");
        let (point, budget) = {
            let budget = RefCell::new(Materialization::new(EXECUTION_BYTES));
            let scalars = Scalars {
                relations: std::slice::from_ref(&relation),
                row: None,
                database: &database,
                connection,
                catalog: None,
                parameter_types: &prepared.parameters,
                parameters: values,
                materialization: &budget,
            };
            let point = match super::locator::split_filter(select.selection.as_ref(), &scalars) {
                Ok((None, locator)) => locator,
                _ => None,
            };
            (point, budget.into_inner())
        };
        budget.check()?;
        let reader = self.txn.begin_visible_snapshot();
        let read_ts = reader.begin_ts;
        let engine = Arc::clone(self);
        let query = query.clone();
        let parameters = values.to_vec();
        let parameter_types = prepared.parameters.clone();
        let description = prepared.columns.clone().unwrap_or_default();
        let connection = connection.cloned();
        let memory = Arc::new(Mutex::new(budget));
        materialization::scope(Arc::clone(&memory), async {
            let read_rows = async {
                match point {
                    Some(locator) => self.rows_for_pg_locator(&table, locator, read_ts).await,
                    None => {
                        crate::engine::state::with_pool_read_ts_async(
                            read_ts,
                            self.fetch_rows_with_ids(&table),
                        )
                        .await
                    }
                }
            };
            let rows = self.with_session_async(session_id, read_rows).await?;
            crate::scheduler()
                .spawn_blocking(move || {
                    // Hold the native read snapshot until the row ids and their
                    // create stamps have both been read.
                    let _reader = reader;
                    let rows = super::locator::append_system_values(
                        &engine,
                        &table,
                        read_ts,
                        &relation.columns,
                        rows,
                    )?;
                    let budget =
                        std::mem::replace(&mut *memory.lock().unwrap(), Materialization::new(0));
                    budget.check()?;
                    let materialization = RefCell::new(budget);
                    let scalars = Scalars {
                        relations: &[relation],
                        row: None,
                        database: &database,
                        connection: connection.as_ref(),
                        catalog: None,
                        parameter_types: &parameter_types,
                        parameters: &parameters,
                        materialization: &materialization,
                    };
                    select_sources(&query, &scalars, description, &Sources::single(rows))
                })
                .await
        })
        .await
    }
}

async fn execute_sleep(
    query: &ast::Query,
    prepared: &PreparedStatement,
    values: &[Value],
    database: &str,
    connection: Option<&ConnectionInfo>,
) -> Result<Option<QueryResult>, QueryError> {
    let Some(select) = query.body.as_select() else {
        return Ok(None);
    };
    let [item] = select.projection.as_slice() else {
        return Ok(None);
    };
    let function = match item {
        ast::SelectItem::UnnamedExpr(ast::Expr::Function(function))
        | ast::SelectItem::ExprWithAlias {
            expr: ast::Expr::Function(function),
            ..
        } => function,
        _ => return Ok(None),
    };
    let Ok((planner::postgres::Builtin::Sleep, args)) =
        planner::postgres::scalar_function(function)
    else {
        return Ok(None);
    };
    ordinary_select(query)?;
    if !select.from.is_empty()
        || select.selection.is_some()
        || select.distinct.is_some()
        || query.limit_clause.is_some()
        || query.order_by.is_some()
    {
        return Err(unsupported("pg_sleep SELECT clause"));
    }
    let seconds = {
        let memory = RefCell::new(Materialization::new(EXECUTION_BYTES));
        let context = Scalars {
            relations: &[],
            row: None,
            database,
            connection,
            catalog: None,
            parameter_types: &prepared.parameters,
            parameters: values,
            materialization: &memory,
        };
        let arg = args[0];
        let value = context
            .constant(arg)?
            .ok_or_else(|| unsupported("pg_sleep expression"))?;
        context.cast_value(
            value,
            context.describe(arg)?.data_type,
            &super::ResultColumn::expression("", super::Type::Float8, true),
        )?
    };
    let value = match seconds {
        Value::Null => Value::Null,
        Value::Float(seconds) => {
            let seconds = std::time::Duration::try_from_secs_f64(seconds)
                .map_err(|_| QueryError::new("22023", "invalid pg_sleep duration"))?;
            let deadline = tokio::time::Instant::now()
                .checked_add(seconds)
                .ok_or_else(|| QueryError::new("22023", "pg_sleep duration is out of range"))?;
            if let Some(cancel) = super::cancellation::current() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(common::Error::Cancelled.into()),
                    () = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                tokio::time::sleep_until(deadline).await;
            }
            Value::Str(String::new())
        }
        _ => {
            return Err(QueryError::new(
                "42883",
                "pg_sleep requires a numeric argument",
            ))
        }
    };
    let columns = prepared
        .columns
        .iter()
        .flatten()
        .map(|column| column.name.clone())
        .collect();
    Ok(Some(QueryResult::Rows {
        columns,
        rows: Batch::from_rows(vec![vec![value]]),
        total_hits_count: None,
    }))
}

fn lower_select(
    query: &ast::Query,
    database: &str,
    public_visible: bool,
    scalars: &Scalars<'_>,
) -> Result<(Statement, bool), QueryError> {
    let select = ordinary_select(query)?;
    let from = match select.from.as_slice() {
        [] => None,
        [input] if input.joins.is_empty() => {
            let ast::TableFactor::Table {
                name,
                alias,
                args: None,
                sample: None,
                version: None,
                ..
            } = &input.relation
            else {
                return Err(unsupported("PostgreSQL derived or sampled relation"));
            };
            if alias
                .as_ref()
                .is_some_and(|alias| !alias.columns.is_empty())
            {
                return Err(unsupported("PostgreSQL relation column aliases"));
            }
            let table = physical_table_name(database, name, public_visible)?;
            if table.contains('.') || table != table.to_ascii_lowercase() {
                return Err(unsupported("PostgreSQL physical relation name"));
            }
            Some(format!("{database}.{table}"))
        }
        _ => return Err(unsupported("PostgreSQL join")),
    };
    let (limit, offset) = select_limits(query, scalars)?;
    let (where_pred, omit_row) = if from.is_none() {
        let selected = match &select.selection {
            Some(expr) => match scalars.constant(expr)? {
                Some(Value::Bool(selected)) => selected,
                Some(Value::Null) => false,
                _ => return Err(QueryError::new("42804", "WHERE must have type boolean")),
            },
            None => true,
        };
        (
            None,
            !selected || limit == Some(0) || offset.is_some_and(|offset| offset > 0),
        )
    } else {
        (
            select
                .selection
                .as_ref()
                .map(|expr| lower_predicate(expr, scalars))
                .transpose()?,
            false,
        )
    };
    let distinct = match select.distinct {
        None | Some(ast::Distinct::All) => false,
        Some(ast::Distinct::Distinct) => true,
        _ => return Err(unsupported("PostgreSQL DISTINCT ON")),
    };
    let mut items = Vec::with_capacity(select.projection.len());
    let mut aliases = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let lower_item = |expr: &ast::Expr| {
            if from.is_some()
                && select.projection.len() == 1
                && matches!(expr, ast::Expr::Function(function) if planner::postgres::is_count_star(function))
            {
                Ok(SelectItem::Aggregate(parser::SelectAgg {
                    func: parser::AggFunc::Count,
                    args: Vec::new(),
                    arg_exprs: Vec::new(),
                    distinct: false,
                }))
            } else {
                lower_item(expr, scalars)
            }
        };
        let (item, alias) = match item {
            ast::SelectItem::UnnamedExpr(expr) => (lower_item(expr)?, None),
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                (lower_item(expr)?, Some(identifier(alias)))
            }
            ast::SelectItem::Wildcard(options) | ast::SelectItem::QualifiedWildcard(_, options)
                if from.is_some()
                    && options.opt_ilike.is_none()
                    && options.opt_exclude.is_none()
                    && options.opt_except.is_none()
                    && options.opt_replace.is_none()
                    && options.opt_rename.is_none()
                    && options.opt_alias.is_none() =>
            {
                (SelectItem::Star, None)
            }
            _ => return Err(unsupported("PostgreSQL projection")),
        };
        items.push(item);
        aliases.push(alias);
    }
    let order_by = lower_order(query.order_by.as_ref(), scalars)?;
    Ok((
        Statement::Select {
            items,
            from,
            join: None,
            where_pred,
            group_by: Vec::new(),
            aliases,
            having: None,
            order_by,
            limit,
            offset,
            search: None,
            distinct,
            highlight: Vec::new(),
            ctes: Vec::new(),
            cross_tables: Vec::new(),
            limit_expr: None,
            offset_expr: None,
        },
        omit_row,
    ))
}

pub(super) fn ordinary_select(query: &ast::Query) -> Result<&ast::Select, QueryError> {
    let Some(select) = query.body.as_select() else {
        return Err(unsupported("PostgreSQL set operation"));
    };
    if query.with.is_some()
        || query.fetch.is_some()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
        || select.exclude.is_some()
        || select.into.is_some()
        || select.top.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.having.is_some()
        || !select.named_window.is_empty()
        || select.qualify.is_some()
        || select.value_table_mode.is_some()
        || !matches!(&select.group_by, ast::GroupByExpr::Expressions(keys, modifiers) if keys.is_empty() && modifiers.is_empty())
    {
        return Err(unsupported("PostgreSQL SELECT clause"));
    }
    Ok(select)
}

pub(super) fn select_limits(
    query: &ast::Query,
    scalars: &Scalars<'_>,
) -> Result<(Option<u64>, Option<u64>), QueryError> {
    match &query.limit_clause {
        None => Ok((None, None)),
        Some(ast::LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        }) if limit_by.is_empty() => Ok((
            row_limit(limit.as_ref(), scalars)?,
            row_limit(offset.as_ref().map(|offset| &offset.value), scalars)?,
        )),
        _ => Err(unsupported("PostgreSQL LIMIT clause")),
    }
}

fn lower_item(expr: &ast::Expr, scalars: &Scalars<'_>) -> Result<SelectItem, QueryError> {
    match lower_expr(expr, scalars)? {
        ExprAst::Column(column) => Ok(SelectItem::Column(column)),
        ExprAst::Literal(literal) => Ok(SelectItem::Literal(literal)),
        other => Ok(SelectItem::Expr(other)),
    }
}

pub(super) fn lower_expr(expr: &ast::Expr, scalars: &Scalars<'_>) -> Result<ExprAst, QueryError> {
    use ast::{BinaryOperator as Op, Expr};
    if let Some(value) = scalars.constant(expr)? {
        return Ok(lower_value(value));
    }
    match expr {
        Expr::Nested(expr) => lower_expr(expr, scalars),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            Ok(ExprAst::Column(scalars.describe(expr)?.name))
        }
        Expr::BinaryOp { left, op, right } => {
            let left = Box::new(lower_expr(left, scalars)?);
            let right = Box::new(lower_expr(right, scalars)?);
            match op {
                Op::And => Ok(ExprAst::And(left, right)),
                Op::Or => Ok(ExprAst::Or(left, right)),
                Op::Eq => Ok(ExprAst::Cmp(left, CmpOp::Eq, right)),
                Op::NotEq => Ok(ExprAst::Cmp(left, CmpOp::Ne, right)),
                Op::Lt => Ok(ExprAst::Cmp(left, CmpOp::Lt, right)),
                Op::LtEq => Ok(ExprAst::Cmp(left, CmpOp::Le, right)),
                Op::Gt => Ok(ExprAst::Cmp(left, CmpOp::Gt, right)),
                Op::GtEq => Ok(ExprAst::Cmp(left, CmpOp::Ge, right)),
                Op::Plus => Ok(ExprAst::Binary(left, parser::BinOp::Add, right)),
                Op::Minus => Ok(ExprAst::Binary(left, parser::BinOp::Sub, right)),
                Op::Multiply => Ok(ExprAst::Binary(left, parser::BinOp::Mul, right)),
                Op::Divide => Ok(ExprAst::Binary(left, parser::BinOp::Div, right)),
                Op::Modulo => Ok(ExprAst::Binary(left, parser::BinOp::Mod, right)),
                _ => Err(unsupported("PostgreSQL row-dependent operator")),
            }
        }
        Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => Ok(ExprAst::Not(Box::new(lower_expr(expr, scalars)?))),
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => Ok(ExprAst::Func {
            name: if matches!(expr, Expr::IsNull(_)) {
                "IS_NULL"
            } else {
                "IS_NOT_NULL"
            }
            .into(),
            args: vec![lower_expr(inner, scalars)?],
        }),
        _ => Err(unsupported("PostgreSQL row-dependent expression")),
    }
}

fn lower_value(value: Value) -> ExprAst {
    ExprAst::Literal(match value {
        Value::Null => Literal::Null,
        Value::Int(value) => Literal::Int(value),
        Value::Float(value) => Literal::Float(value),
        Value::Str(value) => Literal::Str(value),
        value @ Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
        Value::Bool(value) => {
            return ExprAst::Cmp(
                Box::new(ExprAst::Literal(Literal::Int(i64::from(value)))),
                CmpOp::Eq,
                Box::new(ExprAst::Literal(Literal::Int(1))),
            )
        }
    })
}

pub(super) fn lower_predicate(
    expr: &ast::Expr,
    scalars: &Scalars<'_>,
) -> Result<Predicate, QueryError> {
    use ast::{BinaryOperator as Op, Expr};
    match expr {
        Expr::Nested(expr) => lower_predicate(expr, scalars),
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => Ok(Predicate::IsNull(
            lower_expr(inner, scalars)?,
            matches!(expr, Expr::IsNotNull(_)),
        )),
        Expr::BinaryOp {
            left,
            op: op @ (Op::And | Op::Or),
            right,
        } => Ok(Predicate::Bool(
            Box::new(lower_predicate(left, scalars)?),
            if *op == Op::And {
                BoolOp::And
            } else {
                BoolOp::Or
            },
            Box::new(lower_predicate(right, scalars)?),
        )),
        Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => Ok(Predicate::Not(Box::new(lower_predicate(expr, scalars)?))),
        _ => {
            let column = scalars.describe(expr)?;
            if column.data_type != super::Type::Bool
                && !matches!(scalars.constant(expr)?, Some(Value::Null))
            {
                return Err(QueryError::new("42804", "WHERE must have type boolean"));
            }
            match lower_expr(expr, scalars)? {
                ExprAst::Cmp(left, op, right) => Ok(Predicate::Cmp(*left, op, *right)),
                other => Ok(Predicate::IsTrue(other)),
            }
        }
    }
}

fn row_limit(expr: Option<&ast::Expr>, scalars: &Scalars<'_>) -> Result<Option<u64>, QueryError> {
    let Some(expr) = expr else {
        return Ok(None);
    };
    match scalars.constant(expr)? {
        Some(Value::Null) => Ok(None),
        Some(Value::Int(value)) if value >= 0 => Ok(Some(value as u64)),
        _ => Err(QueryError::new(
            "2201W",
            "LIMIT or OFFSET must be a nonnegative integer",
        )),
    }
}

fn lower_order(
    order: Option<&ast::OrderBy>,
    scalars: &Scalars<'_>,
) -> Result<Vec<OrderKey>, QueryError> {
    let Some(order) = order else {
        return Ok(Vec::new());
    };
    let ast::OrderByKind::Expressions(expressions) = &order.kind else {
        return Err(unsupported("PostgreSQL ORDER BY"));
    };
    let mut keys = Vec::with_capacity(expressions.len() * 2);
    for item in expressions {
        let expr = lower_expr(&item.expr, scalars)?;
        let ExprAst::Column(column) = &expr else {
            return Err(unsupported("PostgreSQL ORDER BY expression"));
        };
        let asc = item.options.asc.unwrap_or(true);
        let nulls_first = item.options.nulls_first.unwrap_or(!asc);
        if nulls_first != asc {
            keys.push(OrderKey {
                column: column.clone(),
                asc: !nulls_first,
                expr: Some(ExprAst::Func {
                    name: "IS_NULL".into(),
                    args: vec![expr.clone()],
                }),
            });
        }
        keys.push(OrderKey {
            column: column.clone(),
            asc,
            expr: None,
        });
    }
    Ok(keys)
}

fn unsupported(feature: &str) -> QueryError {
    QueryError::new("0A000", format!("unsupported {feature}"))
}
