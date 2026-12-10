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

//! The async Thrift front end (plan §6.3, route (c)): `volo-thrift` owns the
//! socket, decodes each request into the generated struct and calls one of the
//! 49 `InfinityService` methods below.
//!
//! The handlers never run `Engine::execute` on a reactor worker — a statement
//! is driven from the handler task under `scheduler().run` (`block_in_place`),
//! so it is no longer wrapped in a `spawn_blocking` job, and only the reply
//! encoding happens on the reactor (plan §6.5 / §6.12.4 step 3).
//!
//! Request arguments reach the shared statement logic as bytes: the request is
//! re-encoded from the struct `volo` just decoded, so the SQL rendering
//! (filters, search expressions, literals) has exactly one implementation —
//! the one the byte-parity harnesses exercise. Requests are small; the reply
//! payload (column vectors) is built as the generated struct directly and is
//! never re-parsed.

use std::collections::HashMap;
use std::sync::atomic::AtomicI64;
use std::sync::Arc;

use executor::Engine;
use pilota::thrift::Message;
use volo_thrift::{ApplicationException, ApplicationExceptionKind, ServerError};

use crate::peer::PeerManager;
use crate::volo_gen::infinity as vg;
use crate::{dispatch_arm, ArmResponse, ColumnDefWire, LiveSession, PhysicalWire};

/// A protocol-level failure: the SDK turns message type 3 into an
/// `InfinityException` and does not retry (plan §6.4).
fn application(msg: impl Into<String>) -> ServerError {
    ServerError::Application(ApplicationException::new(
        ApplicationExceptionKind::INTERNAL_ERROR,
        msg.into(),
    ))
}

/// The shared service behind every connection (plan §6.5: `volo` keeps one
/// instance and a task per connection, so there is no per-connection state
/// here beyond the session id the client sends back on each call).
///
/// **No request gate.** An RPC mostly *waits*: the statement awaits the WAL,
/// the row allocator, its table's bottom half and the CPU pool, and none of
/// those waits holds a core. A permit per RPC therefore caps the number of
/// **in-flight** requests, not the amount of computation, and capping that at
/// the core count made a server with many live clients unusable: 10 000
/// clients checking in twice a second need 20 000 statements/s in flight, and
/// four permits on a four-core runner left them queueing behind each other
/// (`TestManyClientsStayOnline` measured the online count falling to 8663).
/// What actually bounds the work is underneath - the decode and the statement
/// run on `spawn_blocking`, and the blocking pool is the real ceiling.
///
/// Connections need no gate either: `volo` runs each one as a task, so an idle
/// client costs a future, not a thread (measured: 1000 idle connections keep
/// the process at its 23 threads). The reference's `connection_pool_size` only
/// exists to bound threads.
pub struct Service {
    engine: Option<Arc<Engine>>,
    sessions: Arc<std::sync::RwLock<HashMap<i64, LiveSession>>>,
    next_session: Arc<AtomicI64>,
    peer: Arc<PeerManager>,
}

impl Service {
    pub fn new(
        engine: Option<Arc<Engine>>,
        sessions: Arc<std::sync::RwLock<HashMap<i64, LiveSession>>>,
        next_session: Arc<AtomicI64>,
        peer: Arc<PeerManager>,
    ) -> Self {
        Self {
            engine,
            sessions,
            next_session,
            peer,
        }
    }

