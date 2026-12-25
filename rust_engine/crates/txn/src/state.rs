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

//! Transaction state and kind.
//!
//! C++: `TxnState` / `TxnState2Str` / `TransactionType` / `TransactionType2Str`
//! (`src/storage/new_txn/txn_state.cppm`).

/// C++: `TxnState` (`txn_state.cppm:23`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    NotStarted,
    Started,
    Committing,
    Committed,
    Rollbacking,
    Rollbacked,
    Invalid,
}

impl TxnState {
    /// C++: `TxnState2Str` (`txn_state.cppm:34`). `kInvalid` is unrecoverable
    /// in the reference; the port keeps the empty string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "Not Started",
            Self::Started => "Started",
            Self::Committing => "Committing",
            Self::Committed => "Committed",
            Self::Rollbacking => "Rollbacking",
            Self::Rollbacked => "Rollbacked",
            Self::Invalid => "",
        }
    }
}

/// C++: `TxnState2Str`.
pub fn txn_state_to_str(state: TxnState) -> &'static str {
    state.as_str()
}

/// C++: `TransactionType` (`txn_state.cppm:66`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionType {
    Invalid,
    SkippedCheckpoint,
    Read,
    Dummy,
    Replay,
    Recovery,
    NewCheckpoint,
    Append,
    Update,
    Import,
    Delete,
    Compact,
    CreateDb,
    CreateTable,
    RestoreTable,
    RestoreDatabase,
    RestoreSystem,
    DropDb,
    DropTable,
    RenameTable,
    CreateIndex,
    DropIndex,
    DumpMemIndex,
    OptimizeIndex,
    AlterIndex,
    AddColumn,
    SetCommand,
    DropColumn,
    Cleanup,
    CreateTableSnapshot,
    CreateDbSnapshot,
    CreateSystemSnapshot,
    DropSnapshot,
}

impl TransactionType {
    /// C++: `TransactionType2Str` (`txn_state.cppm:103`); unlisted kinds fall
    /// back to `"Normal"` in the reference.
    pub fn as_str(self) -> &'static str {
        transaction_type_str_a(self)
            .or_else(|| transaction_type_str_b(self))
            .or_else(|| transaction_type_str_c(self))
            .unwrap_or("Normal")
    }
}

fn transaction_type_str_a(kind: TransactionType) -> Option<&'static str> {
    use TransactionType::*;
    Some(match kind {
        Dummy => "Dummy",
        SkippedCheckpoint => "Skipped_Checkpoint",
        Read => "Read",
        Append => "Append",
        Delete => "Delete",
        CreateIndex => "CreateIndex",
        OptimizeIndex => "optimize_index",
        AlterIndex => "alter_index",
        Compact => "compact",
        DumpMemIndex => "Dump mem index",
        Import => "import",
        _ => return None,
    })
}

fn transaction_type_str_b(kind: TransactionType) -> Option<&'static str> {
    use TransactionType::*;
    Some(match kind {
        Update => "update",
        Replay => "Replay",
        Recovery => "Recovery",
        NewCheckpoint => "NewCheckpoint",
        CreateDb => "CreateDB",
        CreateTable => "CreateTable",
        RestoreTable => "RestoreTable",
        RestoreDatabase => "RestoreDatabase",
        RestoreSystem => "RestoreSystem",
        RenameTable => "RenameTable",
        DropDb => "DropDB",
        _ => return None,
    })
}

fn transaction_type_str_c(kind: TransactionType) -> Option<&'static str> {
    use TransactionType::*;
    Some(match kind {
        DropTable => "DropTable",
        DropIndex => "DropIndex",
        AddColumn => "AddColumn",
        DropColumn => "DropColumn",
        Cleanup => "Cleanup",
        Invalid => "Invalid",
        CreateTableSnapshot => "CreateTableSnapshot",
        CreateDbSnapshot => "CreateDBSnapshot",
        CreateSystemSnapshot => "CreateSystemSnapshot",
        DropSnapshot => "DropSnapshot",
        SetCommand => "SetCommand",
        _ => return None,
    })
}

/// C++: `TransactionType2Str`.
pub fn transaction_type_to_str(kind: TransactionType) -> &'static str {
    kind.as_str()
}

#[cfg(test)]
#[path = "state_tests_ut.rs"]
mod tests;
