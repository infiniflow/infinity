// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

pub(super) use executor::pg_compat::QueryError;
use executor::pg_compat::{
    is_autocommit_write, require_read_only as require_postgres_read_only, session_command,
    ConnectionInfo, PreparedStatement, ResultColumn, SessionCommand,
};
use executor::{Engine, QueryResult, Value};
use parser::postgres::ast;
use parser::Statement;

use super::budget::{Charge, ResidentBudget};
use super::cancel::Requests;

pub(super) struct SimpleResult {
    pub(super) result: Execution,
    pub(super) description: Option<Vec<ResultColumn>>,
    pub(super) resident: Option<Charge>,
}

pub(super) enum Execution {
    Native(QueryResult),
    Command(&'static str),
}

pub(super) struct Session {
    engine: Arc<Engine>,
    pub(super) id: i64,
    pub(super) connection: Option<ConnectionInfo>,
    pub(super) budget: ResidentBudget,
    pub(super) requests: Requests,
}

impl Session {
    pub(super) async fn open(
        engine: Arc<Engine>,
        database: String,
        budget: ResidentBudget,
    ) -> common::Result<Option<Self>> {
        let id = engine.open_session_on_database(database).await?;
        Ok(id.map(|id| Self {
            engine,
            id,
            connection: None,
            budget,
            requests: Requests::default(),
        }))
    }

    pub(super) async fn execute(&self, sql: &str) -> Result<Vec<SimpleResult>, QueryError> {
        let text = sql.to_owned();
        let (text, postgres) = executor::scheduler()
            .spawn_blocking(move || {
                let postgres = parser::postgres::parse(&text);
                (text, postgres)
            })
            .await;
        if let Ok(postgres) = postgres {
            if self.allows_writes() && postgres.iter().any(is_autocommit_write) {
                return self.execute_postgres_write(&text, postgres).await;
            }
            if let Some(results) = self.execute_postgres_read_only(postgres).await? {
                return Ok(results);
            }
        }
        // Legacy SHOW and Infinity SEARCH keep their native grammar and read-only check.
        self.requests.mark_read_only();
        let statements = executor::scheduler()
            .spawn_blocking(move || parser::parse(&text))
            .await
            .map_err(|error| QueryError::new("42601", error.to_string()))?;
        self.execute_checked(statements, sql)
            .await?
            .into_iter()
            .map(|result| self.simple_result(Execution::Native(result), None))
            .collect()
    }

    async fn execute_postgres_write(
        &self,
        text: &str,
        postgres: Vec<ast::Statement>,
    ) -> Result<Vec<SimpleResult>, QueryError> {
        let [statement] = <[ast::Statement; 1]>::try_from(postgres).map_err(|_| {
            QueryError::new(
                "0A000",
                "PostgreSQL writes require a single-statement request",
            )
        })?;
        let plan = self
            .engine
            .bind_postgres(
                self.id,
                text.to_owned(),
                Some(statement),
                &[],
                self.connection.as_ref(),
            )
            .await?;
        let result = self.execute_write(&plan, &[]).await?;
        Ok(vec![self.simple_result(Execution::Native(result), None)?])
    }

    async fn execute_postgres_read_only(
        &self,
        postgres: Vec<ast::Statement>,
    ) -> Result<Option<Vec<SimpleResult>>, QueryError> {
        let mut postgres_executable = true;
        for statement in &postgres {
            require_postgres_read_only(statement)?;
            postgres_executable &= matches!(statement, ast::Statement::Query(_))
                || session_command(statement)?.is_some();
        }
        if !postgres_executable {
            return Ok(None);
        }
        self.requests.mark_read_only();
        let mut results = Vec::with_capacity(postgres.len());
        for statement in postgres {
            executor::pg_compat::check_cancellation()?;
            let plan = self
                .engine
                .bind_postgres(
                    self.id,
                    String::new(),
                    Some(statement),
                    &[],
                    self.connection.as_ref(),
                )
                .await?;
            let result = self.execute_prepared(&plan, &[]).await?;
            results.push(self.simple_result(result, plan.columns)?);
        }
        Ok(Some(results))
    }

    fn simple_result(
        &self,
        result: Execution,
        description: Option<Vec<ResultColumn>>,
    ) -> Result<SimpleResult, QueryError> {
        let resident = match &result {
            Execution::Native(QueryResult::Rows { rows, .. }) => {
                Some(self.budget.hold(rows.allocated_bytes())?)
            }
            _ => None,
        };
        Ok(SimpleResult {
            result,
            description,
            resident,
        })
    }

    pub(super) async fn prepare(
        &self,
        sql: String,
        oids: &[u32],
    ) -> Result<PreparedStatement, QueryError> {
        Ok(self
            .engine
            .prepare_postgres(self.id, sql, oids, self.connection.as_ref())
            .await?)
    }

    pub(super) async fn execute_prepared(
        &self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<Execution, QueryError> {
        executor::pg_compat::check_cancellation()?;
        if let Some(statement) = prepared.statement.as_deref() {
            if let Some(command) = session_command(statement)? {
                let info = self
                    .connection
                    .as_ref()
                    .ok_or_else(|| QueryError::new("08003", "no active PG connection"))?;
                return Ok(match command {
                    SessionCommand::SetSearchPath(path) => {
                        info.set_search_path(path);
                        Execution::Command("SET")
                    }
                    SessionCommand::ResetSearchPath => {
                        info.reset_search_path();
                        Execution::Command("RESET")
                    }
                    SessionCommand::ShowSearchPath => Execution::Native(QueryResult::values(
                        vec!["search_path".to_owned()],
                        vec![vec![Value::Str(info.show_search_path())]],
                    )),
                });
            }
        }
        self.engine
            .execute_postgres(self.id, prepared, values, self.connection.as_ref())
            .await
            .map(Execution::Native)
    }

    pub(super) fn allows_writes(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(ConnectionInfo::allows_writes)
    }

    pub(super) async fn execute_write(
        &self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult, QueryError> {
        self.engine
            .execute_postgres_write(self.id, prepared, values, self.connection.as_ref())
            .await
    }

    // PG entry points share this boundary. Check the entire batch before the
    // executor can change any persistent or session state.
    pub(super) async fn execute_checked(
        &self,
        statements: Vec<Statement>,
        sql: &str,
    ) -> Result<Vec<QueryResult>, QueryError> {
        for statement in &statements {
            require_read_only(statement)?;
        }
        self.engine
            .execute_postgres_native_reads(self.id, statements, sql)
            .await
            .map_err(QueryError::from)
    }
}

fn require_read_only(statement: &Statement) -> Result<(), QueryError> {
    match statement {
        Statement::Select { .. }
        | Statement::Show { .. }
        | Statement::ShowTable { .. }
        | Statement::ShowTableColumns { .. }
        | Statement::ShowTableIndex { .. }
        | Statement::ShowVariable { .. }
        | Statement::Describe { .. } => Ok(()),
        Statement::Explain { inner, .. } => require_read_only(inner),
        Statement::Use { .. } | Statement::Utility { .. } => Err(QueryError {
            code: "0A000",
            message: "session command is not supported on the PG listener".into(),
        }),
        _ => Err(QueryError {
            code: "25006",
            message: "cannot execute a write command on the read-only PG listener".into(),
        }),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.engine.close_session(self.id);
    }
}