    /// Runs one RPC: encodes the arguments, executes the statement on the
    /// scheduler's pool and maps the outcome into the generated reply.
    async fn run<A, R>(
        &self,
        name: &'static str,
        args: A,
        sid: i64,
        map: fn(ArmResponse) -> Result<R, ServerError>,
    ) -> Result<R, ServerError>
    where
        A: Message + Send + 'static,
        R: Send + 'static,
    {
        let mut buf = pilota::BytesMut::with_capacity(512);
        {
            let mut proto = pilota::thrift::binary::TBinaryProtocol::new(&mut buf, false);
            args.encode(&mut proto)
                .map_err(|e| application(format!("encode {name}: {e}")))?;
        }
        let buf = buf.freeze();

        let engine = self.engine.clone();
        let sessions = Arc::clone(&self.sessions);
        let next_session = Arc::clone(&self.next_session);
        let peer = Arc::clone(&self.peer);
        // The statement scope wraps the **whole** handler future: the id
        // `begin_statement` takes below has to be visible to the write path
        // after the statement suspends and resumes on another worker. A thread
        // local would lose it there and the write would spend a second id.
        let job = executor::Engine::with_pending_txn(async move {
            if std::env::var_os("INF_DEBUG_SQL").is_some() {
                eprintln!("[RPC] {name}");
            }
            // `NewTxnManager::BeginTxnShared` runs once per statement, so every
            // RPC but the session handshake spends a transaction id — a
            // read-only one (`SELECT`, `SHOW …`, `GetDatabase`) included. The
            // reference's WAL carries the id in its frame header, so the two
            // engines only agree on that byte when both spend ids at the same
            // points.
            if !matches!(name, "Connect" | "Disconnect") {
                if let Some(eng) = engine.as_ref() {
                    eng.begin_statement();
                }
                // Touch the session so an idle-but-live client is not reaped
                // by the next `Connect` (see `SESSION_TTL_MS`), and hold one
                // in-flight slot for the duration of this RPC: a statement that
                // runs longer than the TTL would otherwise look idle, and the
                // next `Connect` would reap it **while it is working**, so the
                // client's follow-up call answered `SessionNotFound`.
                if sid != 0 {
                    let mut open = sessions.write().unwrap();
                    if let Some(live) = open.get_mut(&sid) {
                        live.last_active_ms = crate::now_ms();
                        live.in_flight += 1;
                    }
                }
            }
            // The statement runs in the client's session, so `USE` and
            // unqualified table names resolve per client (plan §6.1).
            //
            // A session id the server does not know is `SessionNotFound`, as in
            // the reference (`Connect`/`Disconnect` are the handshake and are
            // exempt). Without this check a client that kept a stale id after
            // `Disconnect` kept working, because `ListDatabase` and friends
            // ignored the id they were handed.
            // The per-request panic boundary: a panic anywhere in the arm (the
            // session table's lock, the statement chain, the reply assembly)
            // answers as this RPC's error instead of unwinding the handler task
            // and dropping the client's connection. The process keeps serving;
            // whether the instance should be restarted after a panic is the
            // deployment's decision (`Restart=always`, container policy).
            let out = executor::panic_guard::guard_async(async {
                match engine.as_ref() {
                    Some(eng) if sid != 0 => {
                        if !matches!(name, "Connect" | "Disconnect")
                            && !sessions.read().unwrap().contains_key(&sid)
                        {
                            Ok(ArmResponse::Common(crate::CommonResponse {
                                error_code: 3034, // kSessionNotFound
                                error_msg: format!("Session id: {sid} isn't found"),
                                session_id: sid,
                            }))
                        } else {
                            // The session scope must wrap the **awaited**
                            // statement: the chain suspends on the WAL, the
                            // allocator, the bottom half and the CPU pool, and a
                            // task-local scope keeps the binding across those
                            // suspensions (a thread-local would not).
                            eng.with_session_async(
                                sid,
                                dispatch_arm(
                                    name,
                                    &buf,
                                    engine.clone(),
                                    &sessions,
                                    &next_session,
                                    &peer,
                                ),
                            )
                            .await
                        }
                    }
                    _ => {
                        dispatch_arm(name, &buf, engine.clone(), &sessions, &next_session, &peer)
                            .await
                    }
                }
            })
            .await
            .unwrap_or_else(|payload| Err(executor::panic_guard::to_error(payload)));
            if let Some(eng) = engine.as_ref() {
                eng.end_statement();
            }
            // Release the in-flight slot and stamp the session again: the
            // request just proved the client is alive, and the TTL should count
            // from the end of it, not from its start.
            if sid != 0 {
                let mut open = sessions.write().unwrap();
                if let Some(live) = open.get_mut(&sid) {
                    live.in_flight = live.in_flight.saturating_sub(1);
                    live.last_active_ms = crate::now_ms();
                }
            }
            out.map_err(|e| e.to_string())
        });
        // The statement chain is awaited on this task: no blocking thread is
        // held for the request's lifetime, so 100k in-flight connections remain
        // futures rather than threads (plan 6.12).
        //
        // **Boxed**: `run` is inlined into the volo-generated dispatch, whose
        // `match` over every RPC is already the widest frame in the server. The
        // statement chain behind `dispatch_arm` (plan walk + operator chain)
        // pushed the combined state machine past the 8 MiB worker stack, so the
        // chain is kept behind one pointer here.
        let arm = Box::pin(job).await.map_err(application)?;
        map(arm)
    }
}

