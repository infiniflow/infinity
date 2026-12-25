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

//! The reference's conflict matrix (`NewTxn::CheckConflictTxnStore`).
//!
//! The reference does not compare key sets: every transaction carries a typed
//! store (`AppendTxnStore`, `DeleteTxnStore`, …) and each type's overload of
//! `CheckConflictTxnStore` decides, against every transaction that took an
//! earlier commit ts, whether the pair conflicts and whether re-running the
//! statement could help (`retry_query`). The rules live in
//! `src/storage/new_txn/new_txn_impl.cpp:2922-4560`; [`TxnOp`] is the port's
//! equivalent of "the type plus the fields its rules read", and
//! [`conflict_between`] is the matrix itself.

use storage::wal_entry::WalChunkIndexInfo;

/// A row id in the reference's shape: `segment << 32 | offset`.
pub type RowKey = u64;

/// What a write transaction does. [`TxnOp::Other`] is a statement the executor
/// did not classify; the transaction manager keeps the key-set check for those.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TxnOp {
    #[default]
    Other,
    Append {
        table: String,
    },
    Import {
        table: String,
    },
    Delete {
        table: String,
        rows: Vec<RowKey>,
    },
    Update {
        table: String,
        rows: Vec<RowKey>,
        segments: Vec<u32>,
    },
    Compact {
        table: String,
        segments: Vec<u32>,
    },
    /// `OptimizeIndexTxnStore`: one merge pass, one entry per index segment it
    /// rewrote (`entries_`); `db_names_` / `table_names_in_db_` fall out of the
    /// entries, so they are not stored twice.
    OptimizeIndex {
        entries: Vec<OptimizeEntry>,
    },
    DumpMemIndex {
        table: String,
        index: String,
        segments: Vec<u32>,
    },
    CreateIndex {
        table: String,
        index: String,
        columns: Vec<String>,
    },
    DropIndex {
        table: String,
        index: String,
    },
    AddColumn {
        table: String,
    },
    DropColumn {
        table: String,
        columns: Vec<String>,
    },
    CreateTable {
        db: String,
        table: String,
    },
    DropTable {
        db: String,
        table: String,
    },
    RenameTable {
        db: String,
        old: String,
        new: String,
    },
    CreateDatabase {
        db: String,
    },
    DropDatabase {
        db: String,
    },
    Snapshot {
        name: String,
        /// The table a table snapshot covers (`CreateTableSnapshotTxnStore`),
        /// which is what the appends and updates on it conflict with.
        table: Option<String>,
    },
    Cleanup,
    Checkpoint,
}

impl TxnOp {
    /// The table the operation names, when it names one (`db.table`).
    pub fn table(&self) -> Option<&str> {
        match self {
            Self::Append { table }
            | Self::Import { table }
            | Self::Delete { table, .. }
            | Self::Update { table, .. }
            | Self::Compact { table, .. }
            | Self::DumpMemIndex { table, .. }
            | Self::CreateIndex { table, .. }
            | Self::DropIndex { table, .. }
            | Self::AddColumn { table }
            | Self::DropColumn { table, .. } => Some(table),
            Self::CreateTable { table, .. } | Self::DropTable { table, .. } => Some(table),
            // A rename is judged by the name it moves away from, which is the
            // one an older transaction could have used.
            Self::RenameTable { old, .. } => Some(old),
            _ => None,
        }
    }

    /// Every table the operation touches. All of them but an optimize pass
    /// touch one.
    fn tables(&self) -> Vec<&str> {
        match self {
            Self::OptimizeIndex { entries } => {
                let mut tables: Vec<&str> =
                    entries.iter().map(|entry| entry.table.as_str()).collect();
                tables.sort_unstable();
                tables.dedup();
                tables
            }
            _ => self.table().into_iter().collect(),
        }
    }

    /// Whether the operation touches `table`.
    fn covers_table(&self, table: &str) -> bool {
        self.tables().contains(&table)
    }

