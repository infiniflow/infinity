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
        let query = validate_read_query(statement, prepared, values)?;
        let database = session_database(self, session_id)?;
        super::cancellation::check()?;
        if let Some(result) = execute_sleep(query, prepared, values, &database, connection).await? {
            return Ok(result);
        }
        self.execute_bound_read(
            session_id, statement, query, prepared, values, connection, database,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_bound_read(
        self: &Arc<Self>,
        session_id: i64,
        statement: &ast::Statement,
        query: &ast::Query,
        prepared: &PreparedStatement,
        values: &[Value],
        connection: Option<&ConnectionInfo>,
        database: String,
    ) -> Result<QueryResult, QueryError> {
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
        if !result_types_match(&current_columns, prepared) {
            return Err(QueryError::new(
                "0A000",
                "cached plan must not change result type",
            ));
        }
        if catalog_query_required(&relations, query, &prepared.parameters) {
            return self
                .execute_catalog_query(query, prepared, values, connection, &database, relations)
                .await;
        }
        if let Some(relation) = single_system_relation(&relations) {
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
        let (lowered, omit_row, materialization) = lower_select_with_materialization(
            query,
            &database,
            public_visible,
            &relations,
            prepared,
            values,
            connection,
        )?;
        let (lowered, batch, materialization) = self
            .select_columns_if_from(session_id, lowered, prepared.sql.clone(), materialization)
            .await?;
        if let Some(batch) = batch {
            return Ok(QueryResult::Rows {
                columns: batch.columns.clone(),
                rows: batch,
                total_hits_count: None,
            });
        }
        let results = self
            .execute_bounded_native_reads(session_id, vec![lowered], &prepared.sql, materialization)
            .await?;
        finish_postgres_rows(results, omit_row)
    }

    async fn execute_catalog_query(
        self: &Arc<Self>,
        query: &ast::Query,
        prepared: &PreparedStatement,
        values: &[Value],
        connection: Option<&ConnectionInfo>,
        database: &str,
        relations: Vec<planner::postgres::Relation>,
    ) -> Result<QueryResult, QueryError> {
        let database = database.to_owned();
        let engine = Arc::clone(self);
        let query = query.clone();
        let parameters = values.to_vec();
        let parameter_types = prepared.parameters.clone();
        let columns = prepared.columns.clone().unwrap_or_default();
        let connection = connection.cloned();
        crate::scheduler()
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
            .await
    }

    async fn select_columns_if_from(
        self: &Arc<Self>,
        session_id: i64,
        lowered: Statement,
        text: String,
        mut materialization: Materialization,
    ) -> Result<(Statement, Option<Batch>, Materialization), QueryError> {
        if !matches!(&lowered, Statement::Select { from: Some(_), .. }) {
            return Ok((lowered, None, materialization));
        }
        let engine = Arc::clone(self);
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
        Ok((lowered, batch?, remaining))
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

fn validate_read_query<'a>(
    statement: &'a ast::Statement,
    prepared: &PreparedStatement,
    values: &[Value],
) -> Result<&'a ast::Query, QueryError> {
    require_read_only(statement)?;
    let ast::Statement::Query(query) = statement else {
        return Err(unsupported("PostgreSQL statement"));
    };
    if values.len() != prepared.parameters.len() {
        return Err(super::BindError::Count.into());
    }
    Ok(query)
}

fn session_database(engine: &Engine, session_id: i64) -> Result<String, QueryError> {
    engine
        .session_db(session_id)
        .ok_or_else(|| QueryError::new("08003", "session is closed"))
}

fn result_types_match(
    current: &Option<Vec<super::ResultColumn>>,
    prepared: &PreparedStatement,
) -> bool {
    let result_type = |column: &super::ResultColumn| (column.data_type, column.type_modifier);
    current
        .iter()
        .flatten()
        .map(result_type)
        .eq(prepared.columns.iter().flatten().map(result_type))
}

fn catalog_query_required(
    relations: &[planner::postgres::Relation],
    query: &ast::Query,
    parameters: &[super::Type],
) -> bool {
    relations
        .first()
        .and_then(CatalogRelation::from_binding)
        .is_some()
        || (relations.is_empty() && needs_catalog(query, parameters))
}

fn single_system_relation(
    relations: &[planner::postgres::Relation],
) -> Option<&planner::postgres::Relation> {
    let [relation] = relations else {
        return None;
    };
    relation
        .columns
        .iter()
        .any(super::ResultColumn::is_system_column)
        .then_some(relation)
}

fn lower_select_with_materialization(
    query: &ast::Query,
    database: &str,
    public_visible: bool,
    relations: &[planner::postgres::Relation],
    prepared: &PreparedStatement,
    values: &[Value],
    connection: Option<&ConnectionInfo>,
) -> Result<(Statement, bool, Materialization), QueryError> {
    let materialization = RefCell::new(Materialization::new(EXECUTION_BYTES));
    let scalars = Scalars {
        relations,
        row: None,
        parameter_types: &prepared.parameters,
        parameters: values,
        database,
        connection,
        catalog: None,
        materialization: &materialization,
    };
    let (lowered, omit_row) = lower_select(query, database, public_visible, &scalars)?;
    Ok((lowered, omit_row, materialization.into_inner()))
}

fn finish_postgres_rows(
    results: Vec<QueryResult>,
    omit_row: bool,
) -> Result<QueryResult, QueryError> {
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

async fn execute_sleep(
    query: &ast::Query,
    prepared: &PreparedStatement,
    values: &[Value],
    database: &str,
    connection: Option<&ConnectionInfo>,
) -> Result<Option<QueryResult>, QueryError> {
    let Some((select, args)) = sleep_select(query) else {
        return Ok(None);
    };
    validate_sleep_select(query, select)?;
    let seconds = sleep_seconds(args[0], prepared, values, database, connection)?;
    let value = sleep_result(seconds).await?;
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

fn sleep_select(query: &ast::Query) -> Option<(&ast::Select, Vec<&ast::Expr>)> {
    let select = query.body.as_select()?;
    let [item] = select.projection.as_slice() else {
        return None;
    };
    let function = match item {
        ast::SelectItem::UnnamedExpr(ast::Expr::Function(function))
        | ast::SelectItem::ExprWithAlias {
            expr: ast::Expr::Function(function),
            ..
        } => function,
        _ => return None,
    };
    let Ok((planner::postgres::Builtin::Sleep, args)) =
        planner::postgres::scalar_function(function)
    else {
        return None;
    };
    Some((select, args))
}

fn validate_sleep_select(query: &ast::Query, select: &ast::Select) -> Result<(), QueryError> {
    ordinary_select(query)?;
    if select.from.is_empty()
        && select.selection.is_none()
        && select.distinct.is_none()
        && query.limit_clause.is_none()
        && query.order_by.is_none()
    {
        return Ok(());
    }
    Err(unsupported("pg_sleep SELECT clause"))
}

fn sleep_seconds(
    arg: &ast::Expr,
    prepared: &PreparedStatement,
    values: &[Value],
    database: &str,
    connection: Option<&ConnectionInfo>,
) -> Result<Value, QueryError> {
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
    let value = context
        .constant(arg)?
        .ok_or_else(|| unsupported("pg_sleep expression"))?;
    context.cast_value(
        value,
        context.describe(arg)?.data_type,
        &super::ResultColumn::expression("", super::Type::Float8, true),
    )
}

async fn sleep_result(seconds: Value) -> Result<Value, QueryError> {
    match seconds {
        Value::Null => Ok(Value::Null),
        Value::Float(seconds) => {
            wait_sleep(seconds).await?;
            Ok(Value::Str(String::new()))
        }
        _ => Err(QueryError::new(
            "42883",
            "pg_sleep requires a numeric argument",
        )),
    }
}

async fn wait_sleep(seconds: f64) -> Result<(), QueryError> {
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
    Ok(())
}

fn lower_select(
    query: &ast::Query,
    database: &str,
    public_visible: bool,
    scalars: &Scalars<'_>,
) -> Result<(Statement, bool), QueryError> {
    let select = ordinary_select(query)?;
    let from = lower_from(select, database, public_visible)?;
    let (limit, offset) = select_limits(query, scalars)?;
    let (where_pred, omit_row) = lower_where(select, from.is_some(), limit, offset, scalars)?;
    let distinct = lower_distinct(select)?;
    let (items, aliases) = lower_projection(select, from.is_some(), scalars)?;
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

fn lower_from(
    select: &ast::Select,
    database: &str,
    public_visible: bool,
) -> Result<Option<String>, QueryError> {
    match select.from.as_slice() {
        [] => Ok(None),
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
            Ok(Some(format!("{database}.{table}")))
        }
        _ => Err(unsupported("PostgreSQL join")),
    }
}

fn lower_where(
    select: &ast::Select,
    has_from: bool,
    limit: Option<u64>,
    offset: Option<u64>,
    scalars: &Scalars<'_>,
) -> Result<(Option<Predicate>, bool), QueryError> {
    if has_from {
        let predicate = select
            .selection
            .as_ref()
            .map(|expr| lower_predicate(expr, scalars))
            .transpose()?;
        return Ok((predicate, false));
    }
    let selected = match &select.selection {
        Some(expr) => match scalars.constant(expr)? {
            Some(Value::Bool(selected)) => selected,
            Some(Value::Null) => false,
            _ => return Err(QueryError::new("42804", "WHERE must have type boolean")),
        },
        None => true,
    };
    let omit_row = !selected || limit == Some(0) || offset.is_some_and(|offset| offset > 0);
    Ok((None, omit_row))
}

fn lower_distinct(select: &ast::Select) -> Result<bool, QueryError> {
    match select.distinct {
        None | Some(ast::Distinct::All) => Ok(false),
        Some(ast::Distinct::Distinct) => Ok(true),
        _ => Err(unsupported("PostgreSQL DISTINCT ON")),
    }
}

fn lower_projection(
    select: &ast::Select,
    has_from: bool,
    scalars: &Scalars<'_>,
) -> Result<(Vec<SelectItem>, Vec<Option<String>>), QueryError> {
    let mut items = Vec::with_capacity(select.projection.len());
    let mut aliases = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let (item, alias) =
            lower_select_item(item, has_from, select.projection.len() == 1, scalars)?;
        items.push(item);
        aliases.push(alias);
    }
    Ok((items, aliases))
}

fn lower_select_item(
    item: &ast::SelectItem,
    has_from: bool,
    single: bool,
    scalars: &Scalars<'_>,
) -> Result<(SelectItem, Option<String>), QueryError> {
    match item {
        ast::SelectItem::UnnamedExpr(expr) => {
            Ok((lower_projected_expr(expr, has_from, single, scalars)?, None))
        }
        ast::SelectItem::ExprWithAlias { expr, alias } => Ok((
            lower_projected_expr(expr, has_from, single, scalars)?,
            Some(identifier(alias)),
        )),
        ast::SelectItem::Wildcard(options) | ast::SelectItem::QualifiedWildcard(_, options)
            if has_from && plain_wildcard_options(options) =>
        {
            Ok((SelectItem::Star, None))
        }
        _ => Err(unsupported("PostgreSQL projection")),
    }
}

fn plain_wildcard_options(options: &ast::WildcardAdditionalOptions) -> bool {
    ![
        options.opt_ilike.is_some(),
        options.opt_exclude.is_some(),
        options.opt_except.is_some(),
        options.opt_replace.is_some(),
        options.opt_rename.is_some(),
        options.opt_alias.is_some(),
    ]
    .contains(&true)
}

fn lower_projected_expr(
    expr: &ast::Expr,
    has_from: bool,
    single: bool,
    scalars: &Scalars<'_>,
) -> Result<SelectItem, QueryError> {
    if has_from
        && single
        && matches!(expr, ast::Expr::Function(function) if planner::postgres::is_count_star(function))
    {
        return Ok(SelectItem::Aggregate(parser::SelectAgg {
            func: parser::AggFunc::Count,
            args: Vec::new(),
            arg_exprs: Vec::new(),
            distinct: false,
        }));
    }
    lower_item(expr, scalars)
}

pub(super) fn ordinary_select(query: &ast::Query) -> Result<&ast::Select, QueryError> {
    let Some(select) = query.body.as_select() else {
        return Err(unsupported("PostgreSQL set operation"));
    };
    if unsupported_ordinary_select(query, select) {
        return Err(unsupported("PostgreSQL SELECT clause"));
    }
    Ok(select)
}

fn unsupported_ordinary_select(query: &ast::Query, select: &ast::Select) -> bool {
    let empty_group_by = matches!(
        &select.group_by,
        ast::GroupByExpr::Expressions(keys, modifiers)
            if keys.is_empty() && modifiers.is_empty()
    );
    [
        query.with.is_some(),
        query.fetch.is_some(),
        query.for_clause.is_some(),
        query.settings.is_some(),
        query.format_clause.is_some(),
        !query.pipe_operators.is_empty(),
        select.exclude.is_some(),
        select.into.is_some(),
        select.top.is_some(),
        !select.lateral_views.is_empty(),
        select.prewhere.is_some(),
        !select.connect_by.is_empty(),
        !select.cluster_by.is_empty(),
        !select.distribute_by.is_empty(),
        !select.sort_by.is_empty(),
        select.having.is_some(),
        !select.named_window.is_empty(),
        select.qualify.is_some(),
        select.value_table_mode.is_some(),
        !empty_group_by,
    ]
    .contains(&true)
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
    use ast::Expr;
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
            lower_binary_op(op, left, right)
        }
        Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => Ok(ExprAst::Not(Box::new(lower_expr(expr, scalars)?))),
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => lower_null_check(expr, inner, scalars),
        _ => Err(unsupported("PostgreSQL row-dependent expression")),
    }
}