// -------- reply mapping --------

fn as_common(arm: ArmResponse) -> Result<vg::CommonResponse, ServerError> {
    match arm {
        ArmResponse::Common(r) => Ok(vg::CommonResponse {
            error_code: Some(r.error_code),
            error_msg: Some(r.error_msg.into()),
            session_id: Some(r.session_id),
        }),
        other => Err(unexpected("CommonResponse", &other)),
    }
}

fn unexpected(want: &str, arm: &ArmResponse) -> ServerError {
    let got = match arm {
        ArmResponse::Common(_) => "CommonResponse",
        ArmResponse::Select(_) => "SelectResponse",
        ArmResponse::Delete { .. } => "DeleteResponse",
        ArmResponse::List(_) => "list",
        ArmResponse::ShowTable { .. } => "ShowTableResponse",
        ArmResponse::ShowIndex { .. } => "ShowIndexResponse",
        ArmResponse::ShowDatabase { .. } => "ShowDatabaseResponse",
        ArmResponse::ShowCurrentNode { .. } => "ShowCurrentNodeResponse",
        ArmResponse::ShowSnapshot { .. } => "ShowSnapshotResponse",
        ArmResponse::ListSnapshots(_) => "ListSnapshotsResponse",
        ArmResponse::ShowConfig { .. } => "ShowConfigResponse",
    };
    application(format!("{want} expected, got {got}"))
}

fn select_response(r: crate::SelectResponseWire) -> vg::SelectResponse {
    vg::SelectResponse {
        error_code: Some(r.error_code),
        error_msg: Some(r.error_msg.into()),
        column_defs: Some(r.column_defs.iter().map(column_def).collect()),
        column_fields: Some(r.column_fields.iter().map(column_field).collect()),
        extra_result: Some(r.extra_result.into()),
    }
}

fn as_select(arm: ArmResponse) -> Result<vg::SelectResponse, ServerError> {
    match arm {
        ArmResponse::Select(r) => Ok(select_response(r)),
        other => Err(unexpected("SelectResponse", &other)),
    }
}

fn column_field(f: &crate::ColumnField) -> vg::ColumnField {
    vg::ColumnField {
        column_type: Some(vg::ColumnType::from(f.column_type)),
        column_vectors: Some(
            f.column_vectors
                .iter()
                .map(|v| pilota::Bytes::from(v.clone()))
                .collect(),
        ),
        column_name: Some(f.column_name.clone().into()),
        bitmasks: Some(f.bitmasks.clone()),
    }
}

fn column_def(c: &ColumnDefWire) -> vg::ColumnDef {
    vg::ColumnDef {
        id: Some(c.id),
        name: Some(c.name.clone().into()),
        data_type: Some(vg::DataType {
            logic_type: Some(vg::LogicType::from(c.logic_type)),
            physical_type: physical_type(&c.physical),
        }),
        // The reference's `SelectResponse` carries the type only; the
        // constraint/default/comment fields stay absent, as before.
        constraints: None,
        constant_expr: None,
        comment: None,
    }
}

fn physical_type(p: &PhysicalWire) -> Option<Box<vg::PhysicalType>> {
    Some(Box::new(match p {
        PhysicalWire::None => return None,
        PhysicalWire::Scalar(logic) => {
            if matches!(logic, 11 | 22 | 23) {
                vg::PhysicalType::VarcharType(vg::VarcharType {})
            } else {
                vg::PhysicalType::NumberType(vg::NumberType {})
            }
        }
        PhysicalWire::Embedding {
            dimension,
            element_type,
        } => vg::PhysicalType::EmbeddingType(vg::EmbeddingType {
            dimension: Some(*dimension),
            element_type: Some(vg::ElementType::from(*element_type)),
        }),
        PhysicalWire::Sparse {
            dimension,
            element_type,
            index_type,
        } => vg::PhysicalType::SparseType(vg::SparseType {
            dimension: Some(*dimension),
            element_type: Some(vg::ElementType::from(*element_type)),
            index_type: Some(vg::ElementType::from(*index_type)),
        }),
        PhysicalWire::Array {
            element_logic_type,
            element,
        } => vg::PhysicalType::ArrayType(vg::ArrayType {
            element_data_type: Some(Box::new(vg::DataType {
                logic_type: Some(vg::LogicType::from(*element_logic_type)),
                physical_type: physical_type(element),
            })),
        }),
    }))
}