    fn same_table(&self, other: &Self) -> bool {
        self.tables().iter().any(|mine| other.covers_table(mine))
    }

    fn in_db(&self, db: &str) -> bool {
        self.tables()
            .iter()
            .any(|table| table.split('.').next() == Some(db))
    }
}

/// One `OptimizeIndexStoreEntry`: the index segment a merge pass rewrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizeEntry {
    /// `db.table`.
    pub table: String,
    pub index: String,
    pub segment: u32,
    /// `new_chunk_infos_`: the chunk the pass wrote for this segment, in the
    /// shape the WAL command carries.
    pub chunk_infos: Vec<WalChunkIndexInfo>,
    /// `deprecate_chunks_`: the chunks of the segment the merged one supersedes
    /// (the reference's `RemoveChunkIDs(deprecate_ids)` at optimize, reclaimed
    /// by cleanup).
    pub deprecate_ids: Vec<u32>,
}

/// Whether the pair conflicts, and whether the statement can be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// `kTxnConflict`: re-running the statement against a fresh snapshot may
    /// succeed.
    Retry,
    /// `kTxnConflictNoRetry`: the object the statement targets is gone or its
    /// shape changed, so a retry would fail the same way.
    NoRetry,
}

/// `NewTxn::CheckConflictTxnStore` for the pair `(this, previous)`.
///
/// **Directional**, like the reference: only the transaction that commits
/// *later* runs the check, and only its own overload decides. Both orderings
/// of append and a column change matter: an append that commits second after
/// a `DropColumn` returns `NoRetry`, while a `DropColumn` that commits second
/// returns `Retry` when an append is still in flight.
pub fn conflict_between(this: &TxnOp, previous: &TxnOp) -> Option<Conflict> {
    rule(this, previous)
}

fn intersects(a: &[u64], b: &[u64]) -> bool {
    a.iter().any(|id| b.contains(id))
}

fn segments_intersect(a: &[u32], b: &[u32]) -> bool {
    a.iter().any(|id| b.contains(id))
}

#[allow(clippy::too_many_lines)]
fn rule(this: &TxnOp, previous: &TxnOp) -> Option<Conflict> {
    match this {
        TxnOp::Append { table } | TxnOp::Import { table } => {
            rule_append_import(this, table, previous)
        }
        TxnOp::Delete { rows, .. } => rule_delete(this, rows, previous),
        TxnOp::Update { rows, segments, .. } => rule_update(this, rows, segments, previous),
        TxnOp::Compact { table, segments } => rule_compact(this, table, segments, previous),
        TxnOp::DumpMemIndex { table, index, .. } => {
            rule_dump_mem_index(this, table, index, previous)
        }
        TxnOp::OptimizeIndex { entries } => rule_optimize_index(this, entries, previous),
        TxnOp::CreateIndex {
            table,
            index,
            columns,
        } => rule_create_index(this, table, index, columns, previous),
        TxnOp::DropIndex { table, index } => rule_drop_index(this, table, index, previous),
        TxnOp::DropTable { .. } => rule_drop_table(this, previous),
        TxnOp::RenameTable { old, new, .. } => rule_rename_table(this, old, new, previous),
        TxnOp::CreateTable { .. } => rule_create_table(this, previous),
        TxnOp::DropDatabase { db } => rule_drop_database(db, previous),
        TxnOp::Snapshot { name, .. } => rule_snapshot(name, previous),
        TxnOp::AddColumn { table: t } | TxnOp::DropColumn { table: t, .. } => {
            rule_schema_change(t, previous)
        }
        TxnOp::CreateDatabase { .. } | TxnOp::Cleanup | TxnOp::Checkpoint | TxnOp::Other => None,
    }
}

