// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, ops::ControlFlow, sync::Arc};

use common::{Error, Result};
use parser::postgres::{ast, identifier};
use planner::postgres::{describe_projection_with, parameter_types, relation_name, Relation};
use storage::wal::ddl_def::{LogicalType, TypeInfo};

use super::catalog_query::join_on;
use super::materialization::{Materialization, EXECUTION_BYTES};
use super::scalar::Scalars;
use super::{catalog::CatalogRelation, ConnectionInfo, PreparedStatement, ResultColumn, Type};
use crate::{scheduler, Engine};

impl Engine {
    /// Describes a PostgreSQL statement using the session catalog and bound
    /// parameter types, without executing its plan or reading any table rows.
    /// `None` represents a statement that produces no rows.
    pub async fn describe_postgres(
        self: &Arc<Self>,
        session_id: i64,
        statement: &ast::Statement,
        parameters: &[Type],
    ) -> Result<Option<Vec<ResultColumn>>> {
        let relations = self.postgres_relations(session_id, statement, None).await?;
        self.describe_bound_postgres(session_id, statement, &relations, parameters, None)
            .await
    }

    /// Parses one PostgreSQL statement and binds the parameter and result
    /// descriptions. No command is executed, including DDL and DML.
    pub async fn prepare_postgres(
        self: &Arc<Self>,
        session_id: i64,
        sql: String,
        oids: &[u32],
        connection: Option<&ConnectionInfo>,
    ) -> Result<PreparedStatement> {
        let (sql, parsed) = scheduler()
            .spawn_blocking(move || {
                let parsed = parser::postgres::parse(&sql);
                (sql, parsed)
            })
            .await;
        let mut statements = parsed?;
        if statements.len() > 1 {
            return Err(Error::Syntax(
                "Parse accepts only one PostgreSQL statement".into(),
            ));
        }
        self.bind_postgres(session_id, sql, statements.pop(), oids, connection)
            .await
    }

    /// Binds a statement from an already parsed SQL batch.
    pub async fn bind_postgres(
        self: &Arc<Self>,
        session_id: i64,
        sql: String,
        statement: Option<ast::Statement>,
        oids: &[u32],
        connection: Option<&ConnectionInfo>,
    ) -> Result<PreparedStatement> {
        let Some(statement) = statement else {
            if !oids.is_empty() {
                return Err(Error::Invalid(
                    "an empty prepared statement has no parameters".into(),
                ));
            }
            return Ok(PreparedStatement {
                sql,
                statement: None,
                parameters: Vec::new(),
                columns: None,
            });
        };
        let relations = self
            .postgres_relations(session_id, &statement, connection)
            .await?;
        let parameters = parameter_types(&statement, oids, &relations)?;
        let columns = self
            .describe_bound_postgres(session_id, &statement, &relations, &parameters, connection)
            .await?;
        Ok(PreparedStatement {
            sql,
            statement: Some(Box::new(statement)),
            parameters,
            columns,
        })
    }