fn as_delete(arm: ArmResponse) -> Result<vg::DeleteResponse, ServerError> {
    match arm {
        ArmResponse::Delete {
            error_code,
            error_msg,
            deleted_rows,
        } => Ok(vg::DeleteResponse {
            error_code: Some(error_code),
            error_msg: Some(error_msg.into()),
            deleted_rows: Some(deleted_rows),
        }),
        other => Err(unexpected("DeleteResponse", &other)),
    }
}

fn names(arm: ArmResponse) -> Result<Vec<String>, ServerError> {
    match arm {
        ArmResponse::List(names) => Ok(names),
        other => Err(unexpected("a name list", &other)),
    }
}

fn as_list_database(arm: ArmResponse) -> Result<vg::ListDatabaseResponse, ServerError> {
    // A failed arm (the session check rejecting an unknown id) keeps its code:
    // the reply type has `error_code` fields, so nothing forces an empty-but-OK
    // answer.
    if let ArmResponse::Common(error) = &arm {
        return Ok(vg::ListDatabaseResponse {
            error_code: Some(error.error_code),
            error_msg: Some(error.error_msg.clone().into()),
            db_names: None,
            db_dirs: None,
            db_comments: None,
        });
    }
    Ok(vg::ListDatabaseResponse {
        error_code: Some(0),
        error_msg: Some("OK".into()),
        db_names: Some(names(arm)?.into_iter().map(Into::into).collect()),
        db_dirs: None,
        db_comments: None,
    })
}

fn as_list_table(arm: ArmResponse) -> Result<vg::ListTableResponse, ServerError> {
    Ok(vg::ListTableResponse {
        error_code: Some(0),
        error_msg: Some("OK".into()),
        table_names: Some(names(arm)?.into_iter().map(Into::into).collect()),
    })
}

fn as_list_index(arm: ArmResponse) -> Result<vg::ListIndexResponse, ServerError> {
    Ok(vg::ListIndexResponse {
        error_code: Some(0),
        error_msg: Some("OK".into()),
        index_names: Some(names(arm)?.into_iter().map(Into::into).collect()),
    })
}

fn as_show_table(arm: ArmResponse) -> Result<vg::ShowTableResponse, ServerError> {
    match arm {
        ArmResponse::ShowTable {
            db,
            table,
            error_code,
            error_msg,
            column_count,
            segment_count,
            row_count,
        } => Ok(vg::ShowTableResponse {
            error_code: Some(error_code),
            error_msg: Some(error_msg.into()),
            database_name: Some(db.into()),
            table_name: Some(table.into()),
            store_dir: Some("".into()),
            column_count: Some(column_count),
            segment_count: Some(segment_count),
            row_count: Some(row_count),
        }),
        other => Err(unexpected("ShowTableResponse", &other)),
    }
}

fn as_show_index(arm: ArmResponse) -> Result<vg::ShowIndexResponse, ServerError> {
    match arm {
        ArmResponse::ShowIndex {
            db,
            table,
            index,
            comment,
            error_code,
            error_msg,
            index_type,
            columns,
            other_parameters,
            store_dir,
            segment_index_count,
            column_id,
        } => Ok(vg::ShowIndexResponse {
            error_code: Some(error_code),
            error_msg: Some(error_msg.into()),
            db_name: Some(db.into()),
            table_name: Some(table.into()),
            index_name: Some(index.into()),
            index_comment: Some(comment.into()),
            index_type: Some(index_type.into()),
            index_column_names: Some(columns.into()),
            index_column_ids: Some(column_id.unwrap_or_default().into()),
            index_function_info: Some("".into()),
            // The reference fills all three from `TableIndexInfo`; leaving them
            // empty made an index's encoding, build type and LSG config
            // impossible to check through the SDK.
            other_parameters: Some(other_parameters.unwrap_or_default().into()),
            store_dir: Some(store_dir.unwrap_or_default().into()),
            segment_index_count: Some(segment_index_count.unwrap_or_default().into()),
        }),
        other => Err(unexpected("ShowIndexResponse", &other)),
    }
}

fn as_show_database(arm: ArmResponse) -> Result<vg::ShowDatabaseResponse, ServerError> {
    match arm {
        ArmResponse::ShowDatabase {
            name,
            table_count,
            comment,
        } => Ok(vg::ShowDatabaseResponse {
            error_code: Some(0),
            error_msg: Some("OK".into()),
            database_name: Some(name.into()),
            store_dir: Some("".into()),
            table_count: Some(table_count),
            comment: Some(comment.into()),
        }),
        other => Err(unexpected("ShowDatabaseResponse", &other)),
    }
}