fn rule_append_import(this: &TxnOp, table: &str, previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    let is_append = matches!(this, TxnOp::Append { .. });
    match previous {
        TxnOp::CreateIndex { table: t, .. } | TxnOp::DropIndex { table: t, .. } if t == table => {
            Some(Retry)
        }
        TxnOp::AddColumn { table: t } | TxnOp::DropColumn { table: t, .. } if t == table => {
            Some(NoRetry)
        }
        TxnOp::DropTable { table: t, .. } if t == table => Some(NoRetry),
        TxnOp::RenameTable { old, .. } if is_append && old == table => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if t == table => Some(Retry),
        _ => None,
    }
}

fn rule_delete(this: &TxnOp, rows: &[u64], previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::Compact { .. } if this.same_table(previous) => Some(Retry),
        TxnOp::Delete { rows: theirs, .. } if this.same_table(previous) => {
            intersects(rows, theirs).then_some(Retry)
        }
        TxnOp::Update { rows: theirs, .. } if this.same_table(previous) => {
            intersects(rows, theirs).then_some(Retry)
        }
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_update(this: &TxnOp, rows: &[u64], segments: &[u32], previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::Compact { .. }
        | TxnOp::CreateIndex { .. }
        | TxnOp::DropIndex { .. }
        | TxnOp::AddColumn { .. }
        | TxnOp::DropColumn { .. }
            if this.same_table(previous) =>
        {
            Some(Retry)
        }
        TxnOp::DumpMemIndex {
            segments: theirs, ..
        } if this.same_table(previous) => segments_intersect(segments, theirs).then_some(Retry),
        TxnOp::Update { .. } if this.same_table(previous) => Some(Retry),
        TxnOp::Delete { rows: theirs, .. } if this.same_table(previous) => {
            intersects(rows, theirs).then_some(Retry)
        }
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_compact(this: &TxnOp, table: &str, segments: &[u32], previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::Compact { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::CreateIndex { .. }
        | TxnOp::DropIndex { .. }
        | TxnOp::AddColumn { .. }
        | TxnOp::DropColumn { .. }
        | TxnOp::Delete { .. }
        | TxnOp::Update { .. }
            if this.same_table(previous) =>
        {
            Some(Retry)
        }
        TxnOp::OptimizeIndex { entries } => entries
            .iter()
            .any(|entry| entry.table == *table && segments.contains(&entry.segment))
            .then_some(NoRetry),
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_dump_mem_index(
    this: &TxnOp,
    table: &str,
    index: &str,
    previous: &TxnOp,
) -> Option<Conflict> {
    use Conflict::NoRetry;
    match previous {
        TxnOp::DumpMemIndex {
            table: t, index: i, ..
        }
        | TxnOp::DropIndex { table: t, index: i }
            if t == table && i == index =>
        {
            Some(NoRetry)
        }
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        _ => None,
    }
}

fn rule_optimize_index(
    this: &TxnOp,
    entries: &[OptimizeEntry],
    previous: &TxnOp,
) -> Option<Conflict> {
    if let Some(conflict) = rule_optimize_index_sources(this, entries, previous) {
        return Some(conflict);
    }
    rule_optimize_index_drops(this, entries, previous)
}

fn rule_optimize_index_sources(
    this: &TxnOp,
    entries: &[OptimizeEntry],
    previous: &TxnOp,
) -> Option<Conflict> {
    use Conflict::Retry;
    match previous {
        TxnOp::OptimizeIndex { .. } => Some(Retry),
        TxnOp::Append { .. } | TxnOp::Update { .. } if this.same_table(previous) => Some(Retry),
        TxnOp::Compact {
            table,
            segments: theirs,
        } => entries
            .iter()
            .any(|entry| entry.table == *table && theirs.contains(&entry.segment))
            .then_some(Retry),
        TxnOp::DumpMemIndex { table, index, .. } => entries
            .iter()
            .any(|entry| entry.table == *table && entry.index == *index)
            .then_some(Retry),
        _ => None,
    }
}

fn rule_optimize_index_drops(
    this: &TxnOp,
    entries: &[OptimizeEntry],
    previous: &TxnOp,
) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::DropIndex { table, index } => {
            if this.tables().len() > 1
                || entries
                    .iter()
                    .any(|entry| entry.table == *table && entry.index == *index)
            {
                Some(NoRetry)
            } else {
                None
            }
        }
        TxnOp::DropTable { table, .. } if this.covers_table(table) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if this.covers_table(t) => Some(Retry),
        _ => None,
    }
}

fn rule_create_index(
    this: &TxnOp,
    table: &str,
    index: &str,
    columns: &[String],
    previous: &TxnOp,
) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::CreateIndex {
            table: t, index: i, ..
        } if t == table && i == index => Some(NoRetry),
        TxnOp::Append { .. }
        | TxnOp::Import { .. }
        | TxnOp::Compact { .. }
        | TxnOp::Update { .. }
            if this.same_table(previous) =>
        {
            Some(Retry)
        }
        TxnOp::DropColumn {
            table: t,
            columns: theirs,
        } if t == table => columns
            .iter()
            .any(|c| theirs.contains(c))
            .then_some(NoRetry),
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if t == table => Some(Retry),
        _ => None,
    }
}

