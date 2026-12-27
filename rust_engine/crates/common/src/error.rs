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

//! Error type shared across crates.

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Earlier batches succeeded, but the failed operation may have applied
    /// additional rows. Preserve its wire status and avoid a resume offset.
    #[error("{source}; {completed} of {total} request rows completed successfully before this operation; the failed operation may also have applied rows; reconcile the request before retrying")]
    WriteProgress {
        completed: usize,
        total: usize,
        #[source]
        source: Box<Error>,
    },
    #[error("storage error: {0}")]
    Storage(String),

    #[error("wal error: {0}")]
    Wal(String),

    #[error("wal checksum mismatch: expected {expected:#010x}, got {got:#010x}")]
    WalChecksum { expected: u32, got: u32 },

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("catalog error: {0}")]
    Catalog(String),

    #[error("transaction error: {0}")]
    Txn(String),

    /// The reference's `kTxnConflict` (4002): another transaction changed a row
    /// this one had already read/deleted.
    #[error("transaction conflict: {0}")]
    TxnConflict(String),

    /// The reference's `kTxnConflictNoRetry` (4005): the object the statement
    /// targets was dropped or reshaped, so re-running it would fail the same
    /// way (`retry_query=false` in `NewTxn::CheckConflictTxnStore`).
    #[error("transaction conflict, not retryable: {0}")]
    TxnConflictNoRetry(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid argument: {0}")]
    Invalid(String),

    #[error("{message}")]
    SqlState { code: &'static str, message: String },

    #[error("resource limit: {0}")]
    ResourceLimit(String),

    #[error("canceling statement due to user request")]
    Cancelled,

    /// C++ `Status::NoColumnDefined` (3048): a `CREATE TABLE` without a column
    /// definition. The status keeps the bare message
    /// ("Try to define Table {name} without any column."), so `Display` does too.
    #[error("{0}")]
    NoColumnDefined(String),

    /// C++ `Status::SyntaxError` (3013). The status keeps the bare message, so
    /// `Display` does too — a client that compares the text (the reference
    /// appends its own `@file:line`) sees only what the parser/binder wrote.
    #[error("{0}")]
    Syntax(String),

    /// The reference's `Status::InvalidNodeRole` (8007): the operation needs a
    /// node role the storage is not in (e.g. a write on a non-writable node).
    /// `Status::InvalidNodeRole` keeps the bare message, so `Display` does too;
    /// the SDK dispatches on the code, not the text.
    #[error("{0}")]
    InvalidNodeRole(String),

    /// C++ `Status::InvalidAnalyzerName` (3079): an analyzer family with a
    /// malformed suffix, such as `ngram-0`. It keeps the bare message
    /// (`status_impl.cpp:445`), so `Display` does too.
    #[error("{0}")]
    InvalidAnalyzerName(String),

    /// C++ `Status::InvalidAnalyzerFile`, which `RAGAnalyzer::Load` returns
    /// when a resource file cannot be loaded. The reference builds it with
    /// `kInvalidAnalyzerName` (3079), not `kInvalidAnalyzerFile` (3080), and
    /// the text "Invalid analyzer file path: {detail}"
    /// (`status_impl.cpp:447-448`).
    #[error("Invalid analyzer file path: {0}")]
    InvalidAnalyzerFile(String),

    /// C++ `Status::SnapshotAlreadyExists` (3100). The status keeps the bare
    /// message ("Snapshot: {name} already exists"), so `Display` does too.
    #[error("{0}")]
    SnapshotAlreadyExists(String),

    /// C++ `Status::NotFound` (3088) as the snapshot paths use it: the status
    /// carries the bare text (`Snapshot: {name} not found`).
    #[error("{0}")]
    SnapshotNotFound(String),

    /// C++ `Status::NotSupport` (3032). The status keeps the bare message, so
    /// `Display` does too (`FLUSH LOG` answers "Flush log").
    #[error("{0}")]
    NotSupport(String),

    /// C++ `Status::Unknown` (3091), which renders as `Unknown {detail}` — the
    /// wording `SHOW SNAPSHOT <missing>` produces
    /// (`physical_show_snapshot_impl.cpp:39`).
    #[error("Unknown {0}")]
    Unknown(String),

    /// C++: `UnrecoverableException` (`src/common/utility/exception.cppm`).
    /// Its `what()` is the bare message.
    #[error("{0}")]
    Unrecoverable(String),

    /// C++: `RecoverableException(Status::UnexpectedError(msg))` — the status
    /// renders as `Unexpected error: {msg}`.
    #[error("Unexpected error: {0}")]
    Unexpected(String),
}

impl Error {
    pub fn with_write_progress(self, completed: usize, total: usize) -> Self {
        if completed == 0 {
            return self;
        }
        Self::WriteProgress {
            completed,
            total,
            source: Box::new(self),
        }
    }

    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// The C++ `ErrorCode` this maps to (see `python/infinity_sdk/infinity/errors.py`).
    /// The wire protocol sends this number, and the SDK turns it into
    /// `InfinityException(code, msg)`, so the numbers must match the reference.
    pub fn status_code(&self) -> i64 {
        match self {
            Error::WriteProgress { source, .. } => source.status_code(),
            Error::Invalid(m) => invalid_status_code(m),
            Error::Catalog(m) => catalog_status_code(m),
            Error::NotFound(m) => not_found_status_code(m),
            // 3048 NO_COLUMN_DEFINED.
            Error::NoColumnDefined(_) => 3048,
            // 3032 NOT_SUPPORTED.
            Error::NotSupport(_) => 3032,
            // 3079 INVALID_ANALYZER_NAME.
            Error::InvalidAnalyzerName(_) | Error::InvalidAnalyzerFile(_) => 3079,
            // 3013 SYNTAX_ERROR.
            Error::Syntax(_) => 3013,
            // 4002 TXN_CONFLICT.
            Error::TxnConflict(_) => 4002,
            // 4005 TXN_CONFLICT_NO_RETRY.
            Error::TxnConflictNoRetry(_) => 4005,
            // 3100 SNAPSHOT_ALREADY_EXISTS.
            Error::SnapshotAlreadyExists(_) => 3100,
            // 3088 NOT_FOUND.
            Error::SnapshotNotFound(_) => 3088,
            // 3091 UNKNOWN.
            Error::Unknown(_) => 3091,
            // 8007 INVALID_NODE_ROLE.
            Error::InvalidNodeRole(_) => 8007,
            // Everything else keeps the generic code for internal failures.
            _ => 1,
        }
    }
}

fn invalid_status_code(m: &str) -> i64 {
    invalid_status_first(m)
        .or_else(|| invalid_status_second(m))
        .or_else(|| invalid_status_third(m))
        .or_else(|| invalid_status_fourth(m))
        .unwrap_or(3014)
}

fn invalid_status_first(m: &str) -> Option<i64> {
    if m.starts_with("parser:") {
        return Some(7012);
    }
    if m.starts_with("empty select fields") {
        return Some(3050);
    }
    if m.starts_with("import:") {
        return Some(3037);
    }
    if m.starts_with("index '") && m.ends_with("does not exist") {
        return Some(3023);
    }
    if m.starts_with("fulltext index does not exist") {
        return Some(3053);
    }
    if m.starts_with("not supported type conversion") {
        return Some(3049);
    }
    if m.starts_with("Not supported data type") {
        return Some(3032);
    }
    if m.contains("hamming") && m.contains("bit vector") {
        return Some(3032);
    }
    None
}

fn invalid_status_second(m: &str) -> Option<i64> {
    if m.starts_with("invalid distance type") || m.starts_with("invalid sparse dimension") {
        return Some(3010);
    }
    if m.starts_with("SECONDARY index requires") || m.contains("index requires a") {
        return Some(3009);
    }
    if m.starts_with("Cannot build secondary index on data type") {
        return Some(3009);
    }
    if m.starts_with("analyzer ") && m.contains("not found") {
        return Some(3077);
    }
    if m.starts_with("block_size ")
        || m.starts_with("unsupported compress_type")
        || m.starts_with("nbits ")
        || m.starts_with("invalid element type")
        || m.starts_with("invalid index parameter")
    {
        return Some(3061);
    }
    None
}

fn invalid_status_third(m: &str) -> Option<i64> {
    if m.starts_with("table '") && m.ends_with("already exists") {
        return Some(3017);
    }
    if m.starts_with("table '") && m.ends_with("does not exist") {
        return Some(3022);
    }
    if m.starts_with("invalid sparse index type") || m.starts_with("invalid embedding data type") {
        return Some(3057);
    }
    if m.starts_with("index '") && m.ends_with("already exists") {
        return Some(3018);
    }
    if m.starts_with("dropping the current database") {
        return Some(3033);
    }
    if m.contains("used by an index") || m.starts_with("not supported") {
        return Some(3032);
    }
    if m.starts_with("duplicate column") {
        return Some(3068);
    }
    None
}

fn invalid_status_fourth(m: &str) -> Option<i64> {
    if m.starts_with("parse") || m.starts_with("syntax") || m.starts_with("unexpected") {
        return Some(3013);
    }
    if m.starts_with("Bloom filter can't be created for")
        || m.starts_with("Duplicate table property param name")
        || (m.starts_with("Column ") && m.contains(" not found in table "))
    {
        return Some(3013);
    }
    if m.starts_with("Unknown session variable: ")
        || m.starts_with("Session variable: ")
        || m.starts_with("unknown global variable ")
        || m.starts_with("Global variable: ")
    {
        return Some(3076);
    }
    None
}

fn catalog_status_code(m: &str) -> i64 {
    if m.starts_with("table '") && m.ends_with("already exists") {
        return 3017;
    }
    if m.starts_with("database") && m.ends_with("already exists") {
        return 3016;
    }
    if m.starts_with("database") && m.ends_with("does not exist") {
        return 3021;
    }
    1
}

fn not_found_status_code(m: &str) -> i64 {
    let m = m.to_ascii_lowercase();
    if m.starts_with("database") || m.starts_with("db ") {
        3021
    } else if m.starts_with("index") {
        3023
    } else if m.starts_with("column") {
        3024
    } else {
        // Tables are the common case for a not-found error.
        3022
    }
}

#[cfg(test)]
#[path = "error_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[path = "error_write_progress_tests_ut.rs"]
mod write_progress_tests;
