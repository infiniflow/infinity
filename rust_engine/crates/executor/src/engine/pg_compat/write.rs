// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, collections::HashSet, sync::Arc};

use common::LogicalType;
use expression::Value;
use parser::postgres::ast;
use parser::{ColumnDef, Literal, Statement};
use planner::postgres::{describe_type, relation_name, Relation};

use super::catalog::CatalogRelation;
use super::describe::{describe_declared_column, physical_table_name, table_factor};
use super::locator::{self, RowLocator};
use super::lower::lower_expr;
use super::materialization::{Materialization, EXECUTION_BYTES};
use super::scalar::Scalars;
use super::{ConnectionInfo, PreparedStatement, QueryError, ResultColumn, Type};
use crate::{Engine, QueryResult};

/// Evaluates UPDATE assignments with PostgreSQL types while the native
/// mutation pipeline owns row selection, conflict checks and WAL submission.
struct UpdateExpressions {
    assignments: Vec<(ast::Expr, ResultColumn)>,
    relations: Vec<Relation>,
    database: String,
    connection: Option<ConnectionInfo>,
    parameter_types: Vec<Type>,
    parameters: Vec<Value>,
    materialization: RefCell<Materialization>,
}

tokio::task_local! {
    static PG_UPDATE_EXPRESSIONS: UpdateExpressions;
}

pub(crate) fn has_update_binding() -> bool {
    PG_UPDATE_EXPRESSIONS.try_with(|_| ()).is_ok()
}