fn rule_drop_index(this: &TxnOp, table: &str, index: &str, previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::DropIndex { table: t, index: i } if t == table && i == index => Some(NoRetry),
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_drop_table(this: &TxnOp, previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::DropTable { .. } | TxnOp::DropDatabase { .. }
            if self::conflict_between_drop(this, previous) =>
        {
            Some(NoRetry)
        }
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_rename_table(this: &TxnOp, old: &str, new: &str, previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::CreateTable { table, .. } if table == new => Some(NoRetry),
        TxnOp::RenameTable { old: o, .. } if o == old => Some(NoRetry),
        TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if t == old || t == new => Some(Retry),
        _ => None,
    }
}

fn rule_create_table(this: &TxnOp, previous: &TxnOp) -> Option<Conflict> {
    use Conflict::{NoRetry, Retry};
    match previous {
        TxnOp::RenameTable { new: n, .. } if Some(n.as_str()) == this.table() => Some(NoRetry),
        TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
        TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => Some(Retry),
        _ => None,
    }
}

fn rule_drop_database(db: &str, previous: &TxnOp) -> Option<Conflict> {
    match previous {
        TxnOp::DropDatabase { db: d } if d == db => Some(Conflict::NoRetry),
        TxnOp::Snapshot { .. } => None,
        _ => None,
    }
}

fn rule_snapshot(name: &str, previous: &TxnOp) -> Option<Conflict> {
    match previous {
        TxnOp::Snapshot { name: n, .. } if n == name => Some(Conflict::NoRetry),
        TxnOp::Cleanup => Some(Conflict::Retry),
        _ => None,
    }
}

fn rule_schema_change(table: &str, previous: &TxnOp) -> Option<Conflict> {
    match previous {
        TxnOp::Append { table: a } | TxnOp::Import { table: a }
            if a == table || a == bare_name(table) =>
        {
            Some(Conflict::Retry)
        }
        _ => None,
    }
}

/// The bare table name of a possibly qualified one, so `db.t` and `t` in two
/// different transactions are recognised as the same table.
fn bare_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn conflict_between_drop(this: &TxnOp, previous: &TxnOp) -> bool {
    match (this, previous) {
        (TxnOp::DropTable { db: a, table: t }, TxnOp::DropTable { db: b, table: u }) => {
            a == b && t == u
        }
        (TxnOp::DropTable { db, .. }, TxnOp::DropDatabase { db: other }) => db == other,
        (TxnOp::DropTable { .. }, _) => false,
        _ => false,
    }
}

#[cfg(test)]
#[path = "conflict_tests_ut.rs"]
mod tests;