    pub(super) async fn describe_bound_postgres(
        self: &Arc<Self>,
        session_id: i64,
        statement: &ast::Statement,
        relations: &[Relation],
        parameters: &[Type],
        connection: Option<&ConnectionInfo>,
    ) -> Result<Option<Vec<ResultColumn>>> {
        let ast::Statement::Query(query) = statement else {
            return describe_statement(statement, relations, parameters);
        };
        let Some(select) = query.body.as_select() else {
            return describe_statement(statement, relations, parameters);
        };
        let has_scalar_subquery = select.projection.iter().any(|item| {
            ast::visit_expressions(item, |expression| {
                if matches!(expression, ast::Expr::Subquery(_)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
        });
        if !has_scalar_subquery {
            return describe_statement(statement, relations, parameters);
        }
        if relations
            .first()
            .is_some_and(|relation| CatalogRelation::from_binding(relation).is_none())
        {
            return Err(Error::NotSupport(
                "PostgreSQL scalar subquery projection over a native table".into(),
            ));
        }
        let database = self
            .session_db(session_id)
            .ok_or_else(|| Error::NotFound(format!("session {session_id}")))?;
        let projection = select.projection.clone();
        let relations = relations.to_vec();
        let parameter_types = parameters.to_vec();
        let connection = connection.cloned();
        let engine = Arc::clone(self);
        scheduler()
            .spawn_blocking(move || {
                let materialization = RefCell::new(Materialization::new(EXECUTION_BYTES));
                let snapshot = super::catalog::CatalogSnapshot::open(
                    &engine.storage.catalog,
                    &database,
                    &mut materialization.borrow_mut(),
                )?;
                let scalars = Scalars {
                    relations: &relations,
                    row: None,
                    parameter_types: &parameter_types,
                    parameters: &[],
                    database: &database,
                    connection: connection.as_ref(),
                    catalog: Some(&snapshot),
                    materialization: &materialization,
                };
                describe_projection_with(&projection, &relations, |expr| {
                    scalars.describe_checked(expr).map_err(Into::into)
                })
                .map(Some)
            })
            .await
    }

    pub(super) async fn postgres_relations(
        self: &Arc<Self>,
        session_id: i64,
        statement: &ast::Statement,
        connection: Option<&ConnectionInfo>,
    ) -> Result<Vec<Relation>> {
        let database = self
            .session_db(session_id)
            .ok_or_else(|| Error::NotFound(format!("session {session_id}")))?;
        let system = super::locator::references_system_columns(statement);
        match statement {
            ast::Statement::Query(query) => {
                let ast::SetExpr::Select(select) = query.body.as_ref() else {
                    return Err(Error::NotSupport(
                        "PostgreSQL set operation description".into(),
                    ));
                };
                if query.with.is_some() || select.into.is_some() {
                    return Err(Error::NotSupport(
                        "PostgreSQL WITH or SELECT INTO description".into(),
                    ));
                }
                match select.from.as_slice() {
                    [] => Ok(Vec::new()),
                    [input] => {
                        let (name, alias) = table_factor(&input.relation)?;
                        let first = self
                            .postgres_table(&database, name, alias, connection, system)
                            .await?;
                        let mut relations = vec![first];
                        for join in &input.joins {
                            let (_, left_outer) = join_on(join)?;
                            let (name, alias) = table_factor(&join.relation)?;
                            let mut relation = self
                                .postgres_table(&database, name, alias, connection, system)
                                .await?;
                            if left_outer {
                                for column in &mut relation.columns {
                                    column.nullable = true;
                                }
                            }
                            if relations
                                .iter()
                                .any(|existing| existing.name == relation.name)
                            {
                                return Err(Error::Invalid(format!(
                                    "duplicate relation name {}",
                                    relation.name.join(".")
                                )));
                            }
                            relations.push(relation);
                        }
                        if relations.len() > 1
                            && relations
                                .iter()
                                .any(|relation| CatalogRelation::from_binding(relation).is_none())
                        {
                            return Err(Error::NotSupport(
                                "PostgreSQL joins involving native tables".into(),
                            ));
                        }
                        Ok(relations)
                    }
                    _ => Err(Error::NotSupport("PostgreSQL join description".into())),
                }
            }
            _ => match super::write::write_target(statement)? {
                Some((name, alias)) => Ok(vec![
                    self.postgres_table(&database, name, alias, connection, system)
                        .await?,
                ]),
                None => Ok(Vec::new()),
            },
        }
    }

    async fn postgres_table(
        self: &Arc<Self>,
        database: &str,
        name: &ast::ObjectName,
        alias: Option<&ast::TableAlias>,
        connection: Option<&ConnectionInfo>,
        system: bool,
    ) -> Result<Relation> {
        let (table, schemas) = relation_search(name, database, connection)?;
        for schema in schemas {
            if let Some(catalog) = CatalogRelation::lookup(&schema, &table) {
                return apply_alias(catalog.binding(database), alias);
            }
            if schema == "public" {
                match self.postgres_physical_table(database, &table, system).await {
                    Ok(binding) => return apply_alias(binding, alias),
                    Err(Error::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Err(Error::NotFound(format!("relation {name}")))
    }

    async fn postgres_physical_table(
        self: &Arc<Self>,
        database: &str,
        table: &str,
        system: bool,
    ) -> Result<Relation> {
        let engine = Arc::clone(self);
        let key = format!("{database}.{table}");
        // A cache miss loads catalog metadata through synchronous RocksDB.
        let (meta, oid) = scheduler()
            .spawn_blocking(move || {
                let meta = engine.table_meta(&key)?;
                let oid = system
                    .then(|| super::locator::relation_oid(&engine, &key, &meta))
                    .transpose()?;
                Ok::<_, Error>((meta, oid))
            })
            .await?;
        let mut columns = meta
            .columns
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let declared = meta
                    .types
                    .get(index)
                    .map(String::as_str)
                    .unwrap_or("VARCHAR");
                let nullable = !meta.not_nulls.get(index).copied().unwrap_or(false);
                describe_declared_column(name, declared, nullable)
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(oid) = oid {
            super::locator::add_system_columns(&mut columns, oid);
        }
        Ok(Relation {
            name: vec![database.to_owned(), "public".to_owned(), table.to_owned()],
            columns,
            scope_depth: 0,
        })
    }
}

pub(super) fn relation_search(
    name: &ast::ObjectName,
    database: &str,
    connection: Option<&ConnectionInfo>,
) -> Result<(String, Vec<String>)> {
    let parts = relation_name(name)?;
    match parts.as_slice() {
        [table] => Ok((table.clone(), super::functions::search_schemas(connection))),
        [schema, table] => Ok((table.clone(), vec![schema.clone()])),
        [db, schema, table] if db == database => Ok((table.clone(), vec![schema.clone()])),
        _ => Err(Error::NotFound(format!("relation {name}"))),
    }
}

pub(super) fn table_factor(
    factor: &ast::TableFactor,
) -> Result<(&ast::ObjectName, Option<&ast::TableAlias>)> {
    match factor {
        ast::TableFactor::Table {
            name,
            alias,
            args: None,
            sample: None,
            version: None,
            ..
        } => Ok((name, alias.as_ref())),
        _ => Err(Error::NotSupport(
            "PostgreSQL derived or sampled relation".into(),
        )),
    }
}

pub(super) fn apply_alias(
    mut relation: Relation,
    alias: Option<&ast::TableAlias>,
) -> Result<Relation> {
    if let Some(alias) = alias {
        if alias.columns.len()
            > relation
                .columns
                .iter()
                .filter(|column| !column.is_system_column())
                .count()
        {
            return Err(Error::Invalid(format!(
                "too many column aliases for {}",
                alias.name
            )));
        }
        for (column, alias) in relation
            .columns
            .iter_mut()
            .filter(|column| !column.is_system_column())
            .zip(&alias.columns)
        {
            column.name = identifier(&alias.name);
        }
        relation.name = vec![identifier(&alias.name)];
    }
    Ok(relation)
}

pub(super) fn physical_table_name(
    database: &str,
    name: &ast::ObjectName,
    public_visible: bool,
) -> Result<String> {
    let parts = relation_name(name)?;
    let table = match parts.as_slice() {
        [table] if public_visible => table,
        [schema, table] if schema == "public" => table,
        [db, schema, table] if db == database && schema == "public" => table,
        _ => return Err(Error::NotFound(format!("relation {name}"))),
    };
    Ok(table.clone())
}

pub(super) fn describe_statement(
    statement: &ast::Statement,
    relations: &[Relation],
    parameters: &[Type],
) -> Result<Option<Vec<ResultColumn>>> {
    if matches!(
        super::session_command(statement),
        Ok(Some(super::SessionCommand::ShowSearchPath))
    ) {
        return Ok(Some(vec![ResultColumn::expression(
            "search_path",
            Type::Text,
            false,
        )]));
    }
    let ast::Statement::Query(query) = statement else {
        return Ok(None);
    };
    let ast::SetExpr::Select(select) = query.body.as_ref() else {
        return Err(Error::NotSupport(
            "PostgreSQL set operation description".into(),
        ));
    };
    let budget = RefCell::new(Materialization::new(EXECUTION_BYTES));
    let scalars = Scalars {
        relations,
        row: None,
        parameter_types: parameters,
        parameters: &[],
        database: "",
        connection: None,
        catalog: None,
        materialization: &budget,
    };
    describe_projection_with(&select.projection, relations, |expr| {
        scalars.describe_checked(expr).map_err(Into::into)
    })
    .map(Some)
}

pub(super) fn describe_declared_column(
    name: String,
    declaration: &str,
    nullable: bool,
) -> Result<ResultColumn> {
    let data_type = crate::wal_bridge::data_type_of_text(declaration)
        .ok_or_else(|| Error::NotSupport(format!("PostgreSQL representation of {declaration}")))?;
    use LogicalType as Native;
    let pg_type = match data_type.logical_type {
        Native::Boolean => Type::Bool,
        Native::TinyInt | Native::SmallInt => Type::Int2,
        Native::Integer => Type::Int4,
        Native::BigInt => Type::Int8,
        Native::HugeInt | Native::Decimal => Type::Numeric,
        Native::Float | Native::Float16 | Native::BFloat16 => Type::Float4,
        Native::Double => Type::Float8,
        Native::Varchar => Type::Varchar,
        Native::Date => Type::Date,
        Native::Time => Type::Time,
        Native::DateTime | Native::Timestamp => Type::Timestamp,
        Native::Array
        | Native::Embedding
        | Native::Tensor
        | Native::TensorArray
        | Native::MultiVector
        | Native::Sparse
        | Native::Json
        | Native::Mixed => Type::Text,
        _ => {
            return Err(Error::NotSupport(format!(
                "PostgreSQL representation of {declaration}"
            )))
        }
    };
    let mut column = ResultColumn::expression(name, pg_type, nullable);
    // The native catalog persists variable-length strings as unconstrained
    // VARCHAR, even when native DDL supplies a length.
    if let TypeInfo::Decimal { precision, scale } = data_type.type_info {
        let modifier = (precision << 16) | (scale & 0x7ff);
        column.type_modifier = i32::try_from(modifier)
            .ok()
            .and_then(|modifier| modifier.checked_add(4))
            .ok_or_else(|| Error::Invalid(format!("invalid numeric declaration {declaration}")))?;
    }
    Ok(column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn descriptions_use_declared_types_for_empty_and_null_results() {
        let scratch =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        let directory = tempfile::Builder::new()
            .prefix("describe-")
            .tempdir_in(scratch)
            .unwrap();
        let engine = Arc::new(
            Engine::open_async(directory.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE empty (id SMALLINT NOT NULL, amount FLOAT, recorded DATE, description VARCHAR(20));").await.unwrap();
        let session = engine.open_session("default_db");
        let statement = parser::postgres::parse("SELECT id AS \"Identifier\", amount, recorded, description, description::varchar(20) AS limited, NULL::bigint AS n, 1 + 2 AS total FROM public.empty").unwrap().pop().unwrap();
        let columns = engine
            .describe_postgres(session, &statement, &[])
            .await
            .unwrap()
            .unwrap();
        let actual: Vec<_> = columns
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.data_type.oid(),
                    c.type_modifier,
                    c.nullable,
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                ("Identifier", 21, -1, false),
                ("amount", 700, -1, true),
                ("recorded", 1082, -1, true),
                ("description", 1043, -1, true),
                ("limited", 1043, 24, true),
                ("n", 20, -1, true),
                ("total", 23, -1, false),
            ]
        );
        let update = parser::postgres::parse("INSERT INTO empty (id) VALUES (1)")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            engine
                .describe_postgres(session, &update, &[])
                .await
                .unwrap(),
            None
        );
        let result = engine.execute("SELECT id FROM empty").await.unwrap();
        let [crate::QueryResult::Rows { rows, .. }] = result.as_slice() else {
            panic!("expected rows");
        };
        assert!(rows.is_empty(), "describing an INSERT must not execute it");
        engine
            .execute("INSERT INTO empty (id) VALUES (3)")
            .await
            .unwrap();
        let populated = engine
            .describe_postgres(session, &statement, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            populated, columns,
            "NULL values have no effect on the declared schema"
        );

        let read = engine
            .prepare_postgres(
                session,
                "SELECT $1::bigint AS n FROM empty WHERE id = $2".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(read.parameters, [Type::Int8, Type::Int2]);
        assert_eq!(read.columns.unwrap()[0].name, "n");

        let inferred = engine
            .prepare_postgres(
                session,
                "SELECT $1 = $2 WHERE ($3)".to_owned(),
                &[23, 0, 0],
                None,
            )
            .await
            .unwrap();
        assert_eq!(inferred.parameters, [Type::Int4, Type::Int4, Type::Bool]);
        let privilege = engine
            .prepare_postgres(
                session,
                "SELECT has_schema_privilege($1, 'USAGE')".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(privilege.parameters, [Type::Text]);
        let granted = engine
            .execute_postgres(
                session,
                &privilege,
                &[expression::Value::Str("public".into())],
                None,
            )
            .await
            .unwrap();
        assert_eq!(granted.rows_text(), [["true"]]);
        let invalid = engine
            .prepare_postgres(session, "SELECT $1 IS NULL".to_owned(), &[], None)
            .await
            .unwrap_err();
        assert!(matches!(invalid, Error::SqlState { code: "42P18", .. }));
        let invalid = engine
            .prepare_postgres(session, "SELECT COALESCE(1, 'bad')".to_owned(), &[], None)
            .await
            .unwrap_err();
        assert!(matches!(invalid, Error::SqlState { code: "22P02", .. }));
        let scalar = engine
            .prepare_postgres(session, "SELECT (SELECT 1) AS value".to_owned(), &[], None)
            .await
            .unwrap();
        let columns = scalar.columns.as_deref().unwrap();
        assert_eq!(columns[0].data_type, Type::Int4);
        assert!(columns[0].nullable);
        let rows = engine
            .execute_postgres(session, &scalar, &[], None)
            .await
            .unwrap();
        assert_eq!(rows.rows_text(), [["1"]]);
        let peer = engine
            .prepare_postgres(session, "SELECT $1 = (SELECT 1)".to_owned(), &[], None)
            .await
            .unwrap();
        assert_eq!(peer.parameters, [Type::Int4]);
        let unsupported = engine
            .prepare_postgres(
                session,
                "SELECT (SELECT 1) FROM empty".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(unsupported, Error::NotSupport(_)));
        let typed = engine
            .prepare_postgres(session, "SELECT 1.0 = '1'::text".to_owned(), &[], None)
            .await
            .unwrap_err();
        assert!(matches!(typed, Error::SqlState { code: "42883", .. }));
        let comparisons = engine.prepare_postgres(session, "SELECT (1e39::numeric + 0::float4) = 1e39::float8, 1.0 IN ('1'), CASE 1.0 WHEN '1' THEN 1 ELSE 0 END".to_owned(), &[], None).await.unwrap();
        let result = engine
            .execute_postgres(session, &comparisons, &[], None)
            .await
            .unwrap();
        assert_eq!(result.rows_text(), [["true", "true", "1"]]);
        let underflow = engine
            .prepare_postgres(
                session,
                "SELECT 1e-1000::numeric = 0::float8".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap();
        let error = engine
            .execute_postgres(session, &underflow, &[], None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "22003");
        for sql in [
            "SELECT 1.0 IN ('1', 'bad')",
            "SELECT CASE 1.0 WHEN '1' THEN 1 WHEN 'bad' THEN 0 END",
        ] {
            let error = engine
                .prepare_postgres(session, sql.to_owned(), &[], None)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::SqlState { code: "22P02", .. }));
        }
        let case = engine
            .prepare_postgres(
                session,
                "SELECT CASE '1' WHEN 1.0 THEN 1 ELSE 0 END".to_owned(),
                &[],
                None,
            )
            .await;
        let error = match case {
            Ok(case) => engine
                .execute_postgres(session, &case, &[], None)
                .await
                .unwrap_err(),
            Err(error) => error.into(),
        };
        assert_eq!(error.code, "42883");
        let cast = engine
            .prepare_postgres(
                session,
                "SELECT 1.0000000596046448::float4".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap();
        let crate::QueryResult::Rows { rows, .. } = engine
            .execute_postgres(session, &cast, &[], None)
            .await
            .unwrap()
        else {
            panic!("expected Float4 row");
        };
        assert!(
            matches!(rows.data[0].value_at(0), expression::Value::Float(value) if (value as f32).to_bits() == 0x3f80_0001)
        );

        let write = engine
            .prepare_postgres(
                session,
                "INSERT INTO empty (id, description) VALUES ($1, $2)".to_owned(),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(write.parameters, [Type::Int2, Type::Varchar]);
        assert_eq!(write.columns, None);
        let values = super::super::decode_parameters(
            &write.parameters,
            &[],
            &[Some(b"4"), Some(b"a'; SELECT 1; --")],
        )
        .unwrap();
        assert_eq!(
            values,
            [
                expression::Value::Int(4),
                expression::Value::Str("a'; SELECT 1; --".to_owned())
            ]
        );
        assert!(engine
            .prepare_postgres(session, "SELECT 1; SELECT 2".to_owned(), &[], None)
            .await
            .is_err());
        engine.close_session(session);
    }
}
