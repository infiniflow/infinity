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

//! `infinity-server`: the wire layer (plan §3 D6 / M4). This is the seed of the
//! Thrift `InfinityService` front-end: it speaks **TBinaryProtocol** (matching the
//! Python/Go SDKs) and implements the `Connect` handshake with the
//! `client_version == 37` check.
//!
//! Wire contract (from `thrift/infinity.thrift`):
//!   `CommonResponse Connect(1: ConnectRequest request)`
//!   `ConnectRequest  { 1: i64 client_version }`
//!   `CommonResponse  { 1: i64 error_code, 2: string error_msg, 3: i64 session_id }`
//!
//! The message envelope follows the Thrift TBinaryProtocol: a CALL message named
//! `"Connect"` whose args struct holds field `1 -> ConnectRequest`; the reply is a
//! REPLY message named `"Connect"` whose result struct holds field `0 -> CommonResponse`.
//!
//! The byte-level golden for `CommonResponse` is established in PoC D.

#![deny(unsafe_code)]

pub mod http;
pub mod peer;
pub mod pg;
pub mod ring_buffer;
pub mod service;

// The async service generated from `thrift/infinity.thrift` (plan §6.3.2).
// `volo`'s codec is the one place here that needs `unsafe`; the crate keeps
// `deny` (not `forbid`) so this module alone can opt back in.
#[allow(unsafe_code)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/volo_gen.rs"));
}
pub use generated::volo_gen;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

use common::{Error, Result};

use crate::peer::PeerManager;
use executor::{Batch, ColumnData, Engine, QueryResult, Value};
use parser::{ExprAst, MatchClause, OrderKey, Predicate, SearchClause, SelectItem, Statement};

use thrift::protocol::{
    TBinaryInputProtocol, TBinaryOutputProtocol, TFieldIdentifier, TInputProtocol, TListIdentifier,
    TMessageIdentifier, TMessageType, TOutputProtocol, TStructIdentifier, TType,
};

/// The `client_version` index the current server advertises (0.7.4).
pub const CURRENT_VERSION_INDEX: i64 = 37;

const OK: i64 = 0;

/// The catalog name a request's `db_name` / `table_name` pair refers to.
///
/// The pair arrives as two client strings and becomes one name here, so the
/// statement carries a name rather than statement text.
fn qualify(db: &str, table: &str) -> String {
    if db.is_empty() || table.contains('.') {
        table.to_string()
    } else {
        format!("{db}.{table}")
    }
}
const VERSION_MISMATCH: i64 = 9001;

fn tw(e: thrift::Error) -> Error {
    Error::Invalid(format!("thrift: {e}"))
}
fn io(e: std::io::Error) -> Error {
    Error::io("<wire>", e)
}

/// `ConnectRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRequest {
    pub client_version: i64,
}

/// `CommonResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommonResponse {
    pub error_code: i64,
    pub error_msg: String,
    pub session_id: i64,
}

/// `ShowCurrentNodeResponse` (the node role and status of this server).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShowCurrentNodeResponse {
    pub error_code: i64,
    pub error_msg: String,
    pub node_role: String,
    pub server_status: String,
}

// -------- message writers (server + client) --------

/// Writes a full `Connect` CALL message.
pub fn write_connect_call(w: &mut impl Write, seq: i32, client_version: i64) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new("Connect", TMessageType::Call, seq))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("Connect_args"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("ConnectRequest"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("client_version", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(client_version).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

/// Writes a full `CommonRequest`-based CALL (e.g. `Disconnect`).
pub fn write_common_call(
    w: &mut impl Write,
    method: &str,
    seq: i32,
    session_id: i64,
) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(method, TMessageType::Call, seq))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new(format!("{method}_args")))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("CommonRequest"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(session_id).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

/// Writes a full `Connect` REPLY message carrying a `CommonResponse`.
pub fn write_connect_reply(w: &mut impl Write, seq: i32, resp: &CommonResponse) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(
        "Connect",
        TMessageType::Reply,
        seq,
    ))
    .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("Connect_result"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    write_common_response(&mut o, resp)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

fn write_common_response(
    o: &mut TBinaryOutputProtocol<&mut impl Write>,
    r: &CommonResponse,
) -> Result<()> {
    o.write_struct_begin(&TStructIdentifier::new("CommonResponse"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_code", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(r.error_code).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_msg", TType::String, 2i16))
        .map_err(tw)?;
    o.write_string(&r.error_msg).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 3i16))
        .map_err(tw)?;
    o.write_i64(r.session_id).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    Ok(())
}

// -------- request reader --------

/// Reads a `Connect` CALL, returning `(seqid, client_version)`.
pub fn read_connect_call(r: &mut impl Read) -> Result<(i32, i64)> {
    let mut i = TBinaryInputProtocol::new(r, true);
    let msg = i.read_message_begin().map_err(tw)?;
    if msg.message_type != TMessageType::Call {
        return Err(Error::Invalid("expected CALL".into()));
    }
    i.read_struct_begin().map_err(tw)?;
    let f = i.read_field_begin().map_err(tw)?;
    if f.field_type != TType::Struct {
        return Err(Error::Invalid("expected request struct".into()));
    }
    i.read_struct_begin().map_err(tw)?; // ConnectRequest
    let f2 = i.read_field_begin().map_err(tw)?;
    let client_version = if f2.field_type == TType::I64 {
        i.read_i64().map_err(tw)?
    } else {
        0
    };
    let _ = i.read_field_end();
    let _ = i.read_field_begin(); // stop of ConnectRequest
    i.read_struct_end().map_err(tw)?;
    let _ = i.read_field_end();
    let _ = i.read_field_begin(); // stop of args
    i.read_struct_end().map_err(tw)?;
    Ok((msg.sequence_number, client_version))
}

/// Reads a `Connect` REPLY `CommonResponse`.
pub fn read_connect_reply(r: &mut impl Read) -> Result<CommonResponse> {
    let mut i = TBinaryInputProtocol::new(r, true);
    let _msg = i.read_message_begin().map_err(tw)?;
    i.read_struct_begin().map_err(tw)?;
    let f = i.read_field_begin().map_err(tw)?;
    if f.field_type != TType::Struct {
        return Err(Error::Invalid("expected success struct".into()));
    }
    i.read_struct_begin().map_err(tw)?; // CommonResponse
    let (mut ec, mut em, mut sid) = (0i64, String::new(), 0i64);
    loop {
        let f = i.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => ec = i.read_i64().map_err(tw)?,
            Some(2) => em = i.read_string().map_err(tw)?,
            Some(3) => sid = i.read_i64().map_err(tw)?,
            _ => i.skip(f.field_type).map_err(tw)?,
        }
        i.read_field_end().map_err(tw)?;
    }
    i.read_struct_end().map_err(tw)?;
    Ok(CommonResponse {
        error_code: ec,
        error_msg: em,
        session_id: sid,
    })
}

/// Applies the handshake policy: accept `client_version == 37`, else version-mismatch.
pub fn handshake(client_version: i64, assigned_session: i64) -> CommonResponse {
    if client_version == CURRENT_VERSION_INDEX {
        CommonResponse {
            error_code: OK,
            error_msg: "OK".into(),
            session_id: assigned_session,
        }
    } else {
        CommonResponse {
            error_code: VERSION_MISMATCH,
            error_msg: format!(
                "Client version mismatch: expected {CURRENT_VERSION_INDEX}, got {client_version}"
            ),
            session_id: 0,
        }
    }
}

/// Refuses to bind a wildcard address whose **loopback** is already taken.
///
/// macOS lets a second socket take the wildcard port while another process holds
/// `127.0.0.1:<port>` (both sides set `SO_REUSEADDR`), and the kernel then hands
/// every local client to the *more specific* socket. The engine reports
/// `serving on 0.0.0.0:<port>` and answers on its LAN address, but
/// `127.0.0.1:<port>` belongs to somebody else - so the Python and Go SDKs, whose
/// default host is `127.0.0.1`, hang on the `Connect` handshake instead of
/// getting a connection error, and `lsof -nP -iTCP:<port>` shows two `LISTEN`
/// lines. On a developer's machine that somebody else was an IDE port forwarder
/// holding 23817; every `go test` sat in `Connecting to 127.0.0.1:23817`.
///
/// Refusing to start is the only honest answer: clients that reach us through
/// the wildcard work, clients that reach us through `127.0.0.1` cannot, and they
/// fail by hanging. Linux already fails the wildcard bind with `EADDRINUSE`, so
/// this only changes the error a macOS run reports.
///
/// The probe has to run **before** the wildcard bind - afterwards it would
/// collide with our own listener - and it must be dropped again, because the
/// real bind has to take the port.
pub(crate) fn reject_taken_loopback(addr: &str) -> Result<()> {
    let Ok(wildcard) = addr.parse::<std::net::SocketAddr>() else {
        // A host name: the bind decides.
        return Ok(());
    };
    if !wildcard.ip().is_unspecified() || wildcard.port() == 0 {
        return Ok(());
    }
    let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], wildcard.port()));
    match std::net::TcpListener::bind(loopback) {
        Ok(probe) => {
            drop(probe);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(Error::Invalid(format!(
            "cannot serve on {addr}: {loopback} is bound by another process, and every local \
             client (the SDKs default to 127.0.0.1) would reach that one instead of this server. \
             Free the port or serve on another one"
        ))),
        // AddressNotAvailable and friends: not ours to judge, the bind will say.
        Err(_) => Ok(()),
    }
}

/// Where the thrift front end accepts connections.
enum Listen {
    Tcp(TcpListener),
    /// A socket file: the embedded mode. It is unlinked on shutdown, so a
    /// crashed run leaves one stale path that `bind_unix` clears. The inode is
    /// the one the bind created: unlinking is only this server's business while
    /// the path still names that inode, since a peer engine may bind the same
    /// path the moment this listener closes.
    #[cfg(unix)]
    Unix(
        std::os::unix::net::UnixListener,
        std::path::PathBuf,
        Option<u64>,
    ),
}

/// Refuses a socket path a live listener still serves, and clears one that a
/// killed run left behind.
///
/// The file's presence says nothing: a crash leaves it, and unlinking it while
/// another engine serves it would take the endpoint away from a client that is
/// already connected. Ask the socket instead - a connect that succeeds means a
/// live listener, and `ECONNREFUSED` is the one answer that means stale.
#[cfg(unix)]
fn clear_stale_socket(path: &std::path::Path) -> Result<()> {
    use std::io::ErrorKind;
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "cannot serve on {}: a live listener already accepts connections there. \
                 Stop it or serve on another path",
                path.display()
            )))
        }
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        // Nothing there, or a path that is not a socket at all: the bind is the
        // one that has to report it, and it must not be us deleting a file.
        Err(_) => return Ok(()),
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(path.display().to_string(), e)),
    }
}

/// The inode of the socket file at `path`, when it is there.
#[cfg(unix)]
fn socket_ino(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Unlinks the socket file only while it is still the one this server bound.
#[cfg(unix)]
fn remove_socket_owned_by(path: &std::path::Path, ino: Option<u64>) {
    if ino.is_some() && socket_ino(path) == ino {
        let _ = std::fs::remove_file(path);
    }
}

/// One open session: the client's protocol version and when it last spoke.
///
/// The timestamp exists so a session whose client vanished without
/// `Disconnect` can be reaped. `volo` runs each connection as a task and gives
/// the handler no end-of-connection hook, so there is no other place to release
/// the entry.
#[derive(Clone, Copy, Debug)]
pub struct LiveSession {
    pub client_version: i64,
    pub last_active_ms: u64,
    /// RPCs currently running under this session.
    ///
    /// A reaper that looked only at `last_active_ms` could take a session away
    /// from a client that was in the middle of one long statement: the
    /// timestamp is written when an RPC **starts**, so an RPC running past
    /// `SESSION_TTL_MS` looks exactly like a client that vanished, and the next
    /// `Connect` reaped it while it was working - the follow-up call then got
    /// `SessionNotFound`. A session with a request in flight is never idle by
    /// definition.
    pub in_flight: usize,
}

/// How long a session may stay silent before a new connection reaps it.
///
/// Generous: the reference's SDKs poll `SHOW` variables on a schedule, and a
/// reaped session answers `SessionNotFound`, so the window has to be far longer
/// than any client's idle gap.
pub const SESSION_TTL_MS: u64 = 30 * 60 * 1000;

/// Drops every session that has been silent past [`SESSION_TTL_MS`].
///
/// `volo` runs one task per connection and the handler gets no end-of-connection
/// callback, so a client that vanishes without `Disconnect` would otherwise keep
/// its entry — and the engine-side session — for the process's lifetime.
///
/// Returns the ids that were dropped: the server map and the engine's session
/// map are two halves of one lifetime, so a caller has to release both. Leaving
/// the engine's half behind kept `open_session`'s id reserved and the session's
/// `db` binding alive for every client that ever connected.
fn reap_idle_sessions(open: &mut HashMap<i64, LiveSession>, now: u64) -> Vec<i64> {
    let before = open.len();
    let mut dead = Vec::with_capacity(before);
    open.retain(|id, live| {
        let silent = now.saturating_sub(live.last_active_ms) >= SESSION_TTL_MS;
        // Only a session with nothing running can have vanished: a request in
        // flight is proof the client is still there.
        let keep = !silent || live.in_flight > 0;
        if !keep {
            dead.push(*id);
        }
        keep
    });
    dead
}

/// Closes a session on **both** halves: the server's table and the engine's.
///
/// Every site that ends a session goes through here, so the two maps cannot
/// disagree about which ids exist.
fn release_session(
    sessions: &std::sync::RwLock<HashMap<i64, LiveSession>>,
    engine: Option<&Arc<Engine>>,
    sid: i64,
) {
    sessions.write().unwrap().remove(&sid);
    if let Some(eng) = engine {
        eng.close_session(sid);
    }
}

/// Milliseconds since the local epoch, saturating at 0.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A minimal TCP server that handles one `Connect` per connection.
pub struct Server {
    listen: Listen,
    sessions: Arc<RwLock<HashMap<i64, LiveSession>>>,
    next_session: Arc<AtomicI64>,
    engine: Option<Arc<Engine>>,
    /// The cluster state: this node's `NodeInfo`, the peer registry, the peer
    /// task queue and the event history ring. Shared with every connection.
    peer: Arc<PeerManager>,
}

impl Server {
    pub fn bind(addr: &str) -> Result<Self> {
        reject_taken_loopback(addr)?;
        let listener = TcpListener::bind(addr).map_err(|e| Error::io(addr, e))?;
        let bound = listener.local_addr().map_err(|e| Error::io(addr, e))?;
        Ok(Self {
            listen: Listen::Tcp(listener),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            next_session: Arc::new(AtomicI64::new(1)),
            engine: None,
            // A standalone server is a leader of an empty cluster; its peer
            // endpoint is the address it listens on.
            peer: Arc::new(PeerManager::new(
                "leader",
                bound.ip().to_string(),
                i64::from(bound.port()),
            )),
        })
    }

    /// Binds a server that serves DDL/DML/DQL against the given engine.
    pub fn bind_with_engine(addr: &str, engine: Arc<Engine>) -> Result<Self> {
        // Record the engine's own handle before the first statement runs. A
        // SELECT then reaches `Engine::engine_handle` and is dispatched to the
        // blocking pool as a whole, instead of running inline on a runtime
        // worker - where its scan-gate wait would park that worker for the
        // length of the scan, and enough concurrent readers would leave nothing
        // to poll the fan-out they themselves need.
        engine.install_engine_handle();
        let mut s = Self::bind(addr)?;
        s.engine = Some(engine);
        Ok(s)
    }

    /// [`Self::bind_with_engine`] on a unix socket: the engine runs inside the
    /// caller's process and no port is taken, which is what the embedded mode
    /// of a local client wants. The path is removed on shutdown.
    #[cfg(unix)]
    pub fn bind_unix_with_engine(
        path: impl AsRef<std::path::Path>,
        engine: Arc<Engine>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        // A previous run that was killed leaves the socket file behind, and a
        // bind on it fails with EADDRINUSE - but a *live* listener's file must
        // not be taken away. `clear_stale_socket` tells the two apart.
        clear_stale_socket(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::io(parent.display().to_string(), e))?;
        }
        let listener = std::os::unix::net::UnixListener::bind(&path)
            .map_err(|e| Error::io(path.display().to_string(), e))?;
        engine.install_engine_handle();
        Ok(Self {
            listen: Listen::Unix(listener, path.clone(), socket_ino(&path)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            next_session: Arc::new(AtomicI64::new(1)),
            engine: Some(engine),
            peer: Arc::new(PeerManager::new("leader", path.display().to_string(), 0)),
        })
    }

    /// The peer/cluster manager shared with every connection. Mutating node
    /// state through it (`register_peer`, `heartbeat_peer`, `change_role`) is
    /// reflected by `SHOW CURRENT NODE`.
    pub fn peer(&self) -> Arc<PeerManager> {
        Arc::clone(&self.peer)
    }

    pub fn local_addr(&self) -> Result<String> {
        match &self.listen {
            Listen::Tcp(listener) => Ok(listener
                .local_addr()
                .map_err(|e| Error::io("<addr>", e))?
                .to_string()),
            #[cfg(unix)]
            Listen::Unix(_, path, _) => Ok(path.display().to_string()),
        }
    }

    /// Serves Thrift on the **caller's** runtime, until it is shut down.
    ///
    /// `volo-thrift` runs one task per connection, so an idle client costs a
    /// task, not a thread; the statement itself is handed to the engine's
    /// scheduler by the handler. This used to build a runtime of its own (one
    /// more pool of `cores` threads beside the HTTP, PG and engine runtimes);
    /// now the front end is a task on whichever runtime spawned it, and the
    /// caller decides when the process ends.
    pub async fn serve(self) {
        use volo::net::incoming::DefaultIncoming;
        use volo_thrift::codec::default::thrift::MakeThriftCodec;
        use volo_thrift::codec::default::DefaultMakeCodec;

        let service =
            service::Service::new(self.engine, self.sessions, self.next_session, self.peer);
        // Unframed `TBinaryProtocol`, which is what the python/go SDKs speak.
        let server = volo_gen::infinity::InfinityServiceServer::new(service)
            .make_codec(DefaultMakeCodec::new(MakeThriftCodec::new()));
        match self.listen {
            Listen::Tcp(listener) => {
                listener
                    .set_nonblocking(true)
                    .expect("set the thrift listener non-blocking");
                let listener =
                    tokio::net::TcpListener::from_std(listener).expect("adopt the thrift listener");
                if let Err(e) = server.run(DefaultIncoming::from(listener)).await {
                    common::log_warn!("[THRIFT] server stopped: {e}");
                }
            }
            #[cfg(unix)]
            Listen::Unix(listener, path, ino) => {
                listener
                    .set_nonblocking(true)
                    .expect("set the unix listener non-blocking");
                let listener =
                    tokio::net::UnixListener::from_std(listener).expect("adopt the unix listener");
                let out = server.run(DefaultIncoming::from(listener)).await;
                // The socket file this bind made is ours to unlink - no longer
                // once a peer engine has rebound the path, which the inode
                // tells apart. Leaving ours behind would make the next
                // `bind_unix` look like a live server.
                remove_socket_owned_by(&path, ino);
                if let Err(e) = out {
                    common::log_warn!("[THRIFT] server stopped: {e}");
                }
            }
        }
    }
}

/// Reads the args of a `Connect` CALL (after the message head): `{1: ConnectRequest{1: i64}}`.
fn read_connect_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<i64> {
    ip.read_struct_begin().map_err(tw)?;
    let f = ip.read_field_begin().map_err(tw)?;
    let cv = if f.field_type == TType::Struct {
        ip.read_struct_begin().map_err(tw)?;
        let f2 = ip.read_field_begin().map_err(tw)?;
        let cv = if f2.field_type == TType::I64 {
            ip.read_i64().map_err(tw)?
        } else {
            0
        };
        let _ = ip.read_field_end();
        let _ = ip.read_field_begin();
        ip.read_struct_end().map_err(tw)?;
        cv
    } else {
        0
    };
    let _ = ip.read_field_end();
    let _ = ip.read_field_begin();
    ip.read_struct_end().map_err(tw)?;
    Ok(cv)
}

/// Reads the args of a `CommonRequest` CALL (after the message head): `{1: CommonRequest{1: i64}}`.
fn read_common_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<i64> {
    ip.read_struct_begin().map_err(tw)?;
    let f = ip.read_field_begin().map_err(tw)?;
    let sid = if f.field_type == TType::Struct {
        ip.read_struct_begin().map_err(tw)?;
        let f2 = ip.read_field_begin().map_err(tw)?;
        let sid = if f2.field_type == TType::I64 {
            ip.read_i64().map_err(tw)?
        } else {
            0
        };
        let _ = ip.read_field_end();
        let _ = ip.read_field_begin();
        ip.read_struct_end().map_err(tw)?;
        sid
    } else {
        0
    };
    let _ = ip.read_field_end();
    let _ = ip.read_field_begin();
    ip.read_struct_end().map_err(tw)?;
    Ok(sid)
}

/// Skips an args struct (for unknown methods).
fn skip_struct(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<()> {
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        ip.skip(f.field_type).map_err(tw)?;
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(())
}

/// Writes a `<method>_result` REPLY carrying a `CommonResponse`.
pub fn write_reply_common(
    w: &mut impl Write,
    method: &str,
    seq: i32,
    resp: &CommonResponse,
) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(method, TMessageType::Reply, seq))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new(format!("{method}_result")))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    write_common_response(&mut o, resp)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

/// What one RPC produced, before it becomes a reply.
///
/// The Thrift front end decodes the request, hands the argument bytes to
/// [`dispatch_arm`] and turns the returned value into the generated reply
/// struct (plan §6.3). The same value feeds the byte-parity harnesses in
/// `src/bin`, which is why the arms do not write replies themselves.
pub(crate) enum ArmResponse {
    Common(CommonResponse),
    Select(SelectResponseWire),
    Delete {
        error_code: i64,
        error_msg: String,
        deleted_rows: i64,
    },
    /// `ListDatabase` / `ListTable` / `ListIndex` — the caller knows which
    /// list field of the reply carries the names.
    List(Vec<String>),
    ShowTable {
        db: String,
        table: String,
        error_code: i64,
        error_msg: String,
        column_count: i64,
        segment_count: i64,
        row_count: i64,
    },
    ShowIndex {
        db: String,
        table: String,
        index: String,
        comment: String,
        error_code: i64,
        error_msg: String,
        index_type: String,
        columns: String,
        /// `TableIndexInfo::index_other_params_`; `None` when the index does
        /// not exist (the reference leaves those response fields unset).
        other_parameters: Option<String>,
        store_dir: Option<String>,
        segment_index_count: Option<String>,
        /// `TableIndexInfo::index_column_ids_`.
        column_id: Option<String>,
    },
    ShowDatabase {
        name: String,
        table_count: i64,
        comment: String,
    },
    ShowCurrentNode {
        node_role: String,
        server_status: String,
    },
    ShowSnapshot {
        name: String,
        found: bool,
    },
    ListSnapshots(Vec<String>),
    ShowConfig {
        name: String,
        value: Option<String>,
    },
}

/// Runs one RPC against the engine.
///
/// `reader` is the request as the wire carries it: the caller re-encodes the
/// struct it just decoded, so the SQL rendering below (filters, search
/// expressions, literals) has exactly one implementation for both the async
/// front end and the harnesses.
#[allow(clippy::too_many_lines)]
/// Runs one RPC against the engine.
///
/// `reader` is the request as the wire carries it: the caller re-encodes the
/// struct it just decoded, so the SQL rendering below (filters, search
/// expressions, literals) has exactly one implementation for both the async
/// front end and the harnesses.
///
/// The arms live in one function per family (`dispatch_catalog`,
/// `dispatch_write`, …) so that adding an RPC grows a family rather than this
/// dispatcher; the name sets are disjoint, so the order does not matter.
async fn dispatch_arm(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
    sessions: &RwLock<HashMap<i64, LiveSession>>,
    next_session: &AtomicI64,
    peer: &PeerManager,
) -> Result<ArmResponse> {
    // The families' name sets are disjoint, so the first match wins.
    match name {
        "Connect" | "Disconnect" => {
            dispatch_session(name, reader, engine, sessions, next_session).await
        }
        "AddColumns" | "CreateDatabase" | "CreateTable" | "DropColumns" | "DropDatabase"
        | "DropIndex" | "DropTable" | "GetDatabase" | "GetTable" | "ListDatabase" | "ListTable"
        | "ShowBlocks" | "ShowColumns" | "ShowCurrentNode" | "ShowDatabase" | "ShowSegments"
        | "ShowTable" => dispatch_catalog(name, reader, engine, peer).await,
        "CreateIndex" | "ListIndex" | "ShowIndex" => dispatch_index(name, reader, engine).await,
        "Delete" | "Export" | "Import" | "Insert" | "Update" => {
            dispatch_write(name, reader, engine).await
        }
        "Explain" | "Select" => dispatch_query(name, reader, engine).await,
        "AlterIndex"
        | "Cleanup"
        | "Command"
        | "Compact"
        | "CreateTableSnapshot"
        | "DropSnapshot"
        | "DumpIndex"
        | "Flush"
        | "Optimize"
        | "RenameTable"
        | "SetConfig"
        | "ShowConfig" => dispatch_maintenance(name, reader, engine).await,
        "CreateDatabaseSnapshot"
        | "CreateSystemSnapshot"
        | "ListSnapshots"
        | "RestoreSnapshot"
        | "ShowSnapshot" => dispatch_snapshot(name, reader, engine).await,
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Session lifecycle: `Connect` allocates, `Disconnect` releases.
async fn dispatch_session(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
    sessions: &RwLock<HashMap<i64, LiveSession>>,
    next_session: &AtomicI64,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "Connect" => {
            let cv = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_connect_args(&mut ip)?
            };
            let sid = match engine.as_ref() {
                // The engine owns the session's current database, so
                // two clients that USE different databases do not
                // share a choice (plan 6.1). Every later RPC carries
                // the id back and runs under that session.
                Some(eng) => eng.open_session("default_db"),
                None => next_session.fetch_add(1, Ordering::SeqCst),
            };
            let resp = handshake(cv, sid);
            if resp.error_code == OK {
                let now = now_ms();
                let reaped = {
                    let mut open = sessions.write().unwrap();
                    // A client that dropped without `Disconnect` leaves its
                    // session behind; `volo` gives the handler no hook for the
                    // connection's end. Reap the ones that have been silent past
                    // the TTL here, so the table is bounded by *live* clients
                    // rather than by every client that ever connected.
                    let reaped = reap_idle_sessions(&mut open, now);
                    open.insert(
                        sid,
                        LiveSession {
                            client_version: cv,
                            last_active_ms: now,
                            in_flight: 0,
                        },
                    );
                    reaped
                };
                // The engine's session map is the other half of the lifetime.
                // Dropping only the server's entry left the engine holding the
                // id and the session's database for every vanished client.
                if let Some(eng) = engine.as_ref() {
                    for dead in reaped {
                        eng.close_session(dead);
                    }
                }
            }
            Ok(ArmResponse::Common(resp))
        }
        "Disconnect" => {
            let sid = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_common_args(&mut ip)?
            };
            // A session that is already gone still answers OK: the
            // reference's Disconnect is idempotent.
            release_session(sessions, engine.as_ref(), sid);
            let resp = CommonResponse {
                error_code: OK,
                error_msg: "OK".into(),
                session_id: sid,
            };
            Ok(ArmResponse::Common(resp))
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Databases, tables and columns: DDL, meta and the list/show views.
async fn dispatch_catalog(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
    peer: &PeerManager,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "CreateTable" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_create_table_args(&mut ip)?
            };
            let resp = run_create_table(engine.as_deref(), &req).await;
            Ok(ArmResponse::Common(resp))
        }
        "ListDatabase" => {
            let _sid = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_list_database_args(&mut ip)?
            };
            // Kept on the worker on purpose, unlike the catalog sweeps below.
            // The list is a prefix scan over a handful of `db:` records (~30 us
            // measured), while a `spawn_blocking` round trip costs 10-20 us:
            // handing this one off cut throughput by ~9% on four cores and
            // bought nothing back. It is also the call a client makes to prove
            // it is alive (10 000 sessions poll it twice a second), which is
            // exactly the load that must stay cheap.
            let names = match &engine {
                Some(eng) => eng.catalog().list_databases().unwrap_or_default(),
                None => vec!["default_db".to_string()],
            };
            Ok(ArmResponse::List(names))
        }
        "ShowTable" => {
            let (db, table, _sid) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_show_table_args(&mut ip)?
            };
            let full = full_table_name(&db, &table);
            // Same reason as `ListDatabase`: a catalog read plus a row count is
            // store I/O.
            let found = match engine {
                Some(eng) => {
                    let full = full.clone();
                    executor::scheduler()
                        .spawn_blocking(move || {
                            eng.catalog()
                                .get_table_by_name(&full)
                                .ok()
                                .flatten()
                                .map(|m| {
                                    let rows = eng.row_count(&full).unwrap_or(0) as i64;
                                    let segments = if rows == 0 {
                                        0
                                    } else {
                                        eng.segment_count(&full) as i64
                                    };
                                    (m, rows, segments)
                                })
                        })
                        .await
                }
                None => None,
            };
            let (code, msg, col_count, row_count, segments) = match found {
                Some((meta, rows, segments)) => (
                    0i64,
                    "OK".to_string(),
                    meta.columns.len() as i64,
                    rows,
                    segments,
                ),
                None => (3022i64, format!("Table: {table} doesn't exist."), 0, 0, 0),
            };
            Ok(ArmResponse::ShowTable {
                db,
                table,
                error_code: code,
                error_msg: msg,
                column_count: col_count,
                segment_count: segments,
                row_count,
            })
        }
        "GetDatabase" | "CreateDatabase" | "DropDatabase" | "GetTable" | "DropTable"
        | "DropIndex" => {
            let (sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let db = fields.get(&1).cloned().unwrap_or_default();
            let name2 = fields.get(&2).cloned().unwrap_or_default();
            let name3 = fields.get(&3).cloned().unwrap_or_default();
            // Identifiers are case-insensitive; the engine keeps
            // lower-case names, so existence checks must use them too.
            let qualify = |t: &str| -> String {
                let t = t.to_ascii_lowercase();
                if t.is_empty() || t.contains('.') || db.is_empty() {
                    t
                } else {
                    format!("{}.{t}", db.to_ascii_lowercase())
                }
            };
            // `ConflictType`: 0 = Ignore, 1 = Error, 2 = Replace. The option
            // sits in whichever field the request struct reserves for it
            // (3 for the database ops, 4 for table/index ops), so scan them.
            let conflict: Option<i64> = [3i16, 4, 5]
                .iter()
                .find_map(|id| fields.get(id).and_then(|v| v.parse::<i64>().ok()));
            // A database name must start with a letter and contain only
            // word characters (the reference rejects the rest with 3003).
            let mut chars = db.chars();
            let first_ok = chars
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false);
            let body_ok = db.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let good_db = first_ok && body_ok;
            let bad_db = !db.is_empty() && !good_db;
            let resp = match name {
                "CreateDatabase" | "DropDatabase" if bad_db || db.is_empty() => {
                    CommonResponse {
                        error_code: 3003, // INVALID_IDENTIFIER_NAME
                        error_msg: format!("invalid database name '{db}'"),
                        session_id: sid,
                    }
                }
                "CreateDatabase" if !db.is_empty() => {
                    run_statement(
                        engine.as_ref(),
                        Statement::CreateDatabase {
                            name: db.clone(),
                            if_not_exists: conflict == Some(0),
                        },
                        sid,
                    )
                    .await
                }
                "GetDatabase" if !db.is_empty() => {
                    let exists = engine
                        .as_ref()
                        .and_then(|eng| eng.catalog().list_databases().ok())
                        .map(|dbs| dbs.iter().any(|d| d.eq_ignore_ascii_case(&db)))
                        .unwrap_or(false);
                    if exists {
                        CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        }
                    } else {
                        CommonResponse {
                            error_code: 3021, // DB_NOT_EXIST
                            error_msg: format!("Database: {db} doesn't exist."),
                            session_id: sid,
                        }
                    }
                }
                "DropDatabase" if !db.is_empty() => {
                    run_statement(
                        engine.as_ref(),
                        Statement::DropDatabase {
                            name: db.clone(),
                            if_exists: conflict == Some(0),
                        },
                        sid,
                    )
                    .await
                }
                "GetTable" if !name2.is_empty() => {
                    let full = qualify(&name2);
                    let exists = engine
                        .as_ref()
                        .and_then(|e| e.catalog().get_table_by_name(&full).ok().flatten())
                        .is_some();
                    if exists {
                        CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        }
                    } else {
                        CommonResponse {
                            error_code: 3022, // TABLE_NOT_EXIST
                            error_msg: format!("Table: {name2} doesn't exist."),
                            session_id: sid,
                        }
                    }
                }
                "DropTable" if !name2.is_empty() => {
                    let full = qualify(&name2);
                    let if_exists = conflict == Some(0);
                    // Straight to the executor: the statement is already fully
                    // described here, and formatting it back into SQL only to
                    // parse it again cost every drop a parse plus a plan.
                    run_drop_table(engine.as_ref(), &full, if_exists, sid).await
                }
                "DropIndex" if !name3.is_empty() => {
                    run_drop_index(
                        engine.as_ref(),
                        &name3.to_ascii_lowercase(),
                        (!name2.is_empty()).then(|| qualify(&name2)),
                        conflict == Some(0),
                        sid,
                    )
                    .await
                }
                // `GetDatabase`, `GetTable`, `CreateIndex` have no engine
                // side effect for the operations the SDK performs on the
                // default database.
                _ => CommonResponse {
                    error_code: OK,
                    error_msg: "OK".into(),
                    session_id: sid,
                },
            };
            Ok(ArmResponse::Common(resp))
        }
        "AddColumns" => {
            let (db, table, cols, sid) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_alter_add_args(&mut ip)?
            };
            let full = full_table_name(&db, &table);
            let defs: Vec<parser::ColumnDef> = cols.iter().map(column_def_of_wire).collect();
            let resp = run_statement(
                engine.as_ref(),
                Statement::AlterTableAdd {
                    table: full,
                    columns: defs,
                },
                sid,
            )
            .await;
            Ok(ArmResponse::Common(resp))
        }
        "DropColumns" => {
            let (db, table, names, sid) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_alter_drop_args(&mut ip)?
            };
            let full = full_table_name(&db, &table);
            let mut resp = CommonResponse {
                error_code: OK,
                error_msg: "OK".into(),
                session_id: sid,
            };
            for name in names {
                resp = run_statement(
                    engine.as_ref(),
                    Statement::AlterTableDropColumn {
                        table: full.clone(),
                        column: name.to_ascii_lowercase(),
                    },
                    sid,
                )
                .await;
                if resp.error_code != OK {
                    break;
                }
            }
            Ok(ArmResponse::Common(resp))
        }
        "ShowSegments" => {
            let (sid, db, table) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_table_args(&mut ip)?
            };
            // The request names its database; the handler used to ignore it and
            // resolve the bare table against the session's current database, so
            // a request for another database answered that database's same-named
            // table and still reported success.
            let _ = sid;
            let table = qualify(&db, &table);
            // Same reason as `ListDatabase`: the segment layer is a catalog
            // read.
            let rows = match engine {
                Some(e) => text_cells(show_segments_rows(e, table.clone()).await),
                None => text_cells(Vec::new()),
            };
            let columns: Vec<String> = SHOW_SEGMENTS_COLUMNS
                .iter()
                .map(|c| c.to_string())
                .collect();
            let types: Vec<String> = SHOW_SEGMENTS_TYPES.iter().map(|t| t.to_string()).collect();
            let resp = select_response_from_typed(&columns, &types, &rows);
            Ok(ArmResponse::Select(resp))
        }
        "ShowBlocks" => {
            let (sid, db, table, segment) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_block_args(&mut ip)?
            };
            let _ = sid;
            let table = qualify(&db, &table);
            // Same reason as `ListDatabase`.
            let rows = match engine {
                Some(e) => {
                    text_cells(show_blocks_rows(e, table.clone(), segment.max(0) as u32).await)
                }
                None => text_cells(Vec::new()),
            };
            let columns: Vec<String> = SHOW_BLOCKS_COLUMNS.iter().map(|c| c.to_string()).collect();
            let types: Vec<String> = SHOW_BLOCKS_TYPES.iter().map(|t| t.to_string()).collect();
            let resp = select_response_from_typed(&columns, &types, &rows);
            Ok(ArmResponse::Select(resp))
        }
        "ShowColumns" => {
            let (_sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let db = fields.get(&1).cloned().unwrap_or_default();
            let table = fields.get(&2).cloned().unwrap_or_default();
            let full = full_table_name(&db, &table);
            let resp = match &engine {
                Some(eng) => match eng
                    .execute_parsed(
                        vec![Statement::ShowTableColumns {
                            table: full.clone(),
                        }],
                        "",
                    )
                    .await
                {
                    Ok(rs) => {
                        let mut rows: Vec<Vec<Value>> = Vec::new();
                        for r in rs {
                            if let QueryResult::Rows { rows: rw, .. } = r {
                                rows = rw.rows();
                            }
                        }
                        // The SQL renderer marks an absent comment
                        // `(empty)`; the SDK sees an empty string.
                        for row in rows.iter_mut() {
                            if let Some(Value::Str(c)) = row.get_mut(3) {
                                if c == "(empty)" {
                                    c.clear();
                                }
                            }
                        }
                        select_response_from_typed(
                            &[
                                "name".to_string(),
                                "type".to_string(),
                                "default".to_string(),
                                "comment".to_string(),
                            ],
                            &vec!["VARCHAR".to_string(); 4],
                            &rows,
                        )
                    }
                    Err(e) => SelectResponseWire {
                        error_code: e.status_code(),
                        error_msg: e.to_string(),
                        column_defs: Vec::new(),
                        column_fields: Vec::new(),
                        extra_result: String::new(),
                    },
                },
                None => SelectResponseWire {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    column_defs: Vec::new(),
                    column_fields: Vec::new(),
                    extra_result: String::new(),
                },
            };
            Ok(ArmResponse::Select(resp))
        }
        "ListTable" => {
            let (_sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let db = fields.get(&1).cloned().unwrap_or_default();
            let prefix = format!("{db}.");
            // Same reason as `ListDatabase`: the catalog walk is RocksDB I/O.
            let names: Vec<String> = match engine {
                Some(eng) => executor::scheduler()
                    .spawn_blocking(move || eng.catalog().list_tables())
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| db.is_empty() || t.name.starts_with(&prefix))
                    .map(|t| {
                        if db.is_empty() {
                            t.name
                        } else {
                            t.name.trim_start_matches(&prefix).to_string()
                        }
                    })
                    .collect(),
                None => Vec::new(),
            };
            Ok(ArmResponse::List(names))
        }
        "ShowDatabase" => {
            let (_sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let db = fields.get(&1).cloned().unwrap_or_default();
            let prefix = format!("{db}.");
            // Same reason as `ListDatabase`.
            let table_count = match engine {
                Some(eng) => executor::scheduler()
                    .spawn_blocking(move || eng.catalog().list_tables())
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| db.is_empty() || t.name.starts_with(&prefix))
                    .count() as i64,
                None => 0,
            };
            // Identifiers are normalised to lower case, so `SHOW DATABASE`
            // echoes the canonical name even for `"DEFAULT_DB"`.
            Ok(ArmResponse::ShowDatabase {
                name: db.to_ascii_lowercase(),
                table_count,
                comment: String::new(),
            })
        }
        "ShowCurrentNode" => {
            {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                skip_struct(&mut ip)?;
            }
            let (node_role, server_status) = peer.node_state();
            Ok(ArmResponse::ShowCurrentNode {
                node_role,
                server_status,
            })
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Secondary and full-text indexes.
async fn dispatch_index(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "ShowIndex" => {
            let (db, table, index_name, _sid) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_show_index_args(&mut ip)?
            };
            let full = full_table_name(&db, &table);
            // Same reason as `ListDatabase`: these are catalog reads.
            let probe = full.clone();
            let index_name_owned = index_name.clone();
            let found = match engine {
                Some(eng) => {
                    executor::scheduler()
                        .spawn_blocking(move || {
                            let im = eng
                                .catalog()
                                .indexes_of_table(&probe)
                                .ok()?
                                .into_iter()
                                .find(|im| im.name.eq_ignore_ascii_case(&index_name_owned))?;
                            let comment = eng.index_comment(&probe, &im.name).unwrap_or_default();
                            let info = eng.show_index_info(&probe, &im.name);
                            Some((im, comment, info))
                        })
                        .await
                }
                None => None,
            };
            let (code, msg, name, kind, cols, comment, info) = match found {
                Some((im, comment, info)) => (
                    0i64,
                    "OK".to_string(),
                    im.name,
                    im.index_type,
                    im.column,
                    comment,
                    info,
                ),
                None => (
                    3023i64,
                    format!("index '{index_name}' does not exist"),
                    index_name.clone(),
                    String::new(),
                    String::new(),
                    String::new(),
                    None,
                ),
            };
            Ok(ArmResponse::ShowIndex {
                db,
                table,
                index: name,
                comment,
                error_code: code,
                error_msg: msg,
                index_type: kind,
                columns: cols,
                other_parameters: info.as_ref().map(|i| i.other_parameters.clone()),
                store_dir: info.as_ref().map(|i| i.store_dir.clone()),
                segment_index_count: info.as_ref().map(|i| i.segment_index_count.to_string()),
                column_id: info.as_ref().map(|i| i.column_id.clone()),
            })
        }
        // Database / table / index lifecycle RPCs that return a plain
        // `CommonResponse`.
        "ListIndex" => {
            let (_sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            // `ListIndexRequest { 1: db_name, 2: table_name, ... }`: the
            // database has to name the table, or a bare name resolved against
            // the session's database and listed another database's indexes for
            // the same table name.
            let db = fields.get(&1).cloned().unwrap_or_default();
            let table = qualify(&db, &fields.get(&2).cloned().unwrap_or_default());
            // Same reason as `ListDatabase`: both branches walk the catalog
            // store, and an empty table walks all of it.
            let listed = match engine {
                Some(eng) => {
                    let named = table.clone();
                    executor::scheduler()
                        .spawn_blocking(move || {
                            // An empty table means "every index"; a named one
                            // resolves through the per-table directory.
                            if named.is_empty() {
                                eng.catalog().list_indexes()
                            } else {
                                eng.catalog().indexes_of_table(&named)
                            }
                        })
                        .await
                        .unwrap_or_default()
                }
                None => Vec::new(),
            };
            let names: Vec<String> = listed
                .into_iter()
                .filter(|im| {
                    table.is_empty()
                        || im.table == table
                        || im.table.ends_with(&format!(".{table}"))
                })
                .map(|im| im.name)
                .collect();
            Ok(ArmResponse::List(names))
        }
        "CreateIndex" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                let r = read_create_index_args(&mut ip)?;
                if std::env::var_os("INF_DEBUG_SQL").is_some() {
                    eprintln!("[CREATEINDEX] {r:?}");
                }
                r
            };
            let full = full_table_name(&req.db_name, &req.table_name);
            let target = req.function.clone().unwrap_or_else(|| req.column.clone());
            let resp = if target.is_empty() {
                CommonResponse {
                    error_code: OK,
                    error_msg: "OK".into(),
                    session_id: req.session_id,
                }
            } else {
                // Identifiers are case-insensitive; the catalog keeps the
                // canonical lower-case spelling.
                let name = req.index_name.to_ascii_lowercase();
                // A tree, not a statement string: `index_name`, `target`,
                // `index_type` and every parameter come from the client. The
                // target still gets the parser's validation (see `index_target`).
                let column = match index_target(&target) {
                    Ok(c) => c,
                    Err(msg) => {
                        return Ok(ArmResponse::Common(CommonResponse {
                            error_code: 3013,
                            error_msg: msg,
                            session_id: req.session_id,
                        }))
                    }
                };
                let stmt = Statement::CreateIndex {
                    name: name.clone(),
                    table: full.clone(),
                    column,
                    index_type: req.index_type.clone(),
                    opts: index_params(&req.params),
                    if_not_exists: req.conflict == 0,
                };
                let resp = run_statement(engine.as_ref(), stmt, req.session_id).await;
                if resp.error_code == OK {
                    if let Some(eng) = engine.as_ref() {
                        eng.set_index_comment(&full, &name, &req.index_comment);
                    }
                }
                resp
            };
            Ok(ArmResponse::Common(resp))
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Row writes and the bulk copy paths.
async fn dispatch_write(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "Delete" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_delete_args(&mut ip)?
            };
            let (code, msg, deleted) = match &engine {
                Some(eng) => {
                    match eng.execute_parsed(vec![req.into_statement()], "").await {
                        Ok(rs) => {
                            let deleted = rs
                                .into_iter()
                                .map(|r| {
                                    if let QueryResult::Deleted { count } = r {
                                        count as i64
                                    } else {
                                        0
                                    }
                                })
                                .sum::<i64>();
                            (OK, "OK".to_string(), deleted.max(0))
                        }
                        // A missing table is a request error, not `0 rows`.
                        Err(e) => (e.status_code(), e.to_string(), 0),
                    }
                }
                None => (1, "no engine bound".to_string(), 0),
            };
            Ok(ArmResponse::Delete {
                error_code: code,
                error_msg: msg,
                deleted_rows: deleted,
            })
        }
        "Update" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_update_args(&mut ip)?
            };
            let resp = {
                let sid = req.session_id;
                match &engine {
                    Some(eng) => match eng.execute_parsed(vec![req.into_statement()], "").await {
                        Ok(_) => CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        },
                        Err(e) => CommonResponse {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            session_id: sid,
                        },
                    },
                    None => CommonResponse {
                        error_code: 1,
                        error_msg: "no engine bound".into(),
                        session_id: sid,
                    },
                }
            };
            Ok(ArmResponse::Common(resp))
        }
        "Insert" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_insert_args(&mut ip)?
            };
            let sid = req.session_id;
            let table = if req.db_name.is_empty() {
                req.table_name.clone()
            } else {
                format!("{}.{}", req.db_name, req.table_name)
            };
            // Rows that share a column list are batched into one statement.
            let mut resp = CommonResponse {
                error_code: OK,
                error_msg: "OK".into(),
                session_id: sid,
            };
            // The reference rejects a single INSERT batch above one
            // block's worth of rows (8192).
            if req.rows.is_empty() {
                resp = CommonResponse {
                    error_code: 3014,
                    error_msg: "insert without values".into(),
                    session_id: sid,
                };
            } else if req.rows.len() > 8192 {
                resp = CommonResponse {
                    error_code: 3014,
                    error_msg: "Insert batch row limit shouldn't more than 8193".into(),
                    session_id: sid,
                };
            } else if req.rows.iter().any(|(cols, _)| cols.is_empty()) {
                // An empty row object has no column list: the reference reports
                // a syntax error (the REST handler checks the same thing).
                resp = CommonResponse {
                    error_code: 3013,
                    error_msg: "syntax error: insert row must name a column".into(),
                    session_id: sid,
                };
            }
            // The batch goes straight to the executor: rendering 1000 rows to
            // SQL and re-parsing them cost ~13 ms per batch, more than the
            // insert itself - and a rendered literal had to be escaped for the
            // parser rather than being a value.
            if resp.error_code == OK {
                let mut i = 0usize;
                let mut completed = 0usize;
                while resp.error_code == OK && i < req.rows.len() {
                    let cols = req.rows[i].0.clone();
                    let mut rows_lit: Vec<Vec<parser::Literal>> = Vec::new();
                    while i < req.rows.len() && req.rows[i].0 == cols {
                        rows_lit.push(req.rows[i].1.iter().map(ValueLit::to_literal).collect());
                        i += 1;
                    }
                    let cols_opt = if cols.is_empty() {
                        None
                    } else {
                        Some(cols.as_slice())
                    };
                    // `insert_literals_inner` is awaited **on this task**: not
                    // bridged with `block_on`, and not wrapped in
                    // `spawn_blocking`. The statement is a mixed workload - it
                    // awaits the WAL, the row allocator and the bottom half,
                    // and it encodes rows and writes index entries - so the
                    // blocking pool would put its waits and its compute in one
                    // concurrency budget (plan §6.6), and `block_on` would park
                    // this worker on a future only other workers can finish.
                    // Awaiting keeps the whole statement a future.
                    let cols_owned: Option<Vec<String>> = cols_opt.map(|c| c.to_vec());
                    resp = match engine.as_ref() {
                        Some(eng) => match eng
                            .insert_literals_retrying(&table, cols_owned.as_deref(), rows_lit)
                            .await
                        {
                            Ok(result) => {
                                if let QueryResult::Inserted { count } = result {
                                    completed += count;
                                }
                                CommonResponse {
                                    error_code: OK,
                                    error_msg: "OK".into(),
                                    session_id: sid,
                                }
                            }
                            Err(e) => {
                                let error = e.with_write_progress(completed, req.rows.len());
                                CommonResponse {
                                    error_code: error.status_code(),
                                    error_msg: error.to_string(),
                                    session_id: sid,
                                }
                            }
                        },
                        None => CommonResponse {
                            error_code: 1,
                            error_msg: "no engine bound".into(),
                            session_id: sid,
                        },
                    };
                }
            }
            Ok(ArmResponse::Common(resp))
        }
        "Export" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_export_args(&mut ip)?
            };
            let full = full_table_name(&req.db, &req.table);
            let format = match req.file_type {
                1 => "JSON",
                2 => "JSONL",
                3 => "FVECS",
                _ => "CSV",
            };
            // `limit` is the total number of rows, `row_limit` the size
            // of each part: the reference writes the first `row_limit`
            // rows to `<file>` and the rest to `<file>.part1`, `.part2`…
            let total = (req.limit > 0).then_some(req.limit);
            let part = (req.row_limit > 0).then_some(req.row_limit);
            let mut written = 0i64;
            let mut index = 0i64;
            let mut resp = CommonResponse {
                error_code: OK,
                error_msg: "OK".into(),
                session_id: req.session_id,
            };
            loop {
                let remaining = total.map(|t| t - written);
                if remaining.is_some_and(|r| r <= 0) {
                    break;
                }
                let take = match (part, remaining) {
                    (Some(p), Some(r)) => p.min(r),
                    (Some(p), None) => p,
                    (None, Some(r)) => r,
                    (None, None) => 0,
                };
                let path = if index == 0 {
                    req.file.clone()
                } else {
                    format!("{}.part{index}", req.file)
                };
                // A tree, not a statement string: `path` and `delimiter` come
                // from the client, and text would let them carry a `;`.
                let mut opts = vec![
                    ("DELIMITER".to_string(), req.delimiter.clone()),
                    ("FORMAT".to_string(), format.to_string()),
                    ("OFFSET".to_string(), (req.offset + written).to_string()),
                ];
                if take > 0 {
                    opts.push(("LIMIT".to_string(), take.to_string()));
                }
                if !req.columns.is_empty() {
                    opts.push(("COLUMNS".to_string(), req.columns.join(",")));
                }
                let Some(eng) = engine.as_ref() else {
                    resp = CommonResponse {
                        error_code: 1,
                        error_msg: "no engine bound".into(),
                        session_id: req.session_id,
                    };
                    break;
                };
                let stmt = Statement::Copy {
                    table: full.clone(),
                    from: false,
                    path,
                    opts,
                };
                match eng.execute_parsed(vec![stmt], "").await {
                    Ok(rs) => {
                        let n = rs
                            .into_iter()
                            .map(|r| match r {
                                QueryResult::Inserted { count } => count as i64,
                                _ => 0,
                            })
                            .max()
                            .unwrap_or(0);
                        resp = CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: req.session_id,
                        };
                        written += n;
                        if n == 0 || part.is_none() {
                            break;
                        }
                        index += 1;
                    }
                    Err(e) => {
                        resp = CommonResponse {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            session_id: req.session_id,
                        };
                        break;
                    }
                }
            }
            Ok(ArmResponse::Common(resp))
        }
        "Import" => {
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_import_args(&mut ip)?
            };
            let table = if req.db.is_empty() {
                req.table.clone()
            } else {
                format!("{}.{}", req.db, req.table)
            };
            let format = match req.file_type {
                1 => "JSON",
                2 => "JSONL",
                3 => "FVECS",
                _ => "CSV",
            };
            // C++ takes `delimiter[0]` and zsv treats NUL as `,`; an
            // unset SDK option serialises as a single NUL byte.
            let delimiter = match req.delimiter.chars().next() {
                Some(c) if c != '\0' => c.to_string(),
                _ => ",".to_string(),
            };
            // A tree, not a statement string: `file` and `delimiter` come from
            // the client. `HEADER` is carried as an option; the reference's
            // CSV reader consumes it (it validates and drops the first line).
            let opts = vec![
                ("DELIMITER".to_string(), delimiter),
                ("FORMAT".to_string(), format.to_string()),
                ("HEADER".to_string(), req.has_header.to_string()),
            ];
            let stmt = Statement::Copy {
                table,
                from: true,
                path: req.file.clone(),
                opts,
            };
            let resp = match engine.as_ref() {
                Some(eng) => match eng.execute_parsed(vec![stmt], "").await {
                    Ok(_) => CommonResponse {
                        error_code: OK,
                        error_msg: "OK".into(),
                        session_id: req.session_id,
                    },
                    Err(e) => CommonResponse {
                        error_code: e.status_code(),
                        error_msg: e.to_string(),
                        session_id: req.session_id,
                    },
                },
                None => CommonResponse {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    session_id: req.session_id,
                },
            };
            Ok(ArmResponse::Common(resp))
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Select and Explain.
async fn dispatch_query(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "Select" => {
            let rpc_started = std::time::Instant::now();
            let req = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                match read_select_args(&mut ip) {
                    Ok((_r, bad)) if !bad.is_empty() => {
                        let resp = SelectResponseWire {
                            error_code: 7012,
                            error_msg: bad[0].clone(),
                            column_defs: Vec::new(),
                            column_fields: Vec::new(),
                            extra_result: String::new(),
                        };
                        return Ok(ArmResponse::Select(resp));
                    }
                    Ok((r, _)) => r,
                    // A malformed select list is reported through the
                    // SelectResponse (the SDK turns error_code into an
                    // InfinityException), not a thrift exception.
                    Err(e) => {
                        let resp = SelectResponseWire {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            column_defs: Vec::new(),
                            column_fields: Vec::new(),
                            extra_result: String::new(),
                        };
                        // The request was fully consumed: reply with the
                        // validation error and keep the connection alive
                        // (closing here makes SDKs mark it dead even
                        // though the error was delivered).
                        return Ok(ArmResponse::Select(resp));
                    }
                }
            };
            let err = |msg: String| SelectResponseWire {
                error_code: 1,
                error_msg: msg,
                column_defs: Vec::new(),
                column_fields: Vec::new(),
                extra_result: String::new(),
            };
            // The display text `SHOW QUERIES` records; the statement itself
            // is executed as a tree (`into_statement`), never as this text.
            let display = req.to_sql();
            if std::env::var_os("INF_DEBUG_SQL").is_some() {
                eprintln!("[SELECT] {display}");
            }
            let exec_started = std::time::Instant::now();
            let srv_started = exec_started;
            // Plain projection over one table with no other clause: the
            // engine hands back typed column buffers and the writer packs
            // them without a `Value` per cell.
            // `select_columns_of` takes the tree; `star` and the projection
            // names stay as the request carried them.
            let batching_stmt = req.clone().into_statement();
            let batch_resp = match &engine {
                Some(eng) if !req.total_hits => eng
                    .select_columns_of(&batching_stmt, &display)
                    .ok()
                    .flatten()
                    .and_then(|batch| {
                        let mut columns = batch.columns.clone();
                        if !req.star && req.names.len() == columns.len() {
                            columns = req.names.clone();
                        } else if req.star
                            && !req.names.is_empty()
                            && columns.len() >= req.names.len()
                        {
                            let start = columns.len() - req.names.len();
                            for (i, n) in req.names.iter().enumerate() {
                                columns[start + i] = n.clone();
                            }
                        }
                        let types =
                            declared_types(eng, &qualify(&req.db_name, &req.table_name), &columns);
                        // An output alias can shadow a table column of another
                        // type; only pack the buffer when its family matches.
                        batch_is_directly_packable(&columns, &types, &batch)
                            .then(|| select_response_from_batch(&columns, &types, &batch))
                    }),
                _ => None,
            };
            let resp = match batch_resp {
                Some(resp) => resp,
                None => match &engine {
                    Some(eng) => match eng
                        .execute_parsed(vec![req.clone().into_statement()], &display)
                        .await
                    {
                        Ok(rs) => {
                            let mut columns: Vec<String> = Vec::new();
                            // The result arrives column-major: the writer below
                            // packs these buffers directly instead of walking a
                            // `Value` per cell.
                            let mut block = Batch::default();
                            for r in rs {
                                if let QueryResult::Rows {
                                    columns: c,
                                    rows: rw,
                                } = r
                                {
                                    columns = c;
                                    block = rw;
                                }
                            }
                            if std::env::var_os("INF_DEBUG_SQL").is_some() {
                                eprintln!(
                                    "[COLS] star={} req={:?} got={:?}",
                                    req.star, req.items, columns
                                );
                            }
                            if std::env::var_os("INF_DEBUG_SQL").is_some() {
                                eprintln!(
                                    "[COLS] star={} req={:?} got={:?}",
                                    req.star, req.items, columns
                                );
                            }
                            // A projected expression is named by the SQL
                            // text the client sent (`(c1 + c2)`).
                            if !req.star && req.names.len() == columns.len() {
                                columns = req.names.clone();
                            } else if req.star
                                && !req.names.is_empty()
                                && columns.len() >= req.names.len()
                            {
                                // `SELECT *, distance()`: only the trailing
                                // expression columns are renamed.
                                let start = columns.len() - req.names.len();
                                for (i, n) in req.names.iter().enumerate() {
                                    columns[start + i] = n.clone();
                                }
                            }
                            let exec_elapsed = exec_started.elapsed();
                            let encode_started = std::time::Instant::now();
                            let types = declared_types(
                                eng,
                                &qualify(&req.db_name, &req.table_name),
                                &columns,
                            );
                            // Scalar, text and embedding columns are packed
                            // straight from their own column buffers; tensor /
                            // sparse columns still take the `Value` writer.
                            let mut resp = if batch_is_directly_packable(&columns, &types, &block) {
                                select_response_from_batch(&columns, &types, &block)
                            } else {
                                select_response_from_typed(&columns, &types, &block.rows())
                            };
                            if std::env::var_os("INF_DEBUG_SEL").is_some() {
                                eprintln!(
                                    "[SEL] rows={} exec={:?} encode={:?}",
                                    block.row_count,
                                    exec_elapsed,
                                    encode_started.elapsed()
                                );
                            }
                            if req.total_hits {
                                // The count is the result set *before*
                                // LIMIT/OFFSET.
                                let mut all = req.clone();
                                all.limit = None;
                                all.offset = None;
                                let total = eng
                                    .execute_parsed(vec![all.into_statement()], &display)
                                    .await
                                    .map(|rs| {
                                        rs.into_iter()
                                            .map(|r| {
                                                if let QueryResult::Rows { rows, .. } = r {
                                                    rows.len()
                                                } else {
                                                    0
                                                }
                                            })
                                            .sum::<usize>()
                                    })
                                    .unwrap_or(0);
                                resp.extra_result = format!("{{\"total_hits_count\":{total}}}");
                            }
                            resp
                        }
                        // Keep the engine's C++ error code (3023, 3053, …)
                        // so SDK assertions on `args[0]` hold.
                        Err(e) => SelectResponseWire {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            column_defs: Vec::new(),
                            column_fields: Vec::new(),
                            extra_result: String::new(),
                        },
                    },
                    None => err("no engine bound".into()),
                },
            };
            if std::env::var_os("INF_SERVER_TIMER").is_some() {
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                eprintln!(
                    "[SRV] plan_ms {:.3} search_ms {:.3} ser_ms 0.000 total_ms {:.3}",
                    ms(srv_started.duration_since(rpc_started)),
                    ms(srv_started.elapsed()),
                    ms(rpc_started.elapsed())
                );
            }
            Ok(ArmResponse::Select(resp))
        }
        // Lifecycle / maintenance RPCs returning a plain `CommonResponse`.
        // `Flush` persists table data into the C++ block layout and the
        // indexes into their chunk files, which is what the restart
        // harness inspects on disk.
        // `Flush` persists table data into the C++ block layout and the
        // indexes into their chunk files, which is what the restart
        // harness inspects on disk. `Cleanup` removes the mirrors of
        // dropped tables/indexes, so it flushes too.
        "Explain" => {
            let (req, etype) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_explain_args(&mut ip)?
            };
            let kind = match etype {
                6 => parser::ExplainKind::Fragment,
                _ => parser::ExplainKind::Physical,
            };
            // The inner statement is a tree, and `EXPLAIN` wraps it as one:
            // the plan is computed from the AST, not from a rendered string.
            let stmt = Statement::Explain {
                kind,
                inner: Box::new(req.clone().into_statement()),
            };
            let resp = match engine.as_ref() {
                Some(eng) => match eng.execute_parsed(vec![stmt], &req.to_sql()).await {
                    Ok(rs) => {
                        let mut rows: Vec<Vec<Value>> = Vec::new();
                        for r in rs {
                            if let QueryResult::Rows { rows: rw, .. } = r {
                                rows = rw.rows();
                            }
                        }
                        select_response_from_typed(&["explain".to_string()], &[], &rows)
                    }
                    Err(e) => SelectResponseWire {
                        error_code: e.status_code(),
                        error_msg: e.to_string(),
                        column_defs: Vec::new(),
                        column_fields: Vec::new(),
                        extra_result: String::new(),
                    },
                },
                None => SelectResponseWire {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    column_defs: Vec::new(),
                    column_fields: Vec::new(),
                    extra_result: String::new(),
                },
            };
            Ok(ArmResponse::Select(resp))
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Flush, cleanup, compaction, optimize and the config knobs.
async fn dispatch_maintenance(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "Flush" | "Cleanup" => {
            let (sid, _) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let resp = match engine.as_ref() {
                Some(eng) => match if name == "Cleanup" {
                    eng.cleanup().await
                } else {
                    eng.flush().await
                } {
                    Ok(()) => CommonResponse {
                        error_code: OK,
                        error_msg: "OK".into(),
                        session_id: sid,
                    },
                    Err(e) => CommonResponse {
                        error_code: e.status_code(),
                        error_msg: e.to_string(),
                        session_id: sid,
                    },
                },
                None => CommonResponse {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    session_id: sid,
                },
            };
            Ok(ArmResponse::Common(resp))
        }
        // `Compact` merges the table's segments into one.
        "Compact" => {
            let (sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let (db, table) = (
                fields.get(&2).cloned().unwrap_or_default(),
                fields.get(&3).cloned().unwrap_or_default(),
            );
            let full = full_table_name(&db, &table);
            // Await the async half: `compact_table` bridges it with
            // `block_on`, which parks this worker for the whole merge. Same
            // reason as `insert_literals_inner` above.
            let resp = match engine.as_ref() {
                Some(eng) => match eng.compact_table(&full).await {
                    Ok(()) => CommonResponse {
                        error_code: OK,
                        error_msg: "OK".into(),
                        session_id: sid,
                    },
                    Err(e) => CommonResponse {
                        error_code: e.status_code(),
                        error_msg: e.to_string(),
                        session_id: sid,
                    },
                },
                None => CommonResponse {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    session_id: sid,
                },
            };
            Ok(ArmResponse::Common(resp))
        }
        // Database snapshots are stored as one blob per database; a
        // `RestoreSnapshot` with `scope="database"` restores it (the
        // table scope falls through to the SQL statement).
        "Optimize"
        | "Command"
        | "AlterIndex"
        | "DumpIndex"
        | "CreateTableSnapshot"
        | "DropSnapshot"
        | "RenameTable" => {
            let (sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let get = |id: i16| fields.get(&id).cloned().unwrap_or_default();
            let resp = if name == "RenameTable" {
                let (db, table, new_name) = (get(1), get(2), get(3));
                let full = full_table_name(&db, &table);
                // The name is the client's, and the text path used to hand it
                // to the parser — which rejected `123` (a number, not a name)
                // with `expected table name`. Building the tree skips that, so
                // the fragment is parsed once here to keep the check.
                match rename_target(&new_name) {
                    Ok(new_name) => {
                        run_statement(
                            engine.as_ref(),
                            Statement::RenameTable {
                                table: full,
                                new_name,
                            },
                            sid,
                        )
                        .await
                    }
                    Err(msg) => CommonResponse {
                        error_code: 3013,
                        error_msg: msg,
                        session_id: sid,
                    },
                }
            } else if name == "CreateTableSnapshot" {
                // {1: session_id, 2: db, 3: table, 4: snapshot}
                let (db, table, snap) = (get(2), get(3), get(4));
                run_statement(
                    engine.as_ref(),
                    Statement::CreateSnapshot {
                        name: snap,
                        table: full_table_name(&db, &table),
                    },
                    sid,
                )
                .await
            } else if name == "DropSnapshot" {
                // {1: session_id, 2: snapshot}
                run_statement(
                    engine.as_ref(),
                    Statement::DropSnapshot { name: get(2) },
                    sid,
                )
                .await
            } else if name == "DumpIndex" {
                // `DumpIndexRequest` is the one request whose session id
                // comes last: {1: db, 2: table, 3: index, 4: session_id}
                // (`thrift/infinity.thrift:685`).
                let (db, table, index_name) = (get(1), get(2), get(3));
                let full = full_table_name(&db, &table);
                match engine.as_ref() {
                    Some(eng) => match eng.dump_index_transaction(&full, &index_name).await {
                        Ok(()) => CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        },
                        Err(e) => CommonResponse {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            session_id: sid,
                        },
                    },
                    None => CommonResponse {
                        error_code: 1,
                        error_msg: "no engine bound".into(),
                        session_id: sid,
                    },
                }
            } else if name == "Optimize" {
                // Merge the index chunks that earlier memory dumps left
                // behind, as the reference's optimize does.
                match engine.as_ref() {
                    Some(eng) => match eng.optimize_indexes_async().await {
                        Ok(()) => CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        },
                        Err(e) => CommonResponse {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            session_id: sid,
                        },
                    },
                    None => CommonResponse {
                        error_code: 1,
                        error_msg: "no engine bound".into(),
                        session_id: sid,
                    },
                }
            } else {
                CommonResponse {
                    error_code: OK,
                    error_msg: "OK".into(),
                    session_id: sid,
                }
            };
            Ok(ArmResponse::Common(resp))
        }
        "SetConfig" => {
            let (sid, name, value, kind) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_set_config_args(&mut ip)?
            };
            let resp = match name.to_ascii_lowercase().as_str() {
                // read-only knobs reject any assignment
                "mem_index_capacity" => CommonResponse {
                    error_code: 3076,
                    error_msg: "Invalid command: Config mem_index_capacity is read-only".into(),
                    session_id: sid,
                },
                // `log_level` is a string knob; a number is a type mismatch
                "log_level" if kind != 1 => CommonResponse {
                    error_code: 3010,
                    error_msg: "data type mismatch for config 'log_level'".into(),
                    session_id: sid,
                },
                _ => {
                    let sid2 = sid;
                    match engine.as_ref() {
                        Some(eng) => match eng
                            .execute_parsed(
                                vec![Statement::SetConfig {
                                    key: name.clone(),
                                    value: value.clone(),
                                }],
                                "",
                            )
                            .await
                        {
                            Ok(_) => CommonResponse {
                                error_code: OK,
                                error_msg: "OK".into(),
                                session_id: sid2,
                            },
                            Err(e) => CommonResponse {
                                error_code: e.status_code(),
                                error_msg: e.to_string(),
                                session_id: sid2,
                            },
                        },
                        None => CommonResponse {
                            error_code: 1,
                            error_msg: "no engine bound".into(),
                            session_id: sid2,
                        },
                    }
                }
            };
            Ok(ArmResponse::Common(resp))
        }
        "ShowConfig" => {
            let (_sid, name) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_show_config_args(&mut ip)?
            };
            let value = engine
                .as_ref()
                .and_then(|e| e.config_get(&name))
                // Read-only informational entries the reference always
                // answers, even though nothing sets them.
                .or_else(|| match name.as_str() {
                    "version" => Some("0.0.0".to_string()),
                    "profile" => Some(String::new()),
                    "mem_index_capacity" => Some("0".to_string()),
                    _ => None,
                });
            Ok(ArmResponse::ShowConfig { name, value })
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// Snapshot creation, restore and listing.
async fn dispatch_snapshot(
    name: &str,
    reader: &[u8],
    engine: Option<Arc<Engine>>,
) -> Result<ArmResponse> {
    let mut reader = reader;
    match name {
        "CreateDatabaseSnapshot" | "CreateSystemSnapshot" | "RestoreSnapshot" => {
            let (sid, fields) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_string_request(&mut ip)?
            };
            let get = |id: i16| fields.get(&id).cloned().unwrap_or_default();
            let resp = match engine.as_ref() {
                Some(eng) => {
                    let res = if name == "CreateDatabaseSnapshot" {
                        // `{2: db_name, 3: snapshot_name}`
                        eng.create_database_snapshot(&get(3), &get(2)).await
                    } else if name == "CreateSystemSnapshot" {
                        // `{2: snapshot_name}`
                        eng.create_system_snapshot(&get(2)).await
                    } else if get(3).eq_ignore_ascii_case("system") {
                        // `{2: snapshot_name, 3: scope}`: a system
                        // snapshot nests its tables under each database,
                        // so it has to go through the system restore - a
                        // database restore reads the top-level
                        // `table_snapshots`, which a system snapshot
                        // does not have.
                        eng.restore_system_snapshot(&get(2)).await
                    } else if get(3).eq_ignore_ascii_case("database") {
                        eng.restore_database_snapshot(&get(2)).await
                    } else {
                        eng.execute_parsed(vec![Statement::RestoreSnapshot { name: get(2) }], "")
                            .await
                            .map(|_| ())
                    };
                    match res {
                        Ok(()) => CommonResponse {
                            error_code: OK,
                            error_msg: "OK".into(),
                            session_id: sid,
                        },
                        Err(e) => CommonResponse {
                            error_code: e.status_code(),
                            error_msg: e.to_string(),
                            session_id: sid,
                        },
                    }
                }
                None => CommonResponse {
                    error_code: 1,
                    error_msg: "no engine bound".into(),
                    session_id: sid,
                },
            };
            Ok(ArmResponse::Common(resp))
        }
        // `RenameTable` is executed for real; the rest are engine-level
        // maintenance that the in-memory engine has nothing to do for, so
        // they report success rather than `unknown method`.
        "ShowSnapshot" => {
            let (sid, name) = {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                read_snapshot_args(&mut ip)?
            };
            let _ = sid;
            let known = engine
                .as_ref()
                .and_then(|e| e.snapshot_names().ok())
                .map(|n| n.iter().any(|x| x == &name))
                .unwrap_or(false);
            Ok(ArmResponse::ShowSnapshot { name, found: known })
        }
        "ListSnapshots" => {
            {
                let mut ip = TBinaryInputProtocol::new(&mut reader, true);
                skip_struct(&mut ip)?;
            }
            let names = engine
                .as_ref()
                .and_then(|e| e.snapshot_names().ok())
                .unwrap_or_default();
            Ok(ArmResponse::ListSnapshots(names))
        }
        other => Err(Error::Invalid(format!("unknown method: {other}"))),
    }
}

/// The `ElementType` name the engine expects inside `EMBEDDING(<elem>,<dim>)`.
fn element_type_name(elem: i32) -> &'static str {
    match elem {
        0 => "BIT",
        1 => "UINT8",
        2 => "INT8",
        3 => "INT16",
        4 => "INT32",
        5 => "INT64",
        6 => "FLOAT",
        7 => "FLOAT64",
        8 => "FLOAT16",
        9 => "BFLOAT16",
        _ => "FLOAT",
    }
}

/// Renders a scalar `LogicType` back into the engine's SQL type name.
fn scalar_sql(logic_type: i32) -> String {
    match logic_type {
        0 => "BOOLEAN".into(),
        1 => "TINYINT".into(),
        2 => "SMALLINT".into(),
        3 => "INTEGER".into(),
        4 => "BIGINT".into(),
        5 => "HUGEINT".into(),
        // `Decimal` and `Interval` are on the wire but not in the reference's
        // column-type whitelist (`VerifyColumnDataType`); render their real
        // names so the DDL layer rejects them instead of quietly creating a
        // `VARCHAR` column.
        6 => "DECIMAL".into(),
        7 => "FLOAT".into(),
        8 => "DOUBLE".into(),
        9 => "FLOAT16".into(),
        10 => "BFLOAT16".into(),
        11 => "VARCHAR".into(),
        17 => "DATE".into(),
        18 => "TIME".into(),
        19 => "DATETIME".into(),
        20 => "TIMESTAMP".into(),
        // `Interval` (`LogicType::Interval`, ordinal 21) is rejected by the
        // reference's column-type whitelist.
        21 => "INTERVAL".into(),
        22 => "ARRAY(VARCHAR)".into(),
        23 => "JSON".into(),
        _ => "VARCHAR".into(),
    }
}

/// Renders a `(LogicType, PhysicalType)` pair back into the engine's SQL type
/// text, recursing for array element types.
fn type_sql(logic_type: i32, physical: &PhysicalWire) -> String {
    match physical {
        PhysicalWire::Array {
            element_logic_type,
            element,
        } => format!("ARRAY({})", type_sql(*element_logic_type, element)),
        PhysicalWire::Embedding {
            dimension,
            element_type,
        } => {
            // Tensor / TensorArray / MultiVector share the embedding physical
            // descriptor; the LogicType tells them apart.
            let head = match logic_type {
                13 => "TENSOR",
                14 => "TENSORARRAY",
                16 => "MULTIVECTOR",
                _ => "EMBEDDING",
            };
            format!("{head}({}, {dimension})", element_type_name(*element_type))
        }
        PhysicalWire::Sparse {
            dimension,
            element_type,
            index_type,
        } => format!(
            "SPARSE({}, {}, {dimension})",
            element_type_name(*element_type),
            element_type_name(*index_type)
        ),
        // A scalar array element's descriptor carries no shape.
        PhysicalWire::Scalar(_) | PhysicalWire::None => scalar_sql(logic_type),
    }
}

/// Renders a declared `ColumnDef` back into the engine's SQL type text, so a
/// `CreateTable` RPC preserves the column's real type (embedding included)
/// instead of flattening everything to `VARCHAR`.
fn column_sql_type(c: &ColumnDefWire) -> String {
    type_sql(c.logic_type, &c.physical)
}

/// A wire `ColumnDef` as the parser's [`parser::ColumnDef`], which is what the
/// executor's DDL takes. The declared type keeps its real spelling (embedding
/// and sparse included) instead of being flattened to `VARCHAR`.
fn column_def_of_wire(c: &ColumnDefWire) -> parser::ColumnDef {
    let type_text = column_sql_type(c).to_ascii_uppercase();
    let head = type_text
        .split(['(', ','])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let ty = match head.as_str() {
        "BOOLEAN" | "BOOL" => common::LogicalType::Boolean,
        "TINYINT" => common::LogicalType::TinyInt,
        "SMALLINT" => common::LogicalType::SmallInt,
        "INTEGER" | "INT" => common::LogicalType::Integer,
        "BIGINT" => common::LogicalType::BigInt,
        "FLOAT" => common::LogicalType::Float,
        "DOUBLE" => common::LogicalType::Double,
        "VARCHAR" | "TEXT" => common::LogicalType::Varchar,
        _ => common::LogicalType::Invalid,
    };
    parser::ColumnDef {
        name: c.name.to_ascii_lowercase(),
        ty,
        type_text,
        default: c.default.as_ref().map(ValueLit::to_literal),
        not_null: c.not_null,
        comment: if c.comment.is_empty() {
            None
        } else {
            Some(c.comment.clone())
        },
        sparse_store: None,
    }
}

/// A rename target as the SQL parser used to read it.
///
/// `ALTER TABLE t RENAME TO <new>` went through the parser on the text path,
/// which rejected anything that is not a name (`123` tokenises as a number).
/// The caller now builds `Statement::RenameTable` itself, so the check is
/// applied here with a fragment parse; the canonical (lower-cased) name the
/// parser produced is what the statement should carry.
pub(crate) fn rename_target(new_name: &str) -> std::result::Result<String, String> {
    match parser::parse_one(&format!("ALTER TABLE t RENAME TO {new_name};")) {
        Ok(Statement::RenameTable { new_name, .. }) => Ok(new_name.to_ascii_lowercase()),
        Ok(_) => Err("parse error: unexpected statement".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// True for the identifiers the SQL lexer accepts as an unquoted name.
pub(crate) fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.is_ascii_alphabetic() || c == '_')
        .unwrap_or(false)
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The `CREATE INDEX` target as the SQL parser used to see it.
///
/// The front end now builds `Statement::CreateIndex` directly, so the lexing
/// the parser did for `(column)` has to be reproduced: an invalid name such as
/// `$#%dfva` (an `unexpected character` at tokenise time) or a `;` that starts
/// a second statement was rejected before the executor ever saw it.
/// `parse_expr` is a fragment parser — it parses to an AST and refuses any
/// trailing input; its result is used only as a validation, never executed.
pub(crate) fn index_target(target: &str) -> std::result::Result<String, String> {
    parser::parse_expr(target)
        .map(|_| target.to_string())
        .map_err(|e| e.to_string())
}

/// Index parameters as the parser read them from `WITH (k = v, …)`: a key that
/// is not an identifier was skipped, keys were upper-cased, and — over the API
/// boundary — values were lower-cased (`Infinity::CreateIndex`).
pub(crate) fn index_params(params: &[(String, String)]) -> Vec<(String, String)> {
    params
        .iter()
        .filter(|(k, _)| is_plain_ident(k))
        .map(|(k, v)| (k.to_ascii_uppercase(), v.to_lowercase()))
        .collect()
}

pub async fn run_create_table(engine: Option<&Engine>, req: &CreateTableReq) -> CommonResponse {
    let Some(engine) = engine else {
        return CommonResponse {
            error_code: 1,
            error_msg: "no engine bound".into(),
            session_id: req.session_id,
        };
    };
    // A table needs at least one column (`Status::NoColumnDefined`).
    if req.columns.is_empty() {
        return CommonResponse {
            error_code: 3048,
            error_msg: "no column defined".into(),
            session_id: req.session_id,
        };
    }
    // `ConflictType::kReplace` is not supported by the reference engine.
    if req.conflict == 2 {
        return CommonResponse {
            error_code: 3032,
            error_msg: "not supported: ConflictType::kReplace".into(),
            session_id: req.session_id,
        };
    }
    // A column name must start with a letter and contain only word characters.
    for c in &req.columns {
        if c.name.is_empty() {
            return CommonResponse {
                error_code: 3042, // EMPTY_COLUMN_NAME
                error_msg: "empty column name".into(),
                session_id: req.session_id,
            };
        }
        let valid = c
            .name
            .chars()
            .next()
            .map(|ch| ch.is_ascii_alphabetic())
            .unwrap_or(false)
            && c.name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !valid {
            return CommonResponse {
                error_code: 3005, // INVALID_COLUMN_NAME
                error_msg: format!("invalid column name '{}'", c.name),
                session_id: req.session_id,
            };
        }
    }
    // The column definitions go to the executor as definitions, not as a
    // rendered `CREATE TABLE` body.
    let cols: Vec<parser::ColumnDef> = req.columns.iter().map(column_def_of_wire).collect();
    // `db_name` names the target database; an unqualified table would otherwise
    // land in `default_db`.
    let table = if req.db_name.is_empty() {
        req.table_name.clone()
    } else {
        format!("{}.{}", req.db_name, req.table_name)
    };
    // `ConflictType::kIgnore`: creating an existing table is a no-op. The
    // decision belongs to the executor, **inside** the DDL lock: looking the
    // name up here raced a concurrent create, and 16 parallel `Ignore` creates
    // answered 3017 whenever the lookup missed a table another request was
    // committing (`test_create_or_drop_same_table_in_different_thread`).
    let if_not_exists = req.conflict == 0;
    match engine
        .execute_parsed(
            vec![Statement::CreateTable {
                name: table,
                columns: cols,
                opts: Vec::new(),
                if_not_exists,
            }],
            "",
        )
        .await
    {
        Ok(_) => CommonResponse {
            error_code: OK,
            error_msg: "OK".into(),
            session_id: req.session_id,
        },
        Err(e) => CommonResponse {
            error_code: e.status_code(),
            error_msg: e.to_string(),
            session_id: req.session_id,
        },
    }
}

/// Sends one encoded CALL and decodes its reply.
///
/// The whole exchange is **synchronous**: the thrift codec reads a reply up to
/// the message's own end, and an unframed binary message has no length prefix,
/// so the read cannot be "everything until EOF" - the Thrift server keeps the
/// connection open for the next CALL. A synchronous codec therefore needs a
/// synchronous socket, and the call runs on the blocking pool so a runtime
/// worker is never parked on it.
async fn call_once<T, W, F>(addr: &str, write: W, read: F) -> Result<T>
where
    T: Send + 'static,
    W: FnOnce(&mut Vec<u8>) -> Result<()> + Send + 'static,
    F: FnOnce(&mut std::net::TcpStream) -> Result<T> + Send + 'static,
{
    let addr = addr.to_string();
    executor::scheduler()
        .spawn_blocking(move || {
            let mut stream =
                std::net::TcpStream::connect(&addr).map_err(|e| Error::io(&addr, e))?;
            let mut buf = Vec::new();
            write(&mut buf)?;
            stream.write_all(&buf).map_err(io)?;
            read(&mut stream)
        })
        .await
}

/// A client-side helper used by tests (and, later, by an SDK path).
pub async fn connect(addr: &str, client_version: i64) -> Result<CommonResponse> {
    call_once(
        addr,
        move |buf| write_connect_call(buf, 1, client_version),
        read_connect_reply,
    )
    .await
}

/// A client-side `Disconnect` for the given session.
pub async fn disconnect(addr: &str, session_id: i64) -> Result<CommonResponse> {
    call_once(
        addr,
        move |buf| write_common_call(buf, "Disconnect", 2, session_id),
        read_connect_reply,
    )
    .await
}

/// A client-side `ShowCurrentNode`.
pub async fn show_current_node(addr: &str, session_id: i64) -> Result<ShowCurrentNodeResponse> {
    // `ShowCurrentNodeRequest { 1: session_id }` has the `CommonRequest` shape.
    call_once(
        addr,
        move |buf| write_common_call(buf, "ShowCurrentNode", 3, session_id),
        read_show_current_node_reply,
    )
    .await
}

/// Reads a `ShowCurrentNode` REPLY.
pub fn read_show_current_node_reply(r: &mut impl Read) -> Result<ShowCurrentNodeResponse> {
    let mut i = TBinaryInputProtocol::new(r, true);
    let _msg = i.read_message_begin().map_err(tw)?;
    i.read_struct_begin().map_err(tw)?; // ShowCurrentNode_result
    let success = i.read_field_begin().map_err(tw)?;
    if success.field_type != TType::Struct {
        return Err(Error::Invalid("expected success struct".into()));
    }
    i.read_struct_begin().map_err(tw)?; // ShowCurrentNodeResponse
    let mut response = ShowCurrentNodeResponse::default();
    loop {
        let f = i.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => response.error_code = i.read_i64().map_err(tw)?,
            (Some(2), TType::String) => response.error_msg = i.read_string().map_err(tw)?,
            (Some(3), TType::String) => response.node_role = i.read_string().map_err(tw)?,
            (Some(4), TType::String) => response.server_status = i.read_string().map_err(tw)?,
            _ => i.skip(f.field_type).map_err(tw)?,
        }
        i.read_field_end().map_err(tw)?;
    }
    i.read_struct_end().map_err(tw)?;
    Ok(response)
}

/// A client-side `CreateTable`.
pub async fn create_table(addr: &str, req: &CreateTableReq) -> Result<CommonResponse> {
    let req = req.clone();
    call_once(
        addr,
        move |buf| write_create_table_call(buf, 1, &req),
        read_connect_reply,
    )
    .await
}

// -------- columnar result encoding (SelectResponse `column_fields`) --------

/// A `ColumnField` (from `thrift/infinity.thrift`): one result column as opaque
/// binary vectors plus a null bitmask.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnField {
    pub column_type: i32,
    pub column_name: String,
    pub column_vectors: Vec<Vec<u8>>,
    pub bitmasks: Vec<bool>,
}

/// IEEE-754 binary16 of an `f32` (round to nearest even), enough for the wire.
fn f32_to_f16_bits(f: f32) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        return sign;
    }
    if exp >= 31 {
        return sign | 0x7c00;
    }
    let half = sign | ((exp as u16) << 10) | ((mant >> 13) as u16);
    let rest = mant & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && half & 1 == 1) {
        half + 1
    } else {
        half
    }
}

/// Maps an element-type name (`FLOAT`, `INT8`, `DOUBLE`, …) to the SDK's
/// `ElementType` ordinal.
fn element_type_code(elem: &str) -> i32 {
    if elem.contains("UINT8") {
        1
    } else if elem.contains("INT8") || elem.contains("TINYINT") {
        2
    } else if elem.contains("INT16") {
        3
    } else if elem.contains("INT32") || elem == "INT" {
        4
    } else if elem.contains("INT64") {
        5
    } else if elem.contains("FLOAT64") || elem.contains("DOUBLE") {
        7
    } else if elem.contains("BFLOAT16") {
        9
    } else if elem.contains("FLOAT16") {
        8
    } else if elem.contains("BIT") {
        0
    } else {
        6 // Float32
    }
}

/// Parses `EMBEDDING(<elem>,<dim>)` / `VECTOR(...)` into the wire descriptor
/// `(dimension, element_type)` using the SDK's `ElementType` codes.
fn embedding_info(type_text: &str) -> Option<(i32, i32)> {
    let up = type_text.to_ascii_uppercase();
    if !(up.starts_with("EMBEDDING") || up.starts_with("VECTOR")) {
        return None;
    }
    let inner = up.split_once('(')?.1.trim_end_matches(')').to_string();
    let mut parts = inner.split(',');
    let elem = parts.next()?.trim().to_string();
    let dim: i32 = parts.next()?.trim().parse().ok()?;
    Some((dim, element_type_code(&elem)))
}

/// `LogicType.Embedding` (SDK ordinal) — announced for vector columns.
const LOGIC_EMBEDDING: i32 = 12;

/// `LogicType.Sparse` (SDK ordinal) — announced for sparse columns.
const LOGIC_SPARSE: i32 = 15;

/// `LogicType.Array` (SDK ordinal) — announced for array columns.
const LOGIC_ARRAY: i32 = 22;

// -------- date/time helpers (the SDK expects epoch days/seconds) --------

/// Days from 1970-01-01 for a proleptic-Gregorian civil date (Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parses `YYYY-MM-DD` into days since the epoch (`ColumnDate`'s wire form).
fn date_to_days(s: &str) -> Option<i32> {
    let mut it = s.trim().split(['-', '/']);
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    i32::try_from(days_from_civil(y, m, d)).ok()
}

/// Parses `HH:MM:SS` into seconds since midnight (`ColumnTime`'s wire form).
fn time_to_secs(s: &str) -> Option<i32> {
    let mut it = s.trim().split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next().unwrap_or("0").parse().ok()?;
    let sec: i64 = it.next().unwrap_or("0").parse().ok()?;
    i32::try_from(h * 3600 + m * 60 + sec).ok()
}

/// Splits `YYYY-MM-DD HH:MM:SS` into (epoch days, seconds of day).
fn datetime_to_pair(s: &str) -> Option<(i32, i32)> {
    let (d, t) = s.trim().split_once([' ', 'T'])?;
    Some((date_to_days(d)?, time_to_secs(t)?))
}

/// The wire shape of one result column, resolved from its declared type text.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ColKind {
    /// Packed as the given `ColumnType` (scalars, JSON, date/time).
    Scalar(i32),
    /// Vector column: `(dimension, element_type)` as a raw element stream.
    Embedding(i32, i32),
    /// Sparse column: a per-row `nnz` + indices + values stream.
    Sparse {
        dimension: i64,
        element_type: i32,
        index_type: i32,
    },
    /// Tensor / TensorArray / MultiVector: per-row length-prefixed element
    /// streams (`column_type` is 11 (Tensor), 12 (TensorArray) or 14
    /// (MultiVector)); all share the embedding physical descriptor.
    Tensor {
        column_type: i32,
        dimension: i32,
        element_type: i32,
    },
    /// Array: a per-row `u32 count` + elements packed for `element_column_type`.
    Array { element_column_type: i32 },
}

/// Parses `TENSORARRAY(<elem>,<dim>)` / `TENSOR(<elem>,<dim>)` /
/// `MULTIVECTOR(<elem>,<dim>)` into `(ColumnType, dimension, element_type)`.
fn tensor_info(type_text: &str) -> Option<(i32, i32, i32)> {
    // A `MULTIVECTOR` type text may carry a trailing `WITH (STORAGE=…)`
    // storage codec; it is not part of the `(elem, dim)` shape.
    let trimmed = type_text.trim();
    let up_full = trimmed.to_ascii_uppercase();
    let type_text = match up_full.rfind("WITH") {
        Some(pos)
            if up_full[pos + 4..].trim_start().starts_with('(')
                && up_full.trim_end().ends_with(')') =>
        {
            trimmed[..pos].trim_end()
        }
        _ => trimmed,
    };
    let up = type_text.to_ascii_uppercase();
    // Order matters: `TENSORARRAY(` must be tried before `TENSOR(`.
    let (column_type, rest) = if let Some(r) = up.strip_prefix("TENSORARRAY(") {
        (12, r)
    } else if let Some(r) = up.strip_prefix("MULTIVECTOR(") {
        (14, r)
    } else {
        let r = up.strip_prefix("TENSOR(")?;
        (11, r)
    };
    let inner = rest.trim_end_matches(')');
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    let dim: i32 = parts.get(1)?.parse().ok()?;
    let elem = (*parts.first()?).to_string();
    Some((column_type, dim, element_type_code(&elem)))
}

/// Appends one element of `elem` type (little-endian) to `chunk`.
fn push_element(chunk: &mut Vec<u8>, elem: i32, f: f64) {
    match elem {
        1 => chunk.push(f as u8),
        2 => chunk.push(f as i8 as u8),
        3 => chunk.extend_from_slice(&(f as i16).to_le_bytes()),
        4 => chunk.extend_from_slice(&(f as i32).to_le_bytes()),
        5 => chunk.extend_from_slice(&(f as i64).to_le_bytes()),
        7 => chunk.extend_from_slice(&f.to_le_bytes()),
        8 => chunk.extend_from_slice(&f32_to_f16_bits(f as f32).to_le_bytes()),
        // `bfloat16_t` keeps the top half of the `f32` (truncation).
        9 => chunk.extend_from_slice(&(((f as f32).to_bits() >> 16) as u16).to_le_bytes()),
        _ => chunk.extend_from_slice(&(f as f32).to_le_bytes()),
    }
}

/// Strips exactly one outer `[ … ]` pair (no-op when absent).
fn strip_one_bracket(t: &str) -> &str {
    let t = t.trim();
    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Splits array content into its top-level comma-separated segments, keeping
/// each nested `[…]` group intact (e.g. `[1,2],[3,4]` → `["[1,2]", "[3,4]"]`).
fn split_top_level(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in content.chars() {
        match ch {
            '[' => {
                depth += 1;
                cur.push(ch);
            }
            ']' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => {
                let s = cur.trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let s = cur.trim();
    if !s.is_empty() {
        out.push(s.to_string());
    }
    out
}

/// Parses a comma-separated list of numbers.
fn parse_flat(s: &str) -> Vec<f64> {
    s.split(',')
        .filter_map(|x| x.trim().parse::<f64>().ok())
        .collect()
}

/// Parses the engine's tensor rendering into a list of vectors.
/// `[[1,2],[3,4]]` → two vectors; `[1,2]` → one vector.
fn parse_nested_f64(cell: &str) -> Vec<Vec<f64>> {
    let content = strip_one_bracket(cell.trim());
    if content.trim().is_empty() {
        return Vec::new();
    }
    if !content.contains('[') {
        return vec![parse_flat(content)];
    }
    split_top_level(content)
        .iter()
        .map(|seg| parse_flat(strip_one_bracket(seg)))
        .collect()
}

/// Parses the engine's `TENSORARRAY` rendering into tensors of vectors.
fn parse_tensorarray_f64(cell: &str) -> Vec<Vec<Vec<f64>>> {
    let content = strip_one_bracket(cell.trim());
    if content.trim().is_empty() {
        return Vec::new();
    }
    split_top_level(content)
        .iter()
        .map(|tensor| {
            let tc = strip_one_bracket(tensor);
            if !tc.contains('[') {
                return vec![parse_flat(tc)];
            }
            split_top_level(tc)
                .iter()
                .map(|seg| parse_flat(strip_one_bracket(seg)))
                .collect()
        })
        .collect()
}

/// Packs one tensor body: each vector padded/truncated to `dim` elements.
fn pack_tensor_body(vectors: &[Vec<f64>], dim: i32, elem: i32) -> Vec<u8> {
    let mut body = Vec::new();
    for v in vectors {
        for k in 0..dim as usize {
            push_element(&mut body, elem, v.get(k).copied().unwrap_or(0.0));
        }
    }
    body
}

/// Parses `SPARSE(<elem>,<bound>)` / `SPARSE(<elem>,<index>,<bound>)`. Without
/// an explicit index the width is derived from the bound; with one the declared
/// width wins (`sparse,8,float,int` stores 4-byte indices).
fn sparse_info(type_text: &str) -> Option<(i64, i32, i32)> {
    let up = type_text.to_ascii_uppercase();
    if !up.starts_with("SPARSE(") {
        return None;
    }
    let inner = up.split_once('(')?.1.trim_end_matches(')');
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    let elem = (*parts.first()?).to_string();
    let (explicit_index, bound_text) = if parts.len() >= 3 {
        (Some(parts[1]), parts[2])
    } else {
        (None, *parts.get(1)?)
    };
    let bound: u64 = bound_text.parse().unwrap_or(0);
    let derived_index = if bound <= 127 {
        2 // ElementInt8
    } else if bound <= 32767 {
        3 // ElementInt16
    } else if bound <= 2_147_483_647 {
        4 // ElementInt32
    } else {
        5 // ElementInt64
    };
    let index_code = match explicit_index.and_then(sparse_index_code) {
        Some(code) => code,
        None => derived_index,
    };
    Some((bound as i64, element_type_code(&elem), index_code))
}

/// `int8`/`tinyint`/… -> the `ColKind::Sparse` index-width selector
/// (`src/parser/type/complex/embedding_type.h:33-45`).
fn sparse_index_code(name: &str) -> Option<i32> {
    Some(match name {
        "INT8" | "TINYINT" | "UINT8" => 2,
        "INT16" | "SMALLINT" => 3,
        "INT" | "INTEGER" | "INT32" => 4,
        "INT64" | "BIGINT" => 5,
        _ => return None,
    })
}

/// Classifies a column from its declared type text, falling back to value
/// inference when the type is unknown.
fn classify_column(declared: &str, rows: &[Vec<Value>], ci: usize) -> ColKind {
    if let Some((dim, elem)) = embedding_info(declared) {
        return ColKind::Embedding(dim, elem);
    }
    if let Some((dimension, element_type, index_type)) = sparse_info(declared) {
        return ColKind::Sparse {
            dimension,
            element_type,
            index_type,
        };
    }
    if let Some((column_type, dimension, element_type)) = tensor_info(declared) {
        return ColKind::Tensor {
            column_type,
            dimension,
            element_type,
        };
    }
    if let Some((_logic, element_column_type, _physical)) = array_info(declared) {
        return ColKind::Array {
            element_column_type,
        };
    }
    let up = declared.trim().to_ascii_uppercase();
    let base = up.split('(').next().unwrap_or("").trim();
    match base {
        "JSON" => ColKind::Scalar(22),                   // ColumnJson
        "DATE" => ColKind::Scalar(16),                   // ColumnDate
        "TIME" => ColKind::Scalar(17),                   // ColumnTime
        "DATETIME" | "TIMESTAMP" => ColKind::Scalar(18), // ColumnDateTime
        // An untyped projection of an embedding column (its alias matches no
        // table column) still carries its own shape.
        "" => {
            let mut shape = None;
            let mut all_embedding = true;
            for v in rows.iter().filter_map(|r| r.get(ci)) {
                match v {
                    Value::Null => {}
                    Value::Embedding {
                        dimension,
                        element_type,
                        ..
                    } => {
                        if shape.is_none() {
                            shape = Some((*dimension as i32, *element_type));
                        }
                    }
                    _ => all_embedding = false,
                }
            }
            match shape {
                Some((dim, elem)) if all_embedding => ColKind::Embedding(dim, elem),
                _ => ColKind::Scalar(infer_column_type(rows, ci)),
            }
        }
        // A declared scalar type wins over inference: the rendered value
        // (`1.500000`) would otherwise be announced as Float64 even for a
        // `FLOAT` column.
        _ => ColKind::Scalar(named_type(declared).1),
    }
}

/// Parses the engine's sparse rendering `[i:val,…]` / `(empty)`.
fn parse_sparse_literal(cell: &str) -> (Vec<i64>, Vec<f64>) {
    let inner = cell.trim();
    if inner == "(empty)" || inner.is_empty() || inner == "[]" {
        return (Vec::new(), Vec::new());
    }
    let inner = inner.trim_start_matches('[').trim_end_matches(']');
    let mut idx = Vec::new();
    let mut val = Vec::new();
    for part in inner.split(',') {
        if let Some((i, v)) = part.split_once(':') {
            if let (Ok(i), Ok(v)) = (i.trim().parse::<i64>(), v.trim().parse::<f64>()) {
                idx.push(i);
                val.push(v);
            }
        }
    }
    (idx, val)
}

/// Maps a wire `ColumnType` (how the column bytes are packed) to the SDK's
/// `LogicType` ordinal (`ColumnDef.data_type.logic_type`), which the SDK turns
/// into a Polars dtype via `logic_type_to_dtype`.
fn column_type_to_logic(column_type: i32) -> i32 {
    match column_type {
        0 => 0,   // ColumnBool -> Boolean
        1 => 1,   // ColumnInt8 -> TinyInt
        2 => 2,   // ColumnInt16 -> SmallInt
        3 => 3,   // ColumnInt32 -> Integer
        4 => 4,   // ColumnInt64 -> BigInt
        5 => 7,   // ColumnFloat32 -> Float
        6 => 8,   // ColumnFloat64 -> Double
        7 => 9,   // ColumnFloat16 -> Float16
        8 => 10,  // ColumnBFloat16 -> BFloat16
        9 => 11,  // ColumnVarchar -> Varchar
        10 => 12, // ColumnEmbedding -> Embedding
        11 => 13, // ColumnTensor -> Tensor
        12 => 14, // ColumnTensorArray -> TensorArray
        13 => 15, // ColumnSparse -> Sparse
        14 => 16, // ColumnMultiVector -> MultiVector
        15 => 4,  // ColumnRowID -> BigInt
        16 => 17, // ColumnDate -> Date
        17 => 18, // ColumnTime -> Time
        18 => 19, // ColumnDateTime -> DateTime
        19 => 20, // ColumnTimestamp -> Timestamp
        20 => 21, // ColumnInterval -> Interval
        21 => 22, // ColumnArray -> Array
        22 => 23, // ColumnJson -> Json
        _ => 11,  // Varchar
    }
}

/// The inverse of [`column_type_to_logic`]: the `ColumnType` the SDK unpacks an
/// element of the given `LogicType` with.
fn logic_to_column_type(logic_type: i32) -> i32 {
    match logic_type {
        0 => 0,   // Boolean
        1 => 1,   // TinyInt
        2 => 2,   // SmallInt
        3 => 3,   // Integer
        4 => 4,   // BigInt
        7 => 5,   // Float
        8 => 6,   // Double
        9 => 7,   // Float16
        10 => 8,  // BFloat16
        11 => 9,  // Varchar
        12 => 10, // Embedding
        13 => 11, // Tensor
        14 => 12, // TensorArray
        15 => 13, // Sparse
        16 => 14, // MultiVector
        17 => 16, // Date
        18 => 17, // Time
        19 => 18, // DateTime
        20 => 19, // Timestamp
        21 => 20, // Interval
        22 => 21, // Array
        23 => 22, // Json
        _ => 9,   // Varchar
    }
}

/// Maps a *type name* to its `(LogicType, ColumnType)`. Accepts both the SQL
/// spelling (`INT`) and the `SHOW TABLE … COLUMNS` rendering (`Integer`).
fn named_type(text: &str) -> (i32, i32) {
    let up = text.trim().to_ascii_uppercase();
    let base = up.split('(').next().unwrap_or("").trim();
    let col = match base {
        "BOOL" | "BOOLEAN" => 0,
        "TINYINT" | "INT8" => 1,
        "SMALLINT" | "INT16" => 2,
        "INT" | "INTEGER" | "INT32" => 3,
        "BIGINT" | "INT64" => 4,
        "FLOAT" | "REAL" | "FLOAT32" => 5,
        "DOUBLE" | "FLOAT64" => 6,
        "FLOAT16" => 7,
        "BFLOAT16" => 8,
        "VARCHAR" | "TEXT" | "STRING" => 9,
        "DATE" => 16,
        "TIME" => 17,
        "DATETIME" | "TIMESTAMP" => 18,
        "ARRAY" => 21,
        "JSON" => 22,
        _ => 9,
    };
    (column_type_to_logic(col), col)
}

/// The `PhysicalType` for an element type *text* (embedding/tensor/sparse), or
/// `None` for scalars.
fn element_physical(text: &str) -> PhysicalWire {
    let up = text.trim().to_ascii_uppercase();
    if up.starts_with("EMBEDDING(") || up.starts_with("VECTOR(") {
        if let Some((dim, elem)) = embedding_info(text) {
            return PhysicalWire::Embedding {
                dimension: dim,
                element_type: elem,
            };
        }
    }
    if let Some((_, dim, elem)) = tensor_info(text) {
        return PhysicalWire::Embedding {
            dimension: dim,
            element_type: elem,
        };
    }
    if let Some((dimension, element_type, index_type)) = sparse_info(text) {
        return PhysicalWire::Sparse {
            dimension,
            element_type,
            index_type,
        };
    }
    PhysicalWire::None
}

/// The `(LogicType, PhysicalType)` of an element type text.
fn element_type_meta(text: &str) -> (i32, PhysicalWire) {
    let up = text.trim().to_ascii_uppercase();
    let logic = if up.starts_with("EMBEDDING(") || up.starts_with("VECTOR(") {
        12
    } else if up.starts_with("TENSORARRAY(") {
        14
    } else if up.starts_with("MULTIVECTOR(") {
        16
    } else if up.starts_with("TENSOR(") {
        13
    } else if up.starts_with("SPARSE(") {
        15
    } else if up.starts_with("ARRAY(") {
        22
    } else {
        named_type(text).0
    };
    (logic, element_physical(text))
}

/// Parses `ARRAY(<inner>)` into `(element_logic_type, element_column_type,
/// element_physical)`, recursing for nested arrays.
fn array_info(text: &str) -> Option<(i32, i32, PhysicalWire)> {
    let t = text.trim();
    if !t.to_ascii_uppercase().starts_with("ARRAY(") {
        return None;
    }
    let inner = t[t.find('(')? + 1..].trim_end_matches(')').trim();
    if inner.to_ascii_uppercase().starts_with("ARRAY(") {
        let (l, _c, p) = array_info(inner)?;
        return Some((
            22,
            21,
            PhysicalWire::Array {
                element_logic_type: l,
                element: Box::new(p),
            },
        ));
    }
    let (logic, physical) = element_type_meta(inner);
    let col = logic_to_column_type(logic);
    let physical = match physical {
        PhysicalWire::None => PhysicalWire::Scalar(logic),
        p => p,
    };
    Some((logic, col, physical))
}

/// Splits an engine-rendered array (`{1,2,3}` / `{{1,2},{3}}`) into its
/// top-level elements, keeping nested `{…}` groups intact.
fn parse_array_elements(cell: &str) -> Vec<String> {
    let t = cell.trim();
    // The engine renders an array as `[1,2]`; the reference's SLT form uses
    // braces. Accept either, and track both depths, otherwise a bracketed cell
    // is split at its inner commas and the nesting is lost -- an
    // ARRAY(ARRAY(ARRAY(INT))) column then decodes into garbage.
    let inner = if t.len() >= 2
        && ((t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    };
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in inner.chars() {
        match ch {
            '{' | '[' => {
                depth += 1;
                cur.push(ch);
            }
            '}' | ']' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// [`array_levels`] with each level's type text, which a leaf level needs to
/// know its width: `ARRAY(VECTOR(4,float))` packs each element as four floats,
/// not as text.
fn array_level_types(text: &str) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    let mut cur = text.trim().to_string();
    while cur.to_ascii_uppercase().starts_with("ARRAY(") {
        // Strip exactly one closing paren: the inner type still carries the
        // ones that belong to it. `trim_end_matches(')')` removed all of them,
        // so ARRAY(ARRAY(ARRAY(VARCHAR))) collapsed to "ARRAY(ARRAY(VARCHAR"
        // and the levels came out as [Array, Array, Array] with no VARCHAR --
        // the leaf was then packed as an array of numbers.
        let inner = match cur.find('(') {
            Some(i) => {
                let rest = &cur[i + 1..];
                rest.strip_suffix(')').unwrap_or(rest).trim().to_string()
            }
            None => break,
        };
        let (logic, _col) = element_type_meta(&inner);
        out.push((logic_to_column_type(logic), inner.clone()));
        cur = inner;
    }
    out
}

/// Appends one array value packed for the given per-level `ColumnType`s.
fn pack_array_value(chunk: &mut Vec<u8>, levels: &[(i32, String)], text: &str) {
    let elems = parse_array_elements(text);
    chunk.extend_from_slice(&(elems.len() as u32).to_le_bytes());
    let Some(((head, head_type), rest)) = levels.split_first() else {
        return;
    };
    for e in &elems {
        if rest.is_empty() {
            pack_array_element(chunk, *head, head_type, e);
        } else {
            pack_array_value(chunk, rest, e);
        }
    }
}

/// Appends one scalar array element packed for its `ColumnType`.
fn pack_array_element(
    chunk: &mut Vec<u8>,
    element_column_type: i32,
    element_type_text: &str,
    text: &str,
) {
    let t = text.trim();
    match element_column_type {
        0 => chunk.push(if t.eq_ignore_ascii_case("true") { 1 } else { 0 }),
        1 => chunk.push(t.parse::<i8>().unwrap_or(0) as u8),
        2 => chunk.extend_from_slice(&t.parse::<i16>().unwrap_or(0).to_le_bytes()),
        3 => chunk.extend_from_slice(&t.parse::<i32>().unwrap_or(0).to_le_bytes()),
        4 => chunk.extend_from_slice(&t.parse::<i64>().unwrap_or(0).to_le_bytes()),
        5 => chunk.extend_from_slice(&t.parse::<f32>().unwrap_or(0.0).to_le_bytes()),
        6 => chunk.extend_from_slice(&t.parse::<f64>().unwrap_or(0.0).to_le_bytes()),
        7 => {
            chunk.extend_from_slice(&f32_to_f16_bits(t.parse::<f32>().unwrap_or(0.0)).to_le_bytes())
        }
        10 => {
            // ColumnEmbedding: a run of raw elements with no per-element count,
            // sized by the declared dimension. Writing it as text (the default
            // arm below) desynchronised the reader, which then took the next
            // level's count as float data.
            if let Some((dim, elem)) = embedding_info(element_type_text) {
                let mut values = parse_array_elements(t);
                values.resize(dim as usize, String::new());
                for v in values.iter().take(dim as usize) {
                    pack_scalar_element(chunk, elem, v);
                }
            }
        }
        16 => chunk.extend_from_slice(&date_to_days(t).unwrap_or(0).to_le_bytes()),
        17 => chunk.extend_from_slice(&time_to_secs(t).unwrap_or(0).to_le_bytes()),
        18 => {
            let (d, secs) = datetime_to_pair(t).unwrap_or((0, 0));
            chunk.extend_from_slice(&d.to_le_bytes());
            chunk.extend_from_slice(&secs.to_le_bytes());
        }
        // Varchar / Json: u32 length prefix + UTF-8.
        _ => {
            chunk.extend_from_slice(&(t.len() as u32).to_le_bytes());
            chunk.extend_from_slice(t.as_bytes());
        }
    }
}

/// Appends one embedding element (`ElementType` code) as raw little-endian
/// bytes, matching what the SDK reads for that element type.
fn pack_scalar_element(chunk: &mut Vec<u8>, element_type_code: i32, text: &str) {
    let t = text.trim();
    match element_type_code {
        0 => chunk.push(if t == "1" || t.eq_ignore_ascii_case("true") {
            1
        } else {
            0
        }),
        1 | 2 => chunk.push(t.parse::<i8>().unwrap_or(0) as u8),
        3 => chunk.extend_from_slice(&t.parse::<i16>().unwrap_or(0).to_le_bytes()),
        4 => chunk.extend_from_slice(&t.parse::<i32>().unwrap_or(0).to_le_bytes()),
        5 => chunk.extend_from_slice(&t.parse::<i64>().unwrap_or(0).to_le_bytes()),
        6 => chunk.extend_from_slice(&t.parse::<f32>().unwrap_or(0.0).to_le_bytes()),
        7 => chunk.extend_from_slice(&t.parse::<f64>().unwrap_or(0.0).to_le_bytes()),
        8 => {
            chunk.extend_from_slice(&f32_to_f16_bits(t.parse::<f32>().unwrap_or(0.0)).to_le_bytes())
        }
        9 => chunk.extend_from_slice(
            &((t.parse::<f32>().unwrap_or(0.0).to_bits() >> 16) as u16).to_le_bytes(),
        ),
        _ => chunk.extend_from_slice(&t.parse::<f32>().unwrap_or(0.0).to_le_bytes()),
    }
}

/// Infers the wire `ColumnType` for a column from its values (the response path
/// has no declared types available): ints, floats, bools, otherwise varchar.
/// The text of a cell, borrowed when it already is text.
fn cell_text(value: &Value) -> std::borrow::Cow<'_, str> {
    match value {
        Value::Str(s) => std::borrow::Cow::Borrowed(s),
        other => std::borrow::Cow::Owned(other.to_slt_string()),
    }
}

/// A cell as an integer, straight from the value (a scan no longer hands the
/// protocol layer rendered text, so there is nothing to parse for the common
/// case).
fn cell_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Int(i) => Some(*i),
        Value::Float(f) => Some(*f as i64),
        Value::Bool(b) => Some(*b as i64),
        Value::Str(s) => s.trim().parse().ok(),
        Value::Embedding { .. } | Value::Null => None,
    }
}

fn cell_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Bool(b) => Some(*b as i64 as f64),
        Value::Str(s) => s.trim().parse().ok(),
        Value::Embedding { .. } | Value::Null => None,
    }
}

fn cell_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Int(i) => Some(*i != 0),
        Value::Str(s) => Some(s.trim().eq_ignore_ascii_case("true")),
        _ => None,
    }
}

fn infer_column_type(rows: &[Vec<Value>], ci: usize) -> i32 {
    let (mut int, mut flt, mut boolean, mut any) = (true, true, true, false);
    // Whether every integer value fits in 32 bits. The engine's `Value::Int` is
    // an `i64`, but an untyped integer column is announced as the narrowest
    // type that holds its values: the SDKs read the wire code back as the
    // column's dtype, and a projection of INT columns (`c1 + c2`) has always
    // answered `Int32`. Announcing every integer as 64-bit made
    // `test_select`/`test_unnest` compare `Int64` against their `Int32`
    // frames. A value beyond `i32` still forces 64-bit, which is what the
    // truncation fix needed.
    let mut fits_i32 = true;
    for r in rows {
        let Some(v) = r.get(ci).filter(|v| !matches!(v, Value::Null)) else {
            continue;
        };
        any = true;
        match v {
            Value::Embedding { .. } => {
                int = false;
                flt = false;
                boolean = false;
            }
            Value::Int(i) => {
                boolean = false;
                if i32::try_from(*i).is_err() {
                    fits_i32 = false;
                }
            }
            Value::Float(_) => {
                int = false;
                boolean = false;
            }
            Value::Bool(_) => {
                int = false;
                flt = false;
            }
            // A text cell is inferred from its content: a computed expression
            // can still produce text.
            Value::Str(s) => {
                let t = s.trim();
                match t.parse::<i64>() {
                    Ok(i) => {
                        if i32::try_from(i).is_err() {
                            fits_i32 = false;
                        }
                    }
                    Err(_) => int = false,
                }
                if t.parse::<f64>().is_err() {
                    flt = false;
                }
                if !(t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false")) {
                    boolean = false;
                }
            }
            Value::Null => {}
        }
    }
    if !any {
        9 // ColumnVarchar
    } else if boolean {
        0 // ColumnBool
    } else if int {
        // Narrowest that fits: `c1 + c2` over INT columns stays `Int32`, while
        // a BIGINT above 2^31 is `Int64` - announcing it as 32-bit made the
        // wire writer truncate it, so `id + 0` on 4294967296 came back as 0 on
        // the row-encoder path (a mixed projection such as `id + 0, vec`).
        if fits_i32 {
            3 // ColumnInt32
        } else {
            4 // ColumnInt64
        }
    } else if flt {
        6 // ColumnFloat64
    } else {
        9 // ColumnVarchar
    }
}

/// Encodes a result set into `ColumnField`s (one per column). The whole column
/// is a single chunk packed for its `ColumnType` (the SDK unpacks it with
/// `struct.unpack`); NULL values contribute zero bytes and a `false` bitmask.
pub fn rows_to_column_fields(columns: &[String], rows: &[Vec<String>]) -> Vec<ColumnField> {
    // No declared type is known here, so the SQL NULL marker is the spelling
    // the text pipeline used: "null" in any case.
    let values: Vec<Vec<Value>> = rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| {
                    if c.eq_ignore_ascii_case("null") {
                        Value::Null
                    } else {
                        Value::Str(c.clone())
                    }
                })
                .collect()
        })
        .collect();
    rows_to_column_fields_typed(columns, &[], &values)
}

/// Packs each column for its `ColumnType`; a declared embedding column is a raw
/// element stream sliced by the reader's dimension.
pub fn rows_to_column_fields_typed(
    columns: &[String],
    types: &[String],
    rows: &[Vec<Value>],
) -> Vec<ColumnField> {
    let mut out = Vec::new();
    for (ci, name) in columns.iter().enumerate() {
        let declared = types.get(ci).map(String::as_str).unwrap_or("");
        // A NULL is the `Value::Null` the scan produced; a varchar cell that
        // happens to spell "null" is data.
        let kind = classify_column(declared, rows, ci);
        if let ColKind::Array { .. } = kind {
            let mut chunk: Vec<u8> = Vec::new();
            let mut masks = Vec::with_capacity(rows.len());
            for r in rows {
                let value = r.get(ci).filter(|v| !matches!(v, Value::Null));
                let text = value.map(cell_text);
                let cell = text.as_deref();
                masks.push(cell.is_some());
                let levels = array_level_types(declared);
                match cell {
                    Some(c) => pack_array_value(&mut chunk, &levels, c),
                    None => chunk.extend_from_slice(&0u32.to_le_bytes()),
                }
            }
            out.push(ColumnField {
                column_type: 21, // ColumnArray
                column_name: name.clone(),
                column_vectors: vec![chunk],
                bitmasks: if masks.iter().all(|m| *m) {
                    Vec::new()
                } else {
                    masks
                },
            });
            continue;
        }
        if let ColKind::Sparse {
            dimension: _,
            element_type,
            index_type,
        } = kind
        {
            let mut chunk: Vec<u8> = Vec::new();
            let mut masks = Vec::with_capacity(rows.len());
            for r in rows {
                let value = r.get(ci).filter(|v| !matches!(v, Value::Null));
                let text = value.map(cell_text);
                let cell = text.as_deref();
                masks.push(cell.is_some());
                let (idx, val) = cell.map(parse_sparse_literal).unwrap_or_default();
                let nnz = idx.len() as u32;
                chunk.extend_from_slice(&nnz.to_le_bytes());
                for i in &idx {
                    match index_type {
                        2 => chunk.push(*i as i8 as u8),
                        3 => chunk.extend_from_slice(&(*i as i16).to_le_bytes()),
                        5 => chunk.extend_from_slice(&i.to_le_bytes()),
                        _ => chunk.extend_from_slice(&(*i as i32).to_le_bytes()),
                    }
                }
                for v in &val {
                    match element_type {
                        1 => chunk.push(*v as u8),
                        2 => chunk.push(*v as i8 as u8),
                        3 => chunk.extend_from_slice(&(*v as i16).to_le_bytes()),
                        4 => chunk.extend_from_slice(&(*v as i32).to_le_bytes()),
                        5 => chunk.extend_from_slice(&(*v as i64).to_le_bytes()),
                        7 => chunk.extend_from_slice(&v.to_le_bytes()),
                        8 => chunk.extend_from_slice(&f32_to_f16_bits(*v as f32).to_le_bytes()),
                        _ => chunk.extend_from_slice(&(*v as f32).to_le_bytes()),
                    }
                }
            }
            out.push(ColumnField {
                column_type: 13, // ColumnSparse
                column_name: name.clone(),
                column_vectors: vec![chunk],
                bitmasks: if masks.iter().all(|m| *m) {
                    Vec::new()
                } else {
                    masks
                },
            });
            continue;
        }
        if let ColKind::Tensor {
            column_type,
            dimension,
            element_type,
        } = kind
        {
            let mut chunk: Vec<u8> = Vec::new();
            let mut masks = Vec::with_capacity(rows.len());
            for r in rows {
                let value = r.get(ci).filter(|v| !matches!(v, Value::Null));
                let text = value.map(cell_text);
                let cell = text.as_deref();
                masks.push(cell.is_some());
                let cell = cell.unwrap_or("");
                if column_type == 12 {
                    // TensorArray: u32 tensor_n, then each tensor length-prefixed.
                    let tensors = parse_tensorarray_f64(cell);
                    chunk.extend_from_slice(&(tensors.len() as u32).to_le_bytes());
                    for t in &tensors {
                        let body = pack_tensor_body(t, dimension, element_type);
                        chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
                        chunk.extend_from_slice(&body);
                    }
                } else {
                    // Tensor / MultiVector: a single length-prefixed body of
                    // vectors, each `dimension` elements wide.
                    let vectors = parse_nested_f64(cell);
                    let body = pack_tensor_body(&vectors, dimension, element_type);
                    chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
                    chunk.extend_from_slice(&body);
                }
            }
            out.push(ColumnField {
                column_type,
                column_name: name.clone(),
                column_vectors: vec![chunk],
                bitmasks: if masks.iter().all(|m| *m) {
                    Vec::new()
                } else {
                    masks
                },
            });
            continue;
        }
        if let ColKind::Embedding(dim, elem) = kind {
            let mut chunk: Vec<u8> = Vec::new();
            let mut masks = Vec::with_capacity(rows.len());
            let row_bytes = match elem {
                0 => (dim as usize).div_ceil(8),
                1 | 2 => dim as usize,
                3 | 8 | 9 => dim as usize * 2,
                4 | 6 => dim as usize * 4,
                5 | 7 => dim as usize * 8,
                _ => dim as usize * 4,
            };
            for r in rows {
                let value = r.get(ci).filter(|v| !matches!(v, Value::Null));
                match value {
                    Some(Value::Embedding {
                        dimension,
                        element_type,
                        bytes,
                    }) if *element_type == elem
                        && *dimension == dim as usize
                        && bytes.len() == row_bytes =>
                    {
                        masks.push(true);
                        chunk.extend_from_slice(bytes);
                    }
                    _ => {
                        masks.push(false);
                        chunk.resize(chunk.len() + row_bytes, 0);
                    }
                }
            }
            out.push(ColumnField {
                column_type: 10, // ColumnEmbedding
                column_name: name.clone(),
                column_vectors: vec![chunk],
                bitmasks: if masks.iter().all(|m| *m) {
                    Vec::new()
                } else {
                    masks
                },
            });
            continue;
        }
        let ColKind::Scalar(code) = kind else {
            unreachable!()
        };
        let mut chunk: Vec<u8> = Vec::new();
        let mut masks = Vec::with_capacity(rows.len());
        for r in rows {
            // An embedding cannot be encoded under a scalar wire code:
            // mark it NULL rather than writing misaligned bytes.
            let value = r
                .get(ci)
                .filter(|v| !matches!(v, Value::Null | Value::Embedding { .. }));
            let text = value.map(cell_text);
            let cell = text.as_deref();
            let valid = value.is_some();
            match code {
                // The integers and floats come straight from the value: the
                // scan hands over `Value`s, so there is no text to parse.
                1 => chunk.push(cell_int(value).unwrap_or(0) as i8 as u8),
                2 => chunk.extend_from_slice(&(cell_int(value).unwrap_or(0) as i16).to_le_bytes()),
                3 => chunk.extend_from_slice(&(cell_int(value).unwrap_or(0) as i32).to_le_bytes()),
                4 => chunk.extend_from_slice(&cell_int(value).unwrap_or(0).to_le_bytes()),
                5 => chunk
                    .extend_from_slice(&(cell_float(value).unwrap_or(0.0) as f32).to_le_bytes()),
                6 => chunk.extend_from_slice(&cell_float(value).unwrap_or(0.0).to_le_bytes()),
                7 => {
                    // ColumnFloat16: IEEE half precision.
                    let f = cell_float(value).unwrap_or(0.0) as f32;
                    chunk.extend_from_slice(&f32_to_f16_bits(f).to_le_bytes());
                }
                8 => {
                    // ColumnBFloat16: the C++ bfloat16_t keeps the top 16 bits.
                    let f = cell_float(value).unwrap_or(0.0) as f32;
                    chunk.extend_from_slice(&((f.to_bits() >> 16) as u16).to_le_bytes());
                }
                0 => chunk.push(u8::from(cell_bool(value).unwrap_or(false))),
                16 => {
                    // ColumnDate: i32 days since the epoch.
                    let n = cell.and_then(date_to_days).unwrap_or(0);
                    chunk.extend_from_slice(&n.to_le_bytes());
                }
                17 => {
                    // ColumnTime: i32 seconds since midnight.
                    let n = cell.and_then(time_to_secs).unwrap_or(0);
                    chunk.extend_from_slice(&n.to_le_bytes());
                }
                18 => {
                    // ColumnDateTime: i32 epoch days + i32 seconds of day.
                    let (d, t) = cell.and_then(datetime_to_pair).unwrap_or((0, 0));
                    chunk.extend_from_slice(&d.to_le_bytes());
                    chunk.extend_from_slice(&t.to_le_bytes());
                }
                // strings / JSON are `u32` little-endian length prefixed
                _ => {
                    let s = cell.unwrap_or("");
                    chunk.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    chunk.extend_from_slice(s.as_bytes());
                }
            }
            masks.push(valid);
        }
        out.push(ColumnField {
            column_type: code,
            column_name: name.clone(),
            column_vectors: vec![chunk],
            bitmasks: if masks.iter().all(|m| *m) {
                Vec::new()
            } else {
                masks
            },
        });
    }
    out
}

/// Writes a `list<ColumnField>` value (no enclosing struct).
pub fn write_column_fields(w: &mut impl Write, fields: &[ColumnField]) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_list_begin(&TListIdentifier::new(TType::Struct, fields.len() as i32))
        .map_err(tw)?;
    for f in fields {
        o.write_struct_begin(&TStructIdentifier::new("ColumnField"))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("column_type", TType::I32, 1i16))
            .map_err(tw)?;
        o.write_i32(f.column_type).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("column_vectors", TType::List, 2i16))
            .map_err(tw)?;
        o.write_list_begin(&TListIdentifier::new(
            TType::String,
            f.column_vectors.len() as i32,
        ))
        .map_err(tw)?;
        for v in &f.column_vectors {
            o.write_bytes(v).map_err(tw)?;
        }
        o.write_list_end().map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("column_name", TType::String, 3i16))
            .map_err(tw)?;
        o.write_string(&f.column_name).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("bitmasks", TType::List, 4i16))
            .map_err(tw)?;
        o.write_list_begin(&TListIdentifier::new(TType::Bool, f.bitmasks.len() as i32))
            .map_err(tw)?;
        for b in &f.bitmasks {
            o.write_bool(*b).map_err(tw)?;
        }
        o.write_list_end().map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?;
    }
    o.write_list_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

/// Reads a `list<ColumnField>` value.
pub fn read_column_fields(r: &mut impl Read) -> Result<Vec<ColumnField>> {
    let mut i = TBinaryInputProtocol::new(r, true);
    let li = i.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(li.size.max(0) as usize);
    for _ in 0..li.size {
        i.read_struct_begin().map_err(tw)?;
        let mut f = ColumnField {
            column_type: 0,
            column_name: String::new(),
            column_vectors: vec![],
            bitmasks: vec![],
        };
        loop {
            let fld = i.read_field_begin().map_err(tw)?;
            if fld.field_type == TType::Stop {
                break;
            }
            match fld.id {
                Some(1) => f.column_type = i.read_i32().map_err(tw)?,
                Some(2) => {
                    let l = i.read_list_begin().map_err(tw)?;
                    for _ in 0..l.size {
                        f.column_vectors.push(i.read_bytes().map_err(tw)?);
                    }
                    i.read_list_end().map_err(tw)?;
                }
                Some(3) => f.column_name = i.read_string().map_err(tw)?,
                Some(4) => {
                    let l = i.read_list_begin().map_err(tw)?;
                    for _ in 0..l.size {
                        f.bitmasks.push(i.read_bool().map_err(tw)?);
                    }
                    i.read_list_end().map_err(tw)?;
                }
                _ => i.skip(fld.field_type).map_err(tw)?,
            }
            i.read_field_end().map_err(tw)?;
        }
        i.read_struct_end().map_err(tw)?;
        out.push(f);
    }
    i.read_list_end().map_err(tw)?;
    Ok(out)
}

/// The `PhysicalType` variant a non-scalar column carries (`DataType.physical_type`).
#[derive(Debug, Clone, PartialEq)]
pub enum PhysicalWire {
    /// No physical descriptor (scalars).
    None,
    /// `PhysicalType{3: EmbeddingType{1: dimension, 2: element_type}}`.
    Embedding { dimension: i32, element_type: i32 },
    /// `PhysicalType{4: SparseType{1: dimension, 2: element_type, 3: index_type}}`.
    Sparse {
        dimension: i64,
        element_type: i32,
        index_type: i32,
    },
    /// `PhysicalType{5: ArrayType{1: element_data_type}}` — the element's own
    /// `DataType` nests here.
    Array {
        element_logic_type: i32,
        element: Box<PhysicalWire>,
    },
    /// A scalar array element still carries an (empty) physical descriptor:
    /// the reference sends `NumberType`/`VarcharType` and SDKs require
    /// `physical_type` to be present to decode the element stream.
    Scalar(i32),
}

/// A minimal `ColumnDef` (`thrift` field ids: 1 id, 2 name, 3 data_type).
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefWire {
    pub id: i32,
    pub name: String,
    /// The `ConstantExpr` the column defaults to, kept as the wire value.
    pub default: Option<ValueLit>,
    /// `Constraint::NotNull` is present.
    pub not_null: bool,
    /// `LogicType` enum ordinal (caller-supplied).
    pub logic_type: i32,
    /// The physical descriptor for non-scalar columns (embedding/sparse).
    pub physical: PhysicalWire,
    /// `ColumnDef.comment`
    pub comment: String,
}

/// A minimal `SelectResponse` (fields 1..=5).
#[derive(Debug, Clone, PartialEq)]
pub struct SelectResponseWire {
    pub error_code: i64,
    pub error_msg: String,
    pub column_defs: Vec<ColumnDefWire>,
    pub column_fields: Vec<ColumnField>,
    pub extra_result: String,
}

/// Writes a `Select` REPLY carrying a `SelectResponse`.
pub fn write_select_response(
    w: &mut impl Write,
    seq: i32,
    resp: &SelectResponseWire,
) -> Result<()> {
    write_result_response(w, seq, "Select", resp)
}

/// The same shape as `SelectResponse` (error_code, error_msg, column_defs,
/// column_fields) under any method name — `Explain` returns the same structure.
pub fn write_result_response(
    w: &mut impl Write,
    seq: i32,
    method: &str,
    resp: &SelectResponseWire,
) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(method, TMessageType::Reply, seq))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new(format!("{method}_result")))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("SelectResponse"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_code", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(resp.error_code).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_msg", TType::String, 2i16))
        .map_err(tw)?;
    o.write_string(&resp.error_msg).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    // column_defs (list<ColumnDef>)
    o.write_field_begin(&TFieldIdentifier::new("column_defs", TType::List, 3i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(
        TType::Struct,
        resp.column_defs.len() as i32,
    ))
    .map_err(tw)?;
    for cd in &resp.column_defs {
        o.write_struct_begin(&TStructIdentifier::new("ColumnDef"))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("id", TType::I32, 1i16))
            .map_err(tw)?;
        o.write_i32(cd.id).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("name", TType::String, 2i16))
            .map_err(tw)?;
        o.write_string(&cd.name).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("data_type", TType::Struct, 3i16))
            .map_err(tw)?;
        write_data_type(&mut o, cd.logic_type, &cd.physical)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?; // ColumnDef
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    // column_fields (list<ColumnField>)
    o.write_field_begin(&TFieldIdentifier::new("column_fields", TType::List, 4i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(
        TType::Struct,
        resp.column_fields.len() as i32,
    ))
    .map_err(tw)?;
    for f in &resp.column_fields {
        write_one_column_field(&mut o, f)?;
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("extra_result", TType::String, 5i16))
        .map_err(tw)?;
    o.write_string(&resp.extra_result).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // SelectResponse
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // Select_result
    o.flush().map_err(tw)?;
    Ok(())
}

/// Writes a `DataType` value (`{1: logic_type, 2: physical_type}`), recursing
/// into the element for array types.
fn write_data_type(
    o: &mut TBinaryOutputProtocol<&mut impl Write>,
    logic_type: i32,
    physical: &PhysicalWire,
) -> Result<()> {
    o.write_struct_begin(&TStructIdentifier::new("DataType"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("logic_type", TType::I32, 1i16))
        .map_err(tw)?;
    o.write_i32(logic_type).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    match physical {
        PhysicalWire::None => {}
        PhysicalWire::Scalar(logic) => {
            // `PhysicalType{1: NumberType{}}` / `{2: VarcharType{}}`: the
            // payload is empty, but SDKs check that the field is present.
            let (field, name) = if matches!(logic, 11 | 22 | 23) {
                (2i16, "varchar_type")
            } else {
                (1i16, "number_type")
            };
            o.write_field_begin(&TFieldIdentifier::new("physical_type", TType::Struct, 2i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("PhysicalType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new(name, TType::Struct, field))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new(name))
                .map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
        }
        PhysicalWire::Embedding {
            dimension,
            element_type,
        } => {
            o.write_field_begin(&TFieldIdentifier::new("physical_type", TType::Struct, 2i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("PhysicalType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new(
                "embedding_type",
                TType::Struct,
                3i16,
            ))
            .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("EmbeddingType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("dimension", TType::I32, 1i16))
                .map_err(tw)?;
            o.write_i32(*dimension).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("element_type", TType::I32, 2i16))
                .map_err(tw)?;
            o.write_i32(*element_type).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
        }
        PhysicalWire::Sparse {
            dimension,
            element_type,
            index_type,
        } => {
            o.write_field_begin(&TFieldIdentifier::new("physical_type", TType::Struct, 2i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("PhysicalType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("sparse_type", TType::Struct, 4i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("SparseType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("dimension", TType::I64, 1i16))
                .map_err(tw)?;
            o.write_i64(*dimension).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("element_type", TType::I32, 2i16))
                .map_err(tw)?;
            o.write_i32(*element_type).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("index_type", TType::I32, 3i16))
                .map_err(tw)?;
            o.write_i32(*index_type).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
        }
        PhysicalWire::Array {
            element_logic_type,
            element,
        } => {
            o.write_field_begin(&TFieldIdentifier::new("physical_type", TType::Struct, 2i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("PhysicalType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("array_type", TType::Struct, 5i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("ArrayType"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new(
                "element_data_type",
                TType::Struct,
                1i16,
            ))
            .map_err(tw)?;
            write_data_type(o, *element_logic_type, element)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
        }
    }
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // DataType
    Ok(())
}

fn write_one_column_field(
    o: &mut TBinaryOutputProtocol<&mut impl Write>,
    f: &ColumnField,
) -> Result<()> {
    o.write_struct_begin(&TStructIdentifier::new("ColumnField"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("column_type", TType::I32, 1i16))
        .map_err(tw)?;
    o.write_i32(f.column_type).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("column_vectors", TType::List, 2i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(
        TType::String,
        f.column_vectors.len() as i32,
    ))
    .map_err(tw)?;
    for v in &f.column_vectors {
        o.write_bytes(v).map_err(tw)?;
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("column_name", TType::String, 3i16))
        .map_err(tw)?;
    o.write_string(&f.column_name).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("bitmasks", TType::List, 4i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(TType::Bool, f.bitmasks.len() as i32))
        .map_err(tw)?;
    for b in &f.bitmasks {
        o.write_bool(*b).map_err(tw)?;
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    Ok(())
}

// -------- CreateTable request decode --------

/// The subset of `CreateTableRequest` needed to run a DDL statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableReq {
    pub db_name: String,
    pub table_name: String,
    pub columns: Vec<ColumnDefWire>,
    pub session_id: i64,
    /// `CreateOption.conflict_type`: 0 ignore, 1 error, 2 replace.
    pub conflict: i32,
}

fn read_column_def(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<ColumnDefWire> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut id, mut name, mut lt) = (0i32, String::new(), 0i32);
    let mut default: Option<ValueLit> = None;
    let mut comment = String::new();
    let mut not_null = false;
    let mut physical = PhysicalWire::None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => id = ip.read_i32().map_err(tw)?,
            Some(2) => name = ip.read_string().map_err(tw)?,
            Some(3) => {
                ip.read_struct_begin().map_err(tw)?; // DataType
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    match g.id {
                        Some(1) => lt = ip.read_i32().map_err(tw)?,
                        // physical_type (a struct): embedding / sparse descriptor.
                        Some(2) if g.field_type == TType::Struct => {
                            physical = read_physical_type(ip)?;
                        }
                        _ => ip.skip(g.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            // `4: list<Constraint>` — 0 PrimaryKey, 1 NotNull, 2 Null, 3 Unique.
            Some(4) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if ip.read_i32().map_err(tw)? == 1 {
                        not_null = true;
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            // `5: ConstantExpr` — the column's DEFAULT.
            Some(6) if f.field_type == TType::String => {
                comment = ip.read_string().map_err(tw)?;
            }
            Some(5) if f.field_type == TType::Struct => {
                // Kept as the wire value: rendering it to SQL text here and
                // re-reading it was the round trip that let a default
                // spelling reach the parser as statement text.
                default = match read_constant_expr(ip)? {
                    ValueLit::Null => None,
                    v => Some(v),
                };
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(ColumnDefWire {
        id,
        name,
        default,
        not_null,
        logic_type: lt,
        physical,
        comment,
    })
}

/// Reads `PhysicalType`, extracting the embedding (`field 3`) or sparse
/// (`field 4`) descriptor.
fn read_physical_type(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<PhysicalWire> {
    ip.read_struct_begin().map_err(tw)?;
    let mut out = PhysicalWire::None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(3) if f.field_type == TType::Struct => {
                ip.read_struct_begin().map_err(tw)?; // EmbeddingType
                let (mut dim, mut elem) = (0i32, 0i32);
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    match g.id {
                        Some(1) => dim = ip.read_i32().map_err(tw)?,
                        Some(2) => elem = ip.read_i32().map_err(tw)?,
                        _ => ip.skip(g.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
                out = PhysicalWire::Embedding {
                    dimension: dim,
                    element_type: elem,
                };
            }
            Some(4) if f.field_type == TType::Struct => {
                ip.read_struct_begin().map_err(tw)?; // SparseType
                let (mut dim, mut elem, mut idx) = (0i64, 0i32, 0i32);
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    match g.id {
                        Some(1) => dim = ip.read_i64().map_err(tw)?,
                        Some(2) => elem = ip.read_i32().map_err(tw)?,
                        Some(3) => idx = ip.read_i32().map_err(tw)?,
                        _ => ip.skip(g.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
                out = PhysicalWire::Sparse {
                    dimension: dim,
                    element_type: elem,
                    index_type: idx,
                };
            }
            Some(5) if f.field_type == TType::Struct => {
                // ArrayType{1: element_data_type}
                ip.read_struct_begin().map_err(tw)?;
                let mut element_logic_type = 0i32;
                let mut element = PhysicalWire::None;
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    if g.id == Some(1) && g.field_type == TType::Struct {
                        let dt = read_data_type(ip)?;
                        element_logic_type = dt.0;
                        element = dt.1;
                    } else {
                        ip.skip(g.field_type).map_err(tw)?;
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
                out = PhysicalWire::Array {
                    element_logic_type,
                    element: Box::new(element),
                };
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `DataType` (`{1: logic_type, 2: physical_type}`), recursing for
/// array element types.
fn read_data_type(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(i32, PhysicalWire)> {
    ip.read_struct_begin().map_err(tw)?;
    let mut logic = 0i32;
    let mut physical = PhysicalWire::None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => logic = ip.read_i32().map_err(tw)?,
            Some(2) if f.field_type == TType::Struct => physical = read_physical_type(ip)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((logic, physical))
}

/// Consumes the trailing `stop` of a `<Method>_args` struct.
///
/// The per-method readers stop right after the inner `…Request` struct; that
/// leaves the *enclosing* args struct's own `stop` byte in the stream, which
/// desynchronizes every subsequent message on the same connection (the SDK
/// then silently reconnects and retries, and `Disconnect` surfaces a
/// `CLIENT_CLOSE`). Every `read_*_args` must therefore finish here.
fn end_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<()> {
    let _ = ip.read_field_end();
    let _ = ip.read_field_begin();
    ip.read_struct_end().map_err(tw)?;
    Ok(())
}

/// Reads the args of a `CreateTable` CALL (after the message head).
pub fn read_create_table_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<CreateTableReq> {
    ip.read_struct_begin().map_err(tw)?; // CreateTable_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // CreateTableRequest
    let mut req = CreateTableReq {
        db_name: String::new(),
        table_name: String::new(),
        columns: Vec::new(),
        session_id: 0,
        conflict: 1,
    };
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => req.db_name = ip.read_string().map_err(tw)?,
            Some(2) => req.table_name = ip.read_string().map_err(tw)?,
            Some(3) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    req.columns.push(read_column_def(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(6) => req.session_id = ip.read_i64().map_err(tw)?,
            Some(7) => {
                // CreateOption { 1: conflict_type, 2: properties }
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let o = ip.read_field_begin().map_err(tw)?;
                    if o.field_type == TType::Stop {
                        break;
                    }
                    if o.id == Some(1) && o.field_type == TType::I32 {
                        req.conflict = ip.read_i32().map_err(tw)?;
                    } else {
                        ip.skip(o.field_type).map_err(tw)?;
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // CreateTableRequest
    end_args(ip)?; // CreateTable_args
    Ok(req)
}

/// Reads a full `CreateTable` CALL, returning `(seqid, request)`.
pub fn read_create_table_call(r: &mut impl Read) -> Result<(i32, CreateTableReq)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let req = read_create_table_args(&mut ip)?;
    Ok((msg.sequence_number, req))
}

/// Writes a `CreateTable` CALL (mirrors the SDK `CreateTable_args` layout).
pub fn write_create_table_call(w: &mut impl Write, seq: i32, req: &CreateTableReq) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(
        "CreateTable",
        TMessageType::Call,
        seq,
    ))
    .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("CreateTable_args"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("CreateTableRequest"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 1i16))
        .map_err(tw)?;
    o.write_string(&req.db_name).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("table_name", TType::String, 2i16))
        .map_err(tw)?;
    o.write_string(&req.table_name).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("column_defs", TType::List, 3i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(
        TType::Struct,
        req.columns.len() as i32,
    ))
    .map_err(tw)?;
    for c in &req.columns {
        o.write_struct_begin(&TStructIdentifier::new("ColumnDef"))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("id", TType::I32, 1i16))
            .map_err(tw)?;
        o.write_i32(c.id).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("name", TType::String, 2i16))
            .map_err(tw)?;
        o.write_string(&c.name).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("data_type", TType::Struct, 3i16))
            .map_err(tw)?;
        o.write_struct_begin(&TStructIdentifier::new("DataType"))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("logic_type", TType::I32, 1i16))
            .map_err(tw)?;
        o.write_i32(c.logic_type).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?;
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 6i16))
        .map_err(tw)?;
    o.write_i64(req.session_id).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?;
    o.flush().map_err(tw)?;
    Ok(())
}

// -------- Select request decode + result build --------

/// The subset of `SelectRequest` needed to run `SELECT <cols|*> FROM table`.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectReq {
    pub session_id: i64,
    pub db_name: String,
    pub table_name: String,
    /// The projections, as the statement tree the executor takes.
    pub items: Vec<SelectItem>,
    /// The client-facing names, which follow the C++ `Name()` printer (a cast
    /// prints as `Cast(c3 AS Varchar)`, string arguments lose their quotes).
    pub names: Vec<String>,
    /// The same names without catalog-name canonicalisation, used for
    /// projections that are also group keys (`abs(...)` stays lower case).
    pub raw_names: Vec<String>,
    pub star: bool,
    /// `WHERE`, decoded from the request's `ParsedExpr` rather than rendered.
    pub where_pred: Option<Predicate>,
    /// Order keys, with the sort expression the client sent.
    pub order_by: Vec<OrderKey>,
    /// Group keys, decoded from the request's `ParsedExpr` list.
    pub group_by: Vec<ExprAst>,
    /// `HAVING`, decoded the same way as `where_pred`.
    pub having: Option<Predicate>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// `total_hits_count` option: report how many rows matched before LIMIT.
    pub total_hits: bool,
    /// `(alias, expression)` pairs, so WHERE/ORDER BY can name a projection.
    pub aliases: Vec<(String, ExprAst)>,
    /// Output aliases, aligned with `items` (`sum(c3) AS sum1`).
    pub out_aliases: Vec<Option<String>>,
    /// `HIGHLIGHT` columns.
    pub highlight: Vec<String>,
    /// The `SEARCH` clause, decoded from the request's `SearchExpr`.
    pub search: Option<SearchClause>,
}

impl SelectReq {
    /// The statement this request describes.
    ///
    /// The request is decoded from `ParsedExpr`/`SearchExpr` structures, so it
    /// becomes a [`Statement::Select`] directly. Rendering it to SQL first (see
    /// [`Self::to_sql`], now diagnostic only) put the client's `table_name` and
    /// the index hints of a `KNN` request into statement text, where the
    /// parser - not the request - decided what they meant.
    pub fn into_statement(self) -> Statement {
        let table = qualify(&self.db_name, &self.table_name);
        let mut alias_slots = self.out_aliases.clone();
        alias_slots.resize(self.items.len(), None);
        // `WHERE`/`HAVING`/`GROUP BY` name projections by alias; the planner
        // resolves them against table columns only, so the alias is replaced
        // by what it projects (the SQL text used to get this for free).
        let where_pred = self
            .where_pred
            .as_ref()
            .map(|p| substitute_pred_aliases(p, &self.aliases));
        let having = self
            .having
            .as_ref()
            .map(|p| substitute_pred_aliases(p, &self.aliases));
        let group_by = self
            .group_by
            .iter()
            .map(|e| substitute_expr_aliases(e, &self.aliases))
            .collect();
        Statement::Select {
            items: self.items,
            from: Some(table),
            join: None,
            where_pred,
            group_by,
            // Output names are reported to the client from `names`; the
            // statement itself carries no projection aliases.
            aliases: alias_slots,
            having: having.map(Box::new),
            order_by: self.order_by,
            limit: self.limit.map(|n| n.max(0) as u64),
            offset: self.offset.map(|n| n.max(0) as u64),
            search: self.search.map(Box::new),
            distinct: false,
            highlight: self.highlight,
            ctes: Vec::new(),
            cross_tables: Vec::new(),
            limit_expr: None,
            offset_expr: None,
        }
    }

    /// Renders the request as SQL text.
    ///
    /// **Diagnostic only.** Nothing executes this string: the request runs
    /// through [`Self::into_statement`]. It exists so `EXPLAIN` can be shown in
    /// the form an operator would type, and so `INF_DEBUG_SQL` can print what a
    /// request means.
    pub fn to_sql(&self) -> String {
        let cols = if self.star {
            // `SELECT *, distance()` keeps the trailing projection.
            if self.items.is_empty() {
                "*".to_string()
            } else {
                format!(
                    "*, {}",
                    self.items
                        .iter()
                        .map(parser::render::select_item)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        } else if self.items.is_empty() {
            "*".to_string()
        } else {
            self.items
                .iter()
                .map(parser::render::select_item)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let table = qualify(&self.db_name, &self.table_name);
        let mut sql = format!("SELECT {cols}");
        if !self.highlight.is_empty() {
            sql.push_str(&format!(" HIGHLIGHT {}", self.highlight.join(", ")));
        }
        sql.push_str(&format!(" FROM {table}"));
        if let Some(srch) = &self.search {
            sql.push_str(&format!(" SEARCH {}", parser::render::search_clause(srch)));
        }
        if let Some(w) = &self.where_pred {
            sql.push_str(&format!(" WHERE {}", parser::render::predicate(w)));
        }
        if !self.group_by.is_empty() {
            sql.push_str(&format!(
                " GROUP BY {}",
                self.group_by
                    .iter()
                    .map(parser::render::expr)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(h) = &self.having {
            sql.push_str(&format!(" HAVING {}", parser::render::predicate(h)));
        }
        if !self.order_by.is_empty() {
            sql.push_str(&format!(
                " ORDER BY {}",
                self.order_by
                    .iter()
                    .map(parser::render::order_key)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(n) = self.limit {
            sql.push_str(&format!(" LIMIT {n}"));
        } else if self.offset.is_some() {
            // The reference's planner keeps LIMIT and OFFSET as independent
            // fields, so an OFFSET without a limit means "every row after n".
            sql.push_str(" LIMIT 9223372036854775807");
        }
        if let Some(n) = self.offset {
            sql.push_str(&format!(" OFFSET {n}"));
        }
        sql.push(';');
        sql
    }
}

/// A decoded `ParsedExpr` (subset): a column reference, a constant, a function
/// call (rendered back to SQL text), or unknown.
#[derive(Debug, Clone, PartialEq)]
pub enum PExpr {
    Column(String),
    Value(ValueLit),
    Call(String, Vec<PExpr>),
    /// `CAST(expr AS type)`: the carried text is the C++ `DataType::ToString()`
    /// spelling (`Varchar`, `Integer`, `Double`, ...).
    Cast(Box<PExpr>, String),
    Other,
}

/// A decoded `ParsedExpr` as the parser's expression tree.
///
/// This is the conversion the executing paths use: the wire structure becomes
/// an AST, and nothing is rendered to text and re-parsed. [`pexpr_sql`] is the
/// diagnostic renderer and is not on any execution path.
pub fn pexpr_ast(e: &PExpr) -> ExprAst {
    match e {
        PExpr::Column(c) => ExprAst::Column(c.clone()),
        PExpr::Value(v) => ExprAst::Literal(v.to_literal()),
        PExpr::Call(n, a) => {
            let args: Vec<ExprAst> = a.iter().map(pexpr_ast).collect();
            // The SDK sends a projected binary expression as
            // `FunctionExpr("+", [a, b])`; the AST has a node for that.
            // Boolean connectives are nodes, not functions.
            if n.eq_ignore_ascii_case("and") {
                if let [l, r] = &args[..] {
                    return ExprAst::And(Box::new(l.clone()), Box::new(r.clone()));
                }
            }
            if n.eq_ignore_ascii_case("or") {
                if let [l, r] = &args[..] {
                    return ExprAst::Or(Box::new(l.clone()), Box::new(r.clone()));
                }
            }
            if n.eq_ignore_ascii_case("not") {
                if let [only] = &args[..] {
                    return ExprAst::Not(Box::new(only.clone()));
                }
            }
            // A comparison is a projected boolean expression, not a function
            // call: `num > 2` has no `>` function to bind.
            if let Some(op) = cmp_op_of_name(n) {
                if let [l, r] = &args[..] {
                    return ExprAst::Cmp(Box::new(l.clone()), op, Box::new(r.clone()));
                }
            }
            if let Some(op) = binary_op_of(n) {
                if let [l, r] = &args[..] {
                    return ExprAst::Binary(Box::new(l.clone()), op, Box::new(r.clone()));
                }
                // A unary sign arrives as the same function with one argument:
                // `-c1` is `-(c1)`, which the AST spells as `0 - c1`.
                if let [only] = &args[..] {
                    if op == parser::BinOp::Sub {
                        return ExprAst::Binary(
                            Box::new(ExprAst::Literal(parser::Literal::Int(0))),
                            op,
                            Box::new(only.clone()),
                        );
                    }
                    return only.clone();
                }
            }
            ExprAst::Func {
                name: canonical_fn_name(n).to_string(),
                args,
            }
        }
        // `CAST(x AS <type>)` keeps the reference's type spelling, which the
        // expression evaluator understands.
        PExpr::Cast(inner, ty) => ExprAst::Func {
            name: "CAST".into(),
            args: vec![
                pexpr_ast(inner),
                ExprAst::Literal(parser::Literal::Str(ty.clone())),
            ],
        },
        // An expression this decoder does not model: `NULL` keeps the statement
        // well-formed, and the executor reports the type error.
        PExpr::Other => ExprAst::Literal(parser::Literal::Null),
    }
}

/// The arithmetic operator a `FunctionExpr` name stands for.
fn binary_op_of(name: &str) -> Option<parser::BinOp> {
    use parser::BinOp::*;
    Some(match name {
        "+" => Add,
        "-" => Sub,
        "*" => Mul,
        "/" => Div,
        "%" => Mod,
        _ => return None,
    })
}

/// Renders a decoded `ParsedExpr` back to SQL text, so a projected function
/// (`year(c1)`, `datepart(c4, c1)`) can be sent to the engine as-is.
///
/// **Diagnostic only**: nothing executes the result. See [`pexpr_ast`].
pub fn pexpr_sql(e: &PExpr) -> String {
    match e {
        PExpr::Column(c) => c.clone(),
        PExpr::Value(v) => v.to_sql(),
        // `in(a, 1, 2, 3)` / `not_in(...)` render as SQL `IN` lists.
        PExpr::Call(n, a)
            if (n.eq_ignore_ascii_case("in") || n.eq_ignore_ascii_case("not_in"))
                && a.len() >= 2 =>
        {
            let op = if n.eq_ignore_ascii_case("not_in") {
                "NOT IN"
            } else {
                "IN"
            };
            let list = a[1..].iter().map(pexpr_sql).collect::<Vec<_>>().join(", ");
            format!("({} {op} ({list}))", pexpr_sql(&a[0]))
        }
        // The SDK sends a projected binary expression as `FunctionExpr("+", [a, b])`.
        PExpr::Call(n, a) if a.len() == 2 && is_binary_op(n) => {
            format!("({} {n} {})", pexpr_sql(&a[0]), pexpr_sql(&a[1]))
        }
        PExpr::Call(n, a) => format!(
            "{}({})",
            canonical_fn_name(n),
            a.iter().map(pexpr_sql).collect::<Vec<_>>().join(", ")
        ),
        PExpr::Cast(inner, ty) => format!("CAST({} AS {})", pexpr_sql(inner), ty),
        PExpr::Other => String::new(),
    }
}

/// The C++ `BaseExpression::Name()` spelling of a projected expression.
///
/// Unlike [`pexpr_sql`] this is *display* text: string constants lose their
/// SQL quotes, a cast prints as `Cast(<arg> AS <type>)`, and the registered
/// function name is used (the catalog knows `ABS`, not `abs`).
pub fn pexpr_name(e: &PExpr) -> String {
    pexpr_name_impl(e, true)
}

/// The name a *group key* keeps: the function name is the one the client sent
/// (`abs(...)`), not the catalog's registered spelling (`ABS(...)`).
pub fn pexpr_name_raw(e: &PExpr) -> String {
    pexpr_name_impl(e, false)
}

fn pexpr_name_impl(e: &PExpr, canonical: bool) -> String {
    let fname = |n: &str| {
        if canonical {
            canonical_fn_name(n).to_string()
        } else {
            n.to_string()
        }
    };
    match e {
        PExpr::Column(c) => c.clone(),
        PExpr::Value(v) => v.to_display(),
        // `filter_text` and `filter_fulltext` both analyse to the special
        // `FilterFulltextExpression`, whose `ToString()` is fixed.
        PExpr::Call(n, a) if is_filter_fn(n) => {
            let text = |i: usize| match a.get(i) {
                Some(PExpr::Value(ValueLit::Str(s))) => s.clone(),
                Some(other) => pexpr_name_impl(other, canonical),
                None => String::new(),
            };
            let options = if a.len() > 2 {
                format!(", '{}'", text(2))
            } else {
                String::new()
            };
            format!("FILTER_FULLTEXT('{}', '{}'{options})", text(0), text(1))
        }
        PExpr::Call(n, a) if a.len() == 2 && is_binary_op(n) => {
            format!(
                "({} {} {})",
                pexpr_name_impl(&a[0], canonical),
                canonical_op_name(n),
                pexpr_name_impl(&a[1], canonical)
            )
        }
        // Pseudo-columns (`_score`, `_distance`, …) are named upper-case and
        // without the empty argument list.
        PExpr::Call(n, a)
            if a.is_empty()
                && matches!(
                    n.to_ascii_lowercase().as_str(),
                    "score" | "distance" | "similarity" | "row_id"
                ) =>
        {
            n.to_ascii_uppercase()
        }
        // The analysed AVG is `sum(x) / count(x)`, and so is its name.
        PExpr::Call(n, a) if n.eq_ignore_ascii_case("avg") && a.len() == 1 => {
            let arg = match &a[0] {
                PExpr::Column(c) if c == "*" => "star".to_string(),
                other => pexpr_name_impl(other, canonical),
            };
            format!("(sum({arg}) / count({arg}))")
        }
        PExpr::Call(n, a) => {
            // A star argument is named `star` by the C++ printer
            // (`count(*)` comes back as `count(star)`).
            let args = a
                .iter()
                .map(|x| match x {
                    PExpr::Column(c) if c == "*" => "star".to_string(),
                    other => pexpr_name_impl(other, canonical),
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({args})", fname(n))
        }
        PExpr::Cast(inner, ty) => {
            format!("Cast({} AS {})", pexpr_name_impl(inner, canonical), ty)
        }
        PExpr::Other => String::new(),
    }
}

/// True for the two spellings of the full-text filter function.
fn is_filter_fn(name: &str) -> bool {
    name.eq_ignore_ascii_case("filter_text") || name.eq_ignore_ascii_case("filter_fulltext")
}

/// Connectives are registered in upper case, so the printer spells them so.
fn canonical_op_name(name: &str) -> &str {
    if name.eq_ignore_ascii_case("and") {
        "AND"
    } else if name.eq_ignore_ascii_case("or") {
        "OR"
    } else if name.eq_ignore_ascii_case("not") {
        "NOT"
    } else {
        name
    }
}

/// The C++ catalog registers most scalars in lower case but a few in upper
/// case, and the projection name comes from those registered names.
fn canonical_fn_name(name: &str) -> &str {
    if name.eq_ignore_ascii_case("abs") {
        "ABS"
    } else if name.eq_ignore_ascii_case("pow") {
        "POW"
    } else {
        name
    }
}

/// Functions that return a boolean, usable directly as a filter.
fn is_boolean_fn(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "regex"
            | "like"
            | "not_like"
            | "ilike"
            | "not_ilike"
            | "filter_text"
            | "filter_fulltext"
            | "filter_sparse"
            | "contains"
            | "startswith"
            | "endswith"
            | "json_contains"
            | "json_exists_path"
    )
}

/// True when the expression is a predicate (a comparison, a connective, `IN`
/// or `NOT`) rather than a value.
fn is_predicate_pexpr(e: &PExpr) -> bool {
    match e {
        PExpr::Call(n, args) => {
            let n = n.to_ascii_lowercase();
            is_boolean_fn(&n)
                || matches!(
                    n.as_str(),
                    "=" | "=="
                        | "!="
                        | "<>"
                        | "<"
                        | "<="
                        | ">"
                        | ">="
                        | "and"
                        | "or"
                        | "not"
                        | "in"
                        | "not_in"
                        | "between"
                        | "is_null"
                        | "is_not_null"
                ) && !args.is_empty()
        }
        _ => false,
    }
}

/// Arithmetic/comparison operators the SDK encodes as two-argument functions.
fn is_binary_op(name: &str) -> bool {
    matches!(
        name,
        "+" | "-"
            | "*"
            | "/"
            | "%"
            | "="
            | "=="
            | "!="
            | "<>"
            | "<"
            | "<="
            | ">"
            | ">="
            | "and"
            | "or"
    )
}

/// Reads a `FunctionExpr`: `{1: string function_name, 2: list<ParsedExpr> arguments}`.
fn read_function_expr(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(String, Vec<PExpr>)> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut name, mut args) = (String::new(), Vec::new());
    loop {
        let g = ip.read_field_begin().map_err(tw)?;
        if g.field_type == TType::Stop {
            break;
        }
        match g.id {
            Some(1) => name = ip.read_string().map_err(tw)?,
            Some(2) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    args.push(read_pexpr(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            _ => ip.skip(g.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((name, args))
}

/// Reads any `ParsedExpr`, extracting the `ConstantExpr`/`ColumnExpr` form.
pub fn read_pexpr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<PExpr> {
    ip.read_struct_begin().map_err(tw)?; // ParsedExpr
    let mut out = PExpr::Other;
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        if fd.id == Some(1) {
            ip.read_struct_begin().map_err(tw)?; // union
            let uf = ip.read_field_begin().map_err(tw)?;
            match uf.id {
                Some(1) if uf.field_type == TType::Struct => {
                    out = PExpr::Value(read_constant_expr(ip)?)
                }
                Some(2) if uf.field_type == TType::Struct => {
                    let (names, star) = read_column_expr(ip)?;
                    // `count(*)` carries a star column with no name.
                    out = if star && names.is_empty() {
                        PExpr::Column("*".into())
                    } else {
                        PExpr::Column(names.into_iter().next().unwrap_or_default())
                    };
                }
                Some(3) if uf.field_type == TType::Struct => {
                    let (name, args) = read_function_expr(ip)?;
                    out = PExpr::Call(name, args);
                }
                // `InExpr` nested inside another expression: `c1 IN (1, 2)`.
                Some(11) if uf.field_type == TType::Struct => {
                    ip.read_struct_begin().map_err(tw)?;
                    let mut left = PExpr::Other;
                    let mut vals: Vec<PExpr> = Vec::new();
                    let mut in_type = true;
                    loop {
                        let g = ip.read_field_begin().map_err(tw)?;
                        if g.field_type == TType::Stop {
                            break;
                        }
                        match (g.id, g.field_type) {
                            (Some(1), TType::Struct) => left = read_pexpr(ip)?,
                            (Some(2), TType::List) => {
                                let l = ip.read_list_begin().map_err(tw)?;
                                for _ in 0..l.size {
                                    vals.push(read_pexpr(ip)?);
                                }
                                ip.read_list_end().map_err(tw)?;
                            }
                            (Some(3), TType::Bool) => in_type = ip.read_bool().map_err(tw)?,
                            _ => ip.skip(g.field_type).map_err(tw)?,
                        }
                        ip.read_field_end().map_err(tw)?;
                    }
                    ip.read_struct_end().map_err(tw)?;
                    let mut args = vec![left];
                    args.extend(vals);
                    out = PExpr::Call(if in_type { "in" } else { "not_in" }.to_string(), args);
                }
                // `CastExpr`: `{1: expr, 2: data_type}`.
                Some(12) if uf.field_type == TType::Struct => out = read_cast_pexpr(ip)?,
                _ => ip.skip(uf.field_type).map_err(tw)?,
            }
            let _ = ip.read_field_end();
            let _ = ip.read_field_begin(); // stop of union
            ip.read_struct_end().map_err(tw)?;
        } else {
            ip.skip(fd.field_type).map_err(tw)?;
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `CastExpr` (`{1: expr, 2: data_type}`) into a [`PExpr::Cast`].
fn read_cast_pexpr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<PExpr> {
    ip.read_struct_begin().map_err(tw)?;
    let mut inner = PExpr::Other;
    let mut ty = String::new();
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::Struct => inner = read_pexpr(ip)?,
            Some(2) if f.field_type == TType::Struct => {
                let (logic, _) = read_data_type(ip)?;
                ty = logic_type_name(logic);
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(PExpr::Cast(Box::new(inner), ty))
}

/// The thrift `LogicType` name for a wire ordinal, i.e. the spelling C++'s
/// `DataType::ToString()` uses for a cast target (`Varchar`, `Integer`, ...).
fn logic_type_name(logic: i32) -> String {
    match logic {
        0 => "Boolean",
        1 => "TinyInt",
        2 => "SmallInt",
        3 => "Integer",
        4 => "BigInt",
        5 => "HugeInt",
        6 => "Decimal",
        7 => "Float",
        8 => "Double",
        9 => "Float16",
        10 => "BFloat16",
        11 => "Varchar",
        12 => "Embedding",
        13 => "Tensor",
        14 => "TensorArray",
        15 => "Sparse",
        16 => "MultiVector",
        17 => "Date",
        18 => "Time",
        19 => "DateTime",
        20 => "Timestamp",
        21 => "Interval",
        22 => "Array",
        23 => "Json",
        _ => "Varchar",
    }
    .to_string()
}

/// Reads a `SearchExpr` (`{1: list<GenericMatchExpr>, 2: list<FusionExpr>}`)
/// as a [`SearchClause`].
fn read_search_expr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<SearchClause>> {
    ip.read_struct_begin().map_err(tw)?;
    let mut clause = SearchClause::default();
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::List) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if let Some(m) = read_generic_match(ip)? {
                        clause.matches.push(m);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            (Some(2), TType::List) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if let Some(fs) = read_fusion_expr(ip)? {
                        clause.fusions.push(fs);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    if clause.matches.is_empty() && clause.fusions.is_empty() {
        return Ok(None);
    }
    // The last fusion decides the final score.
    if let Some((name, params)) = clause.fusions.last() {
        clause.fusion = Some(name.clone());
        clause.fusion_params = Some(params.clone());
    }
    Ok(Some(clause))
}

/// Reads a `GenericMatchExpr` union into one `MATCH …` term.
fn read_generic_match(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Option<MatchClause>> {
    ip.read_struct_begin().map_err(tw)?;
    let mut out = None;
    let f = ip.read_field_begin().map_err(tw)?;
    match (f.id, f.field_type) {
        (Some(4), TType::Struct) => out = read_match_text(ip)?,
        (Some(1), TType::Struct) => out = read_knn_match(ip)?,
        (Some(2), TType::Struct) => out = read_sparse_match(ip)?,
        (Some(3), TType::Struct) => out = read_tensor_match(ip)?,
        _ => ip.skip(f.field_type).map_err(tw)?,
    }
    let _ = ip.read_field_end();
    let _ = ip.read_field_begin(); // stop of the union
    ip.read_struct_end().map_err(tw)?;
    Ok(out)
}

/// `MATCH TEXT (fields, 'text'[, 'opts'][, WHERE …])`.
fn read_match_text(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<MatchClause>> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut fields, mut text, mut opts) = (String::new(), String::new(), String::new());
    let mut filter: Option<Predicate> = None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => fields = ip.read_string().map_err(tw)?,
            Some(2) => text = ip.read_string().map_err(tw)?,
            Some(3) => opts = ip.read_string().map_err(tw)?,
            Some(4) if f.field_type == TType::Struct => filter = read_where(ip)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    let mut args = vec![ExprAst::Literal(parser::Literal::Str(text))];
    if !opts.is_empty() {
        args.push(ExprAst::Literal(parser::Literal::Str(opts)));
    }
    Ok(Some(MatchClause {
        kind: "TEXT".into(),
        column: fields,
        args,
        filter,
    }))
}

/// `FUSION('method'[, 'options'])`.
fn read_fusion_expr(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Option<(String, String)>> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut method, mut opts) = (String::new(), String::new());
    let mut tensor: Option<(String, Vec<String>, i32, String)> = None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => method = ip.read_string().map_err(tw)?,
            Some(2) => opts = ip.read_string().map_err(tw)?,
            // `optional_match_tensor_expr`: the fused MaxSim query.
            Some(3) if f.field_type == TType::Struct => tensor = read_tensor_parts(ip)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    // A fused tensor query carries its column, vector and element type as
    // option entries, which is how the engine's fusion reads them.
    if let Some((col, vec, elem, _)) = tensor {
        let extra = format!(
            "column_name={col};search_tensor=[{}];tensor_data_type={}",
            vec.join(","),
            knn_element(elem)
        );
        opts = if opts.is_empty() {
            extra
        } else {
            format!("{opts};{extra}")
        };
    }
    if method.is_empty() {
        return Ok(None);
    }
    Ok(Some((method, opts)))
}

/// Reads the `list<InitParameter>` of a search term.
fn read_init_params(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Vec<(String, String)>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out: Vec<(String, String)> = Vec::new();
    for _ in 0..l.size {
        let (mut k, mut v) = (String::new(), String::new());
        ip.read_struct_begin().map_err(tw)?;
        loop {
            let f = ip.read_field_begin().map_err(tw)?;
            if f.field_type == TType::Stop {
                break;
            }
            match f.id {
                Some(1) => k = ip.read_string().map_err(tw)?,
                Some(2) => v = ip.read_string().map_err(tw)?,
                _ => ip.skip(f.field_type).map_err(tw)?,
            }
            ip.read_field_end().map_err(tw)?;
        }
        ip.read_struct_end().map_err(tw)?;
        if !k.is_empty() {
            out.push((k, v));
        }
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

fn knn_metric(code: i32) -> &'static str {
    match code {
        0 => "l2",
        1 => "cosine",
        2 => "ip",
        3 => "hamming",
        _ => "l2",
    }
}

fn knn_element(code: i32) -> &'static str {
    // Thrift `ElementType`: 0 bit, 1 uint8, 2 int8, 3 int16, 4 int32,
    // 5 int64, 6 float32, 7 float64, 8 float16, 9 bfloat16.
    match code {
        0 => "bit",
        1 => "uint8",
        2 => "int8",
        3 => "int16",
        4 => "int32",
        5 => "int64",
        6 => "float",
        7 => "double",
        8 => "float16",
        9 => "bfloat16",
        _ => "float",
    }
}

/// `MATCH VECTOR (col, [..], 'elem', 'metric', topn[, 'opts'])`.
fn read_knn_match(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<MatchClause>> {
    ip.read_struct_begin().map_err(tw)?;
    let mut col = String::new();
    let mut vec: Vec<String> = Vec::new();
    let mut elem = 6i32;
    let mut metric = 0i32;
    let mut topn = 10i64;
    let mut params: Vec<(String, String)> = Vec::new();
    let mut filter: Option<Predicate> = None;
    let mut query_expr: Option<ExprAst> = None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::Struct => {
                let (names, _) = read_column_expr(ip)?;
                col = names.into_iter().next().unwrap_or_default();
            }
            Some(2) if f.field_type == TType::Struct => vec = read_embedding_values(ip)?,
            Some(3) => elem = ip.read_i32().map_err(tw)?,
            Some(4) => metric = ip.read_i32().map_err(tw)?,
            Some(5) => topn = ip.read_i64().map_err(tw)?,
            Some(6) if f.field_type == TType::List => params = read_init_params(ip)?,
            Some(7) if f.field_type == TType::Struct => filter = read_where(ip)?,
            Some(8) if f.field_type == TType::Struct => {
                let (name, args) = read_function_expr(ip)?;
                query_expr = Some(if name.eq_ignore_ascii_case("fde") {
                    ExprAst::Literal(parser::Literal::Array(
                        fde_arguments(&args)?
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                    ))
                } else {
                    pexpr_ast(&PExpr::Call(name, args))
                });
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    if col.is_empty() {
        return Ok(None);
    }
    // `index_name` and `ignore_index` are mutually exclusive.
    let named = params
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("index_name"));
    let ignoring = params
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("ignore_index") && v.eq_ignore_ascii_case("true"));
    if named && ignoring {
        // Reject it in the *engine*, not while decoding, so the whole request
        // is consumed and the connection stays usable. The engine reads the
        // contradiction from the option bag.
        let name = params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("index_name"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        return Ok(Some(MatchClause {
            kind: "VECTOR".into(),
            column: col,
            args: vec![
                ExprAst::Literal(parser::Literal::Array(vec)),
                ExprAst::Literal(parser::Literal::Str(knn_element(elem).into())),
                ExprAst::Literal(parser::Literal::Str(knn_metric(metric).into())),
                ExprAst::Literal(parser::Literal::Int(topn)),
                ExprAst::Literal(parser::Literal::Str(format!(
                    "index_name={name};ignore_index=true"
                ))),
            ],
            filter,
        }));
    }
    let query = query_expr.unwrap_or(ExprAst::Literal(parser::Literal::Array(vec)));
    // The option bag keeps every entry: the executor validates `index_name`
    // (an unknown one is an error) and reads `ignore_index` from it. Splitting
    // the hints out is only how the *SQL* form spelled them.
    // Every option goes into the bag, index hints included: the executor
    // validates `index_name` and reads `ignore_index` from it.
    let opts = params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";");
    let mut args = vec![
        query,
        ExprAst::Literal(parser::Literal::Str(knn_element(elem).into())),
        ExprAst::Literal(parser::Literal::Str(knn_metric(metric).into())),
        ExprAst::Literal(parser::Literal::Int(topn)),
    ];
    if !opts.is_empty() {
        args.push(ExprAst::Literal(parser::Literal::Str(opts)));
    }
    Ok(Some(MatchClause {
        kind: "VECTOR".into(),
        column: col,
        args,
        filter,
    }))
}

/// `MATCH SPARSE (col, {i:v,…}, 'metric', topn[, 'opts'])`.
fn read_sparse_match(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<MatchClause>> {
    ip.read_struct_begin().map_err(tw)?;
    let mut col = String::new();
    let mut sparse: Vec<String> = Vec::new();
    let mut metric = String::new();
    let mut topn = 10i64;
    let mut params: Vec<(String, String)> = Vec::new();
    let mut filter: Option<Predicate> = None;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::Struct => {
                let (names, _) = read_column_expr(ip)?;
                col = names.into_iter().next().unwrap_or_default();
            }
            Some(2) if f.field_type == TType::Struct => {
                sparse = sparse_pairs(&read_constant_expr(ip)?);
            }
            Some(3) => metric = ip.read_string().map_err(tw)?,
            Some(4) => topn = ip.read_i64().map_err(tw)?,
            Some(5) if f.field_type == TType::List => params = read_init_params(ip)?,
            Some(6) if f.field_type == TType::Struct => filter = read_where(ip)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    if col.is_empty() {
        return Ok(None);
    }
    // Every option goes into the bag, index hints included: the executor
    // validates `index_name` and reads `ignore_index` from it.
    let opts = params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";");
    let mut args = vec![
        ExprAst::Literal(parser::Literal::Array(sparse)),
        ExprAst::Literal(parser::Literal::Str(metric)),
        ExprAst::Literal(parser::Literal::Int(topn)),
    ];
    if !opts.is_empty() {
        args.push(ExprAst::Literal(parser::Literal::Str(opts)));
    }
    Ok(Some(MatchClause {
        kind: "SPARSE".into(),
        column: col,
        args,
        filter,
    }))
}

/// The `i:v` items of a sparse constant, which is how the sparse reader wants
/// the query.
fn sparse_pairs(constant: &ValueLit) -> Vec<String> {
    match constant {
        // A tensor-shaped constant is not a sparse query; the engine reports
        // the empty vector.
        ValueLit::IntTensor(_) | ValueLit::FloatTensor(_) => Vec::new(),
        ValueLit::Sparse {
            indices,
            ints,
            floats,
            is_float,
        } => indices
            .iter()
            .enumerate()
            .map(|(k, i)| {
                if *is_float {
                    format!("{i}:{}", floats[k])
                } else {
                    format!("{i}:{}", ints[k])
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `(column, [..], element_type, opts)` of a tensor match.
type TensorMatchParts = (String, Vec<String>, i32, String);

fn read_tensor_parts(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Option<TensorMatchParts>> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut col, mut vec, mut elem, mut opts) = (String::new(), Vec::new(), 6i32, String::new());
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            // 1 is `search_method`, a string the SQL form passed positionally;
            // the tree carries it in the clause's kind.
            Some(1) => {
                let _method = ip.read_string().map_err(tw)?;
            }
            Some(2) if f.field_type == TType::Struct => {
                let (names, _) = read_column_expr(ip)?;
                col = names.into_iter().next().unwrap_or_default();
            }
            Some(3) => elem = ip.read_i32().map_err(tw)?,
            Some(4) if f.field_type == TType::Struct => vec = read_embedding_values(ip)?,
            Some(5) => opts = ip.read_string().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    if col.is_empty() {
        return Ok(None);
    }
    Ok(Some((col, vec, elem, opts)))
}

/// `MATCH TENSOR (col, [..], 'elem', 'maxsim'[, 'opts'])`.
fn read_tensor_match(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<MatchClause>> {
    let Some((col, vec, elem, opts)) = read_tensor_parts(ip)? else {
        return Ok(None);
    };
    let mut args = vec![
        ExprAst::Literal(parser::Literal::Array(vec)),
        ExprAst::Literal(parser::Literal::Str(knn_element(elem).into())),
        ExprAst::Literal(parser::Literal::Str("maxsim".into())),
    ];
    if !opts.is_empty() {
        args.push(ExprAst::Literal(parser::Literal::Str(opts)));
    }
    Ok(Some(MatchClause {
        kind: "TENSOR".into(),
        column: col,
        args,
        filter: None,
    }))
}

/// Reads an `EmbeddingData` as the query vector's items.
fn read_embedding_values(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<String>> {
    ip.read_struct_begin().map_err(tw)?;
    let mut vals: Vec<String> = Vec::new();
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        if let TType::List = f.field_type {
            let l = ip.read_list_begin().map_err(tw)?;
            // The *element* type is in the list header, not the field header.
            let elem_type = l.element_type;
            vals.clear();
            for _ in 0..l.size {
                match elem_type {
                    TType::Bool => vals.push(ip.read_bool().map_err(tw)?.to_string()),
                    TType::I16 => vals.push(ip.read_i16().map_err(tw)?.to_string()),
                    TType::I32 => vals.push(ip.read_i32().map_err(tw)?.to_string()),
                    TType::I64 => vals.push(ip.read_i64().map_err(tw)?.to_string()),
                    TType::Double => vals.push(fmt_number(ip.read_double().map_err(tw)?)),
                    _ => {
                        ip.skip(elem_type).map_err(tw)?;
                    }
                }
            }
            ip.read_list_end().map_err(tw)?;
        } else {
            ip.skip(f.field_type).map_err(tw)?;
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(vals)
}

/// A compact decimal for a float literal (always with a fractional part, so
/// the SQL lexer reads it as a float rather than an integer).
fn fmt_number(f: f64) -> String {
    let s = format!("{f}");
    if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") {
        s
    } else {
        format!("{s}.0")
    }
}

fn sql_op(name: &str) -> Option<&'static str> {
    Some(match name {
        "=" | "==" => "=",
        "!=" | "<>" => "!=",
        "<" => "<",
        "<=" => "<=",
        ">" => ">",
        ">=" => ">=",
        _ => return None,
    })
}

/// Reads a `where_expr` (`ParsedExpr` → `FunctionExpr`) as a predicate tree.
///
/// The predicate is what the executor takes; it used to be rendered to SQL text
/// here and re-parsed, which made the request's own values statement text.
fn read_where(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Option<Predicate>> {
    ip.read_struct_begin().map_err(tw)?; // ParsedExpr
    let mut pred: Option<Predicate> = None;
    // A ColumnExpr/ConstantExpr is not a predicate ("filter('c1')").
    let mut not_predicate = false;
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        if fd.id == Some(1) {
            // union: field 3 = function_expr
            ip.read_struct_begin().map_err(tw)?;
            let uf = ip.read_field_begin().map_err(tw)?;
            if uf.id == Some(3) && uf.field_type == TType::Struct {
                // FunctionExpr { 1: name, 2: args }
                ip.read_struct_begin().map_err(tw)?;
                let (mut name, mut args) = (String::new(), Vec::new());
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    match g.id {
                        Some(1) => name = ip.read_string().map_err(tw)?,
                        Some(2) => {
                            let l = ip.read_list_begin().map_err(tw)?;
                            for _ in 0..l.size {
                                args.push(read_pexpr(ip)?);
                            }
                            ip.read_list_end().map_err(tw)?;
                        }
                        _ => ip.skip(g.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
                // Either side may be an expression (`sqrt(c1) = 2`), and the
                // connectives arrive as functions too. `as_predicate` decodes
                // any of those shapes, so the wire's nesting is preserved.
                let call = PExpr::Call(name.clone(), args.clone());
                let is_logical = name.eq_ignore_ascii_case("and")
                    || name.eq_ignore_ascii_case("or")
                    || name.eq_ignore_ascii_case("not");
                if sql_op(&name).is_some()
                    || name.eq_ignore_ascii_case("in")
                    || name.eq_ignore_ascii_case("not_in")
                    || name.eq_ignore_ascii_case("is_null")
                    || name.eq_ignore_ascii_case("is_not_null")
                    || is_logical
                {
                    if is_logical
                        && !args.iter().all(is_predicate_pexpr)
                        && !matches!(args.as_slice(), [only]
                            if name.eq_ignore_ascii_case("not") && is_predicate_pexpr(only))
                    {
                        // `AND`/`OR` over non-boolean operands is a type error.
                        not_predicate = true;
                    } else {
                        pred = Some(as_predicate(&call));
                    }
                } else if is_boolean_fn(&name) {
                    // A boolean-valued function (`regex(c1, 'bc')`).
                    pred = Some(Predicate::IsTrue(pexpr_ast(&call)));
                } else {
                    // A non-boolean function (`_row_id()`, `*`, …) — report it
                    // after the request is fully read.
                    not_predicate = true;
                }
                if pred.is_none()
                    && !not_predicate
                    && (name.eq_ignore_ascii_case("and") || name.eq_ignore_ascii_case("or"))
                {
                    // `AND`/`OR` over non-boolean operands is a type error.
                    not_predicate = true;
                }
            } else if uf.id == Some(11) && uf.field_type == TType::Struct {
                // `InExpr { 1: left_operand, 2: arguments, 3: in_type }` —
                // `c1 IN (1, 2, 3)` / `NOT IN`.
                ip.read_struct_begin().map_err(tw)?;
                let mut left = PExpr::Other;
                let mut vals: Vec<PExpr> = Vec::new();
                let mut negated = false;
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    match (g.id, g.field_type) {
                        (Some(1), TType::Struct) => left = read_pexpr(ip)?,
                        (Some(2), TType::List) => {
                            let l = ip.read_list_begin().map_err(tw)?;
                            for _ in 0..l.size {
                                vals.push(read_pexpr(ip)?);
                            }
                            ip.read_list_end().map_err(tw)?;
                        }
                        (Some(3), TType::Bool) => {
                            // `in_type` is true for `IN`, false for `NOT IN`.
                            negated = !ip.read_bool().map_err(tw)?;
                        }
                        _ => ip.skip(g.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
                pred = Some(Predicate::In(
                    pexpr_ast(&left),
                    vals.iter().map(pexpr_ast).collect(),
                    negated,
                ));
            } else {
                // A bare column / star is not a predicate; report it after the
                // whole request is read (see NON_BOOLEAN_FILTER).
                not_predicate = true;
                ip.skip(uf.field_type).map_err(tw)?;
            }
            let _ = ip.read_field_end();
            let _ = ip.read_field_begin();
            ip.read_struct_end().map_err(tw)?;
        } else {
            ip.skip(fd.field_type).map_err(tw)?;
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    if not_predicate && pred.is_none() {
        // The whole request is already consumed, so the caller can still reply
        // with the error without desynchronising the stream.
        return Err(Error::Invalid(
            "parser: the filter must be a boolean expression".into(),
        ));
    }
    Ok(pred)
}

/// A decoded expression as a predicate, for an `AND`/`OR` operand.
fn as_predicate(e: &PExpr) -> Predicate {
    // A nested comparison (`c1 > 0.1` inside `and(...)`) is a predicate, not a
    // boolean expression the evaluator knows how to call: `<` is not a
    // function. Decode it here rather than letting it reach the binder.
    match e {
        PExpr::Call(name, args) => match (sql_op(name), &args[..]) {
            (Some(op), [l, r]) => Predicate::Cmp(pexpr_ast(l), cmp_op_of(op), pexpr_ast(r)),
            (None, [head, rest @ ..])
                if (name.eq_ignore_ascii_case("in") || name.eq_ignore_ascii_case("not_in"))
                    && !rest.is_empty() =>
            {
                Predicate::In(
                    pexpr_ast(head),
                    rest.iter().map(pexpr_ast).collect(),
                    name.eq_ignore_ascii_case("not_in"),
                )
            }
            (None, [l, r]) if name.eq_ignore_ascii_case("and") => Predicate::Bool(
                Box::new(as_predicate(l)),
                parser::BoolOp::And,
                Box::new(as_predicate(r)),
            ),
            (None, [l, r]) if name.eq_ignore_ascii_case("or") => Predicate::Bool(
                Box::new(as_predicate(l)),
                parser::BoolOp::Or,
                Box::new(as_predicate(r)),
            ),
            (None, [only]) if name.eq_ignore_ascii_case("not") => {
                Predicate::Not(Box::new(as_predicate(only)))
            }
            (None, [only]) if name.eq_ignore_ascii_case("is_null") => {
                Predicate::IsNull(pexpr_ast(only), false)
            }
            (None, [only]) if name.eq_ignore_ascii_case("is_not_null") => {
                Predicate::IsNull(pexpr_ast(only), true)
            }
            _ => Predicate::IsTrue(pexpr_ast(e)),
        },
        _ => Predicate::IsTrue(pexpr_ast(e)),
    }
}

/// The aggregate a wire function name stands for, if it is one.
fn agg_func_of(name: &str) -> Option<parser::AggFunc> {
    use parser::AggFunc::*;
    Some(match name.to_ascii_uppercase().as_str() {
        "COUNT" => Count,
        "SUM" => Sum,
        "AVG" => Avg,
        "MIN" => Min,
        "MAX" => Max,
        "FIRST" => First,
        "LAST" => Last,
        _ => return None,
    })
}

/// The comparison a wire function name stands for, if it is a comparison.
fn cmp_op_of_name(name: &str) -> Option<parser::CmpOp> {
    match name {
        "=" | "==" | "!=" | "<>" | "<" | "<=" | ">" | ">=" => Some(cmp_op_of(name)),
        _ => None,
    }
}

/// The comparison a wire operator name stands for.
fn cmp_op_of(op: &str) -> parser::CmpOp {
    use parser::CmpOp::*;
    match op {
        "!=" => Ne,
        "<" => Lt,
        "<=" => Le,
        ">" => Gt,
        ">=" => Ge,
        _ => Eq,
    }
}

/// Reads a `ColumnExpr`: `{1: list<string> column_name, 2: bool star}`.
fn read_column_expr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(Vec<String>, bool)> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut names, mut star) = (Vec::new(), false);
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    names.push(ip.read_string().map_err(tw)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(2) => star = ip.read_bool().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((names, star))
}

/// Replaces projection aliases inside a fragment of **client** SQL text.
///
/// This works on text because the REST DSL carries its filter as text: the
/// fragment is parsed once, after the substitution. The Thrift path decodes
/// structured expressions instead and uses [`substitute_expr_aliases`].
pub(crate) fn substitute_aliases(text: &str, aliases: &[(String, String)]) -> String {
    if aliases.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    while i < bytes.len() {
        let c = bytes[i];
        if c == '\'' || c == '"' {
            let quote = c;
            out.push(c);
            i += 1;
            while i < bytes.len() {
                out.push(bytes[i]);
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len() && is_ident(bytes[i]) {
                out.push(bytes[i]);
                i += 1;
            }
            let word: String = bytes[start..i].iter().collect();
            if let Some((_, expr)) = aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(&word)) {
                out.truncate(out.len() - word.len());
                out.push('(');
                out.push_str(expr);
                out.push(')');
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Replaces a projection alias inside an expression with what it projects.
///
/// `SELECT substring(c2,0,5) AS c2_sub … WHERE c2_sub = 'hello'` names the
/// projection in `WHERE`; the planner resolves `WHERE` against table columns
/// only, so the alias is substituted here - the same thing the SQL text used to
/// get from [`substitute_aliases`].
fn substitute_expr_aliases(e: &ExprAst, aliases: &[(String, ExprAst)]) -> ExprAst {
    if aliases.is_empty() {
        return e.clone();
    }
    let sub = |x: &ExprAst| substitute_expr_aliases(x, aliases);
    match e {
        ExprAst::Column(c) => match aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(c)) {
            Some((_, replacement)) => replacement.clone(),
            None => e.clone(),
        },
        ExprAst::Literal(_) => e.clone(),
        ExprAst::Func { name, args } => ExprAst::Func {
            name: name.clone(),
            args: args.iter().map(sub).collect(),
        },
        ExprAst::Agg {
            func,
            args,
            distinct,
            star,
        } => ExprAst::Agg {
            func: *func,
            args: args.iter().map(sub).collect(),
            distinct: *distinct,
            star: *star,
        },
        ExprAst::Binary(a, op, b) => ExprAst::Binary(Box::new(sub(a)), *op, Box::new(sub(b))),
        ExprAst::Cmp(a, op, b) => ExprAst::Cmp(Box::new(sub(a)), *op, Box::new(sub(b))),
        ExprAst::Not(a) => ExprAst::Not(Box::new(sub(a))),
        ExprAst::And(a, b) => ExprAst::And(Box::new(sub(a)), Box::new(sub(b))),
        ExprAst::Or(a, b) => ExprAst::Or(Box::new(sub(a)), Box::new(sub(b))),
    }
}

/// [`substitute_expr_aliases`] over a predicate.
fn substitute_pred_aliases(p: &Predicate, aliases: &[(String, ExprAst)]) -> Predicate {
    if aliases.is_empty() {
        return p.clone();
    }
    let e = |x: &ExprAst| substitute_expr_aliases(x, aliases);
    match p {
        Predicate::Cmp(a, op, b) => Predicate::Cmp(e(a), *op, e(b)),
        Predicate::IsTrue(x) => Predicate::IsTrue(e(x)),
        Predicate::IsNull(x, negated) => Predicate::IsNull(e(x), *negated),
        Predicate::Like(x, pat, esc, negated) => Predicate::Like(e(x), e(pat), *esc, *negated),
        Predicate::In(x, values, negated) => {
            Predicate::In(e(x), values.iter().map(e).collect(), *negated)
        }
        Predicate::Bool(a, op, b) => Predicate::Bool(
            Box::new(substitute_pred_aliases(a, aliases)),
            *op,
            Box::new(substitute_pred_aliases(b, aliases)),
        ),
        Predicate::Not(a) => Predicate::Not(Box::new(substitute_pred_aliases(a, aliases))),
    }
}

/// The expression a projection stands for, for alias substitution.
fn item_as_expr(item: &Option<SelectItem>) -> Option<ExprAst> {
    match item.as_ref()? {
        SelectItem::Column(c) => Some(ExprAst::Column(c.clone())),
        SelectItem::Expr(e) => Some(e.clone()),
        SelectItem::Func { name, args } => Some(ExprAst::Func {
            name: name.clone(),
            args: args.clone(),
        }),
        SelectItem::Aggregate(a) => Some(ExprAst::Func {
            name: a.func.as_str().to_string(),
            args: a.arg_exprs.iter().flatten().cloned().collect(),
        }),
        SelectItem::Literal(l) => Some(ExprAst::Literal(l.clone())),
        SelectItem::Star => None,
    }
}

/// Reads one `select_list` entry.
///
/// The projection becomes an AST item; the display/raw names the client sees
/// are derived from it. `star` and the alias are recorded on the request as
/// they are met, and `None` means "nothing projectable in this entry".
fn read_select_item(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
    req: &mut SelectReq,
    bad: &mut Vec<String>,
) -> Result<Option<SelectItem>> {
    ip.read_struct_begin().map_err(tw)?; // ParsedExpr
    let mut item: Option<SelectItem> = None;
    let mut display: Vec<String> = Vec::new();
    let mut raw: Vec<String> = Vec::new();
    let mut star = false;
    let mut alias: Option<String> = None;
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        if fd.id == Some(2) && fd.field_type == TType::String {
            // `ParsedExpr.alias_name`: `sum(c1) AS sum1`.
            alias = Some(ip.read_string().map_err(tw)?);
        } else if fd.id == Some(1) {
            ip.read_struct_begin().map_err(tw)?; // ParsedExprType union
            let uf = ip.read_field_begin().map_err(tw)?;
            if uf.id == Some(2) && uf.field_type == TType::Struct {
                let (names, s) = read_column_expr(ip)?;
                star = s;
                if star {
                    // `*` expands to the table's columns, so it contributes no
                    // output name of its own: `names` holds only the
                    // projections the client spelled out, which is what the
                    // response renames (the expanded columns keep the table's).
                    item = Some(SelectItem::Star);
                } else if let Some(first) = names.first() {
                    item = Some(SelectItem::Column(first.clone()));
                    for n in &names {
                        display.push(n.clone());
                        raw.push(n.clone());
                    }
                }
            } else if uf.id == Some(3) && uf.field_type == TType::Struct {
                // A projected function (`year(c1)`).
                let (name, args) = read_function_expr(ip)?;
                // A projection like `c1 + 0.1 AND c2 - 1.0` is a type error.
                // Record it and keep parsing: bailing out here would leave the
                // request half-read and desynchronise the connection.
                if (name.eq_ignore_ascii_case("and") || name.eq_ignore_ascii_case("or"))
                    && !args.iter().all(is_predicate_pexpr)
                {
                    bad.push("parser: AND/OR operands must be boolean expressions".to_string());
                }
                let e = PExpr::Call(name.clone(), args.clone());
                // An aggregate is a select-list node, not a scalar call: the
                // executor groups by it, and `count(*)` has no argument.
                item = Some(match agg_func_of(&name) {
                    Some(func) => {
                        let (mut names, mut exprs) = (Vec::new(), Vec::new());
                        for a in &args {
                            match a {
                                PExpr::Column(c) => {
                                    names.push(c.clone());
                                    exprs.push(None);
                                }
                                other => {
                                    names.push(parser::render::expr(&pexpr_ast(other)));
                                    exprs.push(Some(pexpr_ast(other)));
                                }
                            }
                        }
                        // `count(*)` arrives as one `*` column, which is the
                        // "no argument" spelling of the aggregate.
                        if names == ["*"] {
                            names.clear();
                            exprs.clear();
                        }
                        SelectItem::Aggregate(parser::SelectAgg {
                            func,
                            args: names,
                            arg_exprs: exprs,
                            distinct: false,
                        })
                    }
                    // A scalar function stays `Func`: `UNNEST` and the
                    // aggregate-adjacent helpers are found by name there.
                    None => match pexpr_ast(&e) {
                        ExprAst::Func { name, args } => SelectItem::Func { name, args },
                        other => SelectItem::Expr(other),
                    },
                });
                display.push(pexpr_name(&e));
                raw.push(pexpr_name_raw(&e));
            } else if uf.id == Some(12) && uf.field_type == TType::Struct {
                // A cast: `Cast(c3 AS Varchar)` is the client-facing name.
                let e = read_cast_pexpr(ip)?;
                item = Some(SelectItem::Expr(pexpr_ast(&e)));
                display.push(pexpr_name(&e));
                raw.push(pexpr_name_raw(&e));
            } else if uf.field_type == TType::Struct {
                // consume the nested expression struct explicitly (a `skip` on
                // a struct holding lists can under-consume)
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let f2 = ip.read_field_begin().map_err(tw)?;
                    if f2.field_type == TType::Stop {
                        break;
                    }
                    ip.skip(f2.field_type).map_err(tw)?;
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            } else {
                ip.skip(uf.field_type).map_err(tw)?;
            }
            let _ = ip.read_field_end();
            let _ = ip.read_field_begin(); // stop of union
            ip.read_struct_end().map_err(tw)?;
        } else {
            ip.skip(fd.field_type).map_err(tw)?;
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    // An empty `alias_name` is not an alias.
    let alias = alias.filter(|a| !a.trim().is_empty());
    if let Some(name) = &alias {
        if !display.is_empty() {
            if let Some(d) = display.last_mut() {
                *d = name.clone();
            }
            if let Some(r) = raw.last_mut() {
                *r = name.clone();
            }
        }
        // `SELECT expr AS alias` lets WHERE/ORDER BY/HAVING say `alias`.
        if let Some(expr) = item_as_expr(&item) {
            req.aliases.push((name.clone(), expr));
        }
    }
    req.star |= star;
    req.names.extend(display);
    req.raw_names.extend(raw);
    // `Statement::Select` wants one alias slot per projection.
    if item.is_some() {
        req.out_aliases.push(alias);
    }
    Ok(item)
}

/// Reads an `order_by_list` (`list<OrderByExpr{1: ParsedExpr, 2: bool asc}>`),
/// returning the first `(column, ascending)`.
fn read_order_by(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<OrderKey>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out: Vec<OrderKey> = Vec::new();
    for _ in 0..l.size {
        ip.read_struct_begin().map_err(tw)?; // OrderByExpr
        let mut key: Option<ExprAst> = None;
        let mut asc = true;
        loop {
            let fd = ip.read_field_begin().map_err(tw)?;
            if fd.field_type == TType::Stop {
                break;
            }
            match fd.id {
                Some(1) => key = Some(pexpr_ast(&read_pexpr(ip)?)),
                Some(2) => asc = ip.read_bool().map_err(tw)?,
                _ => ip.skip(fd.field_type).map_err(tw)?,
            }
            ip.read_field_end().map_err(tw)?;
        }
        ip.read_struct_end().map_err(tw)?;
        if let Some(expr) = key {
            // The leading identifier is the text the key sorts by; the full
            // expression is kept for anything more than a plain column.
            let column = match &expr {
                ExprAst::Column(c) => c.clone(),
                other => parser::render::expr(other),
            };
            out.push(OrderKey {
                column,
                asc,
                expr: Some(expr),
            });
        }
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads the args of a `Select` CALL (after the message head). An empty
/// `select_list` is treated as `SELECT *`.
pub fn read_select_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(SelectReq, Vec<String>)> {
    ip.read_struct_begin().map_err(tw)?; // Select_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // SelectRequest
                                         // Projections that are type errors, collected while the whole request is
                                         // still read (so the connection stays in sync).
    let mut bad: Vec<String> = Vec::new();
    let mut r = SelectReq {
        session_id: 0,
        db_name: String::new(),
        table_name: String::new(),
        items: Vec::new(),
        names: Vec::new(),
        raw_names: Vec::new(),
        star: false,
        where_pred: None,
        order_by: Vec::new(),
        group_by: Vec::new(),
        having: None,
        limit: None,
        offset: None,
        total_hits: false,
        aliases: Vec::new(),
        out_aliases: Vec::new(),
        highlight: Vec::new(),
        search: None,
    };
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => r.session_id = ip.read_i64().map_err(tw)?,
            Some(2) => r.db_name = ip.read_string().map_err(tw)?,
            Some(3) => r.table_name = ip.read_string().map_err(tw)?,
            Some(4) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    let item = read_select_item(ip, &mut r, &mut bad)?;
                    if let Some(item) = item {
                        r.items.push(item);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(5) if f.field_type == TType::List => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if let PExpr::Column(c) = read_pexpr(ip)? {
                        r.highlight.push(c);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(6) if f.field_type == TType::Struct => r.search = read_search_expr(ip)?,
            Some(7) if f.field_type == TType::Struct => {
                // A filter that is not a boolean expression is a request
                // error; it is reported through `bad`, not as "no filter".
                match read_where(ip) {
                    Ok(p) => r.where_pred = p,
                    Err(e) => bad.push(e.to_string()),
                }
            }
            Some(8) if f.field_type == TType::List => {
                // group_by_list: one ParsedExpr per group key.
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    r.group_by.push(pexpr_ast(&read_pexpr(ip)?));
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(9) if f.field_type == TType::Struct => match read_where(ip) {
                Ok(p) => r.having = p,
                Err(e) => bad.push(e.to_string()),
            },
            Some(10) if f.field_type == TType::Struct => {
                if let PExpr::Value(ValueLit::Int(n)) = read_pexpr(ip)? {
                    r.limit = Some(n);
                }
            }
            Some(11) if f.field_type == TType::Struct => {
                if let PExpr::Value(ValueLit::Int(n)) = read_pexpr(ip)? {
                    r.offset = Some(n);
                }
            }
            Some(13) if f.field_type == TType::Bool => {
                r.total_hits = ip.read_bool().map_err(tw)?;
            }
            Some(12) => r.order_by = read_order_by(ip)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // SelectRequest
    end_args(ip)?; // Select_args
    if !r.star && r.items.is_empty() {
        // 3050 EMPTY_SELECT_FIELDS: `output([])` must not degrade into `*`.
        return Err(Error::Invalid("empty select fields".into()));
    }
    // A projection that is also a group key keeps the client's spelling.
    for (i, item) in r.items.iter().enumerate() {
        let text = parser::render::select_item(item);
        if !r
            .group_by
            .iter()
            .any(|g| parser::render::expr(g).eq_ignore_ascii_case(&text))
        {
            continue;
        }
        if let (Some(raw), true) = (r.raw_names.get(i).cloned(), i < r.names.len()) {
            r.names[i] = raw;
        }
    }
    Ok((r, bad))
}

/// Reads a full `Select` CALL, returning `(seqid, request)`.
pub fn read_select_call(r: &mut impl Read) -> Result<(i32, SelectReq)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let (req, _) = read_select_args(&mut ip)?;
    Ok((msg.sequence_number, req))
}

/// Text rows as `Value::Str` cells: the SHOW builders still produce text.
fn text_cells(rows: Vec<Vec<String>>) -> Vec<Vec<Value>> {
    rows.into_iter()
        .map(|r| r.into_iter().map(Value::Str).collect())
        .collect()
}

/// Builds a `SelectResponse` from a materialized result set (no declared types).
pub fn select_response_from(columns: &[String], rows: &[Vec<String>]) -> SelectResponseWire {
    select_response_from_typed(columns, &[], &text_cells(rows.to_vec()))
}

/// Resolves each result column to its declared type text via
/// `SHOW TABLE <table> COLUMNS`, so non-scalar columns are announced with their
/// physical descriptor. Unknown columns map to an empty string (inferred).
pub fn declared_types(engine: &Engine, table: &str, columns: &[String]) -> Vec<String> {
    let mut map: HashMap<String, String> = HashMap::new();
    // `SHOW TABLE` resolves unqualified names against `default_db`; qualify
    // explicitly so a session-level `USE` cannot hide the schema.
    let qualified = if table.contains('.') {
        table.to_string()
    } else {
        format!("default_db.{table}")
    };
    // Straight from the catalog, not by running `SHOW TABLE ... COLUMNS` through
    // the executor: that executed a second statement (its own parse, bind, plan
    // and catalog scan) inside every `Select` RPC, which `perf` showed as 5% of
    // the query. The catalog read is the same data without the round trip.
    if let Ok(Some(meta)) = engine.catalog().get_table_by_name(&qualified) {
        for (name, ty) in meta.columns.iter().zip(meta.types.iter()) {
            map.insert(name.to_ascii_lowercase(), ty.clone());
        }
    }
    columns
        .iter()
        .map(|c| {
            let key = c.rsplit('.').next().unwrap_or(c).to_ascii_lowercase();
            // `unnest(col)` yields the array's element type, not the array.
            let inner = c
                .trim()
                .strip_prefix("unnest(")
                .and_then(|r| r.strip_suffix(')'))
                .map(|r| r.trim())
                .unwrap_or("");
            if !inner.is_empty() {
                if let Some(t) = map.get(&inner.to_ascii_lowercase()) {
                    let up = t.to_ascii_uppercase();
                    if let Some(rest) = up.strip_prefix("ARRAY(") {
                        // Strip only the array's own `)`.
                        return rest.strip_suffix(')').unwrap_or(rest).to_string();
                    }
                }
            }
            if let Some(t) = map.get(&key) {
                return t.clone();
            }
            // Pseudo-columns: 32-bit scores, 64-bit row id.
            if matches!(key.as_str(), "score" | "distance" | "similarity") {
                return "FLOAT".to_string();
            }
            if key == "row_id" {
                return "BIGINT".to_string();
            }
            // `Cast(x AS T)` is announced as `T`.
            if let Some(rest) = key
                .strip_prefix("cast(")
                .or_else(|| key.strip_prefix("try_cast("))
            {
                if let Some((_, ty)) = rest.rsplit_once(" as ") {
                    return ty.trim_end_matches(')').trim().to_ascii_uppercase();
                }
            }
            // An aggregate result takes its argument's type, widening the sum
            // (and count/avg) to 64 bits, exactly as the C++ engine does.
            if let Some((func, arg)) = key.strip_suffix(')').and_then(|s| s.split_once('(')) {
                let arg = arg.trim();
                let base = map.get(arg).cloned().unwrap_or_default();
                let up = base.to_ascii_uppercase();
                let is_float = up.contains("FLOAT") || up.contains("DOUBLE") || up.contains("REAL");
                let is_int = up.contains("INT") || up.contains("HUGEINT");
                return match func.trim().to_ascii_lowercase().as_str() {
                    "count" => "BIGINT".to_string(),
                    "avg" => "DOUBLE".to_string(),
                    "sum" if is_float => "DOUBLE".to_string(),
                    "sum" if is_int => "BIGINT".to_string(),
                    // Date parts and string metrics are integers.
                    "year" | "month" | "day" | "hour" | "minute" | "second" | "dayofmonth"
                    | "dayofyear" | "dayofweek" | "weekday" | "week" | "weekofyear" | "quarter"
                    | "century" | "decade" | "epoch" | "era" | "length" | "position" | "strpos" => {
                        "BIGINT".to_string()
                    }
                    // `char_length` is a 32-bit count in the reference
                    // (`UnaryFunctionWithFailure<VarcharT, IntegerT, ...>`).
                    "char_length" | "character_length" => "INTEGER".to_string(),
                    // Text functions return text.
                    "substring"
                    | "substr"
                    | "trim"
                    | "ltrim"
                    | "rtrim"
                    | "upper"
                    | "lower"
                    | "concat"
                    | "replace"
                    | "lpad"
                    | "rpad"
                    | "reverse"
                    | "md5"
                    | "json_extract"
                    | "json_extract_string" => "VARCHAR".to_string(),
                    // JSON extractors return their declared target type.
                    "json_extract_int" => "BIGINT".to_string(),
                    "json_extract_double" | "json_extract_float" => "DOUBLE".to_string(),
                    "json_extract_bool"
                    | "json_extract_isnull"
                    | "json_exists_path"
                    | "json_contains" => "BOOLEAN".to_string(),
                    // `trunc` formats the value as text at a fixed precision,
                    // so it is the one numeric-looking function returning
                    // VARCHAR (`TruncFunction ... -> DataType(kVarchar)`).
                    "trunc" | "truncate" => "VARCHAR".to_string(),
                    // Scalar numeric functions.
                    // `round`/`abs` keep the argument's type; the
                    // transcendental functions widen to DOUBLE.
                    "sqrt" | "pow" | "power" | "exp" | "ln" | "log" | "log2" | "log10" | "sin"
                    | "cos" | "tan" => "DOUBLE".to_string(),
                    // Pseudo-columns are 32-bit scores.
                    "score" | "distance" | "similarity" => "FLOAT".to_string(),
                    // `min`/`max` keep the argument's type.
                    _ => base,
                };
            }
            String::new()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// `SHOW SEGMENTS` / `SHOW BLOCKS` metadata
// (C++ `physical_show_segments_impl.cpp`, `physical_show_blocks_impl.cpp`)
// ---------------------------------------------------------------------------

/// `Utility::FormatByteSize` (`src/common/utility/utility_impl.cpp:40`): `0`
/// renders as `0B`, everything else as `%.2f` with a binary suffix.
pub fn format_byte_size(byte_size: u64) -> String {
    const SUFFIXES: [&str; 9] = ["B", "KB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
    if byte_size == 0 {
        return "0B".to_string();
    }
    let mut index = 0usize;
    let mut size = byte_size as f64;
    while size >= 1024.0 && index + 1 < SUFFIXES.len() {
        size /= 1024.0;
        index += 1;
    }
    format!("{size:.2}{}", SUFFIXES[index])
}

/// Bytes held by the segment and block directories of `table`'s C++ mirror
/// (`data/db_x/tbl_y/seg_z/blk_n/{column}.col`).
///
/// The reference sums the sizes of the files a `SegmentInfo`/`BlockInfo`
/// carries (`physical_show_blocks_impl.cpp:60`, `Utility::FormatByteSize`).
///
/// **The I/O only** - walking the mirror tree and stat-ing each file - is the
/// blocking job the caller dispatches. Everything
/// below is pure arithmetic over `(path, size)` pairs, so it stays on the
/// async side instead of burning a blocking-pool slot for a hash insert.
pub async fn segment_block_bytes(
    engine: Arc<Engine>,
    table: String,
) -> (HashMap<u32, u64>, HashMap<(u32, u32), u64>) {
    // Two different kinds of blocking, handled differently:
    //
    // * the mirror **walk** is a recursive `read_dir` with an `is_dir`/`is_file`
    //   per entry, and it also reads the catalog (RocksDB) for the table id -
    //   that whole step goes to the blocking pool as one job;
    // * each file's **size** is a single `stat`, which `tokio::fs` issues on the
    //   blocking pool too but keeps behind an `await`, so the loop does not
    //   need a thread of its own.
    let paths = executor::scheduler()
        .spawn_blocking(move || engine.table_files(&table))
        .await;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        // `tokio::fs` needs a reactor, and a caller may drive this from a plain
        // thread (a `#[test]` that uses `block_on` on `route`). Falling back to
        // the synchronous `stat` keeps the function usable off the runtime
        // instead of panicking with "there is no reactor running".
        let bytes = file_len(&path).await;
        files.push((path, bytes));
    }
    segment_block_bytes_from(files)
}

/// One file's size, through `tokio::fs` when a reactor is running and with a
/// plain `stat` otherwise.
async fn file_len(path: &std::path::Path) -> u64 {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::fs::metadata(path)
            .await
            .map(|m| m.len())
            .unwrap_or(0)
    } else {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

/// [`segment_block_bytes`]'s aggregation: no I/O, no locks.
pub fn segment_block_bytes_from(
    files: Vec<(PathBuf, u64)>,
) -> (HashMap<u32, u64>, HashMap<(u32, u32), u64>) {
    let mut segments: HashMap<u32, u64> = HashMap::new();
    let mut blocks: HashMap<(u32, u32), u64> = HashMap::new();
    for (path, bytes) in files {
        let parts: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let Some(segment) = parts
            .iter()
            .find_map(|c| c.strip_prefix("seg_").and_then(|v| v.parse::<u32>().ok()))
        else {
            // `idx_*` mirror directories have no block layout.
            continue;
        };
        *segments.entry(segment).or_insert(0) += bytes;
        if let Some(block) = parts
            .iter()
            .find_map(|c| c.strip_prefix("blk_").and_then(|v| v.parse::<u32>().ok()))
        {
            *blocks.entry((segment, block)).or_insert(0) += bytes;
        }
    }
    (segments, blocks)
}

/// The column set of `SHOW SEGMENTS`, in the reference's order
/// (`physical_show_impl.cpp:112`: `id`, `status`, `size`).
///
/// `row_count` is appended: the reference drops it from the list form only
/// because its `status`/`size` cells are stubs (`"No value"` / `"TODO"`),
/// while `SHOW SEGMENT <id>` does report it
/// (`physical_show_segment_detail_impl.cpp`).
pub const SHOW_SEGMENTS_COLUMNS: [&str; 4] = ["id", "status", "size", "row_count"];
pub const SHOW_SEGMENTS_TYPES: [&str; 4] = ["bigint", "varchar", "varchar", "bigint"];

/// The column set of `SHOW BLOCKS` (`physical_show_impl.cpp:130`).
pub const SHOW_BLOCKS_COLUMNS: [&str; 3] = ["id", "size", "row_count"];
pub const SHOW_BLOCKS_TYPES: [&str; 3] = ["bigint", "varchar", "bigint"];

/// Rows of `SHOW SEGMENTS`: one row per live segment, with its real row count
/// and the bytes its directory occupies.
pub async fn show_segments_rows(engine: Arc<Engine>, table: String) -> Vec<Vec<String>> {
    let (segment_bytes, _) = segment_block_bytes(engine.clone(), table.clone()).await;
    engine
        .segments(&table)
        .into_iter()
        .map(|(segment_id, rows)| {
            vec![
                segment_id.to_string(),
                // `physical_show_segments_impl.cpp:37`: the status cell reads
                // the removed `SegmentEntry::status_`, so the reference always
                // prints this string. Reporting it keeps the column truthful
                // instead of inventing a sealed/unsealed state the engine does
                // not track per segment.
                "No value".to_string(),
                format_byte_size(segment_bytes.get(&segment_id).copied().unwrap_or(0)),
                rows.to_string(),
            ]
        })
        .collect()
}

/// Rows of `SHOW BLOCKS <segment>`: the segment's real blocks
/// (`BlockIndex`/`BlockMeta`) with their row counts and on-disk sizes.
///
/// Blocks exist once the C++-format mirror has been written (a flush or
/// checkpoint), exactly as in the reference where blocks appear at dump time.
pub async fn show_blocks_rows(
    engine: Arc<Engine>,
    table: String,
    segment: u32,
) -> Vec<Vec<String>> {
    let (_, block_bytes) = segment_block_bytes(engine.clone(), table.clone()).await;
    engine
        .block_ids(&table, segment)
        .into_iter()
        .map(|block_id| {
            let rows = engine
                .block_row_count(&table, segment, block_id as u16)
                .unwrap_or(0);
            vec![
                block_id.to_string(),
                format_byte_size(block_bytes.get(&(segment, block_id)).copied().unwrap_or(0)),
                rows.to_string(),
            ]
        })
        .collect()
}

/// Builds a `SelectResponse` with declared column type *text* available, so
/// non-scalar columns (embedding/vector/...) are announced with their physical
/// descriptor and packed as their live element stream.
pub fn select_response_from_typed(
    columns: &[String],
    types: &[String],
    rows: &[Vec<Value>],
) -> SelectResponseWire {
    let column_defs = columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let declared = types.get(i).map(String::as_str).unwrap_or("");
            if std::env::var_os("INF_DEBUG_SQL").is_some() {
                eprintln!(
                    "[COLDEF] name={name} declared={declared:?} value={:?}",
                    rows.first().and_then(|r| r.get(i))
                );
            }
            let (logic_type, physical) = match classify_column(declared, rows, i) {
                ColKind::Embedding(dim, elem) => (
                    LOGIC_EMBEDDING,
                    PhysicalWire::Embedding {
                        dimension: dim,
                        element_type: elem,
                    },
                ),
                ColKind::Sparse {
                    dimension,
                    element_type,
                    index_type,
                } => (
                    LOGIC_SPARSE,
                    PhysicalWire::Sparse {
                        dimension,
                        element_type,
                        index_type,
                    },
                ),
                ColKind::Tensor {
                    column_type,
                    dimension,
                    element_type,
                } => (
                    column_type_to_logic(column_type),
                    PhysicalWire::Embedding {
                        dimension,
                        element_type,
                    },
                ),
                ColKind::Array { .. } => (
                    LOGIC_ARRAY,
                    array_info(declared)
                        .map(|(logic, _col, physical)| PhysicalWire::Array {
                            element_logic_type: logic,
                            element: Box::new(physical),
                        })
                        .unwrap_or(PhysicalWire::None),
                ),
                ColKind::Scalar(code) => (column_type_to_logic(code), PhysicalWire::None),
            };
            ColumnDefWire {
                id: i as i32,
                name: name.clone(),
                default: None,
                not_null: false,
                logic_type,
                physical,
                comment: String::new(),
            }
        })
        .collect();
    SelectResponseWire {
        error_code: 0,
        error_msg: "OK".into(),
        column_defs,
        column_fields: rows_to_column_fields_typed(columns, types, rows),
        extra_result: String::new(),
    }
}

/// The wire `ColumnDef` of result column `i`.
fn column_def_of(columns: &[String], types: &[String], i: usize, kind: ColKind) -> ColumnDefWire {
    let name = &columns[i];
    let declared = types.get(i).map(String::as_str).unwrap_or("");
    let (logic_type, physical) = match kind {
        ColKind::Embedding(dim, elem) => (
            LOGIC_EMBEDDING,
            PhysicalWire::Embedding {
                dimension: dim,
                element_type: elem,
            },
        ),
        ColKind::Sparse {
            dimension,
            element_type,
            index_type,
        } => (
            LOGIC_SPARSE,
            PhysicalWire::Sparse {
                dimension,
                element_type,
                index_type,
            },
        ),
        ColKind::Tensor {
            column_type,
            dimension,
            element_type,
        } => (
            column_type_to_logic(column_type),
            PhysicalWire::Embedding {
                dimension,
                element_type,
            },
        ),
        ColKind::Array { .. } => (
            LOGIC_ARRAY,
            array_info(declared)
                .map(|(logic, _col, physical)| PhysicalWire::Array {
                    element_logic_type: logic,
                    element: Box::new(physical),
                })
                .unwrap_or(PhysicalWire::None),
        ),
        ColKind::Scalar(code) => (column_type_to_logic(code), PhysicalWire::None),
    };
    ColumnDefWire {
        id: i as i32,
        name: name.clone(),
        default: None,
        not_null: false,
        logic_type,
        physical,
        comment: String::new(),
    }
}

/// The result column's kind when the rows are typed column buffers.
fn classify_batch_column(declared: &str, batch: &Batch, i: usize) -> ColKind {
    let kind = classify_column(declared, &[], i);
    if declared.trim().is_empty() {
        if let Some(ColumnData::Embedding {
            dimension,
            element_type,
            ..
        }) = batch.data.get(i)
        {
            return ColKind::Embedding(*dimension as i32, *element_type);
        }
        if let ColKind::Scalar(_) = kind {
            // An untyped column is announced the way `infer_column_type` does
            // on the rows: the narrowest width that holds its values. The
            // engine's buffers are always `Int64` for an integer column
            // (`ColumnData::from_values`), but an expression over INT columns
            // (`c1 + c2`) has always answered `Int32`, and the SDKs read the
            // wire code back as the column's dtype - announcing every such
            // column as 64-bit made the projections compare `Int64` against
            // their `Int32` frames. A value beyond `i32` still forces 64-bit:
            // that is what the truncation fix needed.
            return ColKind::Scalar(match batch.data.get(i) {
                Some(ColumnData::Int32 { .. }) => 3,
                Some(ColumnData::Int64 { values, valid }) => {
                    let all_fit = (0..values.len())
                        .all(|r| !valid.get(r) || i32::try_from(values[r]).is_ok());
                    if all_fit {
                        3
                    } else {
                        4
                    }
                }
                Some(ColumnData::Float64 { .. }) => 6,
                Some(ColumnData::Bool { .. }) => 0,
                Some(ColumnData::Utf8 { .. })
                | Some(ColumnData::Empty { .. })
                | Some(ColumnData::Embedding { .. })
                | None => 9,
            });
        }
    }
    kind
}

/// Whether every column of the block is a scalar the columnar writer packs
/// itself (a text, integer, float or bool buffer). A block that still holds an
/// embedding / tensor / sparse column has to go through the `Value` writer,
/// which knows those wire encodings.
pub fn batch_is_scalar(columns: &[String], types: &[String], batch: &Batch) -> bool {
    columns.iter().enumerate().all(|(i, _)| {
        matches!(
            classify_batch_column(types.get(i).map(String::as_str).unwrap_or(""), batch, i),
            ColKind::Scalar(_)
        )
    })
}

/// Whether every column has a direct columnar wire packer: scalars/text plus
/// the raw embedding buffer. Sparse/tensor columns still go through the
/// `Value` encoder.
pub fn batch_is_directly_packable(columns: &[String], types: &[String], batch: &Batch) -> bool {
    columns.iter().enumerate().all(|(i, _)| {
        match classify_batch_column(types.get(i).map(String::as_str).unwrap_or(""), batch, i) {
            // A scalar wire code cannot pack an embedding buffer.
            ColKind::Scalar(_) => !matches!(batch.data.get(i), Some(ColumnData::Embedding { .. })),
            ColKind::Embedding(dim, elem) => matches!(
                batch.data.get(i),
                Some(ColumnData::Embedding {
                    dimension,
                    element_type,
                    ..
                }) if *dimension == dim as usize && *element_type == elem
            ),
            _ => false,
        }
    })
}

/// Rewrites a column whose buffer does not have the shape its wire code packs,
/// so the writer below can assume the code's shape.
///
/// The declared type and the buffer can disagree: `CAST(id AS VARCHAR)` lands in
/// a text buffer under an `INT` code, a `BOOL` result computed from integers
/// lands in an integer buffer under the `BOOL` code. The per-`Value` writer used
/// to bridge that cell by cell; this does it once per column.
fn normalize_for_code(code: i32, column: &ColumnData) -> Option<ColumnData> {
    let wants_text = matches!(code, 9 | 16 | 17 | 18);
    match (wants_text, column) {
        (true, ColumnData::Utf8 { .. }) | (false, ColumnData::Empty { .. }) => None,
        (true, current) => {
            let cells: Vec<Option<String>> = (0..current.len())
                .map(|r| match current.value_at(r) {
                    Value::Null => None,
                    value => Some(value.to_slt_string()),
                })
                .collect();
            Some(ColumnData::text_from_cells(&cells))
        }
        (false, ColumnData::Bool { .. }) if code == 0 => None,
        (false, current) if code == 0 => {
            // Built as a boolean buffer explicitly: `from_values` infers the
            // type, and an all-NULL column came back `Int64`, which is packed
            // eight bytes wide under a `BOOL` code.
            let mut column = ColumnData::new("BOOL");
            for r in 0..current.len() {
                let cell = match current.value_at(r) {
                    Value::Null => Value::Null,
                    Value::Bool(b) => Value::Bool(b),
                    Value::Int(i) => Value::Bool(i != 0),
                    Value::Float(f) => Value::Bool(f != 0.0),
                    Value::Str(s) => Value::Bool(matches!(s.trim(), "true" | "TRUE" | "1")),
                    Value::Embedding { .. } => Value::Null,
                };
                column.push_value(&cell);
            }
            Some(column)
        }
        // An integer code packing a buffer of another family: the width comes
        // from the code, so the buffer has to be integer first - the packer
        // writes a `Bool` cell as one byte and a `Float64` as eight whatever the
        // code says.
        (false, current @ (ColumnData::Bool { .. } | ColumnData::Float64 { .. }))
            if (1..=4).contains(&code) =>
        {
            let mut column = ColumnData::new("BIGINT");
            for r in 0..current.len() {
                let cell = match current.value_at(r) {
                    Value::Null => Value::Null,
                    Value::Bool(b) => Value::Int(i64::from(b)),
                    Value::Float(f) => Value::Int(f as i64),
                    Value::Int(n) => Value::Int(n),
                    Value::Str(_) | Value::Embedding { .. } => Value::Null,
                };
                column.push_value(&cell);
            }
            Some(column)
        }
        // A float code packing an integer or boolean buffer: same reasoning, the
        // packer's integer arms write the integer width for codes 5..8.
        (
            false,
            current @ (ColumnData::Bool { .. }
            | ColumnData::Int32 { .. }
            | ColumnData::Int64 { .. }),
        ) if (5..=8).contains(&code) => {
            let mut column = ColumnData::new("DOUBLE");
            for r in 0..current.len() {
                let cell = match current.value_at(r) {
                    Value::Null => Value::Null,
                    Value::Bool(b) => Value::Float(if b { 1.0 } else { 0.0 }),
                    Value::Int(n) => Value::Float(n as f64),
                    Value::Float(f) => Value::Float(f),
                    Value::Str(_) | Value::Embedding { .. } => Value::Null,
                };
                column.push_value(&cell);
            }
            Some(column)
        }
        (false, ColumnData::Utf8 { .. }) if (1..=4).contains(&code) => {
            let cells: Vec<Value> = (0..column.len())
                .map(|r| match column.value_at(r) {
                    Value::Null => Value::Null,
                    Value::Str(s) => s
                        .trim()
                        .parse::<i64>()
                        .map(Value::Int)
                        .unwrap_or(Value::Null),
                    value => value,
                })
                .collect();
            Some(ColumnData::from_values(&cells))
        }
        (false, ColumnData::Utf8 { .. }) if (5..=8).contains(&code) => {
            let cells: Vec<Value> = (0..column.len())
                .map(|r| match column.value_at(r) {
                    Value::Null => Value::Null,
                    Value::Str(s) => s
                        .trim()
                        .parse::<f64>()
                        .map(Value::Float)
                        .unwrap_or(Value::Null),
                    value => value,
                })
                .collect();
            Some(ColumnData::from_values(&cells))
        }
        _ => None,
    }
}

/// Packs typed column buffers into `ColumnField`s: one contiguous chunk per
/// column, no per-cell `Value` and no text round trip.
pub fn column_fields_from_batch(
    columns: &[String],
    types: &[String],
    batch: &Batch,
) -> Vec<ColumnField> {
    let mut out = Vec::with_capacity(columns.len());
    for (i, name) in columns.iter().enumerate() {
        let declared = types.get(i).map(String::as_str).unwrap_or("");
        let code = match classify_batch_column(declared, batch, i) {
            ColKind::Scalar(code) => code,
            ColKind::Embedding(..) => 10,
            // The batch path only ever holds scalars and text.
            _ => 9,
        };
        // The wire code decides the cell width, so the buffer has to match it:
        // a text buffer under a numeric code is not eight bytes of little
        // endian, and a numeric buffer under `BOOL` is not one byte.
        let rendered = batch
            .data
            .get(i)
            .and_then(|current| normalize_for_code(code, current));
        let mut column = batch.data.get(i);
        if let Some(rendered) = &rendered {
            column = Some(rendered);
        }
        let valid = column
            .map(|column| column.valid().to_vec())
            .unwrap_or_default();
        let mut chunk: Vec<u8> = Vec::with_capacity(batch.row_count * 8);
        match column {
            Some(ColumnData::Int32 { values, .. }) => {
                for n in values {
                    match code {
                        1 => chunk.push(*n as i8 as u8),
                        2 => chunk.extend_from_slice(&(*n as i16).to_le_bytes()),
                        16 | 17 | 18 | 3 => chunk.extend_from_slice(&n.to_le_bytes()),
                        _ => chunk.extend_from_slice(&(*n as i64).to_le_bytes()),
                    }
                }
            }
            Some(ColumnData::Int64 { values, .. }) => {
                for n in values {
                    match code {
                        1 => chunk.push(*n as i8 as u8),
                        2 => chunk.extend_from_slice(&(*n as i16).to_le_bytes()),
                        3 | 16 | 17 | 18 => chunk.extend_from_slice(&(*n as i32).to_le_bytes()),
                        _ => chunk.extend_from_slice(&n.to_le_bytes()),
                    }
                }
            }
            Some(ColumnData::Float64 { values, .. }) => {
                for f in values {
                    match code {
                        5 => chunk.extend_from_slice(&(*f as f32).to_le_bytes()),
                        7 => chunk.extend_from_slice(&f32_to_f16_bits(*f as f32).to_le_bytes()),
                        8 => chunk.extend_from_slice(
                            &(((*f as f32).to_bits() >> 16) as u16).to_le_bytes(),
                        ),
                        _ => chunk.extend_from_slice(&f.to_le_bytes()),
                    }
                }
            }
            Some(ColumnData::Bool { values, .. }) => {
                for b in values {
                    chunk.push(u8::from(*b));
                }
            }
            Some(ColumnData::Utf8 { text, .. }) => {
                // The column is one buffer plus offsets; each cell is a slice of
                // it, so packing is a length prefix and a copy.
                for c in 0..text.len() {
                    let s = text.get(c);
                    match code {
                        16 => chunk.extend_from_slice(&date_to_days(s).unwrap_or(0).to_le_bytes()),
                        17 => chunk.extend_from_slice(&time_to_secs(s).unwrap_or(0).to_le_bytes()),
                        18 => {
                            let (d, t) = datetime_to_pair(s).unwrap_or((0, 0));
                            chunk.extend_from_slice(&d.to_le_bytes());
                            chunk.extend_from_slice(&t.to_le_bytes());
                        }
                        _ => {
                            chunk.extend_from_slice(&(s.len() as u32).to_le_bytes());
                            chunk.extend_from_slice(s.as_bytes());
                        }
                    }
                }
            }
            Some(ColumnData::Embedding { data, .. }) => {
                chunk.extend_from_slice(data);
            }
            Some(ColumnData::Empty { .. }) | None => {}
        }
        out.push(ColumnField {
            column_type: code,
            column_name: name.clone(),
            column_vectors: vec![chunk],
            bitmasks: if valid.iter().all(|v| *v) {
                Vec::new()
            } else {
                valid
            },
        });
    }
    out
}

/// A `SelectResponse` built from typed column buffers.
pub fn select_response_from_batch(
    columns: &[String],
    types: &[String],
    batch: &Batch,
) -> SelectResponseWire {
    let column_defs = columns
        .iter()
        .enumerate()
        .map(|(i, _)| {
            column_def_of(
                columns,
                types,
                i,
                classify_batch_column(types.get(i).map(String::as_str).unwrap_or(""), batch, i),
            )
        })
        .collect();
    SelectResponseWire {
        error_code: 0,
        error_msg: "OK".into(),
        column_defs,
        column_fields: column_fields_from_batch(columns, types, batch),
        extra_result: String::new(),
    }
}

// -------- Insert request decode --------

/// A decoded literal value (from `ConstantExpr`).
#[derive(Debug, Clone, PartialEq)]
pub enum ValueLit {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
    /// `[..]` of ints (embedding/int array).
    IntArray(Vec<i64>),
    /// `[..]` of floats (embedding/float array).
    FloatArray(Vec<f64>),
    /// `[[..],..]` int tensor.
    IntTensor(Vec<Vec<i64>>),
    /// `[[..],..]` float tensor.
    FloatTensor(Vec<Vec<f64>>),
    /// `[[[..],..],..]` int tensor array.
    IntTensorArray(Vec<Vec<Vec<i64>>>),
    /// `[[[..],..],..]` float tensor array.
    FloatTensorArray(Vec<Vec<Vec<f64>>>),
    /// Sparse vector `{index: value}` (index/values paired).
    Sparse {
        indices: Vec<i64>,
        ints: Vec<i64>,
        floats: Vec<f64>,
        is_float: bool,
    },
    /// `{…}` brace-bracketed array (the SDK's `Array(...)` wrapper); nested
    /// arrays nest here.
    Brackets(Vec<ValueLit>),
}

impl ValueLit {
    /// This value as the parser's [`parser::Literal`], which is what the
    /// executor's insert and update paths take.
    pub fn to_literal(&self) -> parser::Literal {
        match self {
            ValueLit::Int(n) => parser::Literal::Int(*n),
            ValueLit::Float(f) => parser::Literal::Float(*f),
            ValueLit::Str(t) => parser::Literal::Str(t.clone()),
            ValueLit::Null => parser::Literal::Null,
            ValueLit::Bool(b) => parser::Literal::Str(b.to_string()),
            ValueLit::IntArray(v) => parser::Literal::Vector(v.iter().map(|x| *x as f64).collect()),
            ValueLit::FloatArray(v) => parser::Literal::Vector(v.clone()),
            ValueLit::IntTensor(rows) => {
                parser::Literal::Vector(rows.iter().flatten().map(|x| *x as f64).collect())
            }
            ValueLit::FloatTensor(rows) => {
                parser::Literal::Vector(rows.iter().flatten().copied().collect())
            }
            ValueLit::Sparse {
                indices,
                ints,
                floats,
                is_float,
            } => parser::Literal::Array(
                indices
                    .iter()
                    .enumerate()
                    .map(|(k, i)| {
                        if *is_float {
                            format!("{i}:{}", floats[k])
                        } else {
                            format!("{i}:{}", ints[k])
                        }
                    })
                    .collect(),
            ),
            // `{a, b, …}`: an ARRAY column's value. Each element keeps the
            // spelling the array reader understands, and a nested bracket set
            // stays nested.
            ValueLit::Brackets(items) => parser::Literal::Array(
                items
                    .iter()
                    .map(|v| match v.to_literal() {
                        parser::Literal::Str(s) => s,
                        other => other.to_slt_string(),
                    })
                    .collect(),
            ),
            // A tensor array is a list of sub-tensors; the encoder reads the
            // same bracketed text a tensor does.
            ValueLit::IntTensorArray(t) => parser::Literal::Array(
                t.iter()
                    .map(|rows| {
                        format!(
                            "[{}]",
                            rows.iter()
                                .map(|r| format!(
                                    "[{}]",
                                    r.iter()
                                        .map(|x| x.to_string())
                                        .collect::<Vec<_>>()
                                        .join(",")
                                ))
                                .collect::<Vec<_>>()
                                .join(",")
                        )
                    })
                    .collect(),
            ),
            ValueLit::FloatTensorArray(t) => parser::Literal::Array(
                t.iter()
                    .map(|rows| {
                        format!(
                            "[{}]",
                            rows.iter()
                                .map(|r| format!(
                                    "[{}]",
                                    r.iter()
                                        .map(|x| x.to_string())
                                        .collect::<Vec<_>>()
                                        .join(",")
                                ))
                                .collect::<Vec<_>>()
                                .join(",")
                        )
                    })
                    .collect(),
            ),
        }
    }

    /// The C++ `ConstantExpr::ToString()` spelling: strings are unquoted.
    pub fn to_display(&self) -> String {
        match self {
            ValueLit::Int(i) => i.to_string(),
            ValueLit::Float(f) => f.to_string(),
            ValueLit::Str(s) => s.clone(),
            ValueLit::Bool(b) => b.to_string(),
            ValueLit::Null => "Null".to_string(),
            other => other.to_sql(),
        }
    }

    pub fn to_sql(&self) -> String {
        match self {
            ValueLit::Int(i) => i.to_string(),
            // A float must render as a *float* literal. `f.to_string()` renders
            // `-0.0` as `-0`, and the lexer reads `-0` as an **integer** (`-0`
            // has no '.', so it becomes `Token::Int(0)`) - the sign of a
            // negative zero is then lost, and the reference stores the f32
            // `-0.0` (0x800000) where the port stored `+0.0` (0x000000).
            // `fmt_number` keeps the fractional part, so the lexer sees a
            // float; it is the same helper the array path uses.
            ValueLit::Float(f) => fmt_number(*f),
            ValueLit::Str(s) => format!("'{}'", s.replace('\'', "''")),
            ValueLit::Bool(b) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            ValueLit::Null => "NULL".to_string(),
            ValueLit::IntArray(v) => {
                format!(
                    "[{}]",
                    v.iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
            ValueLit::FloatArray(v) => {
                format!(
                    "[{}]",
                    v.iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
            ValueLit::IntTensor(v) => format!(
                "[{}]",
                v.iter()
                    .map(|r| format!(
                        "[{}]",
                        r.iter()
                            .map(|x| x.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueLit::FloatTensor(v) => format!(
                "[{}]",
                v.iter()
                    .map(|r| format!(
                        "[{}]",
                        r.iter()
                            .map(|x| x.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueLit::IntTensorArray(v) => format!(
                "[{}]",
                v.iter()
                    .map(|t| format!(
                        "[{}]",
                        t.iter()
                            .map(|r| format!(
                                "[{}]",
                                r.iter()
                                    .map(|x| x.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",")
                            ))
                            .collect::<Vec<_>>()
                            .join(",")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueLit::FloatTensorArray(v) => format!(
                "[{}]",
                v.iter()
                    .map(|t| format!(
                        "[{}]",
                        t.iter()
                            .map(|r| format!(
                                "[{}]",
                                r.iter()
                                    .map(|x| x.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",")
                            ))
                            .collect::<Vec<_>>()
                            .join(",")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueLit::Brackets(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|v| v.to_sql())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ValueLit::Sparse {
                indices,
                ints,
                floats,
                is_float,
            } => {
                let pairs: Vec<String> = indices
                    .iter()
                    .enumerate()
                    .map(|(k, idx)| {
                        let val = if *is_float {
                            floats.get(k).copied().unwrap_or(0.0).to_string()
                        } else {
                            ints.get(k).copied().unwrap_or(0).to_string()
                        };
                        format!("{idx}:{val}")
                    })
                    .collect();
                format!("[{}]", pairs.join(","))
            }
        }
    }
}

/// The subset of `InsertRequest` needed to run `INSERT`.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertReq {
    pub db_name: String,
    pub table_name: String,
    /// One entry per row: its column list and values.
    pub rows: Vec<(Vec<String>, Vec<ValueLit>)>,
    pub session_id: i64,
}

fn read_constant_expr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<ValueLit> {
    ip.read_struct_begin().map_err(tw)?;
    let (mut lt, mut b, mut i, mut f, mut s) = (0i32, None, None, None, None);
    let mut i64_arr: Vec<i64> = Vec::new();
    let mut f64_arr: Vec<f64> = Vec::new();
    let mut i64_tensor: Vec<Vec<i64>> = Vec::new();
    let mut f64_tensor: Vec<Vec<f64>> = Vec::new();
    let mut i64_tensor_array: Vec<Vec<Vec<i64>>> = Vec::new();
    let mut f64_tensor_array: Vec<Vec<Vec<f64>>> = Vec::new();
    let mut idx_arr: Vec<i64> = Vec::new();
    let mut brackets: Vec<ValueLit> = Vec::new();
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => lt = ip.read_i32().map_err(tw)?,
            Some(2) => b = Some(ip.read_bool().map_err(tw)?),
            Some(3) => i = Some(ip.read_i64().map_err(tw)?),
            Some(4) => f = Some(ip.read_double().map_err(tw)?),
            Some(5) => s = Some(ip.read_string().map_err(tw)?),
            Some(6) => i64_arr = read_i64_list(ip)?,
            Some(7) => f64_arr = read_f64_list(ip)?,
            Some(8) => i64_tensor = read_i64_list_list(ip)?,
            Some(9) => f64_tensor = read_f64_list_list(ip)?,
            Some(10) => i64_tensor_array = read_i64_list_list_list(ip)?,
            Some(11) => f64_tensor_array = read_f64_list_list_list(ip)?,
            Some(12) => idx_arr = read_i64_list(ip)?,
            Some(13) => brackets = read_constant_expr_list(ip)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(match lt {
        0 => ValueLit::Bool(b.unwrap_or(false)),
        1 => ValueLit::Float(f.unwrap_or(0.0)),
        2 => ValueLit::Str(s.unwrap_or_default()),
        3 => ValueLit::Int(i.unwrap_or(0)),
        5 => ValueLit::IntArray(i64_arr),       // IntegerArray
        6 => ValueLit::FloatArray(f64_arr),     // DoubleArray
        7 => ValueLit::IntTensor(i64_tensor),   // IntegerTensor
        8 => ValueLit::FloatTensor(f64_tensor), // DoubleTensor
        9 => ValueLit::IntTensorArray(i64_tensor_array), // IntegerTensorArray
        10 => ValueLit::FloatTensorArray(f64_tensor_array), // DoubleTensorArray
        11 => ValueLit::Sparse {
            indices: idx_arr,
            ints: i64_arr,
            floats: Vec::new(),
            is_float: false,
        },
        12 => ValueLit::Sparse {
            indices: idx_arr,
            ints: Vec::new(),
            floats: f64_arr,
            is_float: true,
        },
        18 => ValueLit::Brackets(brackets), // CurlyBracketsArray
        // Date(13)/Time(14)/Interval(15)/DateTime(16)/Timestamp(17): the SDK
        // carries the rendered text, which the engine parses back.
        13..=17 => match (s, i) {
            (Some(text), _) => ValueLit::Str(text),
            (None, Some(days)) => ValueLit::Int(days),
            _ => ValueLit::Null,
        },
        _ => ValueLit::Null,
    })
}

/// Reads a `list<ConstantExpr>` (the brace-bracketed `Array(...)` payload).
fn read_constant_expr_list(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<ValueLit>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(read_constant_expr(ip)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<i64>`.
fn read_i64_list(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<i64>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(ip.read_i64().map_err(tw)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<double>`.
fn read_f64_list(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<f64>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(ip.read_double().map_err(tw)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<list<i64>>`.
fn read_i64_list_list(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<Vec<i64>>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(read_i64_list(ip)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<list<double>>`.
fn read_f64_list_list(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<Vec<Vec<f64>>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(read_f64_list(ip)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<list<list<i64>>>` (tensor array).
fn read_i64_list_list_list(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Vec<Vec<Vec<i64>>>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(read_i64_list_list(ip)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// Reads a `list<list<list<double>>>` (tensor array).
fn read_f64_list_list_list(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<Vec<Vec<Vec<f64>>>> {
    let l = ip.read_list_begin().map_err(tw)?;
    let mut out = Vec::with_capacity(l.size.max(0) as usize);
    for _ in 0..l.size {
        out.push(read_f64_list_list(ip)?);
    }
    ip.read_list_end().map_err(tw)?;
    Ok(out)
}

/// The SDK flattens its tensor before encoding the two FDE arguments on the wire.
fn encode_fde(data: &[f64], target: i64) -> Result<Vec<f64>> {
    use expression::fde::{
        generate_fixed_dimensional_encoding, FixedDimensionalEncodingConfig, ProjectionType,
    };
    if !(1..=100_000).contains(&data.len()) || !(1..=65_536).contains(&target) {
        return Err(Error::Invalid(
            "invalid FDE input length or target dimension".into(),
        ));
    }
    let data: Vec<f32> = data.iter().map(|&x| x as f32).collect();
    if data.iter().any(|x| !x.is_finite()) {
        return Err(Error::Invalid("FDE requires finite float values".into()));
    }
    let config = FixedDimensionalEncodingConfig {
        dimension: data.len() as i32,
        seed: 42,
        projection_type: ProjectionType::AmsSketch,
        projection_dimension: target as i32,
        ..Default::default()
    };
    let encoded = generate_fixed_dimensional_encoding(&data, &config)
        .ok_or_else(|| Error::Invalid("FDE encoding failed".into()))?;
    Ok(encoded.into_iter().map(f64::from).collect())
}

fn fde_arguments(args: &[PExpr]) -> Result<Vec<f64>> {
    match args {
        [PExpr::Value(ValueLit::FloatArray(data)), PExpr::Value(ValueLit::Int(target))] => {
            encode_fde(data, *target)
        }
        [PExpr::Value(ValueLit::FloatTensor(rows)), PExpr::Value(ValueLit::Int(target))] => {
            let width = rows.first().map_or(0, Vec::len);
            if width == 0
                || rows.len().saturating_mul(width) > 100_000
                || rows.iter().any(|r| r.len() != width)
            {
                return Err(Error::Invalid("invalid FDE tensor shape".into()));
            }
            encode_fde(&rows.concat(), *target)
        }
        _ => Err(Error::Invalid(
            "FDE expects a tensor and target dimension".into(),
        )),
    }
}

fn read_parsed_expr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<ValueLit> {
    match read_pexpr(ip)? {
        PExpr::Value(value) => Ok(value),
        PExpr::Call(name, args) if name.eq_ignore_ascii_case("fde") => {
            fde_arguments(&args).map(ValueLit::FloatArray)
        }
        _ => Err(Error::NotSupport("unsupported insert expression".into())),
    }
}

fn read_insert_field(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(Vec<String>, Vec<ValueLit>)> {
    ip.read_struct_begin().map_err(tw)?; // Field
    let mut cols: Vec<String> = Vec::new();
    let mut vals = Vec::new();
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    cols.push(ip.read_string().map_err(tw)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(2) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    vals.push(read_parsed_expr(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((cols, vals))
}

/// Reads the args of an `Insert` CALL (after the message head).
pub fn read_insert_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<InsertReq> {
    ip.read_struct_begin().map_err(tw)?; // Insert_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // InsertRequest
    let mut r = InsertReq {
        db_name: String::new(),
        table_name: String::new(),
        rows: Vec::new(),
        session_id: 0,
    };
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => r.db_name = ip.read_string().map_err(tw)?,
            Some(2) => r.table_name = ip.read_string().map_err(tw)?,
            Some(3) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    r.rows.push(read_insert_field(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(4) => r.session_id = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // InsertRequest
    end_args(ip)?; // Insert_args
    Ok(r)
}

/// Reads a full `Insert` CALL, returning `(seqid, request)`.
pub fn read_insert_call(r: &mut impl Read) -> Result<(i32, InsertReq)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let req = read_insert_args(&mut ip)?;
    Ok((msg.sequence_number, req))
}

// -------- ListDatabase --------

/// Reads the args of a `ListDatabase` CALL (after the message head) → session_id.
pub fn read_list_database_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<i64> {
    ip.read_struct_begin().map_err(tw)?; // ListDatabase_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // ListDatabaseRequest
    let mut sid = 0i64;
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => sid = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?; // ListDatabase_args
    Ok(sid)
}

/// Reads a `<Method>_args` CALL whose sole `request` field is a struct of
/// string fields plus a `session_id`, returning the session id and the string
/// fields keyed by their thrift field id (other fields are skipped).
pub fn read_string_request(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(i64, std::collections::HashMap<i16, String>)> {
    ip.read_struct_begin().map_err(tw)?; // <Method>_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // <Method>Request
    let mut sid = 0i64;
    let mut strs: std::collections::HashMap<i16, String> = Default::default();
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.field_type {
            TType::String => match fd.id {
                Some(id) => {
                    strs.insert(id, ip.read_string().map_err(tw)?);
                }
                None => ip.skip(fd.field_type).map_err(tw)?,
            },
            TType::I64 => sid = ip.read_i64().map_err(tw)?,
            // enum options (ConflictType …) are carried as i32 fields
            TType::I32 => match fd.id {
                Some(id) => {
                    strs.insert(id, ip.read_i32().map_err(tw)?.to_string());
                }
                None => ip.skip(fd.field_type).map_err(tw)?,
            },
            // a wrapper struct holding the option enum (`{[1: enum]}`)
            TType::Struct => {
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let fd2 = ip.read_field_begin().map_err(tw)?;
                    if fd2.field_type == TType::Stop {
                        break;
                    }
                    if fd2.field_type == TType::I32 {
                        if let Some(id) = fd.id {
                            strs.insert(id, ip.read_i32().map_err(tw)?.to_string());
                        } else {
                            ip.skip(fd2.field_type).map_err(tw)?;
                        }
                    } else {
                        ip.skip(fd2.field_type).map_err(tw)?;
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?; // <Method>_args
    Ok((sid, strs))
}

/// Executes `sql` against the bound engine, mapping the outcome to a
/// `CommonResponse` (`error_code` 0 on success).
/// A `CreateIndex` request reduced to what the engine needs.
#[derive(Debug)]
pub struct CreateIndexReq {
    pub db_name: String,
    pub table_name: String,
    pub index_name: String,
    pub index_comment: String,
    pub column: String,
    pub index_type: String,
    pub params: Vec<(String, String)>,
    /// `IndexInfo.function_expr`: a functional index's expression text.
    pub function: Option<String>,
    pub conflict: i64,
    pub session_id: i64,
}

/// The engine's index-kind name for the thrift `IndexType` ordinal.
fn index_type_sql(code: i32) -> &'static str {
    match code {
        0 => "IVF",
        1 => "HNSW",
        2 => "FULLTEXT",
        3 => "BMP",
        // functional secondary indexes share the SECONDARY kind
        4 | 5 => "SECONDARY",
        6 => "EMVB",
        7 => "DISKANN",
        8 => "PLAID",
        9 => "SMVE",
        // `thrift/infinity.thrift`'s appended enum value
        // (`rust_engine/docs/SPANN_DESIGN.md`).
        10 => "SPANN",
        _ => "",
    }
}

/// Reads an `IndexInfo` struct: column, index type, parameters, expression.
fn read_index_info(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
    out: &mut CreateIndexReq,
) -> Result<()> {
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::String => {
                out.column = ip.read_string().map_err(tw)?;
            }
            Some(2) if f.field_type == TType::I32 => {
                // `IndexType` is an enum on the wire.
                out.index_type = index_type_sql(ip.read_i32().map_err(tw)?).to_string();
            }
            Some(3) if f.field_type == TType::List => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    let mut k = String::new();
                    let mut v = String::new();
                    ip.read_struct_begin().map_err(tw)?;
                    loop {
                        let g = ip.read_field_begin().map_err(tw)?;
                        if g.field_type == TType::Stop {
                            break;
                        }
                        match g.id {
                            Some(1) => k = ip.read_string().map_err(tw)?,
                            Some(2) => v = ip.read_string().map_err(tw)?,
                            _ => ip.skip(g.field_type).map_err(tw)?,
                        }
                        ip.read_field_end().map_err(tw)?;
                    }
                    ip.read_struct_end().map_err(tw)?;
                    out.params.push((k, v));
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(4) if f.field_type == TType::Struct => {
                // A functional index carries a bare `FunctionExpr`; some clients
                // send an empty one, which is not an expression.
                let (name, args) = read_function_expr(ip)?;
                if !name.trim().is_empty() {
                    out.function = Some(pexpr_sql(&PExpr::Call(name, args)));
                }
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(())
}

/// Reads a `CreateIndex` CALL, extracting `db.table(index_name, column)`.
pub fn read_create_index_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<CreateIndexReq> {
    ip.read_struct_begin().map_err(tw)?; // CreateIndex_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // CreateIndexRequest
    let mut r = CreateIndexReq {
        db_name: String::new(),
        table_name: String::new(),
        index_name: String::new(),
        index_comment: String::new(),
        column: String::new(),
        index_type: String::new(),
        params: Vec::new(),
        function: None,
        conflict: 1,
        session_id: 0,
    };
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::String => r.db_name = ip.read_string().map_err(tw)?,
            Some(2) if f.field_type == TType::String => {
                r.table_name = ip.read_string().map_err(tw)?;
            }
            Some(3) if f.field_type == TType::String => {
                r.index_name = ip.read_string().map_err(tw)?;
            }
            Some(4) if f.field_type == TType::String => {
                r.index_comment = ip.read_string().map_err(tw)?;
            }
            Some(5) if f.field_type == TType::Struct => read_index_info(ip, &mut r)?,
            Some(6) => r.session_id = ip.read_i64().map_err(tw)?,
            Some(7) if f.field_type == TType::Struct => {
                // `CreateOption { 1: conflict_type, 2: properties }`
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    if g.id == Some(1) {
                        r.conflict = ip.read_i32().map_err(tw)? as i64;
                    } else {
                        ip.skip(g.field_type).map_err(tw)?;
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?; // CreateIndex_args
    Ok(r)
}

/// The reference lower-cases every identifier at its API boundary
/// (`infinity_impl.cpp`), so a Thrift request may name `db.Table` in any case
/// while the engine keeps lower-case names.
fn full_table_name(db: &str, table: &str) -> String {
    let db = db.trim().to_ascii_lowercase();
    let table = table.trim().to_ascii_lowercase();
    if db.is_empty() || table.contains('.') {
        table
    } else {
        format!("{db}.{table}")
    }
}

/// Runs `sql` on the caller's task and maps the outcome to a `CommonResponse`.
///
/// **Async on purpose.** It used to call `execute_blocking`, which bridges
/// `Engine::execute` with `scheduler::block_on`: on a runtime worker that is a
/// park/unpark loop holding the worker, and the statement it waits for needs
/// workers of its own (the WAL reply, the allocator, the bottom half). Under
/// concurrent DDL and inserts that parked every worker and the server sat at
/// 8% CPU with all threads asleep while the client timed out.
/// Runs `DROP TABLE` on the engine without an SQL round trip.
///
/// A missing name is `TABLE_NOT_EXIST` unless the request said `IF EXISTS`,
/// which is the pair the reference's handler produces.
async fn run_drop_table(
    engine: Option<&Arc<Engine>>,
    name: &str,
    if_exists: bool,
    session_id: i64,
) -> CommonResponse {
    let Some(eng) = engine else {
        return CommonResponse {
            error_code: 1,
            error_msg: "no engine bound".into(),
            session_id,
        };
    };
    match eng.drop_table_direct(name, if_exists).await {
        Ok(_) => CommonResponse {
            error_code: OK,
            error_msg: "OK".into(),
            session_id,
        },
        Err(e) => CommonResponse {
            error_code: e.status_code(),
            error_msg: e.to_string(),
            session_id,
        },
    }
}

/// Runs statements the handler built itself, so nothing the client sent is
/// re-parsed as statement text.
async fn run_statement(
    engine: Option<&Arc<Engine>>,
    stmt: Statement,
    session_id: i64,
) -> CommonResponse {
    let Some(eng) = engine else {
        return CommonResponse {
            error_code: 1,
            error_msg: "no engine bound".into(),
            session_id,
        };
    };
    match eng.execute_parsed(vec![stmt], "").await {
        Ok(_) => CommonResponse {
            error_code: OK,
            error_msg: "OK".into(),
            session_id,
        },
        Err(e) => CommonResponse {
            error_code: e.status_code(),
            error_msg: e.to_string(),
            session_id,
        },
    }
}

/// `DROP INDEX … ON <table>`, with the index name treated as a name rather
/// than text.
async fn run_drop_index(
    engine: Option<&Arc<Engine>>,
    name: &str,
    table: Option<String>,
    if_exists: bool,
    session_id: i64,
) -> CommonResponse {
    run_statement(
        engine,
        Statement::DropIndex {
            name: name.to_string(),
            table,
            if_exists,
        },
        session_id,
    )
    .await
}

/// Reads a full `ListDatabase` CALL, returning `(seqid, session_id)`.
pub fn read_list_database_call(r: &mut impl Read) -> Result<(i32, i64)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let sid = read_list_database_args(&mut ip)?;
    Ok((msg.sequence_number, sid))
}

/// Writes a `ListDatabase` REPLY with the given database names.
pub fn write_list_database_response(w: &mut impl Write, seq: i32, names: &[String]) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(
        "ListDatabase",
        TMessageType::Reply,
        seq,
    ))
    .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("ListDatabase_result"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("ListDatabaseResponse"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_code", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(0).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_msg", TType::String, 2i16))
        .map_err(tw)?;
    o.write_string("OK").map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("db_names", TType::List, 3i16))
        .map_err(tw)?;
    o.write_list_begin(&TListIdentifier::new(TType::String, names.len() as i32))
        .map_err(tw)?;
    for n in names {
        o.write_string(n).map_err(tw)?;
    }
    o.write_list_end().map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // ListDatabaseResponse
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // ListDatabase_result
    o.flush().map_err(tw)?;
    Ok(())
}

// -------- Delete --------

/// Writes a `ListSnapshots` REPLY with the given snapshot names
/// (`ListSnapshotsResponse.snapshots` is a list of `Snapshot` structs).
/// `ShowSnapshotRequest { 1: session_id, 2: snapshot_name }`.
fn read_snapshot_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(i64, String)> {
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    let (mut sid, mut name) = (0i64, String::new());
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => sid = ip.read_i64().map_err(tw)?,
            (Some(2), TType::String) => name = ip.read_string().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((sid, name))
}

/// The subset of `DeleteRequest` needed to run `DELETE`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteReq {
    pub db_name: String,
    pub table_name: String,
    pub where_pred: Option<Predicate>,
    pub session_id: i64,
}

impl DeleteReq {
    /// The statement this request describes, with the filter parsed as one
    /// predicate and the table name taken as a **name**.
    ///
    /// The request used to be rendered to `DELETE FROM <table> WHERE <filter>`
    /// and re-parsed, which put the client's `table_name` into the statement
    /// text: a name carrying `;` was a second statement.
    pub fn into_statement(self) -> Statement {
        Statement::Delete {
            table: qualify(&self.db_name, &self.table_name),
            where_pred: self.where_pred,
        }
    }
}

/// Reads the args of a `Delete` CALL (after the message head).
pub fn read_delete_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<DeleteReq> {
    ip.read_struct_begin().map_err(tw)?; // Delete_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // DeleteRequest
    let mut r = DeleteReq {
        db_name: String::new(),
        table_name: String::new(),
        where_pred: None,
        session_id: 0,
    };
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => r.db_name = ip.read_string().map_err(tw)?,
            Some(2) => r.table_name = ip.read_string().map_err(tw)?,
            Some(3) if fd.field_type == TType::Struct => r.where_pred = read_where(ip)?,
            Some(4) => r.session_id = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // DeleteRequest
    end_args(ip)?; // Delete_args
    Ok(r)
}

/// Reads a full `Delete` CALL, returning `(seqid, request)`.
pub fn read_delete_call(r: &mut impl Read) -> Result<(i32, DeleteReq)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let req = read_delete_args(&mut ip)?;
    Ok((msg.sequence_number, req))
}

/// Writes a `Delete` REPLY.
pub fn write_delete_response(
    w: &mut impl Write,
    seq: i32,
    error_code: i64,
    error_msg: &str,
    deleted_rows: i64,
) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new("Delete", TMessageType::Reply, seq))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("Delete_result"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("DeleteResponse"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_code", TType::I64, 1i16))
        .map_err(tw)?;
    o.write_i64(error_code).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("error_msg", TType::String, 2i16))
        .map_err(tw)?;
    o.write_string(error_msg).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("deleted_rows", TType::I64, 3i16))
        .map_err(tw)?;
    o.write_i64(deleted_rows).map_err(tw)?;
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // DeleteResponse
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // Delete_result
    o.flush().map_err(tw)?;
    Ok(())
}

// -------- Update --------

/// The subset of `UpdateRequest` needed to run `UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateReq {
    pub db_name: String,
    pub table_name: String,
    pub where_pred: Option<Predicate>,
    pub assignments: Vec<(String, ValueLit)>,
    pub session_id: i64,
}

impl UpdateReq {
    /// The statement this request describes.
    ///
    /// The assignment values go in as literals and the filter is parsed as one
    /// predicate, so neither reaches the parser as a fragment of statement
    /// text around the client's `table_name`.
    pub fn into_statement(self) -> Statement {
        Statement::Update {
            table: qualify(&self.db_name, &self.table_name),
            assignments: self
                .assignments
                .iter()
                .map(|(c, v)| (c.clone(), ExprAst::Literal(v.to_literal())))
                .collect(),
            where_pred: self.where_pred,
        }
    }
}

fn read_update_expr(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(String, ValueLit)> {
    ip.read_struct_begin().map_err(tw)?; // UpdateExpr
    let mut col = String::new();
    let mut val = ValueLit::Null;
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => col = ip.read_string().map_err(tw)?,
            Some(2) => {
                if let PExpr::Value(v) = read_pexpr(ip)? {
                    val = v;
                }
            }
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((col, val))
}

/// Reads the args of an `Update` CALL (after the message head).
pub fn read_update_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<UpdateReq> {
    ip.read_struct_begin().map_err(tw)?; // Update_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // UpdateRequest
    let mut r = UpdateReq {
        db_name: String::new(),
        table_name: String::new(),
        where_pred: None,
        assignments: Vec::new(),
        session_id: 0,
    };
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => r.db_name = ip.read_string().map_err(tw)?,
            Some(2) => r.table_name = ip.read_string().map_err(tw)?,
            Some(3) if fd.field_type == TType::Struct => r.where_pred = read_where(ip)?,
            Some(4) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    r.assignments.push(read_update_expr(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(5) => r.session_id = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // UpdateRequest
    end_args(ip)?; // Update_args
    Ok(r)
}
pub fn read_update_call(r: &mut impl Read) -> Result<(i32, UpdateReq)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let req = read_update_args(&mut ip)?;
    Ok((msg.sequence_number, req))
}

// -------- ShowIndex --------

/// Reads the args of a `ShowIndex` CALL.
pub fn read_show_index_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(String, String, String, i64)> {
    ip.read_struct_begin().map_err(tw)?; // ShowIndex_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // ShowIndexRequest
    let (mut db, mut table, mut index, mut sid) =
        (String::new(), String::new(), String::new(), 0i64);
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => db = ip.read_string().map_err(tw)?,
            Some(2) => table = ip.read_string().map_err(tw)?,
            Some(3) => index = ip.read_string().map_err(tw)?,
            Some(4) => sid = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // ShowIndexRequest
    end_args(ip)?; // ShowIndex_args
    Ok((db, table, index, sid))
}

// -------- ShowTable --------

/// Reads the args of a `ShowTable` CALL (after the message head).
pub fn read_show_table_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(String, String, i64)> {
    ip.read_struct_begin().map_err(tw)?; // ShowTable_args
    let _ = ip.read_field_begin().map_err(tw)?; // request (Struct)
    ip.read_struct_begin().map_err(tw)?; // ShowTableRequest
    let (mut db, mut table, mut sid) = (String::new(), String::new(), 0i64);
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match fd.id {
            Some(1) => db = ip.read_string().map_err(tw)?,
            Some(2) => table = ip.read_string().map_err(tw)?,
            Some(3) => sid = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // ShowTableRequest
    end_args(ip)?; // ShowTable_args
    Ok((db, table, sid))
}

/// Reads a full `ShowTable` CALL, returning `(seqid, db, table, session_id)`.
pub fn read_show_table_call(r: &mut impl Read) -> Result<(i32, String, String, i64)> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    let (db, table, sid) = read_show_table_args(&mut ip)?;
    Ok((msg.sequence_number, db, table, sid))
}

/// Writes a `ShowTable` REPLY.
#[allow(clippy::too_many_arguments)]
pub fn write_show_table_response(
    w: &mut impl Write,
    seq: i32,
    db: &str,
    table: &str,
    code: i64,
    msg: &str,
    column_count: i64,
    segment_count: i64,
    row_count: i64,
) -> Result<()> {
    let mut o = TBinaryOutputProtocol::new(w, true);
    o.write_message_begin(&TMessageIdentifier::new(
        "ShowTable",
        TMessageType::Reply,
        seq,
    ))
    .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("ShowTable_result"))
        .map_err(tw)?;
    o.write_field_begin(&TFieldIdentifier::new("success", TType::Struct, 0i16))
        .map_err(tw)?;
    o.write_struct_begin(&TStructIdentifier::new("ShowTableResponse"))
        .map_err(tw)?;
    for (name, id, val) in [
        ("error_code", 1i16, code),
        ("row_count", 8i16, row_count),
        ("column_count", 6i16, column_count),
        ("segment_count", 7i16, segment_count),
    ] {
        o.write_field_begin(&TFieldIdentifier::new(name, TType::I64, id))
            .map_err(tw)?;
        o.write_i64(val).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
    }
    for (name, id, val) in [
        ("error_msg", 2i16, msg),
        ("database_name", 3i16, db),
        ("table_name", 4i16, table),
        ("store_dir", 5i16, ""),
    ] {
        o.write_field_begin(&TFieldIdentifier::new(name, TType::String, id))
            .map_err(tw)?;
        o.write_string(val).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
    }
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // ShowTableResponse
    o.write_field_end().map_err(tw)?;
    o.write_field_stop().map_err(tw)?;
    o.write_struct_end().map_err(tw)?; // ShowTable_result
    o.flush().map_err(tw)?;
    Ok(())
}

/// `ShowSegmentsRequest { 1: session_id, 2: db_name, 3: table_name }`.
fn read_table_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(i64, String, String)> {
    let (mut sid, mut db, mut table) = (0i64, String::new(), String::new());
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => sid = ip.read_i64().map_err(tw)?,
            (Some(2), TType::String) => db = ip.read_string().map_err(tw)?,
            (Some(3), TType::String) => table = ip.read_string().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((sid, db, table))
}

/// `ShowBlocksRequest { 1: session_id, 2: db_name, 3: table_name, 4: segment_id }`.
fn read_block_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(i64, String, String, i64)> {
    let (mut sid, mut db, mut table, mut segment) = (0i64, String::new(), String::new(), 0i64);
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => sid = ip.read_i64().map_err(tw)?,
            (Some(2), TType::String) => db = ip.read_string().map_err(tw)?,
            (Some(3), TType::String) => table = ip.read_string().map_err(tw)?,
            (Some(4), TType::I64) => segment = ip.read_i64().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((sid, db, table, segment))
}

/// `ExportRequest { 1: db, 2: table, 3: columns, 4: file, 5: ExportOption, 6: session_id }`.
struct ExportArgs {
    db: String,
    table: String,
    file: String,
    delimiter: String,
    file_type: i32,
    columns: Vec<String>,
    offset: i64,
    limit: i64,
    row_limit: i64,
    session_id: i64,
}

fn read_export_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<ExportArgs> {
    let mut a = ExportArgs {
        db: String::new(),
        table: String::new(),
        file: String::new(),
        delimiter: ",".into(),
        file_type: 0,
        columns: Vec::new(),
        offset: 0,
        limit: 0,
        row_limit: 0,
        session_id: 0,
    };
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::String) => a.db = ip.read_string().map_err(tw)?,
            (Some(2), TType::String) => a.table = ip.read_string().map_err(tw)?,
            (Some(3), TType::List) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    a.columns.push(ip.read_string().map_err(tw)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            (Some(4), TType::String) => a.file = ip.read_string().map_err(tw)?,
            (Some(5), TType::Struct) => {
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let of = ip.read_field_begin().map_err(tw)?;
                    if of.field_type == TType::Stop {
                        break;
                    }
                    match (of.id, of.field_type) {
                        (Some(1), TType::String) => a.delimiter = ip.read_string().map_err(tw)?,
                        (Some(3), TType::I32) => a.file_type = ip.read_i32().map_err(tw)?,
                        (Some(4), TType::I64) => a.offset = ip.read_i64().map_err(tw)?,
                        (Some(5), TType::I64) => a.limit = ip.read_i64().map_err(tw)?,
                        (Some(6), TType::I64) => a.row_limit = ip.read_i64().map_err(tw)?,
                        _ => ip.skip(of.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            (Some(6), TType::I64) => a.session_id = ip.read_i64().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok(a)
}

/// `SetConfigRequest { 1: session_id, 2: config_name, 3: ConfigValue }`.
fn read_set_config_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(i64, String, String, i32)> {
    let (mut sid, mut name, mut value) = (0i64, String::new(), String::new());
    let mut kind = 1i32; // ConfigValue arm: 1 string, 2 int, 3 bool, 4 double
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => sid = ip.read_i64().map_err(tw)?,
            (Some(2), TType::String) => name = ip.read_string().map_err(tw)?,
            (Some(3), TType::Struct) => {
                // `union ConfigValue { 1: string, 2: i64, 3: bool, 4: double }`
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let vf = ip.read_field_begin().map_err(tw)?;
                    if vf.field_type == TType::Stop {
                        break;
                    }
                    kind = vf.id.map(i32::from).unwrap_or(kind);
                    value = match (vf.id, vf.field_type) {
                        (Some(1), TType::String) => ip.read_string().map_err(tw)?,
                        (Some(2), TType::I64) => ip.read_i64().map_err(tw)?.to_string(),
                        (Some(3), TType::Bool) => {
                            if ip.read_bool().map_err(tw)? {
                                "true".into()
                            } else {
                                "false".into()
                            }
                        }
                        (Some(4), TType::Double) => format!("{}", ip.read_double().map_err(tw)?),
                        _ => {
                            ip.skip(vf.field_type).map_err(tw)?;
                            value
                        }
                    };
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    // The value travels in the AST (`Statement::SetConfig`), not through the
    // SQL parser, so it is returned verbatim. Quoting it here left the quotes in
    // the stored value: `SET CONFIG x ''` stored `''` and `SHOW` printed it.
    Ok((sid, name, value, kind))
}

/// `ShowConfigRequest { 1: session_id, 2: config_name }`.
fn read_show_config_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(i64, String)> {
    let (mut sid, mut name) = (0i64, String::new());
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match (f.id, f.field_type) {
            (Some(1), TType::I64) => sid = ip.read_i64().map_err(tw)?,
            (Some(2), TType::String) => name = ip.read_string().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((sid, name))
}

/// `AddColumnsRequest { 1: db, 2: table, 3: list<ColumnDef>, 4: session_id }`.
fn read_alter_add_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(String, String, Vec<ColumnDefWire>, i64)> {
    let (mut db, mut table, mut cols, mut sid) = (String::new(), String::new(), Vec::new(), 0i64);
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => db = ip.read_string().map_err(tw)?,
            Some(2) => table = ip.read_string().map_err(tw)?,
            Some(3) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    cols.push(read_column_def(ip)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(4) => sid = ip.read_i64().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((db, table, cols, sid))
}

/// `DropColumnsRequest { 1: db, 2: table, 3: list<string>, 4: session_id }`.
fn read_alter_drop_args(
    ip: &mut TBinaryInputProtocol<&mut impl Read>,
) -> Result<(String, String, Vec<String>, i64)> {
    let (mut db, mut table, mut names, mut sid) = (String::new(), String::new(), Vec::new(), 0i64);
    ip.read_struct_begin().map_err(tw)?;
    let _ = ip.read_field_begin().map_err(tw)?;
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => db = ip.read_string().map_err(tw)?,
            Some(2) => table = ip.read_string().map_err(tw)?,
            Some(3) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    names.push(ip.read_string().map_err(tw)?);
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(4) => sid = ip.read_i64().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    end_args(ip)?;
    Ok((db, table, names, sid))
}

/// `ExplainRequest`: the `SelectRequest` prefix plus `13: ExplainType`.
fn read_explain_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<(SelectReq, i32)> {
    let mut req = SelectReq {
        session_id: 0,
        db_name: String::new(),
        table_name: String::new(),
        items: Vec::new(),
        names: Vec::new(),
        raw_names: Vec::new(),
        star: false,
        where_pred: None,
        order_by: Vec::new(),
        group_by: Vec::new(),
        having: None,
        limit: None,
        offset: None,
        total_hits: false,
        aliases: Vec::new(),
        out_aliases: Vec::new(),
        highlight: Vec::new(),
        search: None,
    };
    let mut explain_type = 4; // Physical
    ip.read_struct_begin().map_err(tw)?; // Explain_args
    let _ = ip.read_field_begin().map_err(tw)?; // request
    ip.read_struct_begin().map_err(tw)?; // ExplainRequest
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) => req.session_id = ip.read_i64().map_err(tw)?,
            Some(2) => req.db_name = ip.read_string().map_err(tw)?,
            Some(3) => req.table_name = ip.read_string().map_err(tw)?,
            Some(4) => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if let Some(item) = read_select_item(ip, &mut req, &mut Vec::new())? {
                        req.items.push(item);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            // 5 highlight_list, 6 search_expr, 7 where_expr, 8 group_by_list,
            // 9 having_expr, 10 limit_expr, 11 offset_expr, 12 sort_list,
            // 13 explain_type - the same ids `SelectRequest` uses.
            //
            // Only a subset used to be read, so `explain()` of a `match_dense`
            // query came back as a plain table scan (the SDK test
            // `test_explain_with_match_dense` caught it) and `having` was
            // dropped from an explained group-by.
            Some(5) if f.field_type == TType::List => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    if let PExpr::Column(c) = read_pexpr(ip)? {
                        req.highlight.push(c);
                    }
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(6) if f.field_type == TType::Struct => req.search = read_search_expr(ip)?,
            Some(7) if f.field_type == TType::Struct => req.where_pred = read_where(ip)?,
            Some(8) if f.field_type == TType::List => {
                let l = ip.read_list_begin().map_err(tw)?;
                for _ in 0..l.size {
                    req.group_by.push(pexpr_ast(&read_pexpr(ip)?));
                }
                ip.read_list_end().map_err(tw)?;
            }
            Some(9) if f.field_type == TType::Struct => req.having = read_where(ip)?,
            Some(10) if f.field_type == TType::Struct => {
                if let PExpr::Value(ValueLit::Int(n)) = read_pexpr(ip)? {
                    req.limit = Some(n);
                }
            }
            Some(11) if f.field_type == TType::Struct => {
                if let PExpr::Value(ValueLit::Int(n)) = read_pexpr(ip)? {
                    req.offset = Some(n);
                }
            }
            Some(12) => req.order_by = read_order_by(ip)?,
            Some(13) => explain_type = ip.read_i32().map_err(tw)?,
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?; // ExplainRequest
    end_args(ip)?; // Explain_args
    Ok((req, explain_type))
}

/// `ImportRequest { 1: db_name, 2: table_name, 3: file_name, 4: ImportOption, 5: session_id }`
/// where `ImportOption { 1: delimiter, 2: has_header, 3: copy_file_type }`.
struct ImportArgs {
    db: String,
    table: String,
    file: String,
    delimiter: String,
    has_header: bool,
    file_type: i32,
    session_id: i64,
}

fn read_import_args(ip: &mut TBinaryInputProtocol<&mut impl Read>) -> Result<ImportArgs> {
    let mut args = ImportArgs {
        db: String::new(),
        table: String::new(),
        file: String::new(),
        delimiter: ",".into(),
        has_header: false,
        file_type: 0,
        session_id: 0,
    };
    ip.read_struct_begin().map_err(tw)?; // Import_args
    let _ = ip.read_field_begin().map_err(tw)?; // request
    ip.read_struct_begin().map_err(tw)?; // ImportRequest
    loop {
        let fd = ip.read_field_begin().map_err(tw)?;
        if fd.field_type == TType::Stop {
            break;
        }
        match (fd.id, fd.field_type) {
            (Some(1), TType::String) => args.db = ip.read_string().map_err(tw)?,
            (Some(2), TType::String) => args.table = ip.read_string().map_err(tw)?,
            (Some(3), TType::String) => args.file = ip.read_string().map_err(tw)?,
            (Some(4), TType::Struct) => {
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let of = ip.read_field_begin().map_err(tw)?;
                    if of.field_type == TType::Stop {
                        break;
                    }
                    match (of.id, of.field_type) {
                        (Some(1), TType::String) => {
                            args.delimiter = ip.read_string().map_err(tw)?
                        }
                        (Some(2), TType::Bool) => args.has_header = ip.read_bool().map_err(tw)?,
                        (Some(3), TType::I32) => args.file_type = ip.read_i32().map_err(tw)?,
                        _ => ip.skip(of.field_type).map_err(tw)?,
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            }
            (Some(5), TType::I64) => args.session_id = ip.read_i64().map_err(tw)?,
            _ => ip.skip(fd.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    // Consume the enclosing `Import_args` stop byte: leaving it unread shifts
    // every later request on the connection by one byte.
    end_args(ip)?;
    Ok(args)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn thrift_insert_group_failure_reports_request_progress() {
        let scratch = std::path::Path::new(".scratch/thrift-write-progress");
        std::fs::create_dir_all(scratch).unwrap();
        let dir = tempfile::tempdir_in(scratch).unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE t (id INT, doc JSON);")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
            o.write_struct_begin(&TStructIdentifier::new("Insert_args"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("InsertRequest"))
                .unwrap();
            for (id, value) in [(1i16, "default_db"), (2, "t")] {
                o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                    .unwrap();
                o.write_string(value).unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_begin(&TFieldIdentifier::new("rows", TType::List, 3i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, 2))
                .unwrap();
            for column in ["id", "doc"] {
                o.write_struct_begin(&TStructIdentifier::new("Field"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("columns", TType::List, 1i16))
                    .unwrap();
                o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                    .unwrap();
                o.write_string(column).unwrap();
                o.write_list_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_begin(&TFieldIdentifier::new("values", TType::List, 2i16))
                    .unwrap();
                o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
                    .unwrap();
                o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                    .unwrap();
                o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("constant", TType::Struct, 1i16))
                    .unwrap();
                o.write_struct_begin(&TStructIdentifier::new("ConstantExpr"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("literal_type", TType::I32, 1i16))
                    .unwrap();
                o.write_i32(if column == "id" { 3 } else { 2 }).unwrap();
                o.write_field_end().unwrap();
                if column == "id" {
                    o.write_field_begin(&TFieldIdentifier::new("integer", TType::I64, 3i16))
                        .unwrap();
                    o.write_i64(7).unwrap();
                } else {
                    o.write_field_begin(&TFieldIdentifier::new("string", TType::String, 5i16))
                        .unwrap();
                    o.write_string("18446744073709551615").unwrap();
                }
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
                o.write_list_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
            }
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
        }
        let response = dispatch_write("Insert", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Common(response) = response else {
            panic!("expected common response")
        };
        assert_eq!(response.error_code, 3014);
        assert!(response.error_msg.contains("typed WAL encoder"));
        assert!(
            response
                .error_msg
                .contains("1 of 2 request rows completed successfully"),
            "{}",
            response.error_msg
        );
        assert!(response
            .error_msg
            .contains("reconcile the request before retrying"));
        assert!(!response.error_msg.contains("resubmit from row"));
        assert_eq!(engine.row_count("t").unwrap(), 1);
    }

    #[tokio::test]
    async fn an_unknown_rpc_name_is_rejected() {
        let peer = PeerManager::new("leader", "127.0.0.1", 0);
        let sessions = RwLock::new(HashMap::new());
        let next_session = AtomicI64::new(1);
        match dispatch_arm("NoSuchRpc", &[], None, &sessions, &next_session, &peer).await {
            Err(err) => assert!(err.to_string().contains("unknown method"), "{err}"),
            Ok(_) => panic!("NoSuchRpc was routed"),
        }
    }

    /// An untyped integer column is announced as the narrowest width that
    /// holds its values: `Int32` for a projection of INT columns (which is what
    /// the SDK tests compare against), `Int64` for a value beyond `i32` (which
    /// the wire writer would otherwise truncate).
    #[test]
    fn infer_column_type_uses_the_narrowest_fitting_integer() {
        let rows =
            |v: &[i64]| -> Vec<Vec<Value>> { v.iter().map(|i| vec![Value::Int(*i)]).collect() };
        assert_eq!(infer_column_type(&rows(&[1, 2, 3]), 0), 3, "Int32");
        assert_eq!(
            infer_column_type(&rows(&[1, i64::from(i32::MAX)]), 0),
            3,
            "Int32 at the boundary"
        );
        assert_eq!(
            infer_column_type(&rows(&[1, i64::from(i32::MAX) + 1]), 0),
            4,
            "Int64 just past it"
        );
        assert_eq!(
            infer_column_type(&rows(&[4_294_967_296]), 0),
            4,
            "Int64 for a BIGINT"
        );
        // A NULL contributes no width constraint.
        let mut with_null = rows(&[1, 4_294_967_296]);
        with_null.push(vec![Value::Null]);
        assert_eq!(infer_column_type(&with_null, 0), 4);
        assert_eq!(infer_column_type(&rows(&[1]), 1), 9, "all NULL -> varchar");
    }

    /// Runs a test body on a thread with the **production** stack size.
    ///
    /// A test that drives the real `serve()` loop nests a statement's
    /// `execute` future inside the volo dispatch match; that frame is the
    /// ~8 MiB one the CLI's runtime sizes its workers for
    /// (`executor::scheduler`, `thread_stack_size(8 MiB)`). The default 2 MiB
    /// test thread overflows it, and `cargo test --workspace` -- the command
    /// the plan's final verification runs -- would abort without an environment
    /// variable. The runtime the body builds inside this thread inherits the
    /// stack, so the whole body gets it.
    fn with_server_stack<F, Fut>(body: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + 'static,
    {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime")
                    .block_on(body());
            })
            .expect("spawn the test thread")
            .join()
            .expect("test thread panicked");
    }

    /// `thrift/infinity.thrift`'s `IndexType` ordinals are on the wire: a kind
    /// appended to the IDL must get its own arm here, and an unknown value must
    /// stay empty rather than silently becoming another index's kind - the
    /// engine's `validate_index` then rejects the statement.
    #[test]
    fn every_thrift_index_type_maps_to_its_engine_kind() {
        let expected = [
            (0, "IVF"),
            (1, "HNSW"),
            (2, "FULLTEXT"),
            (3, "BMP"),
            (4, "SECONDARY"),
            (5, "SECONDARY"),
            (6, "EMVB"),
            (7, "DISKANN"),
            (8, "PLAID"),
            (9, "SMVE"),
            (10, "SPANN"),
        ];
        for (code, kind) in expected {
            assert_eq!(index_type_sql(code), kind, "thrift IndexType {code}");
        }
        assert_eq!(index_type_sql(11), "");
        assert_eq!(index_type_sql(-1), "");
    }

    /// A block is packed straight from its column buffers: an `INT` column stays
    /// four bytes per cell (`ColumnField::column_type` 3), a varchar cell is a
    /// length prefix plus bytes, a NULL shows up in `bitmasks` at the same row,
    /// and a column declared `VARCHAR` whose buffer is numeric is rendered to
    /// text rather than sent as raw little-endian integers.
    #[test]
    fn a_batch_is_packed_column_by_column() {
        let block = Batch::from_rows(vec![
            vec![
                Value::Int(7),
                Value::Str("a".into()),
                Value::Null,
                Value::Int(9),
            ],
            vec![
                Value::Int(8),
                Value::Str("bb".into()),
                Value::Int(1),
                Value::Int(10),
            ],
        ]);
        assert!(matches!(block.data[0], ColumnData::Int64 { .. }));
        let columns = vec![
            "id".to_string(),
            "name".to_string(),
            "ok".to_string(),
            "label".to_string(),
        ];
        let types = vec![
            "INT".to_string(),
            "VARCHAR".to_string(),
            "BOOL".to_string(),
            "VARCHAR".to_string(),
        ];
        assert!(batch_is_scalar(&columns, &types, &block));
        let fields = column_fields_from_batch(&columns, &types, &block);

        assert_eq!(fields[0].column_type, 3);
        assert_eq!(fields[0].column_vectors[0].len(), 8);
        assert_eq!(&fields[0].column_vectors[0][0..4], &7i32.to_le_bytes());
        assert_eq!(&fields[0].column_vectors[0][4..8], &8i32.to_le_bytes());

        // A varchar chunk is a length prefix plus the bytes, per cell.
        let text_chunk = |cells: &[&str]| -> Vec<u8> {
            let mut out = Vec::new();
            for cell in cells {
                out.extend_from_slice(&(cell.len() as u32).to_le_bytes());
                out.extend_from_slice(cell.as_bytes());
            }
            out
        };
        assert_eq!(fields[1].column_type, 9);
        assert_eq!(fields[1].column_vectors[0], text_chunk(&["a", "bb"]));

        // A bool column is one byte per cell, and the NULL row is flagged.
        assert_eq!(fields[2].column_type, 0);
        assert_eq!(fields[2].column_vectors[0], vec![0u8, 1u8]);
        assert_eq!(fields[2].bitmasks, vec![false, true]);

        // `label` is declared VARCHAR but holds integers: they are sent as text.
        assert_eq!(fields[3].column_type, 9);
        assert_eq!(fields[3].column_vectors[0], text_chunk(&["9", "10"]));
    }

    /// The declared type decides the cell width, so a buffer of another family
    /// is converted before packing: an all-NULL `BOOL` column still goes out one
    /// byte per cell, an `INT` column holding booleans four, and a `DOUBLE`
    /// column holding integers eight as `f64` rather than as `i64`.
    #[test]
    fn a_batch_packs_across_type_families() {
        let columns = vec!["c".to_string()];
        let bool_types = vec!["BOOL".to_string()];

        // `from_values` inferred `Int64` from two NULLs and wrote eight bytes
        // per cell under a one-byte code.
        let all_null = Batch::from_rows(vec![vec![Value::Null], vec![Value::Null]]);
        let fields = column_fields_from_batch(&columns, &bool_types, &all_null);
        assert_eq!(fields[0].column_type, 0);
        assert_eq!(fields[0].column_vectors[0], vec![0u8, 0u8]);
        assert_eq!(fields[0].bitmasks, vec![false, false]);

        // Integers under a `BOOL` code are truth values, one byte each.
        let ints = Batch::from_rows(vec![vec![Value::Int(0)], vec![Value::Int(5)]]);
        assert!(matches!(ints.data[0], ColumnData::Int64 { .. }));
        let fields = column_fields_from_batch(&columns, &bool_types, &ints);
        assert_eq!(fields[0].column_type, 0);
        assert_eq!(fields[0].column_vectors[0], vec![0u8, 1u8]);

        // Booleans under an `INT` code take the code's four bytes.
        let bools = Batch::from_rows(vec![vec![Value::Bool(true)], vec![Value::Bool(false)]]);
        assert!(matches!(bools.data[0], ColumnData::Bool { .. }));
        let int_types = vec!["INT".to_string()];
        let fields = column_fields_from_batch(&columns, &int_types, &bools);
        assert_eq!(fields[0].column_type, 3);
        let mut expected = Vec::new();
        expected.extend_from_slice(&1i32.to_le_bytes());
        expected.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(fields[0].column_vectors[0], expected);

        // Integers under a `DOUBLE` code are packed as floats.
        let double_types = vec!["DOUBLE".to_string()];
        let fields = column_fields_from_batch(&columns, &double_types, &ints);
        assert_eq!(fields[0].column_type, 6);
        let mut expected = Vec::new();
        expected.extend_from_slice(&0.0f64.to_le_bytes());
        expected.extend_from_slice(&5.0f64.to_le_bytes());
        assert_eq!(fields[0].column_vectors[0], expected);
    }

    /// `ARRAY(ARRAY(ARRAY(VARCHAR)))` has three levels and a VARCHAR leaf.
    /// Stripping every trailing paren at once collapsed the nesting, so the
    /// leaf was packed as a number and the thrift client's unpack failed.
    #[test]
    fn array_levels_keep_the_nesting_and_the_leaf_type() {
        let cols =
            |t: &str| -> Vec<i32> { array_level_types(t).into_iter().map(|(c, _)| c).collect() };
        // 21 = ColumnArray, 9 = ColumnVarchar.
        assert_eq!(cols("ARRAY(ARRAY(ARRAY(VARCHAR)))"), vec![21, 21, 9]);
        assert_eq!(cols("ARRAY(INT)"), vec![3]);
        assert_eq!(cols("ARRAY(ARRAY(INT))"), vec![21, 3]);
        assert!(cols("INT").is_empty());
        // The leaf keeps the type text a packer needs for its width.
        let leaf = array_level_types("ARRAY(VECTOR(4,FLOAT))");
        assert_eq!(leaf.last().unwrap().1, "VECTOR(4,FLOAT)");
    }

    /// An array cell is rendered `[1,2]` by the engine but `{1,2}` in the SLT
    /// form. Splitting must respect both bracket kinds: with only braces
    /// tracked, `[[1,2],[3,4]]` split at its inner commas and an
    /// ARRAY(ARRAY(ARRAY(INT))) column decoded into garbage.
    #[test]
    fn array_elements_split_at_the_outer_level_in_either_bracket_kind() {
        assert_eq!(parse_array_elements("{1,2}"), vec!["1", "2"]);
        assert_eq!(parse_array_elements("[1,2]"), vec!["1", "2"]);
        assert_eq!(
            parse_array_elements("[[1,2],[3,4]]"),
            vec!["[1,2]", "[3,4]"]
        );
        assert_eq!(
            parse_array_elements("{{{1,2},{3,4}},{{5,6}}}"),
            vec!["{{1,2},{3,4}}", "{{5,6}}"]
        );
        assert_eq!(parse_array_elements("[[[]]]"), vec!["[[]]"]);
        assert!(parse_array_elements("[]").is_empty());
    }

    /// `RENAME TO` carries a client-supplied name; the text path let the parser
    /// reject one that is not a name. `123` tokenises as a number, so it must
    /// fail rather than become a table called `123`.
    #[test]
    fn rename_target_keeps_the_parser_validation() {
        assert_eq!(rename_target("New_Name").unwrap(), "new_name");
        assert!(rename_target("123").is_err());
        // `999abc` lexes as `999` then `abc`; the parser's `RENAME` branch
        // skips to `TO` and takes one name, so the tail must be rejected.
        assert!(rename_target("999abc").is_err());
        assert!(rename_target("a; DROP TABLE victim;").is_err());
        assert!(rename_target("").is_err());
    }

    /// Building `CreateIndex` as a tree must keep the parser's rejection of an
    /// invalid target — a name with stray characters, or a `;` that would have
    /// started a second statement.
    #[test]
    fn index_target_keeps_the_parser_validation() {
        assert_eq!(index_target("c1").unwrap(), "c1");
        assert_eq!(index_target("lower(c1)").unwrap(), "lower(c1)");
        // The functional-index targets the SDK sends are legal expressions.
        assert!(index_target("sqrt(c1)").is_ok());
        assert!(index_target("substring(c2, 0, 5)").is_ok());
        // An unknown function is syntactically fine; the executor rejects it.
        assert!(index_target("abc(c2)").is_ok());
        assert!(index_target("$#%dfva").is_err());
        assert!(index_target("c1; DROP TABLE victim;").is_err());
        // A key that is not an identifier was skipped by the SQL parser.
        assert_eq!(
            index_params(&[
                ("analyzer".into(), "Chinese".into()),
                ("1bad".into(), "x".into())
            ]),
            vec![("ANALYZER".to_string(), "chinese".to_string())]
        );
    }

    /// A header that never ends must not grow the server's buffer (plan 6.2.1).
    #[tokio::test]
    async fn an_endless_header_is_rejected() {
        let dir = std::env::temp_dir().join(format!("inf_http_431_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::open_async(&dir, Default::default()).await.unwrap();
        let server = crate::http::HttpServer::bind("127.0.0.1:0", Arc::new(engine)).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());
        // The listener is already bound by `bind`, so a connect after the
        // spawn is enough; no sleep to wait for the accept loop.

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Async, like the server's own serve loop on this runtime: a blocking
        // read here would starve the task that has to answer it.
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.writable().await.unwrap();
        sock.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        // 96 KiB of header bytes with no terminator.
        sock.write_all(&vec![b'a'; 96 * 1024]).await.unwrap();
        let mut buf = [0u8; 128];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut buf))
            .await
            .expect("the server answers 431 instead of waiting for the terminator")
            .unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 431"),
            "expected 431, got {head:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handshake_policy() {
        assert_eq!(handshake(CURRENT_VERSION_INDEX, 7).session_id, 7);
        assert_eq!(handshake(CURRENT_VERSION_INDEX, 7).error_code, OK);
        let bad = handshake(1, 7);
        assert_eq!(bad.error_code, VERSION_MISMATCH);
        assert_eq!(bad.session_id, 0);
    }

    #[test]
    fn column_fields_roundtrip() {
        let cols = vec!["id".to_string(), "name".to_string()];
        let rows = vec![
            vec!["1".to_string(), "a".to_string()],
            vec!["2".to_string(), "NULL".to_string()],
        ];
        let fields = rows_to_column_fields(&cols, &rows);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1].bitmasks, vec![true, false]);
        let mut buf = Vec::new();
        write_column_fields(&mut buf, &fields).unwrap();
        let got = read_column_fields(&mut &buf[..]).unwrap();
        assert_eq!(got, fields);
    }

    #[test]
    fn call_reply_byte_roundtrip() {
        let mut buf = Vec::new();
        write_connect_call(&mut buf, 1, CURRENT_VERSION_INDEX).unwrap();
        let (seq, cv) = read_connect_call(&mut &buf[..]).unwrap();
        assert_eq!(seq, 1);
        assert_eq!(cv, CURRENT_VERSION_INDEX);

        let resp = CommonResponse {
            error_code: OK,
            error_msg: "OK".into(),
            session_id: 42,
        };
        let mut rbuf = Vec::new();
        write_connect_reply(&mut rbuf, 1, &resp).unwrap();
        let got = read_connect_reply(&mut &rbuf[..]).unwrap();
        assert_eq!(got, resp);
    }

    /// A wildcard bind must not report success while another process owns the
    /// loopback: macOS allows both to coexist and sends every `127.0.0.1` client
    /// to the *other* socket, so the SDKs (which default to `127.0.0.1`) hang in
    /// `Connect` while the engine looks healthy. This is the dev-box failure the
    /// check exists for.
    #[test]
    fn a_wildcard_bind_refuses_a_loopback_owned_by_someone_else() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = free.local_addr().unwrap().port();
        drop(free);
        let server = Server::bind(&format!("0.0.0.0:{free_port}"))
            .expect("a free loopback is not a conflict");
        assert_eq!(server.local_addr().unwrap(), format!("0.0.0.0:{free_port}"));

        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        let Err(err) = Server::bind(&format!("0.0.0.0:{taken_port}")) else {
            panic!("a wildcard bind over another process's loopback must be refused");
        };
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("127.0.0.1:{taken_port}")) && msg.contains("bound by another"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn tcp_connect_success_and_mismatch() {
        let server = Server::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        let ok = connect(&addr, CURRENT_VERSION_INDEX).await.unwrap();
        assert_eq!(ok.error_code, OK);
        assert!(ok.session_id >= 1);

        let bad = connect(&addr, 1).await.unwrap();
        assert_eq!(bad.error_code, VERSION_MISMATCH);

        let dc = disconnect(&addr, ok.session_id).await.unwrap();
        assert_eq!(dc.error_code, OK);
        assert_eq!(dc.session_id, ok.session_id);
    }

    /// The peer manager owns the node `SHOW CURRENT NODE` reports: register,
    /// heartbeat and change-role all go through the manager `Server` holds, and
    /// every mutation is visible either on the wire or in the registry.
    #[tokio::test]
    async fn show_current_node_reflects_the_peer_manager() {
        use crate::peer::{NodeRole, NodeStatus};

        let server = Server::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let peer = server.peer();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        let node = show_current_node(&addr, 1).await.unwrap();
        assert_eq!(node.error_code, OK);
        assert_eq!(node.node_role, "leader");
        assert_eq!(node.server_status, "alive");

        // Register a follower; the local node stays the leader and the
        // registry records the new peer.
        peer.set_now_secs(100);
        peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 10)
            .unwrap();
        assert_eq!(
            peer.node_state(),
            ("leader".to_string(), "alive".to_string())
        );
        let nodes = peer.list_nodes();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1].node_name(), "follower0");
        assert_eq!(nodes[1].node_status(), NodeStatus::Alive);

        // A heartbeat advances the follower's replicated timestamp while the
        // leader keeps answering `SHOW CURRENT NODE` from its own `NodeInfo`.
        peer.set_now_secs(101);
        peer.heartbeat_peer("follower0", "127.0.0.2", 23818, 20)
            .unwrap();
        let follower = peer
            .list_nodes()
            .into_iter()
            .find(|node| node.node_name() == "follower0")
            .unwrap();
        assert_eq!(follower.txn_ts(), 20);
        assert_eq!(follower.heartbeat_count(), 1);
        let node = show_current_node(&addr, 1).await.unwrap();
        assert_eq!(node.node_role, "leader");
        assert_eq!(node.server_status, "alive");

        // The role transition reaches the client through the same NodeInfo.
        peer.change_role(NodeRole::Admin).unwrap();
        let node = show_current_node(&addr, 1).await.unwrap();
        assert_eq!(node.node_role, "admin");
        assert_eq!(node.server_status, "alive");
        assert_eq!(
            peer.events(),
            vec![
                "register@follower0, 127.0.0.2:23818, follower".to_string(),
                "heartbeat@follower0, 20".to_string(),
                "change-role@admin".to_string(),
            ]
        );
    }

    /// The registry history is a real `RingBufferIterator`: it records the
    /// register / heartbeat / terminate sequence, keeps only the newest 64
    /// records and captures leader-side timeouts.
    #[test]
    fn peer_registry_records_register_heartbeat_and_terminate_events() {
        use crate::peer::{NodeRole, PEER_EVENT_CAPACITY};

        let server = Server::bind("127.0.0.1:0").unwrap();
        let peer = server.peer();
        peer.set_now_secs(100);

        peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 10)
            .unwrap();
        peer.register_peer("learner0", NodeRole::Learner, "127.0.0.3", 23819, 11)
            .unwrap();
        peer.heartbeat_peer("follower0", "127.0.0.2", 23818, 12)
            .unwrap();
        let follower = peer
            .list_nodes()
            .into_iter()
            .find(|node| node.node_name() == "follower0")
            .unwrap();
        assert_eq!(follower.txn_ts(), 12);
        assert_eq!(follower.heartbeat_count(), 1);

        // A duplicate registration is rejected and leaves the log untouched.
        assert!(peer
            .register_peer("learner0", NodeRole::Learner, "127.0.0.9", 23820, 13)
            .is_err());

        peer.terminate_peer("follower0").unwrap();
        assert!(peer
            .list_nodes()
            .iter()
            .all(|node| node.node_name() != "follower0"));
        assert_eq!(
            peer.events(),
            vec![
                "register@follower0, 127.0.0.2:23818, follower".to_string(),
                "register@learner0, 127.0.0.3:23819, learner".to_string(),
                "heartbeat@follower0, 12".to_string(),
                "terminate@follower0".to_string(),
            ]
        );

        // The ring keeps the newest 64 events. Re-register the peer, then push
        // enough heartbeats to wrap the buffer several times over.
        peer.set_now_secs(100);
        peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 0)
            .unwrap();
        for txn in 0..80 {
            peer.heartbeat_peer("follower0", "127.0.0.2", 23818, txn)
                .unwrap();
        }
        let events = peer.events();
        assert_eq!(events.len(), PEER_EVENT_CAPACITY);
        // 4 earlier records + re-register + 80 heartbeats = 85; the oldest 21
        // are overwritten, so the history starts at heartbeat #16.
        assert_eq!(events.first().unwrap(), "heartbeat@follower0, 16");
        assert_eq!(events.last().unwrap(), "heartbeat@follower0, 79");

        // Four silent seconds mark both silent peers timed out and record it.
        peer.set_now_secs(1000);
        assert_eq!(
            peer.check_heartbeat().unwrap(),
            vec!["follower0".to_string(), "learner0".to_string()]
        );
        assert_eq!(peer.events().last().unwrap(), "timeout@learner0");

        // The client terminates last: after this the task queue is closed.
        peer.shutdown();
        assert_eq!(peer.events().last().unwrap(), "terminate@leader");
    }

    #[test]
    fn tcp_create_table_round_trip_with_engine() {
        with_server_stack(tcp_create_table_round_trip_with_engine_async);
    }

    async fn tcp_create_table_round_trip_with_engine_async() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let server = Server::bind_with_engine("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        // A real session: the server rejects an id it never handed out
        // (`SessionNotFound`), so the test connects first like any client.
        let session_id = connect(&addr, CURRENT_VERSION_INDEX)
            .await
            .unwrap()
            .session_id;
        assert!(session_id > 0);
        let req = CreateTableReq {
            db_name: "default_db".into(),
            table_name: "t".into(),
            columns: vec![ColumnDefWire {
                id: 0,
                name: "id".into(),
                default: None,
                not_null: false,
                // `LogicType::Integer`; `HugeInt` (5) is one of the types the
                // reference's column whitelist rejects.
                logic_type: 3,
                physical: PhysicalWire::None,
                comment: String::new(),
            }],
            session_id,
            conflict: 1,
        };
        assert_eq!(create_table(&addr, &req).await.unwrap().error_code, OK);
        // creating the same table again must fail: the engine kept the state
        assert_ne!(create_table(&addr, &req).await.unwrap().error_code, OK);

        // The reference refuses `HugeInt` at DDL time; the RPC reports its
        // `NOT_SUPPORTED` code instead of quietly creating a `VARCHAR`.
        let mut huge = req.clone();
        huge.table_name = "h".into();
        huge.columns[0].logic_type = 5;
        assert_eq!(create_table(&addr, &huge).await.unwrap().error_code, 3032);
    }

    /// Regression: every `read_*_args` must consume the *enclosing*
    /// `<Method>_args` struct's `stop`. Leaving it behind desynchronizes the
    /// stream (the next message starts one byte late) — which reset the
    /// connection and made the SDK silently reconnect before every later RPC.
    #[test]
    fn args_readers_consume_the_enclosing_struct() {
        fn frame(
            method: &str,
            body: impl FnOnce(&mut TBinaryOutputProtocol<&mut Vec<u8>>),
        ) -> Vec<u8> {
            // `<Method>_args { 1: request{ body } }`
            let mut buf = Vec::new();
            let mut o = TBinaryOutputProtocol::new(&mut buf, true);
            o.write_struct_begin(&TStructIdentifier::new(format!("{method}_args")))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            body(&mut o);
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
            buf
        }
        fn check(buf: &[u8], read: impl FnOnce(&mut TBinaryInputProtocol<&mut &[u8]>)) {
            let mut rd = buf;
            {
                let mut ip = TBinaryInputProtocol::new(&mut rd, true);
                read(&mut ip);
            }
            assert!(rd.is_empty(), "reader left {} trailing byte(s)", rd.len());
        }

        // ListDatabase { session_id: i64 }
        let buf = frame("ListDatabase", |o| {
            o.write_struct_begin(&TStructIdentifier::new("ListDatabaseRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .unwrap();
            o.write_i64(7).unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        });
        check(&buf, |ip| {
            assert_eq!(read_list_database_args(ip).unwrap(), 7);
        });

        // Delete { db, table, session_id }
        let buf = frame("Delete", |o| {
            o.write_struct_begin(&TStructIdentifier::new("DeleteRequest"))
                .unwrap();
            for (id, name) in [(1i16, "db_name"), (2, "table_name")] {
                o.write_field_begin(&TFieldIdentifier::new(name, TType::String, id))
                    .unwrap();
                o.write_string("x").unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 4i16))
                .unwrap();
            o.write_i64(9).unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        });
        check(&buf, |ip| {
            let r = read_delete_args(ip).unwrap();
            assert_eq!((r.db_name.as_str(), r.session_id), ("x", 9));
        });

        // ShowTable { db, table, session_id }
        let buf = frame("ShowTable", |o| {
            o.write_struct_begin(&TStructIdentifier::new("ShowTableRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 1i16))
                .unwrap();
            o.write_string("d").unwrap();
            o.write_field_end().unwrap();
            o.write_field_begin(&TFieldIdentifier::new("table_name", TType::String, 2i16))
                .unwrap();
            o.write_string("t").unwrap();
            o.write_field_end().unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 3i16))
                .unwrap();
            o.write_i64(11).unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        });
        check(&buf, |ip| {
            let (db, table, sid) = read_show_table_args(ip).unwrap();
            assert_eq!((db.as_str(), table.as_str(), sid), ("d", "t", 11));
        });

        // `<Method>_args` with string fields (used by DropTable/CreateIndex/…)
        let buf = frame("DropTable", |o| {
            o.write_struct_begin(&TStructIdentifier::new("DropTableRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 1i16))
                .unwrap();
            o.write_string("d").unwrap();
            o.write_field_end().unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 3i16))
                .unwrap();
            o.write_i64(13).unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        });
        check(&buf, |ip| {
            let (sid, strs) = read_string_request(ip).unwrap();
            assert_eq!((sid, strs.get(&1).map(String::as_str)), (13, Some("d")));
        });
    }

    #[test]
    fn embedding_value_packs_raw_bytes_without_text() {
        let cols = vec!["e".to_string()];
        let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
        let row_bytes: Vec<u8> = [1.0f32, 2.0, 3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut expected = row_bytes.clone();
        expected.resize(row_bytes.len() * 2, 0);
        let rows = vec![
            vec![Value::Embedding {
                dimension: 3,
                element_type: 6,
                bytes: row_bytes,
            }],
            vec![Value::Null],
        ];

        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].column_vectors[0], expected);
        assert_eq!(fields[0].bitmasks, vec![true, false]);

        // The columnar writer packs the same bytes straight from the buffer.
        let batch = Batch::from_rows(rows);
        assert!(matches!(batch.data[0], ColumnData::Embedding { .. }));
        assert!(batch_is_directly_packable(&cols, &types, &batch));
        let resp = select_response_from_batch(&cols, &types, &batch);
        assert_eq!(resp.column_fields[0].column_type, 10);
        assert_eq!(resp.column_fields[0].column_vectors[0], expected);
        assert_eq!(resp.column_fields[0].bitmasks, vec![true, false]);
    }

    #[test]
    fn unsupported_embedding_values_are_marked_null() {
        let cols = vec!["e".to_string()];
        let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
        let expected: Vec<u8> = [1.0f32, 2.0, 3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let rows = vec![
            vec![Value::Str("[1,2,3]".into())],
            vec![Value::Int(7)],
            vec![Value::Embedding {
                dimension: 3,
                element_type: 4,
                bytes: vec![9u8; 12],
            }],
            vec![Value::Embedding {
                dimension: 3,
                element_type: 6,
                bytes: expected.clone(),
            }],
            vec![Value::Null],
        ];
        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].bitmasks, vec![false, false, false, true, false]);
        let mut want = vec![0u8; 36];
        want.extend_from_slice(&expected);
        want.extend_from_slice(&[0u8; 12]);
        assert_eq!(fields[0].column_vectors[0], want);
    }

    /// `UNNEST` over `ARRAY(EMBEDDING(...))` returns packed embedding bytes
    /// through the Thrift `Select` entry point.
    #[tokio::test]
    async fn unnest_array_of_embeddings_packs_raw_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE uenn (id INT, c ARRAY(EMBEDDING(FLOAT, 2)));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO uenn VALUES (1, [[1.0, 2.0], [3.0, 4.0]]);")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
            o.write_struct_begin(&TStructIdentifier::new("Select_args"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .unwrap();
            o.write_i64(1).unwrap();
            o.write_field_end().unwrap();
            for (id, value) in [(2i16, "default_db"), (3, "uenn")] {
                o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                    .unwrap();
                o.write_string(value).unwrap();
                o.write_field_end().unwrap();
            }
            // select_list = [ ParsedExpr(FunctionExpr("unnest", [column("c")])) ]
            o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("function_expr", TType::Struct, 3i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("FunctionExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("function_name", TType::String, 1i16))
                .unwrap();
            o.write_string("unnest").unwrap();
            o.write_field_end().unwrap();
            o.write_field_begin(&TFieldIdentifier::new("arguments", TType::List, 2i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                .unwrap();
            o.write_string("c").unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
        }
        let response = dispatch_query("Select", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Select(response) = response else {
            panic!("expected a select response");
        };
        assert_eq!(response.error_code, 0, "{}", response.error_msg);
        let fields = &response.column_fields;
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].column_type, 10);
        let mut want: Vec<u8> = Vec::new();
        for v in [[1.0f32, 2.0], [3.0, 4.0]] {
            for x in v {
                want.extend_from_slice(&x.to_le_bytes());
            }
        }
        assert_eq!(fields[0].column_vectors[0], want);
        assert!(
            fields[0].bitmasks.is_empty() || fields[0].bitmasks == vec![true, true],
            "embedding cells must not be marked NULL: {:?}",
            fields[0].bitmasks
        );
    }

    /// A scalar wire code never packs an embedding buffer; cells become NULL.
    #[test]
    fn scalar_wire_code_rejects_embedding_buffer() {
        let cols = vec!["id".to_string()];
        let types = vec!["INT".to_string()];
        let emb = Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
        };
        let rows = vec![vec![emb]];
        let batch = Batch::from_rows(rows.clone());
        assert!(!batch_is_directly_packable(&cols, &types, &batch));
        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_type, 3);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; 4]);
        assert_eq!(fields[0].bitmasks, vec![false]);
    }

    fn select_args_bytes(table: &str, items: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
            o.write_struct_begin(&TStructIdentifier::new("Select_args"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .unwrap();
            o.write_i64(1).unwrap();
            o.write_field_end().unwrap();
            for (id, value) in [(2i16, "default_db"), (3, table)] {
                o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                    .unwrap();
                o.write_string(value).unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, items.len() as i32))
                .unwrap();
            for (col, alias) in items {
                o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                    .unwrap();
                o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
                    .unwrap();
                o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
                    .unwrap();
                o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
                    .unwrap();
                o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                    .unwrap();
                o.write_string(col).unwrap();
                o.write_list_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
                o.write_field_end().unwrap();
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
                o.write_field_end().unwrap();
                if let Some(alias) = alias {
                    o.write_field_begin(&TFieldIdentifier::new("alias_name", TType::String, 2i16))
                        .unwrap();
                    o.write_string(alias).unwrap();
                    o.write_field_end().unwrap();
                }
                o.write_field_stop().unwrap();
                o.write_struct_end().unwrap();
            }
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
        }
        bytes
    }

    /// `SELECT id AS e` (scalar buffer under an embedding alias) packs as NULL.
    #[tokio::test]
    async fn scalar_projection_as_embedding_alias_stays_null() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE ta (id INT, e EMBEDDING(FLOAT, 2));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO ta VALUES (1, [1.0, 2.0]);")
            .await
            .unwrap();
        let bytes = select_args_bytes("ta", &[("id", Some("e"))]);
        let response = dispatch_query("Select", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Select(response) = response else {
            panic!("expected a select response");
        };
        assert_eq!(response.error_code, 0, "{}", response.error_msg);
        let fields = &response.column_fields;
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; 8]);
        assert_eq!(fields[0].bitmasks, vec![false]);
    }

    /// An untyped embedding projection next to a fallback column keeps its
    /// embedding bytes.
    #[tokio::test]
    async fn mixed_fallback_keeps_untyped_embedding_column() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE tm (id INT, e EMBEDDING(FLOAT, 2), a ARRAY(INT));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO tm VALUES (1, [1.0, 2.0], [3, 4]);")
            .await
            .unwrap();
        let bytes = select_args_bytes("tm", &[("e", Some("x")), ("a", None)]);
        let response = dispatch_query("Select", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Select(response) = response else {
            panic!("expected a select response");
        };
        assert_eq!(response.error_code, 0, "{}", response.error_msg);
        let fields = &response.column_fields;
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].column_type, 10);
        let want: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(fields[0].column_vectors[0], want);
        assert_eq!(response.column_defs[0].logic_type, LOGIC_EMBEDDING);
        assert_eq!(fields[1].column_type, 21);
    }

    /// An untyped embedding projection keeps its embedding encoding.
    #[test]
    fn untyped_embedding_projection_stays_embedding_on_the_value_fallback() {
        let cols = vec!["x".to_string()];
        let types = vec![String::new()];
        let bytes: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let rows = vec![vec![Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes: bytes.clone(),
        }]];
        let resp = select_response_from_typed(&cols, &types, &rows);
        assert_eq!(resp.column_fields[0].column_type, 10);
        assert_eq!(resp.column_fields[0].column_vectors[0], bytes);
        assert_eq!(resp.column_defs[0].logic_type, LOGIC_EMBEDDING);
    }

    /// `SELECT e AS id` (alias shadowing the table's `id` column) through the
    /// Thrift `Select` entry point answers NULL cells, not misaligned bytes.
    #[tokio::test]
    async fn select_embedding_as_scalar_alias_marks_nulls() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE t (id INT, e EMBEDDING(FLOAT, 2));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO t VALUES (1, [1.0, 2.0]);")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
            o.write_struct_begin(&TStructIdentifier::new("Select_args"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .unwrap();
            o.write_i64(1).unwrap();
            o.write_field_end().unwrap();
            for (id, value) in [(2i16, "default_db"), (3, "t")] {
                o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                    .unwrap();
                o.write_string(value).unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                .unwrap();
            o.write_string("e").unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            // `AS id`
            o.write_field_begin(&TFieldIdentifier::new("alias_name", TType::String, 2i16))
                .unwrap();
            o.write_string("id").unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
        }
        let response = dispatch_query("Select", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Select(response) = response else {
            panic!("expected a select response");
        };
        assert_eq!(response.error_code, 0, "{}", response.error_msg);
        let fields = &response.column_fields;
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].column_type, 3);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; 4]);
        assert_eq!(fields[0].bitmasks, vec![false]);
    }

    /// A mismatched embedding dimension is neither padded nor truncated into
    /// another vector: the Value fallback marks the cell NULL instead.
    #[test]
    fn mismatched_embedding_batch_uses_the_value_fallback() {
        let cols = vec!["e".to_string()];
        // Declared dim 3, cell dim 2: used to be padded to [1,2,0].
        let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
        let batch = Batch::from_rows(vec![vec![Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
        }]]);
        assert!(!batch_is_directly_packable(&cols, &types, &batch));
        let rows = batch.rows();
        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; 12]);
        assert_eq!(fields[0].bitmasks, vec![false]);
        // Declared dim 2, cell dim 3: used to be truncated to 8 bytes.
        let types = vec!["EMBEDDING(FLOAT,2)".to_string()];
        let batch = Batch::from_rows(vec![vec![Value::Embedding {
            dimension: 3,
            element_type: 6,
            bytes: [1.0f32, 2.0, 3.0]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
        }]]);
        assert!(!batch_is_directly_packable(&cols, &types, &batch));
        let rows = batch.rows();
        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; 8]);
        assert_eq!(fields[0].bitmasks, vec![false]);
        // A matching cell keeps its raw bytes.
        let types = vec!["EMBEDDING(FLOAT,2)".to_string()];
        let bytes: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let rows = vec![vec![Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes: bytes.clone(),
        }]];
        let fields = rows_to_column_fields_typed(&cols, &types, &rows);
        assert_eq!(fields[0].column_vectors[0], bytes);
        assert!(fields[0].bitmasks.is_empty() || fields[0].bitmasks == vec![true]);
    }

    /// `SELECT e2 AS e3` / `e3 AS e2` (embedding aliases of other dimensions)
    /// through the Thrift `Select` entry point answer NULL cells.
    #[tokio::test]
    async fn select_embedding_alias_with_other_dimension_marks_nulls() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE td (id INT, e2 EMBEDDING(FLOAT,2), e3 EMBEDDING(FLOAT,3));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO td VALUES (1, [1.0, 2.0], [4.0, 5.0, 6.0]);")
            .await
            .unwrap();
        for (col, alias, row_bytes) in [("e2", "e3", 12), ("e3", "e2", 8)] {
            let bytes = select_args_bytes("td", &[(col, Some(alias))]);
            let response = dispatch_query("Select", &bytes, Some(engine.clone()))
                .await
                .unwrap();
            let ArmResponse::Select(response) = response else {
                panic!("expected a select response");
            };
            assert_eq!(response.error_code, 0, "{}", response.error_msg);
            let fields = &response.column_fields;
            assert_eq!(fields[0].column_type, 10);
            assert_eq!(fields[0].column_vectors[0], vec![0u8; row_bytes]);
            assert_eq!(fields[0].bitmasks, vec![false]);
        }
    }

    /// Date/Time/Datetime/Json columns are packed the way the SDK's
    /// `parse_*_bytes` expects, and announced with the matching `LogicType`.
    #[test]
    fn non_scalar_column_packing() {
        let cols: Vec<String> = ["d", "tm", "dt", "j"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let types: Vec<String> = ["Date", "Time", "Datetime", "Json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let rows = vec![vec![
            "2024-01-22".to_string(),
            "00:03:55".to_string(),
            "2024-01-22 00:03:55".to_string(),
            "{\"a\":1}".to_string(),
        ]];

        let fields = rows_to_column_fields_typed(&cols, &types, &text_cells(rows.clone()));
        // ColumnDate: i32 days since the epoch (2024-01-22 -> 19744).
        assert_eq!(fields[0].column_type, 16);
        assert_eq!(
            i32::from_le_bytes(fields[0].column_vectors[0][..4].try_into().unwrap()),
            19744
        );
        // ColumnTime: i32 seconds of day (00:03:55 -> 235).
        assert_eq!(fields[1].column_type, 17);
        assert_eq!(
            i32::from_le_bytes(fields[1].column_vectors[0][..4].try_into().unwrap()),
            235
        );
        // ColumnDateTime: (epoch days, seconds of day).
        assert_eq!(fields[2].column_type, 18);
        let dt = &fields[2].column_vectors[0];
        assert_eq!(i32::from_le_bytes(dt[..4].try_into().unwrap()), 19744);
        assert_eq!(i32::from_le_bytes(dt[4..8].try_into().unwrap()), 235);
        // ColumnJson: same length-prefixed UTF-8 framing as varchar.
        assert_eq!(fields[3].column_type, 22);
        let j = &fields[3].column_vectors[0];
        assert_eq!(
            u32::from_le_bytes(j[..4].try_into().unwrap()) as usize,
            "{\"a\":1}".len()
        );
        assert_eq!(&j[4..], b"{\"a\":1}");

        // ... and the announced LogicType is the matching one.
        let resp = select_response_from_typed(&cols, &types, &text_cells(rows.clone()));
        let logic: Vec<i32> = resp.column_defs.iter().map(|c| c.logic_type).collect();
        assert_eq!(logic, vec![17, 18, 19, 23]); // Date, Time, DateTime, Json
        assert!(resp
            .column_defs
            .iter()
            .all(|c| c.physical == PhysicalWire::None));

        // Sparse: `u32 nnz` + i8 indices (bound 100) + f32 values.
        let scols = vec!["v".to_string()];
        let stypes = vec!["SPARSE(FLOAT,100)".to_string()];
        let srows = vec![vec!["[0:1.5,3:2.5]".to_string()]];
        let sf = rows_to_column_fields_typed(&scols, &stypes, &text_cells(srows.clone()));
        assert_eq!(sf[0].column_type, 13); // ColumnSparse
        let b = &sf[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // nnz
        assert_eq!(&b[4..6], &[0u8, 3u8]); // indices as i8
        assert_eq!(f32::from_le_bytes(b[6..10].try_into().unwrap()), 1.5);
        assert_eq!(f32::from_le_bytes(b[10..14].try_into().unwrap()), 2.5);
        let sresp = select_response_from_typed(&scols, &stypes, &text_cells(srows.clone()));
        assert_eq!(sresp.column_defs[0].logic_type, 15); // Sparse
        assert_eq!(
            sresp.column_defs[0].physical,
            PhysicalWire::Sparse {
                dimension: 100,
                element_type: 6, // Float32
                index_type: 2,   // Int8
            }
        );

        // An empty sparse vector still emits an `nnz = 0` prefix.
        let erows = vec![vec!["(empty)".to_string()]];
        let ef = rows_to_column_fields_typed(&scols, &stypes, &text_cells(erows.clone()));
        assert_eq!(ef[0].column_vectors[0], vec![0, 0, 0, 0]);

        // Tensor: u32 byte-length + dim*rows little-endian elements per row.
        let tcols = vec!["t".to_string()];
        let ttypes = vec!["TENSOR(FLOAT,3)".to_string()];
        let trows = vec![vec!["[[1,2,3],[4,5,6]]".to_string()]];
        let tf = rows_to_column_fields_typed(&tcols, &ttypes, &text_cells(trows.clone()));
        assert_eq!(tf[0].column_type, 11); // ColumnTensor
        let b = &tf[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 24); // 2*3*4 bytes
        let vals: Vec<f32> = (0..6)
            .map(|i| f32::from_le_bytes(b[4 + i * 4..8 + i * 4].try_into().unwrap()))
            .collect();
        assert_eq!(vals, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        let tresp = select_response_from_typed(&tcols, &ttypes, &text_cells(trows.clone()));
        assert_eq!(tresp.column_defs[0].logic_type, 13); // Tensor
        assert_eq!(
            tresp.column_defs[0].physical,
            PhysicalWire::Embedding {
                dimension: 3,
                element_type: 6, // Float32
            }
        );

        // TensorArray: u32 tensor_n, then each tensor length-prefixed.
        let acols = vec!["a".to_string()];
        let atypes = vec!["TENSORARRAY(FLOAT,3)".to_string()];
        let arows = vec![vec!["[[[1,2,3],[5,7,8]],[[9,9,9]]]".to_string()]];
        let af = rows_to_column_fields_typed(&acols, &atypes, &text_cells(arows.clone()));
        assert_eq!(af[0].column_type, 12); // ColumnTensorArray
        let b = &af[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // tensor_n
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 24); // first tensor
        let second = 8 + 24;
        assert_eq!(
            u32::from_le_bytes(b[second..second + 4].try_into().unwrap()),
            12
        );
        let aresp = select_response_from_typed(&acols, &atypes, &text_cells(arows.clone()));
        assert_eq!(aresp.column_defs[0].logic_type, 14); // TensorArray

        // Array: u32 element count + each element packed for its ColumnType.
        let rcols = vec!["r".to_string()];
        let rtypes = vec!["ARRAY(INT)".to_string()];
        let rrows = vec![vec!["{1,2,3}".to_string()]];
        let rf = rows_to_column_fields_typed(&rcols, &rtypes, &text_cells(rrows.clone()));
        assert_eq!(rf[0].column_type, 21); // ColumnArray
        let b = &rf[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(b[4..8].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(b[8..12].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(b[12..16].try_into().unwrap()), 3);
        let rresp = select_response_from_typed(&rcols, &rtypes, &text_cells(rrows.clone()));
        assert_eq!(rresp.column_defs[0].logic_type, 22); // Array
        assert_eq!(
            rresp.column_defs[0].physical,
            PhysicalWire::Array {
                element_logic_type: 3,                      // Integer
                element: Box::new(PhysicalWire::Scalar(3)), // ColumnInt32
            }
        );

        // Varchar arrays are length-prefixed per element.
        let vcols = vec!["s".to_string()];
        let vtypes = vec!["ARRAY(VARCHAR)".to_string()];
        let vrows = vec![vec!["{ab,cd}".to_string()]];
        let vf = rows_to_column_fields_typed(&vcols, &vtypes, &text_cells(vrows.clone()));
        let b = &vf[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2); // "ab"
        assert_eq!(&b[8..10], b"ab");

        // Nested arrays recurse: `{{1,2},{3}}` -> count 2, then each sub-array.
        let ncols = vec!["n".to_string()];
        let ntypes = vec!["ARRAY(ARRAY(INT))".to_string()];
        let nrows = vec![vec!["{{1,2},{3}}".to_string()]];
        let nf = rows_to_column_fields_typed(&ncols, &ntypes, &text_cells(nrows.clone()));
        let b = &nf[0].column_vectors[0];
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // outer
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2); // inner #1
        assert_eq!(i32::from_le_bytes(b[8..12].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(b[12..16].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 1); // inner #2
        assert_eq!(i32::from_le_bytes(b[20..24].try_into().unwrap()), 3);
        let nresp = select_response_from_typed(&ncols, &ntypes, &text_cells(nrows.clone()));
        assert_eq!(nresp.column_defs[0].logic_type, 22); // Array
        assert_eq!(
            nresp.column_defs[0].physical,
            PhysicalWire::Array {
                element_logic_type: 22, // Array
                element: Box::new(PhysicalWire::Array {
                    element_logic_type: 3, // Integer
                    // SDKs need a physical descriptor even for scalar elements.
                    element: Box::new(PhysicalWire::Scalar(3)),
                }),
            }
        );
    }

    // -------- `SHOW SEGMENTS` / `SHOW BLOCKS` over the wire --------

    /// Decodes one `ColumnField` inside a `SelectResponse` into its values.
    fn read_column_field<R: Read>(
        ip: &mut TBinaryInputProtocol<R>,
    ) -> Result<(String, Vec<String>)> {
        let (mut column_type, mut name) = (0i32, String::new());
        let mut chunk: Vec<u8> = Vec::new();
        ip.read_struct_begin().map_err(tw)?;
        loop {
            let f = ip.read_field_begin().map_err(tw)?;
            if f.field_type == TType::Stop {
                break;
            }
            match f.id {
                Some(1) if f.field_type == TType::I32 => {
                    column_type = ip.read_i32().map_err(tw)?;
                }
                Some(2) if f.field_type == TType::List => {
                    let list = ip.read_list_begin().map_err(tw)?;
                    if list.size > 0 {
                        let first = ip.read_bytes().map_err(tw)?;
                        chunk = first;
                        for _ in 1..list.size {
                            let _ = ip.read_bytes().map_err(tw)?;
                        }
                    }
                }
                Some(3) if f.field_type == TType::String => {
                    name = ip.read_string().map_err(tw)?;
                }
                _ => ip.skip(f.field_type).map_err(tw)?,
            }
            ip.read_field_end().map_err(tw)?;
        }
        ip.read_struct_end().map_err(tw)?;
        Ok((name, decode_column(column_type, &chunk)))
    }

    /// Unpacks the column chunk for the two types `SHOW SEGMENTS`/`SHOW BLOCKS`
    /// declare (BigInt, Varchar).
    fn decode_column(column_type: i32, chunk: &[u8]) -> Vec<String> {
        match column_type {
            4 => chunk
                .as_chunks::<8>()
                .0
                .iter()
                .map(|b| i64::from_le_bytes(*b).to_string())
                .collect(),
            9 => {
                let mut out = Vec::new();
                let mut i = 0usize;
                while i + 4 <= chunk.len() {
                    let n = u32::from_le_bytes(chunk[i..i + 4].try_into().unwrap()) as usize;
                    i += 4;
                    if i + n > chunk.len() {
                        break;
                    }
                    out.push(String::from_utf8_lossy(&chunk[i..i + n]).into_owned());
                    i += n;
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Reads a `<Method>_result` REPLY and returns the `SelectResponse`'s
    /// column fields as `(name, values)`.
    fn read_show_reply<R: Read>(r: &mut R, method: &str) -> Result<Vec<(String, Vec<String>)>> {
        let mut ip = TBinaryInputProtocol::new(r, true);
        let msg = ip.read_message_begin().map_err(tw)?;
        assert_eq!(msg.name, method);
        ip.read_struct_begin().map_err(tw)?;
        let mut out = Vec::new();
        loop {
            let f = ip.read_field_begin().map_err(tw)?;
            if f.field_type == TType::Stop {
                break;
            }
            if f.id == Some(0) && f.field_type == TType::Struct {
                ip.read_struct_begin().map_err(tw)?;
                loop {
                    let g = ip.read_field_begin().map_err(tw)?;
                    if g.field_type == TType::Stop {
                        break;
                    }
                    if g.id == Some(4) && g.field_type == TType::List {
                        let list = ip.read_list_begin().map_err(tw)?;
                        for _ in 0..list.size {
                            out.push(read_column_field(&mut ip)?);
                        }
                    } else {
                        ip.skip(g.field_type).map_err(tw)?;
                    }
                    ip.read_field_end().map_err(tw)?;
                }
                ip.read_struct_end().map_err(tw)?;
            } else {
                ip.skip(f.field_type).map_err(tw)?;
            }
            ip.read_field_end().map_err(tw)?;
        }
        ip.read_struct_end().map_err(tw)?;
        Ok(out)
    }

    /// Writes a `Show*Request { session_id, db_name, table_name, segment_id? }`
    /// CALL and returns the decoded reply.
    async fn show_call(
        addr: &str,
        method: &str,
        table: &str,
        segment: Option<i64>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        // A real session: the server rejects an id it never handed out.
        let session_id = connect(addr, CURRENT_VERSION_INDEX).await?.session_id;
        let (addr, method, table) = (addr.to_string(), method.to_string(), table.to_string());
        // The exchange is synchronous - the thrift reply has no length prefix,
        // so it is read up to the message's own end - hence the blocking pool.
        executor::scheduler()
            .spawn_blocking(move || show_call_blocking(&addr, &method, &table, session_id, segment))
            .await
    }

    fn show_call_blocking(
        addr: &str,
        method: &str,
        table: &str,
        session_id: i64,
        segment: Option<i64>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        let mut buf = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut buf, true);
            o.write_message_begin(&TMessageIdentifier::new(method, TMessageType::Call, 7))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new(format!("{method}_args")))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new(format!("{method}Request")))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .map_err(tw)?;
            o.write_i64(session_id).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 2i16))
                .map_err(tw)?;
            o.write_string("default_db").map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("table_name", TType::String, 3i16))
                .map_err(tw)?;
            o.write_string(table).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            if let Some(segment) = segment {
                o.write_field_begin(&TFieldIdentifier::new("segment_id", TType::I64, 4i16))
                    .map_err(tw)?;
                o.write_i64(segment).map_err(tw)?;
                o.write_field_end().map_err(tw)?;
            }
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.flush().map_err(tw)?;
        }
        stream.write_all(&buf).map_err(io)?;
        read_show_reply(&mut stream, method)
    }

    /// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
    /// (`physical_show_segments_impl.cpp`, `physical_show_blocks_impl.cpp`):
    /// one row per live segment with its row count, and one row per block of
    /// that segment with the block's row count — not `rows / 8192`.
    /// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
    /// A session id the server never handed out is `SessionNotFound` (3034),
    /// and `Disconnect` really removes one - the reference keeps sessions in a
    /// static map keyed by id, so a stale id must stop working.
    #[tokio::test]
    async fn an_unknown_session_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let server = Server::bind_with_engine("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        // `ListDatabase` is a business RPC: it takes the session id and its
        // reply carries `error_code`, so a rejected session is observable here
        // (unlike `Disconnect`, which is idempotent by design).
        let call_with = async |session_id: i64| -> Result<(i64, String)> {
            // The exchange is synchronous (a thrift reply is read to the
            // message's own end), so it runs on the blocking pool.
            let addr = addr.clone();
            executor::scheduler()
                .spawn_blocking(move || list_database_call(&addr, session_id))
                .await
        };
        #[allow(clippy::items_after_statements)]
        fn list_database_call(addr: &str, session_id: i64) -> Result<(i64, String)> {
            use std::io::Write;
            let mut stream = std::net::TcpStream::connect(addr).map_err(io)?;
            let mut buf = Vec::new();
            {
                let mut o = TBinaryOutputProtocol::new(&mut buf, true);
                o.write_message_begin(&TMessageIdentifier::new(
                    "ListDatabase",
                    TMessageType::Call,
                    9,
                ))
                .map_err(tw)?;
                o.write_struct_begin(&TStructIdentifier::new("ListDatabase_args"))
                    .map_err(tw)?;
                o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                    .map_err(tw)?;
                o.write_struct_begin(&TStructIdentifier::new("ListDatabaseRequest"))
                    .map_err(tw)?;
                o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                    .map_err(tw)?;
                o.write_i64(session_id).map_err(tw)?;
                o.write_field_end().map_err(tw)?;
                o.write_field_stop().map_err(tw)?;
                o.write_struct_end().map_err(tw)?;
                o.write_field_end().map_err(tw)?;
                o.write_field_stop().map_err(tw)?;
                o.write_struct_end().map_err(tw)?;
            }
            stream.write_all(&buf).map_err(io)?;
            let mut i = TBinaryInputProtocol::new(&mut stream, true);
            i.read_message_begin().map_err(tw)?;
            i.read_struct_begin().map_err(tw)?; // ListDatabase_result
            let success = i.read_field_begin().map_err(tw)?;
            if success.field_type != TType::Struct {
                return Err(Error::Invalid("expected success struct".into()));
            }
            i.read_struct_begin().map_err(tw)?; // ListDatabaseResponse
            let (mut code, mut msg) = (0i64, String::new());
            loop {
                let f = i.read_field_begin().map_err(tw)?;
                if f.field_type == TType::Stop {
                    break;
                }
                match f.id {
                    Some(1) => code = i.read_i64().map_err(tw)?,
                    Some(2) => msg = i.read_string().map_err(tw)?,
                    _ => i.skip(f.field_type).map_err(tw)?,
                }
                i.read_field_end().map_err(tw)?;
            }
            Ok((code, msg))
        }

        // An id nobody opened.
        let (code, msg) = call_with(999_999).await.unwrap();
        assert_eq!(code, 3034);
        assert!(msg.contains("isn't found"), "{msg}");

        // A session that exists answers ...
        let session_id = connect(&addr, CURRENT_VERSION_INDEX)
            .await
            .unwrap()
            .session_id;
        assert_ne!(call_with(session_id).await.unwrap().0, 3034);

        // ... and stops answering once it is disconnected.
        let _ = disconnect(&addr, session_id).await;
        assert_eq!(call_with(session_id).await.unwrap().0, 3034);
    }

    /// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
    /// (`physical_show_segments_impl.cpp`, `physical_show_blocks_impl.cpp`):
    /// one row per live segment with its row count, and one row per block of
    /// that segment with the block's row count — not `rows / 8192`.
    #[test]
    fn thrift_show_segments_and_blocks_report_real_metadata() {
        with_server_stack(thrift_show_segments_and_blocks_report_real_metadata_async);
    }

    async fn thrift_show_segments_and_blocks_report_real_metadata_async() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        // An `INSERT` appends to the open segment; a `COPY` seals the segment
        // it writes, so `INSERT` + `COPY` leaves two segments of one row each
        // (the C++ row-id allocator behaves the same way).
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
        let csv = dir.path().join("one_row.csv");
        std::fs::write(&csv, "2\n").unwrap();
        engine
            .execute(&format!(
                "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                csv.display()
            ))
            .await
            .unwrap();
        let segments = engine.segments("t");
        assert_eq!(segments.len(), 2, "{segments:?}");
        // Blocks are materialised by the C++-format mirror (a flush or
        // checkpoint), as in the reference.
        engine.flush().await.unwrap();
        let segment0 = segments[0].0;
        let blocks = engine.block_ids("t", segment0);
        assert!(!blocks.is_empty(), "flush must create blocks");
        let block_rows = engine.block_row_count("t", segment0, blocks[0] as u16);

        let server = Server::bind_with_engine("127.0.0.1:0", engine.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        let cols = show_call(&addr, "ShowSegments", "t", None).await.unwrap();
        let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            SHOW_SEGMENTS_COLUMNS.to_vec(),
            "C++ physical_show_impl.cpp:112 column set"
        );
        let ids = &cols[0].1;
        let status = &cols[1].1;
        let sizes = &cols[2].1;
        let rows = &cols[3].1;
        assert_eq!(ids.len(), 2, "{cols:?}");
        assert_eq!(rows, &vec!["1".to_string(), "1".to_string()], "{cols:?}");
        // Real on-disk size, formatted like `Utility::FormatByteSize`.
        assert!(sizes.iter().all(|s| s.ends_with('B')), "{sizes:?}");
        // The reference's status cell is the removed `SegmentEntry::status_`.
        assert_eq!(status, &vec!["No value".to_string(); 2]);

        let cols = show_call(&addr, "ShowBlocks", "t", Some(i64::from(segment0)))
            .await
            .unwrap();
        let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            SHOW_BLOCKS_COLUMNS.to_vec(),
            "C++ physical_show_impl.cpp:130 column set"
        );
        let ids = &cols[0].1;
        assert_eq!(ids.len(), blocks.len(), "{cols:?}");
        assert_eq!(ids[0], blocks[0].to_string());
        assert_eq!(
            cols[2].1[0],
            block_rows.unwrap_or(0).to_string(),
            "the block's real row count"
        );
        assert!(cols[1].1[0].ends_with('B'), "{:?}", cols[1].1);
    }

    /// A float value must reach the engine as a *float*, or the sign of a
    /// negative zero is lost: `f.to_string()` renders `-0.0` as `-0`, and the
    /// lexer reads `-0` as an **integer** (`Token::Int(0)`). The reference
    /// stores the f32 `-0.0` (0x800000); the port stored `+0.0` (0x000000).
    #[test]
    fn a_negative_zero_stays_a_float() {
        assert_eq!(ValueLit::Float(-0.0).to_sql(), "-0.0");
        // The lexer must read it back as a float, not as the integer 0.
        let tokens = parser::lexer::tokenize("-0.0").unwrap();
        assert!(
            tokens.iter().any(|t| matches!(
                t,
                parser::lexer::Token::Float(f) if f.is_sign_negative() && *f == 0.0
            )),
            "{tokens:?}"
        );
        // A whole float keeps its fractional part too, so it is a float literal.
        assert_eq!(ValueLit::Float(1.0).to_sql(), "1.0");
        assert_eq!(ValueLit::Float(1.5).to_sql(), "1.5");
    }

    /// A session whose client vanished is reaped; a live one is not.
    ///
    /// `volo` gives the handler no end-of-connection hook, so without this the
    /// table grows with every client that ever connected — and each entry also
    /// pins the engine-side session.
    #[test]
    fn idle_sessions_are_reaped() {
        let mut open: HashMap<i64, LiveSession> = HashMap::new();
        open.insert(
            1,
            LiveSession {
                client_version: 1,
                last_active_ms: 1_000,
                in_flight: 0,
            },
        );
        open.insert(
            2,
            LiveSession {
                client_version: 1,
                last_active_ms: 1_000 + SESSION_TTL_MS + 1,
                in_flight: 0,
            },
        );
        // A third session expired too, but has a request in flight: a statement
        // running past the TTL is proof the client is there, so it stays.
        open.insert(
            3,
            LiveSession {
                client_version: 1,
                last_active_ms: 1_000,
                in_flight: 1,
            },
        );
        // At a moment after session 1 expired but while session 2 is fresh.
        let reaped = reap_idle_sessions(&mut open, 1_000 + SESSION_TTL_MS);
        assert!(!open.contains_key(&1), "the silent session must be dropped");
        assert!(open.contains_key(&2), "the live session must stay");
        assert!(
            open.contains_key(&3),
            "a session running a request must not be reaped"
        );
        // The ids are returned so the caller can release the engine's half:
        // without them the engine kept the session (and its database binding)
        // for every client that vanished.
        assert_eq!(reaped, vec![1]);
    }

    /// `Disconnect` releases both halves of a session, and is idempotent.
    #[tokio::test]
    async fn disconnect_closes_both_session_maps() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            executor::Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let sid = engine.open_session("default_db");
        let mut map: HashMap<i64, LiveSession> = HashMap::new();
        map.insert(
            sid,
            LiveSession {
                client_version: 1,
                last_active_ms: 0,
                in_flight: 0,
            },
        );
        let sessions = std::sync::RwLock::new(map);
        assert!(engine.session_db(sid).is_some());
        release_session(&sessions, Some(&engine), sid);
        assert!(
            sessions.read().unwrap().is_empty(),
            "server half still holds it"
        );
        assert!(
            engine.session_db(sid).is_none(),
            "engine half still holds it"
        );
        // A second Disconnect for the same id must not fail or panic.
        release_session(&sessions, Some(&engine), sid);
    }

    /// The `DropIndex` RPC drops the index of the table its request names
    /// (`DropIndexRequest.table_name`, which the SDK's `table.drop_index`
    /// fills): `t1`'s index of the same name stays.
    #[test]
    fn thrift_drop_index_drops_from_the_named_table() {
        with_server_stack(thrift_drop_index_drops_from_the_named_table_async);
    }

    async fn thrift_drop_index_drops_from_the_named_table_async() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        for sql in [
            "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
            "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
            "CREATE INDEX ft_a ON t1 (doc) USING FULLTEXT;",
            "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
        ] {
            engine.execute(sql).await.unwrap();
        }
        // `DropIndex_args { 1: DropIndexRequest { db_name, table_name, index_name } }`
        let mut buf = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut buf, true);
            o.write_struct_begin(&TStructIdentifier::new("DropIndex_args"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("DropIndexRequest"))
                .unwrap();
            for (field, id, value) in [
                ("db_name", 1i16, "default_db"),
                ("table_name", 2, "t2"),
                ("index_name", 3, "ft_a"),
            ] {
                o.write_field_begin(&TFieldIdentifier::new(field, TType::String, id))
                    .unwrap();
                o.write_string(value).unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.flush().unwrap();
        }
        let sessions = RwLock::new(HashMap::new());
        let next_session = AtomicI64::new(1);
        let peer = PeerManager::new("leader", "127.0.0.1", 0);
        let response = dispatch_arm(
            "DropIndex",
            &buf,
            Some(engine.clone()),
            &sessions,
            &next_session,
            &peer,
        )
        .await
        .unwrap();
        let ArmResponse::Common(response) = response else {
            panic!("DropIndex answers with a CommonResponse");
        };
        assert_eq!(response.error_code, OK, "{}", response.error_msg);
        assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
        assert!(engine.show_index_info("default_db.t2", "ft_a").is_none());
    }

    /// `json_contains(col, value)` is a boolean-valued function: the C++ filter
    /// grammar accepts it as a predicate on its own (and as an AND/OR operand),
    /// so the SDK's `FilterExpression` tree must not be rejected as a
    /// non-boolean filter.
    #[test]
    fn json_contains_is_a_boolean_filter_predicate() {
        assert!(is_boolean_fn("json_contains"));
        assert!(is_boolean_fn("JSON_CONTAINS"));
        assert!(is_boolean_fn("json_exists_path"));
        let expr = PExpr::Call(
            "json_contains".to_string(),
            vec![
                PExpr::Column("compilation_template_ids".to_string()),
                PExpr::Value(ValueLit::Str("\"tpl-1\"".to_string())),
            ],
        );
        assert!(is_predicate_pexpr(&expr));
    }
}
