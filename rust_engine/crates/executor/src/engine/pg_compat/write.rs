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
        let update = match (statement, &native, relations.as_slice()) {
            (ast::Statement::Update(update), Statement::Update { assignments, .. }, [binding]) => {
                let assignments = update
                    .assignments
                    .iter()
                    .zip(assignments)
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
                    .collect::<Result<_, QueryError>>()?;
                Some(UpdateExpressions {
                    assignments,
                    relations,
                    database,
                    connection: connection.cloned(),
                    parameter_types: prepared.parameters.clone(),
                    parameters: values.to_vec(),
                    materialization: RefCell::new(Materialization::new(EXECUTION_BYTES)),
                })
            }
            _ => None,
        };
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
    if relations
        .iter()
        .any(|relation| CatalogRelation::from_binding(relation).is_some())
    {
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
    match statement {
        ast::Statement::CreateTable(create) => {
            Ok((create_table(create, connection, &scalars)?, None))
        }
        ast::Statement::Insert(insert) => {
            let (target, _) =
                write_target(statement)?.ok_or_else(|| unsupported("INSERT target"))?;
            Ok((
                insert_values(insert, native_name(database, target, public)?, &scalars)?,
                None,
            ))
        }
        ast::Statement::Update(update) => {
            let (target, _) =
                write_target(statement)?.ok_or_else(|| unsupported("UPDATE target"))?;
            update_rows(update, native_name(database, target, public)?, &scalars)
        }
        ast::Statement::Delete(delete) => {
            let (target, _) =
                write_target(statement)?.ok_or_else(|| unsupported("DELETE target"))?;
            if delete.using.is_some()
                || delete.returning.is_some()
                || delete.output.is_some()
                || delete.limit.is_some()
                || !delete.tables.is_empty()
                || !delete.order_by.is_empty()
                || !delete.optimizer_hints.is_empty()
            {
                return Err(unsupported("DELETE clause"));
            }
            let (where_pred, locator) = locator::split_filter(delete.selection.as_ref(), &scalars)?;
            Ok((
                Statement::Delete {
                    table: native_name(database, target, public)?,
                    where_pred,
                },
                locator,
            ))
        }
        _ => Err(unsupported("write command")),
    }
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
        let name = parser::postgres::identifier(&column.name);
        if !native_identifier(&name) {
            return Err(unsupported("column name"));
        }
        if columns
            .iter()
            .any(|defined: &ColumnDef| defined.name == name)
        {
            return Err(QueryError::new(
                "42701",
                format!("column {name:?} specified more than once"),
            ));
        }
        let descriptor = describe_type(&column.data_type, &name, true)?;
        let (ty, type_text) = native_type(&descriptor)?;
        let mut default = None;
        let mut not_null = false;
        for option in &column.options {
            match &option.option {
                ast::ColumnOption::Null if !not_null => {}
                ast::ColumnOption::NotNull => not_null = true,
                ast::ColumnOption::Default(expr) if default.is_none() => {
                    default = Some(constant(expr, &descriptor, scalars)?)
                }
                _ => return Err(unsupported("column constraint or default")),
            }
        }
        columns.push(ColumnDef {
            name,
            ty,
            type_text: type_text.to_owned(),
            default,
            not_null,
            comment: None,
            sparse_store: None,
        });
    }
    Ok(Statement::CreateTable {
        name,
        columns,
        opts: Vec::new(),
        if_not_exists: create.if_not_exists,
    })
}

