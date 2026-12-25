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

//! PostgreSQL v3 wire front end on the engine's runtime.

mod budget;
mod cancel;
mod codec;
mod connection;
mod extended;
mod session;
mod types;

use std::net::TcpListener;
use std::sync::Arc;

use executor::pg_compat::{ResultColumn, Type};
use executor::{Engine, QueryResult};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{Error, Result};
use budget::InstanceBudget;
use cancel::Backends;
use codec::{cstr, error_frame, typed};
use session::{Execution, QueryError, Session, SimpleResult};

use types::{data_row_frame, row_description_frame};

fn be_i32(v: i32) -> [u8; 4] {
    v.to_be_bytes()
}

/// `AuthenticationOk`.
fn authentication_frame() -> Vec<u8> {
    typed(b'R', &be_i32(0))
}

/// `ParameterStatus`.
fn parameter_frame(key: &str, value: &str) -> Vec<u8> {
    typed(b'S', &cstr(&[key, value]))
}

/// `BackendKeyData`.
fn backend_key_frame(process_id: i32, secret_key: i32) -> Vec<u8> {
    let mut key = Vec::new();
    key.extend_from_slice(&be_i32(process_id));
    key.extend_from_slice(&be_i32(secret_key));
    typed(b'K', &key)
}

/// `ReadyForQuery` in the idle transaction state.
fn ready_frame() -> Vec<u8> {
    typed(b'Z', b"I")
}

/// `CommandComplete`.
fn command_complete_frame(tag: &str) -> Vec<u8> {
    typed(b'C', &cstr(&[tag]))
}

async fn simple_query_response_async(
    session: &Session,
    sql: &str,
    writer: &mut (impl AsyncWrite + Unpin),
) -> std::io::Result<()> {
    session
        .requests
        .run(false, async {
            let result = executor::panic_guard::guard_async(session.execute(sql))
                .await
                .unwrap_or_else(|payload| Err(executor::panic_guard::to_error(payload).into()));
            write_simple_query(result, writer).await
        })
        .await
}

async fn write_simple_query(
    result: std::result::Result<Vec<SimpleResult>, QueryError>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> std::io::Result<()> {
    match result {
        Ok(results) => {
            if results.is_empty() {
                writer.write_all(&typed(b'I', b"")).await?;
            }
            'results: for SimpleResult {
                result,
                description,
                resident: _resident,
            } in results
            {
                let result = match result {
                    Execution::Native(result) => result,
                    Execution::Command(tag) => {
                        writer.write_all(&command_complete_frame(tag)).await?;
                        continue;
                    }
                };
                let tag = match result {
                    QueryResult::Rows {
                        mut columns, rows, ..
                    } => {
                        // Several legacy SHOW results carry anonymous columns.
                        // The batch retains the column buffers even when names
                        // were omitted from the native response.
                        for index in columns.len()..rows.data.len() {
                            columns.push(format!("c{index}"));
                        }
                        if columns.len() > i16::MAX as usize {
                            writer
                                .write_all(&error_frame(
                                    "ERROR",
                                    "54000",
                                    "too many PostgreSQL result columns",
                                ))
                                .await?;
                            break;
                        }
                        let description = description
                            .filter(|description| description.len() == columns.len())
                            .unwrap_or_else(|| {
                                columns
                                    .into_iter()
                                    .map(|name| ResultColumn::expression(name, Type::Text, true))
                                    .collect()
                            });
                        match row_description_frame(&description, &[]) {
                            Ok(frame) => writer.write_all(&frame).await?,
                            Err(error) => {
                                writer
                                    .write_all(&error_frame("ERROR", error.code, &error.message))
                                    .await?;
                                break;
                            }
                        }
                        for row in 0..rows.len() {
                            if let Err(error) = executor::pg_compat::check_cancellation() {
                                let error = QueryError::from(error);
                                writer
                                    .write_all(&error_frame("ERROR", error.code, &error.message))
                                    .await?;
                                break 'results;
                            }
                            match data_row_frame(&rows, row, &description, &[]) {
                                Ok(data) => writer.write_all(&data).await?,
                                Err(error) => {
                                    writer
                                        .write_all(&error_frame(
                                            "ERROR",
                                            error.code,
                                            &error.message,
                                        ))
                                        .await?;
                                    break 'results;
                                }
                            }
                        }
                        format!("SELECT {}", rows.len())
                    }
                    QueryResult::Inserted { count } => format!("INSERT 0 {count}"),
                    QueryResult::Deleted { count } => format!("DELETE {count}"),
                    QueryResult::Updated { count } => format!("UPDATE {count}"),
                    QueryResult::CreatedTable { .. } => "CREATE TABLE".to_owned(),
                    QueryResult::CreatedDatabase { .. } => "CREATE DATABASE".to_owned(),
                    QueryResult::DroppedDatabase { .. } => "DROP DATABASE".to_owned(),
                    QueryResult::CreatedIndex { .. } => "CREATE INDEX".to_owned(),
                    QueryResult::DroppedTable { .. } => "DROP TABLE".to_owned(),
                    QueryResult::DroppedIndex { .. } => "DROP INDEX".to_owned(),
                };
                writer.write_all(&command_complete_frame(&tag)).await?;
            }
        }
        Err(error) => {
            writer
                .write_all(&error_frame("ERROR", error.code, &error.message))
                .await?;
        }
    }
    writer.write_all(&ready_frame()).await?;
    writer.flush().await
}

