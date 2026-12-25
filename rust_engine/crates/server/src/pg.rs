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
mod tests {
    use super::*;
    use std::path::Path;

    use codec::read_message;

    fn test_dir() -> tempfile::TempDir {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        tempfile::Builder::new()
            .prefix("server-test-")
            .tempdir_in(scratch)
            .unwrap()
    }

    fn startup_message(params: &[&str]) -> Vec<u8> {
        let mut body = cstr(params);
        body.push(0);
        let mut message = be_i32((8 + body.len()) as i32).to_vec();
        message.extend_from_slice(&be_i32(196608));
        message.extend_from_slice(&body);
        message
    }

    /// A panicking statement answers with an `E` frame, and the next query on
    /// the same engine still answers: the connection is not dropped and nothing
    /// exits the process.
    #[tokio::test]
    async fn a_panicking_query_answers_with_an_error_frame() {
        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );

        let session = Session::open(
            engine.clone(),
            "default_db".to_owned(),
            InstanceBudget::default().connection(),
        )
        .await
        .unwrap()
        .unwrap();
        engine.arm_injected_panic();
        let mut failed = Vec::new();
        simple_query_response_async(&session, "SELECT 1;", &mut failed)
            .await
            .unwrap();
        assert_eq!(failed[0], b'E', "an error frame, not a dropped connection");
        let text = String::from_utf8_lossy(&failed);
        assert!(text.contains("injected panic"), "{text}");