fn insert_values(
    insert: &ast::Insert,
    table: String,
    scalars: &Scalars<'_>,
) -> Result<Statement, QueryError> {
    if !insert.into
        || insert.on.is_some()
        || insert.returning.is_some()
        || insert.table_alias.is_some()
        || insert.output.is_some()
        || insert.overwrite
        || insert.or.is_some()
        || insert.ignore
        || !insert.optimizer_hints.is_empty()
        || !insert.assignments.is_empty()
        || insert.partitioned.is_some()
        || !insert.after_columns.is_empty()
        || insert.has_table_keyword
        || insert.replace_into
        || insert.priority.is_some()
        || insert.insert_alias.is_some()
        || insert.settings.is_some()
        || insert.format_clause.is_some()
        || insert.multi_table_insert_type.is_some()
        || !insert.multi_table_into_clauses.is_empty()
        || !insert.multi_table_when_clauses.is_empty()
        || insert.multi_table_else_clause.is_some()
    {
        return Err(unsupported("INSERT clause"));
    }
    let source = insert
        .source
        .as_deref()
        .ok_or_else(|| unsupported("INSERT without VALUES"))?;
    let ast::SetExpr::Values(values) = source.body.as_ref() else {
        return Err(unsupported("INSERT without VALUES"));
    };
    if values.explicit_row
        || values.value_keyword
        || source.with.is_some()
        || source.order_by.is_some()
        || source.limit_clause.is_some()
        || !source.locks.is_empty()
        || source.fetch.is_some()
        || source.for_clause.is_some()
        || source.settings.is_some()
        || source.format_clause.is_some()
        || !source.pipe_operators.is_empty()
    {
        return Err(unsupported("INSERT source clause"));
    }
    let names = insert
        .columns
        .iter()
        .map(target_column)
        .collect::<Result<Vec<_>, _>>()?;
    if names.iter().collect::<HashSet<_>>().len() != names.len() {
        return Err(QueryError::new(
            "42701",
            "an INSERT target column was specified more than once",
        ));
    }
    let [binding] = scalars.relations else {
        return Err(QueryError::new("42P01", "INSERT target not found"));
    };
    let columns = if names.is_empty() {
        binding
            .columns
            .iter()
            .filter(|column| !column.is_system_column())
            .collect::<Vec<_>>()
    } else {
        names
            .iter()
            .map(|name| {
                binding
                    .columns
                    .iter()
                    .find(|column| column.name == *name && !column.is_system_column())
                    .ok_or_else(|| {
                        QueryError::new("42703", format!("column {name:?} does not exist"))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?
    };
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
                .zip(&columns)
                .map(|(expr, target)| constant(expr, target, scalars))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    let columns = (!names.is_empty()).then_some(names);
    Ok(Statement::Insert {
        table,
        columns,
        rows,
    })
}

fn update_rows(
    update: &ast::Update,
    table: String,
    scalars: &Scalars<'_>,
) -> Result<(Statement, Option<RowLocator>), QueryError> {
    if update.from.is_some()
        || update.returning.is_some()
        || update.output.is_some()
        || update.or.is_some()
        || update.limit.is_some()
        || !update.order_by.is_empty()
        || !update.optimizer_hints.is_empty()
    {
        return Err(unsupported("UPDATE clause"));
    }
    let [binding] = scalars.relations else {
        return Err(QueryError::new("42P01", "UPDATE target not found"));
    };
    let mut assignments = Vec::new();
    for assignment in &update.assignments {
        let ast::AssignmentTarget::ColumnName(name) = &assignment.target else {
            return Err(unsupported("UPDATE assignment target"));
        };
        let name = target_column(name)?;
        let target = binding
            .columns
            .iter()
            .find(|column| column.name == name && !column.is_system_column())
            .ok_or_else(|| QueryError::new("42703", format!("column {name:?} does not exist")))?;
        if assignments.iter().any(|(column, _)| column == &name) {
            return Err(QueryError::new(
                "42701",
                format!("column {name:?} specified more than once"),
            ));
        }
        let expr = if let Some(value) = scalars.constant(&assignment.value)? {
            let source = scalars.describe(&assignment.value)?.data_type;
            parser::ExprAst::Literal(write_literal(scalars.cast_value(value, source, target)?))
        } else {
            lower_expr(&assignment.value, scalars)?
        };
        assignments.push((name, expr));
    }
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

fn write_literal(value: Value) -> Literal {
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
    QueryError::new(
        "0A000",
        format!("unsupported PostgreSQL autocommit {feature}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::{WalCmd, WalManager};

    #[tokio::test]
    async fn postgres_update_refuses_a_stale_column_layout_before_wal_submission() {
        let scratch =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        tokio::fs::create_dir_all(&scratch).await.unwrap();
        let directory = tempfile::Builder::new()
            .prefix("pg-stale-update-")
            .tempdir_in(scratch)
            .unwrap();
        let engine = Arc::new(
            Engine::open_async(directory.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE shape (unused INT, id INT, src INT, dst INT); INSERT INTO shape VALUES (9, 1, 10, 100)").await.unwrap();
        let session = engine.open_session("default_db");
        let sql = "UPDATE shape SET dst = src + 1 WHERE id = 1";
        let connection = ConnectionInfo::new(
            "127.0.0.1:5432".parse().unwrap(),
            1,
            String::new(),
            "postgres".into(),
        )
        .with_autocommit_writes(true);
        let prepared = engine
            .prepare_postgres(session, sql.to_owned(), &[], Some(&connection))
            .await
            .unwrap();
        let relations = engine
            .postgres_relations(
                session,
                prepared.statement.as_deref().unwrap(),
                Some(&connection),
            )
            .await
            .unwrap();

        engine
            .execute("ALTER TABLE shape DROP COLUMN unused")
            .await
            .unwrap();
        let wal = directory.path().join("wal/wal.log");
        let entries = WalManager::read_all(&wal).await.unwrap().len();
        let stale = UpdateExpressions {
            assignments: Vec::new(),
            relations,
            database: "default_db".into(),
            connection: Some(connection.clone()),
            parameter_types: Vec::new(),
            parameters: Vec::new(),
            materialization: RefCell::new(Materialization::new(EXECUTION_BYTES)),
        };
        let result = PG_UPDATE_EXPRESSIONS
            .scope(stale, engine.execute(sql))
            .await;
        assert!(matches!(result, Err(common::Error::TxnConflictNoRetry(_))));
        assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), entries);
        assert_eq!(
            engine.execute("SELECT dst FROM shape").await.unwrap()[0].rows_text(),
            [["100"]]
        );

        engine
            .execute_postgres_write(session, &prepared, &[], Some(&connection))
            .await
            .unwrap();
        assert_eq!(
            engine.execute("SELECT dst FROM shape").await.unwrap()[0].rows_text(),
            [["11"]]
        );
    }

    #[tokio::test]
    async fn each_postgres_write_statement_has_its_own_wal_entry() {
        let scratch =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("pg-statement-wal-")
            .tempdir_in(scratch)
            .unwrap();
        let wal = dir.path().join("wal/wal.log");

        {
            let engine = Arc::new(
                Engine::open_async(dir.path(), Default::default())
                    .await
                    .unwrap(),
            );
            engine
                .execute("CREATE TABLE sample (id INT, note VARCHAR NOT NULL)")
                .await
                .unwrap();
            let session = engine.open_session("default_db");
            let connection = ConnectionInfo::new(
                "127.0.0.1:5432".parse().unwrap(),
                1,
                String::new(),
                "postgres".into(),
            )
            .with_autocommit_writes(true);
            let write = async |sql: &str| {
                let prepared = engine
                    .prepare_postgres(session, sql.to_owned(), &[], Some(&connection))
                    .await?;
                engine
                    .execute_postgres_write(session, &prepared, &[], Some(&connection))
                    .await
            };

            let start = WalManager::read_all(&wal).await.unwrap().len();
            assert!(matches!(
                write("INSERT INTO sample VALUES (1, 'a'), (2, 'b')")
                    .await
                    .unwrap(),
                QueryResult::Inserted { count: 2 }
            ));
            let after_insert = WalManager::read_all(&wal).await.unwrap();
            let [insert] = &after_insert[start..] else {
                panic!("expected one INSERT WAL entry");
            };
            assert!(
                matches!(insert.cmds.as_slice(), [WalCmd::Append { row_ranges, .. }] if row_ranges.iter().map(|(_, n)| n).sum::<u64>() == 2)
            );

            let overflow = write("UPDATE sample SET id = id + 2147483646 WHERE id <= 2")
                .await
                .unwrap_err();
            assert_eq!(overflow.code, "22003");
            assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), start + 1);

            assert!(matches!(
                write("UPDATE sample SET id = id + 10 WHERE id <= 2")
                    .await
                    .unwrap(),
                QueryResult::Updated { count: 2 }
            ));
            let after_update = WalManager::read_all(&wal).await.unwrap();
            let [insert, update] = &after_update[start..] else {
                panic!("expected separate INSERT and UPDATE WAL entries");
            };
            assert_ne!(insert.txn_id, update.txn_id);
            assert!(insert.commit_ts < update.commit_ts);
            assert!(
                matches!(update.cmds.as_slice(), [WalCmd::Delete { row_ids, .. }, WalCmd::Append { row_ranges, .. }]
                if row_ids.len() == 2 && row_ranges.iter().map(|(_, n)| n).sum::<u64>() == 2)
            );

            assert!(write("INSERT INTO sample VALUES (90, 'c'), (91, NULL)")
                .await
                .is_err());
            assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), start + 2);
            assert_eq!(engine.row_count("sample").unwrap(), 2);
        }

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let result = reopened
            .execute("SELECT id FROM sample ORDER BY id")
            .await
            .unwrap();
        let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
            panic!("expected rows after reopening");
        };
        assert_eq!(
            rows.rows(),
            vec![vec![Value::Int(11)], vec![Value::Int(12)]]
        );
    }
}