fn lower_null_check(
    expr: &ast::Expr,
    inner: &ast::Expr,
    scalars: &Scalars<'_>,
) -> Result<ExprAst, QueryError> {
    let name = if matches!(expr, ast::Expr::IsNull(_)) {
        "IS_NULL"
    } else {
        "IS_NOT_NULL"
    };
    Ok(ExprAst::Func {
        name: name.into(),
        args: vec![lower_expr(inner, scalars)?],
    })
}

fn lower_binary_op(
    op: &ast::BinaryOperator,
    left: Box<ExprAst>,
    right: Box<ExprAst>,
) -> Result<ExprAst, QueryError> {
    use ast::BinaryOperator as Op;
    const CMP: &[(Op, CmpOp)] = &[
        (Op::Eq, CmpOp::Eq),
        (Op::NotEq, CmpOp::Ne),
        (Op::Lt, CmpOp::Lt),
        (Op::LtEq, CmpOp::Le),
        (Op::Gt, CmpOp::Gt),
        (Op::GtEq, CmpOp::Ge),
    ];
    const ARITH: &[(Op, parser::BinOp)] = &[
        (Op::Plus, parser::BinOp::Add),
        (Op::Minus, parser::BinOp::Sub),
        (Op::Multiply, parser::BinOp::Mul),
        (Op::Divide, parser::BinOp::Div),
        (Op::Modulo, parser::BinOp::Mod),
    ];
    if op == &Op::And {
        return Ok(ExprAst::And(left, right));
    }
    if op == &Op::Or {
        return Ok(ExprAst::Or(left, right));
    }
    if let Some(cmp) = CMP
        .iter()
        .find_map(|(candidate, mapped)| (candidate == op).then_some(*mapped))
    {
        return Ok(ExprAst::Cmp(left, cmp, right));
    }
    if let Some(arith) = ARITH
        .iter()
        .find_map(|(candidate, mapped)| (candidate == op).then_some(*mapped))
    {
        return Ok(ExprAst::Binary(left, arith, right));
    }
    Err(unsupported("PostgreSQL row-dependent operator"))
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
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => lower_predicate_null(expr, inner, scalars),
        Expr::BinaryOp { left, op, right } if op == &Op::And || op == &Op::Or => {
            lower_predicate_bool(left, op, right, scalars)
        }
        Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => Ok(Predicate::Not(Box::new(lower_predicate(expr, scalars)?))),
        other => lower_leaf_predicate(other, scalars),
    }
}

fn lower_predicate_null(
    expr: &ast::Expr,
    inner: &ast::Expr,
    scalars: &Scalars<'_>,
) -> Result<Predicate, QueryError> {
    Ok(Predicate::IsNull(
        lower_expr(inner, scalars)?,
        matches!(expr, ast::Expr::IsNotNull(_)),
    ))
}

fn lower_predicate_bool(
    left: &ast::Expr,
    op: &ast::BinaryOperator,
    right: &ast::Expr,
    scalars: &Scalars<'_>,
) -> Result<Predicate, QueryError> {
    let op = if *op == ast::BinaryOperator::And {
        BoolOp::And
    } else {
        BoolOp::Or
    };
    Ok(Predicate::Bool(
        Box::new(lower_predicate(left, scalars)?),
        op,
        Box::new(lower_predicate(right, scalars)?),
    ))
}

fn lower_leaf_predicate(expr: &ast::Expr, scalars: &Scalars<'_>) -> Result<Predicate, QueryError> {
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