fn as_show_current_node(arm: ArmResponse) -> Result<vg::ShowCurrentNodeResponse, ServerError> {
    match arm {
        ArmResponse::ShowCurrentNode {
            node_role,
            server_status,
        } => Ok(vg::ShowCurrentNodeResponse {
            error_code: Some(0),
            error_msg: Some("OK".into()),
            node_role: Some(node_role.into()),
            server_status: Some(server_status.into()),
        }),
        other => Err(unexpected("ShowCurrentNodeResponse", &other)),
    }
}

fn snapshot_info(name: &str) -> vg::SnapshotInfo {
    vg::SnapshotInfo {
        name: Some(name.to_string().into()),
        scope: Some("table".into()),
        time: Some("".into()),
        commit: Some(0),
        size: Some("".into()),
    }
}

fn as_show_snapshot(arm: ArmResponse) -> Result<vg::ShowSnapshotResponse, ServerError> {
    match arm {
        ArmResponse::ShowSnapshot { name, found } => Ok(vg::ShowSnapshotResponse {
            error_code: Some(if found { 0 } else { 3022 }),
            error_msg: Some(if found {
                "OK".to_string().into()
            } else {
                format!("snapshot '{name}' does not exist").into()
            }),
            snapshot: found.then(|| snapshot_info(&name)),
        }),
        other => Err(unexpected("ShowSnapshotResponse", &other)),
    }
}

fn as_list_snapshots(arm: ArmResponse) -> Result<vg::ListSnapshotsResponse, ServerError> {
    match arm {
        ArmResponse::ListSnapshots(names) => Ok(vg::ListSnapshotsResponse {
            error_code: Some(0),
            error_msg: Some("OK".into()),
            snapshots: Some(names.iter().map(|n| snapshot_info(n)).collect()),
        }),
        other => Err(unexpected("ListSnapshotsResponse", &other)),
    }
}

fn as_show_config(arm: ArmResponse) -> Result<vg::ShowConfigResponse, ServerError> {
    match arm {
        ArmResponse::ShowConfig { name, value } => Ok(vg::ShowConfigResponse {
            error_code: Some(if value.is_some() { 0 } else { 3014 }),
            error_msg: Some(value.as_ref().map_or("unknown config", |_| "OK").into()),
            config_value: value.map(|v| {
                // The reference's `IntegerOption`s answer with `int_value`;
                // everything else carries a string.
                match (
                    crate::http::config_is_numeric(&name),
                    v.trim().parse::<i64>(),
                ) {
                    (true, Ok(number)) => vg::ConfigValue::IntValue(number),
                    _ => vg::ConfigValue::StringValue(v.into()),
                }
            }),
            config_name: Some(name.into()),
        }),
        other => Err(unexpected("ShowConfigResponse", &other)),
    }
}

/// Every `InfinityService` method, as one row per RPC.
///
/// The 45 session-scoped handlers differ only in the request type, the
/// `ArgsRecv` wrapper `dispatch_arm` decodes, the reply type and the
/// response mapper; writing them out by hand produced ~1000 lines of
/// structurally identical code (dryer scored 994 duplicate pairs here).
///
/// `connect` is the one handler that must pass session id `0`: its request
/// has no `session_id` and the reply is what allocates one. The three `stub`
/// rows keep answering `unknown method` — `dispatch_arm` does decode those
/// requests, but this engine never served segment/block introspection.
///
/// The RPC name in each row is the key `dispatch_arm` (`lib.rs`) matches on;
/// `every_rpc_in_the_table_is_known_to_dispatch_arm` below pins that pairing.
macro_rules! infinity_service {
    (
        session: [ $( ($m:ident, $rpc:literal, $req:ty, $args:ident, $resp:ty, $map:path) ),* $(,)? ]
        connect: [ $( ($crpc:literal, $creq:ty, $cargs:ident, $cresp:ty, $cmap:path) ),* $(,)? ]
        stub:    [ $( ($sm:ident, $srpc:literal, $sreq:ty, $sresp:ty) ),* $(,)? ]
    ) => {
        impl vg::InfinityService for Service {
            $(
                async fn $m(&self, request: $req) -> Result<$resp, ServerError> {
                    let sid = request.session_id.unwrap_or(0);
                    self.run($rpc, vg::$args { request }, sid, $map).await
                }
            )*
            $(
                async fn connect(&self, request: $creq) -> Result<$cresp, ServerError> {
                    self.run($crpc, vg::$cargs { request }, 0, $cmap).await
                }
            )*
            $(
                async fn $sm(&self, _request: $sreq) -> Result<$sresp, ServerError> {
                    Err(application(concat!("unknown method: ", $srpc)))
                }
            )*
        }

        #[cfg(test)]
        impl Service {
            /// The RPCs `dispatch_arm` decodes, for the parity test. The three
            /// `stub` rows are absent: `dispatch_arm` rejects those names with
            /// `unknown method` too, which is exactly what the stub answers.
            pub(crate) const DISPATCHABLE_RPC_NAMES: &'static [&'static str] =
                &[ $( $crpc, )* $( $rpc, )* ];
        }
    };
}