        let mut ok = Vec::new();
        simple_query_response_async(&session, "SELECT 1;", &mut ok)
            .await
            .unwrap();
        assert_eq!(ok[0], b'T', "the next query gets its row description");
    }

    #[tokio::test]
    async fn pg_simple_query_over_socket() {
        use std::time::Duration;
        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (42);").await.unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(&startup_message(&[
                "user",
                "postgres",
                "database",
                "default_db",
            ]))
            .await
            .unwrap();

        // simple query
        stream
            .write_all(&typed(b'Q', b"SELECT * FROM t;\0"))
            .await
            .unwrap();

        // Startup and the query each end with a ReadyForQuery frame.
        let resp = tokio::time::timeout(Duration::from_secs(5), async {
            let mut resp = Vec::new();
            for _ in 0..2 {
                loop {
                    let (kind, body) = read_message(&mut stream)
                        .await
                        .unwrap()
                        .expect("connection closed before ReadyForQuery");
                    resp.extend(body);
                    if kind == b'Z' {
                        break;
                    }
                }
            }
            resp
        })
        .await
        .expect("timed out waiting for ReadyForQuery");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("42"), "response: {text:?}");
        assert!(text.contains("SELECT 1"), "response: {text:?}");

        for sql in [
            "INSERT INTO t VALUES (99)",
            "SELECT 1; INSERT INTO t VALUES (99)",
            "EXPLAIN ANALYZE INSERT INTO t VALUES (99)",
            "SELECT id INTO other FROM t",
            "WITH changed AS (DELETE FROM t RETURNING id) SELECT id FROM changed",
            "SELECT id FROM t FOR UPDATE",
        ] {
            stream.write_all(&typed(b'Q', &cstr(&[sql]))).await.unwrap();
            let (kind, error) =
                tokio::time::timeout(Duration::from_secs(5), read_message(&mut stream))
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            assert_eq!(kind, b'E');
            assert!(
                String::from_utf8_lossy(&error).contains("C25006\0"),
                "{sql}: {error:?}"
            );
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
        }
        let native = engine.execute("SELECT id FROM t").await.unwrap();
        let [QueryResult::Rows { rows, .. }] = native.as_slice() else {
            panic!("expected data rows");
        };
        assert_eq!(rows.len(), 1);

        stream
            .write_all(&typed(b'Q', b"SELECT NULL; SELECT 'null';\0"))
            .await
            .unwrap();
        let mut actual = Vec::new();
        let mut tags = Vec::new();
        loop {
            let (kind, body) = read_message(&mut stream).await.unwrap().unwrap();
            match kind {
                b'D' => actual.push(body),
                b'C' => tags.push(body),
                b'Z' => break,
                _ => {}
            }
        }
        assert_eq!(
            actual,
            [
                b"\0\x01\xff\xff\xff\xff".to_vec(),
                b"\0\x01\0\0\0\x04null".to_vec()
            ]
        );
        assert_eq!(tags, [b"SELECT 1\0".to_vec(), b"SELECT 1\0".to_vec()]);

        stream
            .write_all(&typed(b'Q', b"SELECT id AS sample FROM t WHERE id = 0\0"))
            .await
            .unwrap();
        let (kind, description) =
            tokio::time::timeout(Duration::from_secs(5), read_message(&mut stream))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert_eq!(kind, b'T');
        assert_eq!(&description[..9], b"\0\x01sample\0");
        assert_eq!(
            u32::from_be_bytes(description[15..19].try_into().unwrap()),
            23
        );
        assert_eq!(
            read_message(&mut stream).await.unwrap(),
            Some((b'C', b"SELECT 0\0".to_vec()))
        );
        assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

        // End the session the way a client does. The connection task runs on
        // the process-wide scheduler, so it outlives this test's runtime; if it
        // is still holding the `Arc<Engine>` when the process tears down, its
        // drop closes RocksDB after RocksDB's own statics are destroyed and
        // `pthread_mutex_lock` aborts with "pthread lock: Invalid argument"
        // (seen as a SIGABRT after "test result: ok"). A `Terminate` makes
        // `connection::serve` return and release the engine here.
        stream.write_all(&typed(b'X', b"")).await.unwrap();
        let mut rest = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut rest))
            .await
            .expect("server did not close the session after Terminate")
            .unwrap();
        assert_eq!(n, 0, "unexpected bytes after Terminate: {:?}", &rest[..n]);
    }

    #[tokio::test]
    async fn pg_discards_failed_extended_cycles_until_sync() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
                .await
                .unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), b'N');
            let startup = startup_message(&["user", "postgres"]);
            stream.write_all(&startup[..3]).await.unwrap();
            stream.write_all(&startup[3..]).await.unwrap();
            while read_message(&mut stream).await.unwrap().unwrap().0 != b'Z' {}

            let mut pipeline = typed(b'P', b"statement\0SELECT 1\0");
            pipeline.extend(typed(b'Q', b"SELECT 2\0"));
            pipeline.extend(typed(b'H', b""));
            pipeline.extend(typed(b'S', b""));
            pipeline.extend(typed(b'Q', b"SELECT 3\0"));
            stream.write_all(&pipeline).await.unwrap();

            let (kind, body) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(String::from_utf8_lossy(&body).contains("C08P01\0"));
            assert_eq!(
                read_message(&mut stream).await.unwrap(),
                Some((b'Z', b"I".to_vec()))
            );
            for kind in *b"TDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for protocol recovery");
    }

    #[tokio::test]
    async fn pg_pipeline_binds_describes_and_resumes_a_binary_portal() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE items (id INT, note VARCHAR); INSERT INTO items VALUES (1, 'first'), (2, NULL)").await.unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;

            let value = b"a'; SELECT 42; --";
            let mut bind = b"rows\0items\0\0\0\0\x01".to_vec();
            bind.extend_from_slice(&(value.len() as i32).to_be_bytes());
            bind.extend_from_slice(value);
            bind.extend_from_slice(b"\0\x01\0\x01"); // every result column in binary
            let mut pipeline = typed(
                b'P',
                b"items\0SELECT id, note, $1::text AS marker FROM public.items ORDER BY id\0\0\0",
            );
            pipeline.extend(typed(b'D', b"Sitems\0"));
            pipeline.extend(typed(b'B', &bind));
            pipeline.extend(typed(b'D', b"Prows\0"));
            pipeline.extend(typed(b'E', b"rows\0\0\0\0\x01"));
            pipeline.extend(typed(b'H', b""));
            stream.write_all(&pipeline).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'1');
            assert_eq!(
                read_message(&mut stream).await.unwrap(),
                Some((b't', b"\0\x01\0\0\0\x19".to_vec()))
            );
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'2');
            let (kind, description) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'T');
            assert_eq!(&description[21..23], b"\0\x01");
            let (kind, first) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'D');
            assert!(first.ends_with(value));
            assert_eq!(&first[..10], b"\0\x03\0\0\0\x04\0\0\0\x01");
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b's');
            let held = budget.used();
            assert!(held > 0);

            bind[..4].copy_from_slice(b"more");
            let mut other = typed(b'B', &bind);
            other.extend(typed(b'E', b"more\0\0\0\0\x01"));
            stream.write_all(&other).await.unwrap();
            for kind in *b"2Ds" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
            }
            assert!(budget.used() > held);
            stream.write_all(&typed(b'C', b"Pmore\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'3');
            assert_eq!(budget.used(), held);

            let mut resume = typed(b'E', b"rows\0\0\0\0\0");
            resume.extend(typed(b'S', b""));
            stream.write_all(&resume).await.unwrap();
            let (kind, second) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'D');
            assert_eq!(&second[..14], b"\0\x03\0\0\0\x04\0\0\0\x02\xff\xff\xff\xff");
            assert!(second.ends_with(value));
            assert_eq!(
                read_message(&mut stream).await.unwrap(),
                Some((b'C', b"SELECT 1\0".to_vec()))
            );
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            assert_eq!(budget.used(), 0);

            let mut expired = typed(b'E', b"rows\0\0\0\0\0");
            expired.extend(typed(b'S', b""));
            stream.write_all(&expired).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C34000\0"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            let mut write = typed(b'P', b"write\0INSERT INTO items VALUES (3, NULL)\0\0\0");
            write.extend(typed(b'B', b"\0write\0\0\0\0\0\0\0"));
            write.extend(typed(b'E', b"\0\0\0\0\0"));
            write.extend(typed(b'S', b""));
            stream.write_all(&write).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'1');
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'2');
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C25006\0"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            let result = engine.execute("SELECT id FROM items").await.unwrap();
            assert!(matches!(&result[0], QueryResult::Rows { rows, .. } if rows.len() == 2));
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for the binary portal");
    }

    #[tokio::test]
    async fn pg_database_is_selected_per_connection_and_released_on_disconnect() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute(
                "CREATE DATABASE second; CREATE TABLE default_db.same_name (id INT); \
             CREATE TABLE second.same_name (id INT); INSERT INTO default_db.same_name VALUES (11); \
             INSERT INTO second.same_name VALUES (22);",
            )
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut missing = TcpStream::connect(&addr).await.unwrap();
            missing
                .write_all(&startup_message(&[
                    "user", "postgres", "database", "missing",
                ]))
                .await
                .unwrap();
            let (kind, error) = read_message(&mut missing).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(String::from_utf8_lossy(&error).contains("C3D000\0"));
            assert!(read_message(&mut missing).await.unwrap().is_none());

            let mut first = TcpStream::connect(&addr).await.unwrap();
            first
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            let first_id = read_session_id(&mut first).await;
            let mut second = TcpStream::connect(&addr).await.unwrap();
            second
                .write_all(&startup_message(&[
                    "user", "postgres", "database", "second",
                ]))
                .await
                .unwrap();
            let second_id = read_session_id(&mut second).await;
            assert_ne!(first_id, second_id);
            assert_eq!(engine.session_db(first_id).as_deref(), Some("default_db"));
            assert_eq!(engine.session_db(second_id).as_deref(), Some("second"));

            for (select_second, expected) in [(false, b"11"), (true, b"22"), (false, b"11")] {
                let stream = if select_second {
                    &mut second
                } else {
                    &mut first
                };
                stream
                    .write_all(&typed(b'Q', b"SELECT id FROM same_name\0"))
                    .await
                    .unwrap();
                assert_eq!(read_message(stream).await.unwrap().unwrap().0, b'T');
                let (kind, body) = read_message(stream).await.unwrap().unwrap();
                assert_eq!(kind, b'D');
                assert_eq!(&body[6..], expected);
                assert_eq!(read_message(stream).await.unwrap().unwrap().0, b'C');
                assert_eq!(read_message(stream).await.unwrap().unwrap().0, b'Z');
            }

            first.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut first).await.unwrap().is_none());
            drop(second);
            while engine.session_db(first_id).is_some() || engine.session_db(second_id).is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for database selection or disconnect cleanup");
    }

    #[tokio::test]
    async fn pg_bounded_scan_preserves_stored_text_and_recovers_from_large_results() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpSocket, TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE pg_limits (id INT, note VARCHAR, v EMBEDDING(FLOAT, 2)); INSERT INTO pg_limits VALUES (1, 'null', [1,0]), (2, NULL, [1,0])").await.unwrap();
        let text = "a".repeat(180_000);
        for id in 3..55 {
            engine
                .execute(&format!(
                    "INSERT INTO pg_limits VALUES ({id}, '{text}', [1,0])"
                ))
                .await
                .unwrap();
        }
        let outlined_values = (1..=220)
            .map(|id| format!("({id}, [1,2,3,4,5,6,7,8,9,10])"))
            .collect::<Vec<_>>()
            .join(", ");
        engine.execute(&format!("CREATE TABLE pg_outline (id INT, items ARRAY(INT)); INSERT INTO pg_outline VALUES {outlined_values}")).await.unwrap();
        engine.execute("FLUSH DATA").await.unwrap();
        engine
            .execute("CREATE TABLE pg_pending_page (id INT, unselected VARCHAR)")
            .await
            .unwrap();
        for id in 1..55 {
            engine
                .execute(&format!(
                    "INSERT INTO pg_pending_page VALUES ({id}, '{text}')"
                ))
                .await
                .unwrap();
        }
        engine.execute("CREATE DATABASE other_db").await.unwrap();
        engine
            .execute("CREATE TABLE other_db.other_table (id INT)")
            .await
            .unwrap();
        let large_default = "x".repeat(1100 * 1024);
        engine
            .execute(&format!(
                "CREATE TABLE pg_wide_metadata (note VARCHAR DEFAULT '{large_default}')"
            ))
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut stream).await;
            stream.write_all(&typed(b'Q', b"SHOW TABLES FROM other_db\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            let (kind, row) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'D');
            assert!(row.windows(b"other_table".len()).any(|v| v == b"other_table"));
            for expected in *b"CZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }
            for sql in [b"SHOW TABLES\0".as_slice(), b"DESCRIBE pg_wide_metadata\0"] {
                stream.write_all(&typed(b'Q', sql)).await.unwrap();
                let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(kind, b'E');
                assert!(error.windows(7).any(|field| field == b"C54000\0"));
                assert!(String::from_utf8_lossy(&error).contains("metadata snapshot"));
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            }
            stream.write_all(&typed(b'Q', b"SELECT note FROM pg_limits\0")).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            stream.write_all(&typed(b'Q', b"SELECT note FROM pg_limits LIMIT 1\0")).await.unwrap();
            for expected in *b"TDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }

            stream.write_all(&typed(b'Q', b"SELECT id FROM pg_pending_page WHERE id > 1 LIMIT 1 OFFSET 1\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            let (kind, row) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'D');
            assert_eq!(&row[6..], b"3");
            for expected in *b"CZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }

            stream.write_all(&typed(b'Q', b"SELECT id FROM pg_outline WHERE items IS NOT NULL LIMIT 200\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            for _ in 0..200 {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'D');
            }
            for expected in *b"CZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }

            let mut extended = typed(b'P', b"large\0SELECT note FROM pg_limits\0\0\0");
            extended.extend(typed(b'B', b"\0large\0\0\0\0\0\0\0"));
            extended.extend(typed(b'E', b"\0\0\0\0\x01"));
            extended.extend(typed(b'S', b""));
            stream.write_all(&extended).await.unwrap();
            for expected in *b"12" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            assert_eq!(budget.used(), 0);

            stream.write_all(&typed(b'Q', b"SELECT DISTINCT id, note FROM pg_limits\0")).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            stream.write_all(&typed(b'Q', b"SELECT DISTINCT id FROM pg_limits WHERE id < 3 ORDER BY id\0")).await.unwrap();
            for expected in *b"TDDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }

            stream.write_all(&typed(b'Q', b"SELECT id FROM pg_limits SEARCH MATCH VECTOR (v, [1,0], 'float', 'l2', 1)\0")).await.unwrap();
            for expected in *b"TDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }
            stream.write_all(&typed(b'Q', b"SELECT note FROM pg_limits SEARCH MATCH VECTOR (v, [1,0], 'float', 'l2', 100)\0")).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            let sql = format!("SELECT '{}'\0", "b".repeat(1024 * 1024));
            stream.write_all(&typed(b'Q', sql.as_bytes())).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("send buffer"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            stream.write_all(&typed(b'Q', b"SELECT note FROM pg_limits WHERE id = 1; SELECT note FROM pg_limits WHERE id = 2\0")).await.unwrap();
            for expected in [b"\0\x01\0\0\0\x04null".as_slice(), b"\0\x01\xff\xff\xff\xff".as_slice()] {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
                let (kind, row) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(kind, b'D');
                assert_eq!(row, expected);
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'C');
            }
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            let socket = TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let mut slow = socket.connect(addr.parse().unwrap()).await.unwrap();
            slow.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut slow).await;
            slow.write_all(&typed(b'Q', b"SELECT note FROM pg_limits WHERE id >= 3 AND id <= 33\0")).await.unwrap();
            while budget.used() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let held_by_one = budget.used();
            let socket = TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let mut second_slow = socket.connect(addr.parse().unwrap()).await.unwrap();
            second_slow.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut second_slow).await;
            second_slow.write_all(&typed(b'Q', b"SELECT note FROM pg_limits WHERE id >= 3 AND id <= 33\0")).await.unwrap();
            while budget.used() <= held_by_one {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            stream.write_all(&typed(b'Q', b"SELECT 17\0")).await.unwrap();
            for kind in *b"TDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
            }
            assert_eq!(budget.used(), held_by_one * 2, "both stalled connections retain their charged batches");
            drop(slow);
            while budget.used() > held_by_one {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(budget.used(), held_by_one);
            drop(second_slow);
            while budget.used() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        }).await.expect("timed out waiting for bounded PG results");
    }

    #[tokio::test]
    async fn pg_native_fallback_keeps_the_budget_spent_by_lowering() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE pg_budget (id INT); INSERT INTO pg_budget VALUES (1);")
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            let value = "x".repeat(1_950_000);
            for suffix in ["", " FROM pg_budget"] {
                let sql = format!("SELECT DISTINCT '{value}'{suffix}\0");
                stream
                    .write_all(&typed(b'Q', sql.as_bytes()))
                    .await
                    .unwrap();
                let (tag, error) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(
                    tag, b'E',
                    "expected the executor to refuse before RowDescription"
                );
                assert!(error.windows(7).any(|field| field == b"C54000\0"));
                assert!(String::from_utf8_lossy(&error).contains("materialization"));
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            }
            stream
                .write_all(&typed(b'Q', b"SELECT DISTINCT id FROM pg_budget\0"))
                .await
                .unwrap();
            for expected in *b"TDCZ" {
                assert_eq!(
                    read_message(&mut stream).await.unwrap().unwrap().0,
                    expected
                );
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for the native fallback");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_fulltext_phrase_bounds_owned_posting_positions() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE ft_budget (id INT, body VARCHAR);")
            .await
            .unwrap();
        let words = "alpha ".repeat(80_000);
        engine
            .execute(&format!("INSERT INTO ft_budget VALUES (1, '{words}beta');"))
            .await
            .unwrap();
        engine
            .execute("CREATE INDEX ft_budget_idx ON ft_budget (body) USING FULLTEXT WITH (analyzer='whitespace');")
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(20), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            let phrase = ["alpha"; 36].join(" ");
            let sql = format!(
                "SELECT id FROM ft_budget SEARCH MATCH TEXT (body, '\"{phrase}\" AND beta', 1)\0"
            );
            stream
                .write_all(&typed(b'Q', sql.as_bytes()))
                .await
                .unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            assert_eq!(budget.used(), 0);

            stream
                .write_all(&typed(
                    b'Q',
                    b"SELECT id FROM ft_budget SEARCH MATCH TEXT (body, 'alpha AND beta', 1)\0",
                ))
                .await
                .unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            assert_eq!(
                read_message(&mut stream).await.unwrap().unwrap(),
                (b'D', b"\0\x01\0\0\0\x011".to_vec())
            );
            for expected in *b"CZ" {
                assert_eq!(
                    read_message(&mut stream).await.unwrap().unwrap().0,
                    expected
                );
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for full-text PG queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_tensor_fusion_includes_rerank_in_the_materialization_budget() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute(
            "CREATE TABLE fusion_budget (title VARCHAR, tensor TENSOR(FLOAT, 2), body VARCHAR); \
             CREATE INDEX fusion_budget_idx ON fusion_budget (body) USING FULLTEXT; \
             INSERT INTO fusion_budget VALUES ('a', [[1,0]], 'alpha'), ('b', [[0,1]], 'alpha');",
        ).await.unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut stream).await;
            let prefix = "SELECT title FROM fusion_budget SEARCH MATCH TEXT ('body', 'alpha', 'topn=2'), ";
            let values = "1e-300,".repeat(32_768);
            let fusion = |input: &str| format!("{prefix}FUSION('match_tensor', 'column_name=tensor;search_tensor={input};tensor_data_type=float;topn=1')\0");
            let oversized = fusion(&format!("[{}]", values.trim_end_matches(',')));
            stream.write_all(&typed(b'Q', oversized.as_bytes())).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');

            for sql in [fusion("[[10.0,0.0]]"), format!("{prefix}FUSION('rrf', 'topn=1')\0")] {
                stream.write_all(&typed(b'Q', sql.as_bytes())).await.unwrap();
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap(), (b'D', b"\0\x01\0\0\0\x01a".to_vec()));
                for expected in *b"CZ" {
                    assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
                }
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for PG fusion queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_bounds_snapshot_metadata_and_explain_output() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute(
                "CREATE TABLE snap_budget (id INT); CREATE SNAPSHOT small ON TABLE snap_budget;",
            )
            .await
            .unwrap();
        let dense = engine.snapshot_dir().join("dense");
        tokio::fs::create_dir(&dense).await.unwrap();
        // The manifest is smaller than the execution budget. Its parsed JSON
        // array is larger because each element occupies a Json slot.
        let entries = "0,".repeat(600_000);
        let manifest =
            format!(r#"{{"snapshot_scope":0,"max_commit_ts":42,"segments":[{entries}0]}}"#);
        tokio::fs::write(dense.join("dense.json"), manifest)
            .await
            .unwrap();

        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            let explain = format!("EXPLAIN AST SELECT '{}'\0", "\u{1}".repeat(3 * 1024 * 1024));
            for sql in [
                b"SHOW SNAPSHOT dense\0".as_slice(),
                b"SHOW SNAPSHOTS\0",
                explain.as_bytes(),
            ] {
                stream.write_all(&typed(b'Q', sql)).await.unwrap();
                let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(kind, b'E');
                assert!(error.windows(7).any(|field| field == b"C54000\0"));
                assert!(String::from_utf8_lossy(&error).contains("materialization"));
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
                assert_eq!(budget.used(), 0);
            }
            stream
                .write_all(&typed(b'Q', b"SHOW SNAPSHOT small\0"))
                .await
                .unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            let (kind, row) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'D');
            assert!(row.windows(5).any(|text| text == b"small"));
            for kind in *b"DDDDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
            }
            stream
                .write_all(&typed(b'Q', b"EXPLAIN AST SELECT 1\0"))
                .await
                .unwrap();
            for kind in *b"TDCZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for snapshot and explain queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_bounds_field_qualified_match_tokenization() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE field_budget (id INT, body VARCHAR);")
            .await
            .unwrap();
        let text = "a".repeat(600_000);
        engine
            .execute(&format!(
                "INSERT INTO field_budget VALUES (1, '{text}'), (2, 'bbb');"
            ))
            .await
            .unwrap();
        engine.execute("CREATE INDEX field_budget_idx ON field_budget (body) USING FULLTEXT WITH (analyzer='ngram-3');")
            .await.unwrap();

        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut stream).await;
            for options in ["topn=1", "topn=1;similarity=boolean"] {
                let sql = |term| format!("SELECT id FROM field_budget SEARCH MATCH TEXT ('', 'body:{term}', '{options}')\0");
                stream.write_all(&typed(b'Q', sql("aaa").as_bytes())).await.unwrap();
                let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(kind, b'E');
                assert!(error.windows(7).any(|field| field == b"C54000\0"));
                assert!(String::from_utf8_lossy(&error).contains("materialization"));
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
                assert_eq!(budget.used(), 0);

                stream.write_all(&typed(b'Q', sql("bbb").as_bytes())).await.unwrap();
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap(), (b'D', b"\0\x01\0\0\0\x012".to_vec()));
                for kind in *b"CZ" {
                    assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, kind);
                }
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for field-qualified text queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_bounds_explain_search_literals_before_emitting_columns() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE explain_budget (id INT, v TENSOR(FLOAT,2));")
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(&startup_message(&["user", "postgres"])).await.unwrap();
            read_session_id(&mut stream).await;

            let values = "1e-300,".repeat(24_000);
            for variant in ["", " FRAGMENT"] {
                let sql = format!("EXPLAIN{variant} SELECT id FROM explain_budget SEARCH MATCH TENSOR (v, [{}], 'float', 'maxsim', 'topn=1')\0", values.trim_end_matches(','));
                stream.write_all(&typed(b'Q', sql.as_bytes())).await.unwrap();
                let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
                assert_eq!(kind, b'E');
                assert!(error.windows(7).any(|field| field == b"C54000\0"));
                assert!(String::from_utf8_lossy(&error).contains("materialization"));
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
                assert_eq!(budget.used(), 0);
            }

            stream.write_all(&typed(b'Q', b"EXPLAIN SELECT id FROM explain_budget SEARCH MATCH TENSOR (v, [1,0], 'float', 'maxsim', 'topn=1')\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            let mut found_tensor = false;
            loop {
                let (kind, row) = read_message(&mut stream).await.unwrap().unwrap();
                if kind == b'C' { break; }
                assert_eq!(kind, b'D');
                found_tensor |= row.windows(b"MatchTensor expression".len()).any(|text| text == b"MatchTensor expression");
            }
            assert!(found_tensor);
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for PG search plans");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_sparse_scan_bounds_temporary_index_before_returning_one_row() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute(
                "CREATE TABLE sparse_small (id INT, v SPARSE(FLOAT, 100)); \
                 INSERT INTO sparse_small VALUES (1, [5:2.0]), (2, [5:1.0]); \
                 CREATE TABLE sparse_wide (id INT, v SPARSE(FLOAT, 1000001)); \
                 INSERT INTO sparse_wide VALUES (1, [1000000:1.0]);",
            )
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            stream
                .write_all(&typed(
                    b'Q',
                    b"SELECT id FROM sparse_wide SEARCH MATCH SPARSE (v, [1000000:1.0], 'ip', 1)\0",
                ))
                .await
                .unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(
                kind, b'E',
                "expected the BMP work to exceed the request budget"
            );
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            assert_eq!(budget.used(), 0);

            stream
                .write_all(&typed(
                    b'Q',
                    b"SELECT id FROM sparse_small SEARCH MATCH SPARSE (v, [5:1.0], 'ip', 1)\0",
                ))
                .await
                .unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            assert_eq!(
                read_message(&mut stream).await.unwrap().unwrap(),
                (b'D', b"\0\x01\0\0\0\x011".to_vec())
            );
            for expected in *b"CZ" {
                assert_eq!(
                    read_message(&mut stream).await.unwrap().unwrap().0,
                    expected
                );
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for sparse PG queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_multivector_scan_bounds_smve_workspace_and_recovers() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute(
                "CREATE TABLE mv_limit (id INT, v MULTIVECTOR(FLOAT, 2)); \
                 INSERT INTO mv_limit VALUES (1, [[2.0,0.0]]), (2, [[1.0,0.0]]); \
                 CREATE INDEX mv_smve ON mv_limit (v) USING SMVE;",
            )
            .await
            .unwrap();
        let server = PgServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        let budget = server.budget.clone();
        let task = tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            let tokens = ["[1.0,0.0]"; 2048].join(",");
            let sql = format!("SELECT id FROM mv_limit SEARCH MATCH TENSOR (v, [{tokens}], 'float', 'maxsim', 'topn=1')\0");
            stream.write_all(&typed(b'Q', sql.as_bytes())).await.unwrap();
            let (kind, error) = read_message(&mut stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E', "expected the SMVE work to exceed the request budget");
            assert!(error.windows(7).any(|field| field == b"C54000\0"));
            assert!(String::from_utf8_lossy(&error).contains("materialization"));
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'Z');
            assert_eq!(budget.used(), 0);

            stream.write_all(&typed(b'Q', b"SELECT id FROM mv_limit SEARCH MATCH TENSOR (v, [[1.0,0.0]], 'float', 'maxsim', 'topn=1')\0")).await.unwrap();
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, b'T');
            assert_eq!(read_message(&mut stream).await.unwrap().unwrap(), (b'D', b"\0\x01\0\0\0\x011".to_vec()));
            for expected in *b"CZ" {
                assert_eq!(read_message(&mut stream).await.unwrap().unwrap().0, expected);
            }
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .expect("timed out waiting for multivector PG queries");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn pg_autocommit_waits_for_sync_and_rejects_write_batches() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream};

        async fn connect(addr: &str) -> TcpStream {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            read_session_id(&mut stream).await;
            stream
        }

        async fn response(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let (kind, body) = read_message(stream).await.unwrap().unwrap();
                if kind == b'Z' {
                    assert_eq!(body, b"I");
                    return frames;
                }
                frames.push((kind, body));
            }
        }

        async fn query(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
            stream.write_all(&typed(b'Q', &cstr(&[sql]))).await.unwrap();
            response(stream).await
        }

        async fn execute(stream: &mut TcpStream, sql: &str) {
            let mut parse = cstr(&["", sql]);
            parse.extend_from_slice(&[0, 0]);
            let pipeline = [
                typed(b'P', &parse),
                typed(b'B', &[0; 8]),
                typed(b'E', &[0; 5]),
            ]
            .concat();
            stream.write_all(&pipeline).await.unwrap();
            for expected in *b"12" {
                assert_eq!(read_message(stream).await.unwrap().unwrap().0, expected);
            }
        }

        fn assert_error(frames: &[(u8, Vec<u8>)], sqlstate: &str) {
            let [(b'E', body)] = frames else {
                panic!("expected one ErrorResponse: {frames:?}");
            };
            assert!(
                String::from_utf8_lossy(body).contains(&format!("C{sqlstate}\0")),
                "{body:?}"
            );
        }

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let server = PgServer::bind("127.0.0.1:0", engine.clone())
            .unwrap()
            .with_autocommit_writes(true);
        let addr = server.local_addr().unwrap();
        tokio::spawn(server.serve());

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = connect(&addr).await;
            assert_eq!(
                query(
                    &mut stream,
                    "CREATE TABLE public.pg_write (id int, name text NOT NULL DEFAULT 'ok')"
                )
                .await,
                vec![(b'C', b"CREATE TABLE\0".to_vec())]
            );
            for tail in ["SELECT 1", "SELECT * FROM absent_table"] {
                assert_error(
                    &query(
                        &mut stream,
                        &format!("INSERT INTO pg_write (id) VALUES (9); {tail}"),
                    )
                    .await,
                    "0A000",
                );
                assert_eq!(engine.row_count("pg_write").unwrap(), 0);
            }
            execute(&mut stream, "INSERT INTO pg_write (id) VALUES (1)").await;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), read_message(&mut stream))
                    .await
                    .is_err()
            );
            assert_eq!(engine.row_count("pg_write").unwrap(), 0);
            stream.write_all(&typed(b'S', b"")).await.unwrap();
            assert_eq!(
                response(&mut stream).await,
                vec![(b'C', b"INSERT 0 1\0".to_vec())]
            );
            assert_eq!(engine.row_count("pg_write").unwrap(), 1);

            assert_error(
                &query(
                    &mut stream,
                    "INSERT INTO pg_write (id) VALUES (9) RETURNING id",
                )
                .await,
                "0A000",
            );
            let rejected = query(
                &mut stream,
                "INSERT INTO pg_write (id, name) VALUES (9, NULL)",
            )
            .await;
            let [(b'E', error)] = rejected.as_slice() else {
                panic!("expected the NOT NULL constraint to fail: {rejected:?}");
            };
            assert!(!String::from_utf8_lossy(error).contains("C40003\0"));
            assert_eq!(engine.row_count("pg_write").unwrap(), 1);

            for (next, code) in [
                (typed(b'C', b"P\0"), "0A000"),
                (typed(b'D', b"P\0"), "0A000"),
                (typed(b'H', b""), "0A000"),
                (typed(b'E', &[0; 5]), "0A000"),
                (typed(b'Q', b"SELECT 1\0"), "0A000"),
                (typed(b'S', b"invalid"), "08P01"),
            ] {
                execute(&mut stream, "INSERT INTO pg_write (id) VALUES (9)").await;
                stream
                    .write_all(&[next, typed(b'S', b"")].concat())
                    .await
                    .unwrap();
                assert_error(&response(&mut stream).await, code);
                assert_eq!(engine.row_count("pg_write").unwrap(), 1);
            }

            assert_eq!(
                query(&mut stream, "UPDATE pg_write SET id = id + 1 WHERE id = 1").await,
                vec![(b'C', b"UPDATE 1\0".to_vec())]
            );
            assert_eq!(
                query(&mut stream, "DELETE FROM pg_write WHERE id = 2").await,
                vec![(b'C', b"DELETE 1\0".to_vec())]
            );
            for command in [
                "BEGIN",
                "COMMIT",
                "ROLLBACK",
                "SAVEPOINT staged",
                "ROLLBACK TO SAVEPOINT staged",
            ] {
                assert_error(&query(&mut stream, command).await, "0A000");
                execute(&mut stream, command).await;
                stream.write_all(&typed(b'S', b"")).await.unwrap();
                assert_error(&response(&mut stream).await, "0A000");
            }
            assert_eq!(engine.row_count("pg_write").unwrap(), 0);

            for terminate in [false, true] {
                let mut early = connect(&addr).await;
                execute(&mut early, "INSERT INTO pg_write (id) VALUES (9)").await;
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), read_message(&mut early))
                        .await
                        .is_err()
                );
                if terminate {
                    early.write_all(&typed(b'X', b"")).await.unwrap();
                    assert!(read_message(&mut early).await.unwrap().is_none());
                }
                drop(early);
                assert_eq!(engine.row_count("pg_write").unwrap(), 0);
            }
            let mut late = connect(&addr).await;
            execute(&mut late, "INSERT INTO pg_write (id) VALUES (3)").await;
            late.write_all(&typed(b'S', b"")).await.unwrap();
            drop(late);
            while engine.row_count("pg_write").unwrap() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(engine.row_count("pg_write").unwrap(), 1);
            assert_eq!(
                query(&mut stream, "SELECT 1 AS a").await[2],
                (b'C', b"SELECT 1\0".to_vec())
            );
            stream.write_all(&typed(b'X', b"")).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pg_cancel_targets_an_active_request_and_disconnect_releases_it() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::TcpStream, time::timeout};

        async fn connect(addr: &str) -> (TcpStream, (i32, i32)) {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(&startup_message(&["user", "postgres"]))
                .await
                .unwrap();
            let key = read_backend_key(&mut stream).await;
            assert_ne!(key.1, 0);
            (stream, key)
        }

        async fn cancel(addr: &str, (pid, secret): (i32, i32)) {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let packet = [16_i32, 80877102, pid, secret]
                .map(i32::to_be_bytes)
                .concat();
            stream.write_all(&packet).await.unwrap();
            assert!(read_message(&mut stream).await.unwrap().is_none());
        }

        async fn wait_for_request(backends: &Backends, pid: i32) {
            while !backends.is_active(pid) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        async fn read_cancelled(stream: &mut TcpStream) {
            let (kind, body) = read_message(stream).await.unwrap().unwrap();
            assert_eq!(kind, b'E');
            assert!(
                body.windows(7).any(|field| field == b"C57014\0"),
                "{body:?}"
            );
            assert_eq!(
                read_message(stream).await.unwrap(),
                Some((b'Z', b"I".to_vec()))
            );
        }

        let dir = test_dir();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let server = PgServer::bind("127.0.0.1:0", engine.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        let backends = server.backends.clone();
        let budget = server.budget.clone();
        tokio::spawn(server.serve());

        timeout(Duration::from_secs(8), async {
            let (mut simple, key) = connect(&addr).await;
            let (mut extended, other_key) = connect(&addr).await;
            cancel(&addr, key).await; // A cancel while idle must not affect the next query.
            simple
                .write_all(&typed(b'Q', b"SELECT pg_sleep(60)\0"))
                .await
                .unwrap();
            wait_for_request(&backends, key.0).await;
            assert!(
                timeout(Duration::from_millis(30), read_message(&mut simple))
                    .await
                    .is_err()
            );

            let pipeline = [
                typed(b'P', b"\0SELECT pg_sleep(60)\0\0\0"),
                typed(b'B', &[0; 8]),
                typed(b'E', &[0; 5]),
                typed(b'S', b""),
            ]
            .concat();
            extended.write_all(&pipeline).await.unwrap();
            for kind in *b"12" {
                assert_eq!(read_message(&mut extended).await.unwrap().unwrap().0, kind);
            }
            wait_for_request(&backends, other_key.0).await;
            cancel(&addr, (other_key.0, other_key.1 ^ 1)).await;
            cancel(&addr, key).await;
            read_cancelled(&mut simple).await;
            assert!(
                timeout(Duration::from_millis(30), read_message(&mut extended))
                    .await
                    .is_err()
            );
            cancel(&addr, other_key).await;
            read_cancelled(&mut extended).await;

            for stream in [&mut simple, &mut extended] {
                stream
                    .write_all(&typed(b'Q', b"SELECT pg_sleep(0)\0"))
                    .await
                    .unwrap();
                for kind in *b"TDCZ" {
                    assert_eq!(read_message(stream).await.unwrap().unwrap().0, kind);
                }
            }
            for (mut stream, key, disconnect) in [(simple, key, false), (extended, other_key, true)]
            {
                // Hold a result during a second statement in the simple batch.
                stream
                    .write_all(&typed(b'Q', b"SELECT 'retained'; SELECT pg_sleep(60)\0"))
                    .await
                    .unwrap();
                while budget.used() == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                if !disconnect {
                    cancel(&addr, key).await;
                    read_cancelled(&mut stream).await;
                    assert_eq!(budget.used(), 0);
                    stream.write_all(&typed(b'X', b"")).await.unwrap();
                    assert!(read_message(&mut stream).await.unwrap().is_none());
                }
                drop(stream);
                while engine.session_db(i64::from(key.0)).is_some() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(budget.used(), 0);
            }
        })
        .await
        .expect("timed out waiting for PostgreSQL cancellation");
    }

    async fn read_session_id(stream: &mut tokio::net::TcpStream) -> i64 {
        i64::from(read_backend_key(stream).await.0)
    }

    async fn read_backend_key(stream: &mut tokio::net::TcpStream) -> (i32, i32) {
        let mut key = None;
        loop {
            let (kind, body) = read_message(stream).await.unwrap().unwrap();
            match kind {
                b'E' => panic!("startup failed: {}", String::from_utf8_lossy(&body)),
                b'K' => {
                    key = Some((
                        i32::from_be_bytes(body[..4].try_into().unwrap()),
                        i32::from_be_bytes(body[4..].try_into().unwrap()),
                    ))
                }
                b'Z' => return key.expect("startup sent BackendKeyData"),
                _ => {}
            }
        }
    }
}