pub(crate) fn validate_update_layout(schema: &[String], declared: &[String]) -> common::Result<()> {
    PG_UPDATE_EXPRESSIONS
        .try_with(|update| {
            let bound = update.relations[0]
                .columns
                .iter()
                .filter(|column| !column.is_system_column());
            if schema.len() != declared.len()
                || !bound.clone().map(|column| &column.name).eq(schema)
            {
                return Err(common::Error::TxnConflictNoRetry(
                    "PostgreSQL UPDATE column layout changed".into(),
                ));
            }
            for (column, ty) in bound.zip(declared) {
                let live = describe_declared_column(column.name.clone(), ty, column.nullable)?;
                if (column.data_type, column.type_modifier) != (live.data_type, live.type_modifier)
                {
                    return Err(common::Error::TxnConflictNoRetry(
                        "PostgreSQL UPDATE column type changed".into(),
                    ));
                }
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

pub(crate) fn update_assignment_value(
    index: usize,
    row: &[Value],
) -> Option<common::Result<Value>> {
    PG_UPDATE_EXPRESSIONS
        .try_with(|update| {
            let (assignment, target) = &update.assignments[index];
            let scalars = Scalars {
                relations: &update.relations,
                database: &update.database,
                connection: update.connection.as_ref(),
                row: Some(&[row]),
                catalog: None,
                parameter_types: &update.parameter_types,
                parameters: &update.parameters,
                materialization: &update.materialization,
            };
            let result = (|| {
                let value = scalars
                    .constant(assignment)?
                    .ok_or_else(|| unsupported("UPDATE expression"))?;
                let source = scalars.describe(assignment)?.data_type;
                scalars.cast_value(value, source, target)
            })();
            result.map_err(|error| common::Error::SqlState {
                code: error.code,
                message: error.message,
            })
        })
        .ok()
}

impl Engine {
    /// Commits one validated write for an autocommit-enabled physical session.
    /// The protocol calls this only after accepting the whole Simple Query
    /// message or the Sync immediately following a staged Execute.
    pub async fn execute_postgres_write(
        self: &Arc<Self>,
        session_id: i64,
        prepared: &PreparedStatement,
        values: &[Value],
        connection: Option<&ConnectionInfo>,
    ) -> Result<QueryResult, QueryError> {
        super::cancellation::check()?;
        if !connection.is_some_and(ConnectionInfo::allows_writes) {
            return Err(QueryError::new(
                "25006",
                "cannot execute a write command on the read-only PG listener",
            ));
        }
        let statement = prepared
            .statement
            .as_deref()
            .ok_or_else(|| unsupported("empty write"))?;
        let database = self
            .session_db(session_id)
            .ok_or_else(|| QueryError::new("08003", "session is closed"))?;
        let relations = self
            .postgres_relations(session_id, statement, connection)
            .await?;
        let (native, locator) = lower_write(prepared, &database, &relations, values, connection)?;
        let update = update_expressions(
            statement, &native, relations, database, connection, prepared, values,
        )?;
        let request = async {
            // Both branches hold this future across an await, and the native
            // execution chain is large enough to overflow a debug stack.
            let execution =
                Box::pin(self.with_session_async(
                    session_id,
                    self.execute_parsed(vec![native], &prepared.sql),
                ));
            let execution = async {
                match locator {
                    Some(locator) => locator::scope(locator, execution).await,
                    None => execution.await,
                }
            };
            match update {
                Some(update) => PG_UPDATE_EXPRESSIONS.scope(update, execution).await,
                None => execution.await,
            }
        };
        let (observed, progress) = txn::observe_wal_with_cancellation(
            crate::panic_guard::guard_async(request),
            super::cancellation::commit_cancellation(),
        )
        .await;
        let results = observed.unwrap_or_else(|payload| Err(crate::panic_guard::to_error(payload)));
        let result = autocommit_result(results, progress)?;
        Ok(result)
    }
}

fn update_expressions(
    statement: &ast::Statement,
    native: &Statement,
    relations: Vec<Relation>,
    database: String,
    connection: Option<&ConnectionInfo>,
    prepared: &PreparedStatement,
    values: &[Value],
) -> Result<Option<UpdateExpressions>, QueryError> {
    let ast::Statement::Update(update) = statement else {
        return Ok(None);
    };
    let Statement::Update { assignments, .. } = native else {
        return Ok(None);
    };
    let [binding] = relations.as_slice() else {
        return Ok(None);
    };
    let assignments = update_assignments(&update.assignments, assignments, binding)?;
    Ok(Some(UpdateExpressions {
        assignments,
        relations,
        database,
        connection: connection.cloned(),
        parameter_types: prepared.parameters.clone(),
        parameters: values.to_vec(),
        materialization: RefCell::new(Materialization::new(EXECUTION_BYTES)),
    }))
}

fn update_assignments(
    ast_assignments: &[ast::Assignment],
    native_assignments: &[(String, parser::ExprAst)],
    binding: &Relation,
) -> Result<Vec<(ast::Expr, ResultColumn)>, QueryError> {
    ast_assignments
        .iter()
        .zip(native_assignments)
        .map(|(assignment, (name, _))| {
            let target = binding
                .columns
                .iter()
                .find(|column| column.name == *name && !column.is_system_column())
                .ok_or_else(|| {
                    QueryError::new("42703", format!("column {name:?} does not exist"))
                })?;
            Ok((assignment.value.clone(), target.clone()))
        })
        .collect()
}

fn autocommit_result(
    results: Result<Vec<QueryResult>, common::Error>,
    progress: txn::WalProgress,
) -> Result<QueryResult, QueryError> {
    let results = match (results, progress) {
        (Ok(results), _) => results,
        (
            Err(common::Error::TxnConflict(reason) | common::Error::TxnConflictNoRetry(reason)),
            txn::WalProgress::BeforeAppend,
        ) => {
            return Err(QueryError::new("40001", reason));
        }
        (Err(error), txn::WalProgress::BeforeAppend) => return Err(error.into()),
        (Err(error), _) => {
            common::log_warn!("PG autocommit failed after WAL admission: {error}");
            return Err(QueryError::new(
                "40003",
                "statement completion unknown; check the database state before retrying",
            ));
        }
    };
    let [result] = <[QueryResult; 1]>::try_from(results).map_err(|_| {
        QueryError::new(
            "40003",
            "unexpected autocommit result; check the database state before retrying",
        )
    })?;
    Ok(result)
}

/// The write commands offered by the single-statement autocommit listener.
pub fn is_autocommit_write(statement: &ast::Statement) -> bool {
    matches!(
        statement,
        ast::Statement::CreateTable(_)
            | ast::Statement::Insert(_)
            | ast::Statement::Update(_)
            | ast::Statement::Delete(_)
    )
}

pub(super) fn write_target(
    statement: &ast::Statement,
) -> common::Result<Option<(&ast::ObjectName, Option<&ast::TableAlias>)>> {
    let source = match statement {
        ast::Statement::Insert(insert) => {
            return match &insert.table {
                ast::TableObject::TableName(name) => Ok(Some((name, None))),
                _ => Err(common::Error::NotSupport("PostgreSQL INSERT target".into())),
            };
        }
        ast::Statement::Update(update) => &update.table,
        ast::Statement::Delete(delete) => {
            let from = match &delete.from {
                ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from) => {
                    from
                }
            };
            let [source] = from.as_slice() else {
                return Err(common::Error::NotSupport("PostgreSQL DELETE target".into()));
            };
            source
        }
        _ => return Ok(None),
    };
    if !source.joins.is_empty() {
        return Err(common::Error::NotSupport(
            "a PostgreSQL write target must be one table".into(),
        ));
    }
    table_factor(&source.relation).map(Some)
}

fn lower_write(
    prepared: &PreparedStatement,
    database: &str,
    relations: &[Relation],
    values: &[Value],
    connection: Option<&ConnectionInfo>,
) -> Result<(Statement, Option<RowLocator>), QueryError> {
    let statement = prepared
        .statement
        .as_deref()
        .ok_or_else(|| unsupported("empty write"))?;
    if values.len() != prepared.parameters.len() {
        return Err(super::BindError::Count.into());
    }
    if ctalog_relation_in_scope(relations) {
        return Err(QueryError::new(
            "25006",
            "PostgreSQL catalog relations are read-only",
        ));
    }
    let memory = RefCell::new(Materialization::new(EXECUTION_BYTES));
    let scalars = Scalars {
        relations,
        database,
        connection,
        row: None,
        catalog: None,
        parameter_types: &prepared.parameters,
        parameters: values,
        materialization: &memory,
    };
    let public = connection.is_none_or(ConnectionInfo::public_visible);
    let lower = WriteLower {
        scalars: &scalars,
        database,
        public,
    };
    match statement {
        ast::Statement::CreateTable(create) => {
            Ok((create_table(create, connection, &scalars)?, None))
        }
        ast::Statement::Insert(insert) => lower.lower_insert(statement, insert),
        ast::Statement::Update(update) => lower.lower_update(statement, update),
        ast::Statement::Delete(delete) => lower.lower_delete(statement, delete),
        _ => Err(unsupported("write command")),
    }
}

fn ctalog_relation_in_scope(relations: &[Relation]) -> bool {
    relations
        .iter()
        .any(|relation| CatalogRelation::from_binding(relation).is_some())
}

struct WriteLower<'a, 'b> {
    scalars: &'a Scalars<'b>,
    database: &'a str,
    public: bool,
}

impl WriteLower<'_, '_> {
    fn target(&self, statement: &ast::Statement, kind: &str) -> Result<String, QueryError> {
        let (target, _) = write_target(statement)?.ok_or_else(|| unsupported(kind))?;
        native_name(self.database, target, self.public)
    }

    fn lower_insert(
        &self,
        statement: &ast::Statement,
        insert: &ast::Insert,
    ) -> Result<(Statement, Option<RowLocator>), QueryError> {
        let table = self.target(statement, "INSERT target")?;
        Ok((insert_values(insert, table, self.scalars)?, None))
    }

    fn lower_update(
        &self,
        statement: &ast::Statement,
        update: &ast::Update,
    ) -> Result<(Statement, Option<RowLocator>), QueryError> {
        let table = self.target(statement, "UPDATE target")?;
        update_rows(update, table, self.scalars)
    }

    fn lower_delete(
        &self,
        statement: &ast::Statement,
        delete: &ast::Delete,
    ) -> Result<(Statement, Option<RowLocator>), QueryError> {
        let table = self.target(statement, "DELETE target")?;
        if unsupported_delete_clause(delete) {
            return Err(unsupported("DELETE clause"));
        }
        let (where_pred, locator) = locator::split_filter(delete.selection.as_ref(), self.scalars)?;
        Ok((Statement::Delete { table, where_pred }, locator))
    }
}

fn unsupported_delete_clause(delete: &ast::Delete) -> bool {
    [
        delete.using.is_some(),
        delete.returning.is_some(),
        delete.output.is_some(),
        delete.limit.is_some(),
        !delete.tables.is_empty(),
        !delete.order_by.is_empty(),
        !delete.optimizer_hints.is_empty(),
    ]
    .contains(&true)
}

fn create_table(
    create: &ast::CreateTable,
    connection: Option<&ConnectionInfo>,
    scalars: &Scalars<'_>,
) -> Result<Statement, QueryError> {
    use ast::helpers::stmt_create_table::CreateTableBuilder;
    let ordinary = CreateTableBuilder::new(create.name.clone())
        .if_not_exists(create.if_not_exists)
        .columns(create.columns.clone())
        .build();
    if *create != ordinary || create.columns.is_empty() {
        return Err(unsupported("CREATE TABLE clause"));
    }
    let public = connection.is_none_or(|connection| {
        connection
            .current_schemas(false)
            .first()
            .is_some_and(|schema| schema == "public")
    });
    let name = native_name(scalars.database, &create.name, public)?;
    let mut columns = Vec::new();
    for column in &create.columns {
        columns.push(create_table_column(column, scalars)?);
    }
    Ok(Statement::CreateTable {
        name,
        columns,
        opts: Vec::new(),
        if_not_exists: create.if_not_exists,
    })
}

fn create_table_column(
    column: &ast::ColumnDef,
    scalars: &Scalars<'_>,
) -> Result<ColumnDef, QueryError> {
    let name = parser::postgres::identifier(&column.name);
    if !native_identifier(&name) {
        return Err(unsupported("column name"));
    }
    let descriptor = describe_type(&column.data_type, &name, true)?;
    let (ty, type_text) = native_type(&descriptor)?;
    let (default, not_null) = column_defaults(column, &descriptor, scalars)?;
    Ok(ColumnDef {
        name,
        ty,
        type_text: type_text.to_owned(),
        default,
        not_null,
        comment: None,
        sparse_store: None,
    })
}

fn column_defaults(
    column: &ast::ColumnDef,
    descriptor: &ResultColumn,
    scalars: &Scalars<'_>,
) -> Result<(Option<Literal>, bool), QueryError> {
    let mut default = None;
    let mut not_null = false;
    for option in &column.options {
        match &option.option {
            ast::ColumnOption::Null if !not_null => {}
            ast::ColumnOption::NotNull => not_null = true,
            ast::ColumnOption::Default(expr) if default.is_none() => {
                default = Some(constant(expr, descriptor, scalars)?)
            }
            _ => return Err(unsupported("column constraint or default")),
        }
    }
    Ok((default, not_null))
}

fn insert_values(
    insert: &ast::Insert,
    table: String,
    scalars: &Scalars<'_>,
) -> Result<Statement, QueryError> {
    if unsupported_insert_clause(insert) {
        return Err(unsupported("INSERT clause"));
    }
    let values = insert_values_source(insert)?;
    let names = insert_names(insert)?;
    let [binding] = scalars.relations else {
        return Err(QueryError::new("42P01", "INSERT target not found"));
    };
    let columns = insert_targets(&names, binding)?;
    let rows = insert_rows(values, &columns, scalars)?;
    let columns = (!names.is_empty()).then_some(names);
    Ok(Statement::Insert {
        table,
        columns,
        rows,
    })
}

fn unsupported_insert_clause(insert: &ast::Insert) -> bool {
    [
        !insert.into,
        insert.on.is_some(),
        insert.returning.is_some(),
        insert.table_alias.is_some(),
        insert.output.is_some(),
        insert.overwrite,
        insert.or.is_some(),
        insert.ignore,
        !insert.optimizer_hints.is_empty(),
        !insert.assignments.is_empty(),
        insert.partitioned.is_some(),
        !insert.after_columns.is_empty(),
        insert.has_table_keyword,
        insert.replace_into,
        insert.priority.is_some(),
        insert.insert_alias.is_some(),
        insert.settings.is_some(),
        insert.format_clause.is_some(),
        insert.multi_table_insert_type.is_some(),
        !insert.multi_table_into_clauses.is_empty(),
        !insert.multi_table_when_clauses.is_empty(),
        insert.multi_table_else_clause.is_some(),
    ]
    .contains(&true)
}

fn insert_values_source(insert: &ast::Insert) -> Result<&ast::Values, QueryError> {
    let source = insert
        .source
        .as_deref()
        .ok_or_else(|| unsupported("INSERT without VALUES"))?;
    let ast::SetExpr::Values(values) = source.body.as_ref() else {
        return Err(unsupported("INSERT without VALUES"));
    };
    if unsupported_insert_source(source, values) {
        return Err(unsupported("INSERT source clause"));
    }
    Ok(values)
}

fn unsupported_insert_source(source: &ast::Query, values: &ast::Values) -> bool {
    [
        values.explicit_row,
        values.value_keyword,
        source.with.is_some(),
        source.order_by.is_some(),
        source.limit_clause.is_some(),
        !source.locks.is_empty(),
        source.fetch.is_some(),
        source.for_clause.is_some(),
        source.settings.is_some(),
        source.format_clause.is_some(),
        !source.pipe_operators.is_empty(),
    ]
    .contains(&true)
}

fn insert_names(insert: &ast::Insert) -> Result<Vec<String>, QueryError> {
    let names = insert
        .columns
        .iter()
        .map(target_column)
        .collect::<Result<Vec<_>, _>>()?;
    let unique: HashSet<&String> = names.iter().collect();
    if unique.len() != names.len() {
        return Err(QueryError::new(
            "42701",
            "an INSERT target column was specified more than once",
        ));
    }
    Ok(names)
}

fn insert_targets<'a>(
    names: &[String],
    binding: &'a Relation,
) -> Result<Vec<&'a ResultColumn>, QueryError> {
    if names.is_empty() {
        return Ok(binding
            .columns
            .iter()
            .filter(|column| !column.is_system_column())
            .collect());
    }
    names
        .iter()
        .map(|name| {
            binding
                .columns
                .iter()
                .find(|column| column.name == *name && !column.is_system_column())
                .ok_or_else(|| QueryError::new("42703", format!("column {name:?} does not exist")))
        })
        .collect()
}

fn insert_rows(
    values: &ast::Values,
    columns: &[&ResultColumn],
    scalars: &Scalars<'_>,
) -> Result<Vec<Vec<Literal>>, QueryError> {
    let mut rows = Vec::new();
    for row in &values.rows {
        if row.len() != columns.len() {
            return Err(QueryError::new(
                "42601",
                "each INSERT row must match the target columns",
            ));
        }
        rows.push(
            row.iter()
                .zip(columns)
                .map(|(expr, target)| constant(expr, target, scalars))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(rows)
}

fn update_rows(
    update: &ast::Update,
    table: String,
    scalars: &Scalars<'_>,
) -> Result<(Statement, Option<RowLocator>), QueryError> {
    if unsupported_update_clause(update) {
        return Err(unsupported("UPDATE clause"));
    }
    let [binding] = scalars.relations else {
        return Err(QueryError::new("42P01", "UPDATE target not found"));
    };
    let assignments = update_assignments_ast(update, binding, scalars)?;
    let (where_pred, locator) = locator::split_filter(update.selection.as_ref(), scalars)?;
    Ok((
        Statement::Update {
            table,
            assignments,
            where_pred,
        },
        locator,
    ))
}

fn unsupported_update_clause(update: &ast::Update) -> bool {
    [
        update.from.is_some(),
        update.returning.is_some(),
        update.output.is_some(),
        update.or.is_some(),
        update.limit.is_some(),
        !update.order_by.is_empty(),
        !update.optimizer_hints.is_empty(),
    ]
    .contains(&true)
}

fn update_assignments_ast(
    update: &ast::Update,
    binding: &Relation,
    scalars: &Scalars<'_>,
) -> Result<Vec<(String, parser::ExprAst)>, QueryError> {
    let mut assignments: Vec<(String, parser::ExprAst)> = Vec::new();
    for assignment in &update.assignments {
        let ast::AssignmentTarget::ColumnName(name) = &assignment.target else {
            return Err(unsupported("UPDATE assignment target"));
        };
        let name = target_column(name)?;
        let target = update_target(binding, &name)?;
        if assignments.iter().any(|(column, _)| column == &name) {
            return Err(QueryError::new(
                "42701",
                format!("column {name:?} specified more than once"),
            ));
        }
        let expr = update_value(&assignment.value, target, scalars)?;
        assignments.push((name, expr));
    }
    Ok(assignments)
}

fn update_target<'a>(binding: &'a Relation, name: &str) -> Result<&'a ResultColumn, QueryError> {
    binding
        .columns
        .iter()
        .find(|column| column.name == name && !column.is_system_column())
        .ok_or_else(|| QueryError::new("42703", format!("column {name:?} does not exist")))
}

fn update_value(
    expr: &ast::Expr,
    target: &ResultColumn,
    scalars: &Scalars<'_>,
) -> Result<parser::ExprAst, QueryError> {
    let Some(value) = scalars.constant(expr)? else {
        return lower_expr(expr, scalars);
    };
    let source = scalars.describe(expr)?.data_type;
    Ok(parser::ExprAst::Literal(write_literal(
        scalars.cast_value(value, source, target)?,
    )))
}

fn native_name(database: &str, name: &ast::ObjectName, public: bool) -> Result<String, QueryError> {
    let table = physical_table_name(database, name, public)?;
    if !native_identifier(&table) {
        return Err(unsupported("physical table name"));
    }
    Ok(format!("{database}.{table}"))
}

fn target_column(name: &ast::ObjectName) -> Result<String, QueryError> {
    let mut parts = relation_name(name)?;
    if parts.len() != 1 || !native_identifier(&parts[0]) {
        return Err(unsupported("write target column"));
    }
    Ok(parts.remove(0))
}

fn native_identifier(name: &str) -> bool {
    !name.is_empty() && !name.contains('.') && name == name.to_ascii_lowercase()
}

fn constant(
    expr: &ast::Expr,
    target: &ResultColumn,
    scalars: &Scalars<'_>,
) -> Result<Literal, QueryError> {
    let value = scalars
        .constant(expr)?
        .ok_or_else(|| unsupported("write requires a scalar value"))?;
    let source = scalars.describe(expr)?.data_type;
    Ok(write_literal(scalars.cast_value(value, source, target)?))
}

pub(super) fn write_literal(value: Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Int(value) => Literal::Int(value),
        Value::Float(value) => Literal::Float(value),
        Value::Str(value) => Literal::Str(value),
        Value::Bool(value) => Literal::Str(value.to_string()),
        value @ Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
    }
}

fn native_type(column: &ResultColumn) -> Result<(LogicalType, &'static str), QueryError> {
    Ok(match column.data_type {
        Type::Bool => (LogicalType::Boolean, "BOOLEAN"),
        Type::Int2 => (LogicalType::SmallInt, "SMALLINT"),
        Type::Int4 => (LogicalType::Integer, "INT"),
        Type::Int8 => (LogicalType::BigInt, "BIGINT"),
        Type::Float4 => (LogicalType::Float, "FLOAT"),
        Type::Float8 => (LogicalType::Double, "DOUBLE"),
        Type::Text | Type::Varchar if column.type_modifier < 0 => (LogicalType::Varchar, "VARCHAR"),
        Type::Date => (LogicalType::Date, "DATE"),
        Type::Time => (LogicalType::Time, "TIME"),
        Type::Timestamp => (LogicalType::Timestamp, "TIMESTAMP"),
        _ => return Err(unsupported("column type for CREATE TABLE")),
    })
}

fn unsupported(feature: &str) -> QueryError {
    let message = format!("unsupported PostgreSQL autocommit {feature}");
    QueryError::new("0A000", message)
}

#[cfg(test)]
#[path = "write_tests_ut.rs"]
mod tests;