infinity_service! {
    session: [
        (disconnect, "Disconnect", vg::CommonRequest,
         InfinityServiceDisconnectArgsRecv, vg::CommonResponse, as_common),
        (create_database, "CreateDatabase", vg::CreateDatabaseRequest,
         InfinityServiceCreateDatabaseArgsRecv, vg::CommonResponse, as_common),
        (drop_database, "DropDatabase", vg::DropDatabaseRequest,
         InfinityServiceDropDatabaseArgsRecv, vg::CommonResponse, as_common),
        (create_table, "CreateTable", vg::CreateTableRequest,
         InfinityServiceCreateTableArgsRecv, vg::CommonResponse, as_common),
        (drop_table, "DropTable", vg::DropTableRequest,
         InfinityServiceDropTableArgsRecv, vg::CommonResponse, as_common),
        (rename_table, "RenameTable", vg::RenameTableRequest,
         InfinityServiceRenameTableArgsRecv, vg::CommonResponse, as_common),
        (insert, "Insert", vg::InsertRequest,
         InfinityServiceInsertArgsRecv, vg::CommonResponse, as_common),
        (import, "Import", vg::ImportRequest,
         InfinityServiceImportArgsRecv, vg::CommonResponse, as_common),
        (export, "Export", vg::ExportRequest,
         InfinityServiceExportArgsRecv, vg::CommonResponse, as_common),
        (select, "Select", vg::SelectRequest,
         InfinityServiceSelectArgsRecv, vg::SelectResponse, as_select),
        (explain, "Explain", vg::ExplainRequest,
         InfinityServiceExplainArgsRecv, vg::SelectResponse, as_select),
        (delete, "Delete", vg::DeleteRequest,
         InfinityServiceDeleteArgsRecv, vg::DeleteResponse, as_delete),
        (update, "Update", vg::UpdateRequest,
         InfinityServiceUpdateArgsRecv, vg::CommonResponse, as_common),
        (list_database, "ListDatabase", vg::ListDatabaseRequest,
         InfinityServiceListDatabaseArgsRecv, vg::ListDatabaseResponse, as_list_database),
        (list_table, "ListTable", vg::ListTableRequest,
         InfinityServiceListTableArgsRecv, vg::ListTableResponse, as_list_table),
        (list_index, "ListIndex", vg::ListIndexRequest,
         InfinityServiceListIndexArgsRecv, vg::ListIndexResponse, as_list_index),
        (show_table, "ShowTable", vg::ShowTableRequest,
         InfinityServiceShowTableArgsRecv, vg::ShowTableResponse, as_show_table),
        (show_columns, "ShowColumns", vg::ShowColumnsRequest,
         InfinityServiceShowColumnsArgsRecv, vg::SelectResponse, as_select),
        (show_database, "ShowDatabase", vg::ShowDatabaseRequest,
         InfinityServiceShowDatabaseArgsRecv, vg::ShowDatabaseResponse, as_show_database),
        (show_segments, "ShowSegments", vg::ShowSegmentsRequest,
         InfinityServiceShowSegmentsArgsRecv, vg::SelectResponse, as_select),
        (show_blocks, "ShowBlocks", vg::ShowBlocksRequest,
         InfinityServiceShowBlocksArgsRecv, vg::SelectResponse, as_select),
        (show_current_node, "ShowCurrentNode", vg::ShowCurrentNodeRequest,
         InfinityServiceShowCurrentNodeArgsRecv, vg::ShowCurrentNodeResponse, as_show_current_node),
        (get_database, "GetDatabase", vg::GetDatabaseRequest,
         InfinityServiceGetDatabaseArgsRecv, vg::CommonResponse, as_common),
        (get_table, "GetTable", vg::GetTableRequest,
         InfinityServiceGetTableArgsRecv, vg::CommonResponse, as_common),
        (create_index, "CreateIndex", vg::CreateIndexRequest,
         InfinityServiceCreateIndexArgsRecv, vg::CommonResponse, as_common),
        (drop_index, "DropIndex", vg::DropIndexRequest,
         InfinityServiceDropIndexArgsRecv, vg::CommonResponse, as_common),
        (show_index, "ShowIndex", vg::ShowIndexRequest,
         InfinityServiceShowIndexArgsRecv, vg::ShowIndexResponse, as_show_index),
        (optimize, "Optimize", vg::OptimizeRequest,
         InfinityServiceOptimizeArgsRecv, vg::CommonResponse, as_common),
        (alter_index, "AlterIndex", vg::AlterIndexRequest,
         InfinityServiceAlterIndexArgsRecv, vg::CommonResponse, as_common),
        (add_columns, "AddColumns", vg::AddColumnsRequest,
         InfinityServiceAddColumnsArgsRecv, vg::CommonResponse, as_common),
        (drop_columns, "DropColumns", vg::DropColumnsRequest,
         InfinityServiceDropColumnsArgsRecv, vg::CommonResponse, as_common),
        (cleanup, "Cleanup", vg::CommonRequest,
         InfinityServiceCleanupArgsRecv, vg::CommonResponse, as_common),
        (dump_index, "DumpIndex", vg::DumpIndexRequest,
         InfinityServiceDumpIndexArgsRecv, vg::CommonResponse, as_common),
        (command, "Command", vg::CommandRequest,
         InfinityServiceCommandArgsRecv, vg::CommonResponse, as_common),
        (flush, "Flush", vg::FlushRequest,
         InfinityServiceFlushArgsRecv, vg::CommonResponse, as_common),
        (compact, "Compact", vg::CompactRequest,
         InfinityServiceCompactArgsRecv, vg::CommonResponse, as_common),
        (create_table_snapshot, "CreateTableSnapshot", vg::CreateTableSnapshotRequest,
         InfinityServiceCreateTableSnapshotArgsRecv, vg::CommonResponse, as_common),
        (create_database_snapshot, "CreateDatabaseSnapshot", vg::CreateDatabaseSnapshotRequest,
         InfinityServiceCreateDatabaseSnapshotArgsRecv, vg::CommonResponse, as_common),
        (create_system_snapshot, "CreateSystemSnapshot", vg::CreateSystemSnapshotRequest,
         InfinityServiceCreateSystemSnapshotArgsRecv, vg::CommonResponse, as_common),
        (restore_snapshot, "RestoreSnapshot", vg::RestoreSnapshotRequest,
         InfinityServiceRestoreSnapshotArgsRecv, vg::CommonResponse, as_common),
        (show_snapshot, "ShowSnapshot", vg::ShowSnapshotRequest,
         InfinityServiceShowSnapshotArgsRecv, vg::ShowSnapshotResponse, as_show_snapshot),
        (list_snapshots, "ListSnapshots", vg::ListSnapshotsRequest,
         InfinityServiceListSnapshotsArgsRecv, vg::ListSnapshotsResponse, as_list_snapshots),
        (drop_snapshot, "DropSnapshot", vg::DropSnapshotRequest,
         InfinityServiceDropSnapshotArgsRecv, vg::CommonResponse, as_common),
        (set_config, "SetConfig", vg::SetConfigRequest,
         InfinityServiceSetConfigArgsRecv, vg::CommonResponse, as_common),
        (show_config, "ShowConfig", vg::ShowConfigRequest,
         InfinityServiceShowConfigArgsRecv, vg::ShowConfigResponse, as_show_config),
    ]
    connect: [
        ("Connect", vg::ConnectRequest,
         InfinityServiceConnectArgsRecv, vg::CommonResponse, as_common),
    ]
    stub: [
        (show_segment, "ShowSegment", vg::ShowSegmentRequest, vg::ShowSegmentResponse),
        (show_block, "ShowBlock", vg::ShowBlockRequest, vg::ShowBlockResponse),
        (show_block_column, "ShowBlockColumn", vg::ShowBlockColumnRequest, vg::ShowBlockColumnResponse),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name the macro table routes through `dispatch_arm` must be a key
    /// that match knows. Empty bytes cannot decode, so each call errors; what
    /// matters is that the error is not the "unknown method" fallback, which is
    /// what a typo in the table would produce at runtime and nowhere else.
    ///
    /// The three stub rows are excluded by construction: `dispatch_arm` answers
    /// `unknown method` for them, the same reply the stub returns.
    #[tokio::test]
    async fn every_rpc_in_the_table_is_known_to_dispatch_arm() {
        let sessions = std::sync::RwLock::new(std::collections::HashMap::new());
        let next_session = std::sync::atomic::AtomicI64::new(1);
        let peer = crate::peer::PeerManager::new("node", "127.0.0.1", 0);
        assert_eq!(
            Service::DISPATCHABLE_RPC_NAMES.len(),
            46,
            "45 session rows plus Connect"
        );
        assert_eq!(
            Service::DISPATCHABLE_RPC_NAMES
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            46,
            "an RPC name appears twice in the table"
        );
        for name in Service::DISPATCHABLE_RPC_NAMES {
            let out = crate::dispatch_arm(name, &[], None, &sessions, &next_session, &peer).await;
            // Empty bytes either fail to decode or decode into a default arm;
            // both mean the name matched, which is what this test is about.
            if let Err(error) = out {
                let message = error.to_string();
                assert!(
                    !message.contains("unknown method"),
                    "{name} is in the handler table but dispatch_arm does not know it: {message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn show_table_decodes_the_generated_request_and_returns_catalog_metadata() {
        use vg::InfinityService;

        let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
        tokio::fs::create_dir_all(&scratch).await.unwrap();
        let dir = tempfile::tempdir_in(scratch).unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE items (id INT, name VARCHAR)")
            .await
            .unwrap();
        let service = Service::new(
            Some(Arc::new(engine)),
            Default::default(),
            Arc::new(AtomicI64::new(1)),
            Arc::new(PeerManager::new("node", "127.0.0.1", 0)),
        );
        let session = service
            .connect(vg::ConnectRequest {
                client_version: Some(crate::CURRENT_VERSION_INDEX),
            })
            .await
            .unwrap();
        assert_eq!(session.error_code, Some(crate::OK));
        let sid = session.session_id.unwrap();
        let response = service
            .show_table(vg::ShowTableRequest {
                db_name: Some("default_db".into()),
                table_name: Some("items".into()),
                session_id: Some(sid),
            })
            .await
            .unwrap();
        assert_eq!(response.error_code, Some(crate::OK));
        assert_eq!(response.database_name.as_deref(), Some("default_db"));
        assert_eq!(response.table_name.as_deref(), Some("items"));
        assert_eq!(response.column_count, Some(2));
    }

    /// The boundary [`Service::run`] wraps every RPC in: a panicking request
    /// comes back as a value, not as an unwind that kills the handler task and
    /// drops the client's connection.
    #[tokio::test]
    async fn a_panicking_request_becomes_an_error_value() {
        let out = executor::panic_guard::guard_async::<(), _>(async {
            if std::hint::black_box(true) {
                panic!("boom in a request");
            }
        })
        .await;
        let payload = out.expect_err("a panic must not unwind the handler task");
        let message = executor::panic_guard::message(payload.as_ref());
        assert!(message.contains("boom in a request"), "{message}");
    }

    /// A statement that panics deep in the engine answers with an error, and the
    /// same instance keeps serving the next statement: the reply changes, the
    /// process does not. (Whether it should be restarted afterwards is the
    /// deployment's decision, so nothing here exits.)
    #[tokio::test]
    async fn a_statement_panic_is_answered_and_the_engine_keeps_serving() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
        assert!(engine.execute("SELECT * FROM t;").await.is_ok());

        engine.arm_injected_panic();
        let failed = engine
            .execute("SELECT * FROM t;")
            .await
            .expect_err("a panicking statement must answer with an error");
        assert!(failed.to_string().contains("injected panic"), "{failed}");

        // The same engine, in the same process: reads still answer, writes still
        // commit.
        assert!(engine.execute("SELECT * FROM t;").await.is_ok());
        assert!(engine.execute("INSERT INTO t VALUES (2);").await.is_ok());
        assert_eq!(
            engine.execute("SELECT * FROM t;").await.unwrap().len(),
            1,
            "one Select response"
        );
    }
}