/// Bytes for the startup handshake (`AuthenticationOk`, the parameters, the
/// backend key and `ReadyForQuery`).
fn startup_response(backend_id: i32, secret: i32, user: &str, application: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&authentication_frame());
    out.extend_from_slice(&parameter_frame(
        "server_version",
        executor::pg_compat::SERVER_VERSION,
    ));
    out.extend_from_slice(&parameter_frame("client_encoding", "UTF8"));
    out.extend_from_slice(&parameter_frame("server_encoding", "UTF8"));
    out.extend_from_slice(&parameter_frame("DateStyle", "ISO, MDY"));
    out.extend_from_slice(&parameter_frame("TimeZone", "UTC"));
    out.extend_from_slice(&parameter_frame("integer_datetimes", "on"));
    out.extend_from_slice(&parameter_frame("standard_conforming_strings", "on"));
    out.extend_from_slice(&parameter_frame("session_authorization", user));
    out.extend_from_slice(&parameter_frame("application_name", application));
    out.extend_from_slice(&backend_key_frame(backend_id, secret));
    out.extend_from_slice(&ready_frame());
    out
}

/// Accepts PostgreSQL connections and hands each one to an async handler.
pub struct PgServer {
    listener: TcpListener,
    engine: Arc<Engine>,
    budget: InstanceBudget,
    backends: Backends,
    autocommit_writes: bool,
}

impl PgServer {
    pub fn bind(addr: &str, engine: Arc<Engine>) -> Result<Self> {
        let listener = TcpListener::bind(addr).map_err(|e| Error::io(addr, e))?;
        Ok(Self {
            listener,
            engine,
            budget: InstanceBudget::default(),
            backends: Backends::default(),
            autocommit_writes: false,
        })
    }

    /// Enables the single-statement autocommit contract on this listener.
    pub fn with_autocommit_writes(mut self, enabled: bool) -> Self {
        self.autocommit_writes = enabled;
        self
    }

    pub fn local_addr(&self) -> Result<String> {
        Ok(self
            .listener
            .local_addr()
            .map_err(|e| Error::io("<addr>", e))?
            .to_string())
    }

    /// Serves PG on the **caller's** runtime.
    ///
    /// One task per connection, exactly like the Thrift front end: an idle
    /// client costs a future, not a thread. The statement itself runs on the
    /// engine's scheduler, so a long query never pins a reactor worker.
    pub async fn serve(self) {
        self.listener
            .set_nonblocking(true)
            .expect("set the pg listener non-blocking");
        let listener =
            tokio::net::TcpListener::from_std(self.listener).expect("adopt the pg listener");
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            let engine = Arc::clone(&self.engine);
            let budget = self.budget.connection();
            let backends = self.backends.clone();
            let autocommit_writes = self.autocommit_writes;
            // Per connection, on the engine's runtime (see the HTTP front end).
            executor::scheduler().spawn_task(async move {
                let _ =
                    connection::serve(stream, engine, budget, backends, autocommit_writes).await;
            });
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "pg_tests_ut.rs"]
mod tests;
