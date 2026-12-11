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
    use Conflict::{NoRetry, Retry};
    match this {
        // `new_txn_impl.cpp:3347-3424`: appends conflict with schema and index
        // changes on the same table (table level - the row range is not even
        // allocated yet), and with a snapshot of it.
        TxnOp::Append { table } => match previous {
            TxnOp::CreateIndex { table: t, .. } | TxnOp::DropIndex { table: t, .. }
                if t == table =>
            {
                Some(Retry)
            }
            TxnOp::AddColumn { table: t } | TxnOp::DropColumn { table: t, .. } if t == table => {
                Some(NoRetry)
            }
            TxnOp::DropTable { table: t, .. } if t == table => Some(NoRetry),
            TxnOp::RenameTable { old, .. } if old == table => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if t == table => Some(Retry),
            _ => None,
        },
        // `new_txn_impl.cpp:3426-3495`: the same, without the rename rule.
        TxnOp::Import { table } => match previous {
            TxnOp::CreateIndex { table: t, .. } | TxnOp::DropIndex { table: t, .. }
                if t == table =>
            {
                Some(Retry)
            }
            TxnOp::AddColumn { table: t } | TxnOp::DropColumn { table: t, .. } if t == table => {
                Some(NoRetry)
            }
            TxnOp::DropTable { table: t, .. } if t == table => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if t == table => Some(Retry),
            _ => None,
        },
        // `new_txn_impl.cpp:4135-4203`: row level against other deletes and
        // updates, table level against a compaction.
        TxnOp::Delete { rows, .. } => match previous {
            TxnOp::Compact { .. } if this.same_table(previous) => Some(Retry),
            TxnOp::Delete { rows: theirs, .. } if this.same_table(previous) => {
                intersects(rows, theirs).then_some(Retry)
            }
            TxnOp::Update { rows: theirs, .. } if this.same_table(previous) => {
                intersects(rows, theirs).then_some(Retry)
            }
            TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:4269-4375`: delete-vs-update is row level,
        // update-vs-update is table level, dump is segment level.
        TxnOp::Update { rows, segments, .. } => match previous {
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
            // Update-vs-update is table level, not row level.
            TxnOp::Update { .. } if this.same_table(previous) => Some(Retry),
            TxnOp::Delete { rows: theirs, .. } if this.same_table(previous) => {
                intersects(rows, theirs).then_some(Retry)
            }
            TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:3666-3767`. The reference does not retry a
        // compaction that lost to another compaction of the table or to an
        // optimize of one of its segments: run again, it would merge the same
        // segment ids. This port's compaction picks its segments afresh on
        // every pass (`Engine::compact_table`), so both are worth a new pass
        // like any other write it lost to.
        TxnOp::Compact { table, segments } => match previous {
            TxnOp::Compact { .. }
            | TxnOp::CreateIndex { .. }
            | TxnOp::DropIndex { .. }
            | TxnOp::AddColumn { .. }
            | TxnOp::DropColumn { .. }
            | TxnOp::Delete { .. }
            | TxnOp::Update { .. }
                if this.same_table(previous) =>
            {
                Some(Retry)
            }
            // `new_txn_impl.cpp:3722-3734`: the pair matches on the optimize
            // entry's own segment.
            TxnOp::OptimizeIndex { entries } => entries
                .iter()
                .any(|entry| entry.table == *table && segments.contains(&entry.segment))
                .then_some(Retry),
            TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // Each dump seals and publishes only the named index. Older snapshots
        // can keep an unrelated dump in the candidate list after it commits.
        TxnOp::DumpMemIndex { table, index, .. } => match previous {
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
        },
        // `new_txn_impl.cpp:3949-4087`: the pass knows every index segment it
        // rewrote, so each rule matches on the entry that names the object.
        TxnOp::OptimizeIndex { entries } => match previous {
            // "Even if a previous optimize transaction has committed, it may
            // still be in the conflict detection list if there are older
            // uncommitted transactions. The next optimize will detect this
            // conflict." - unconditional.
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
            TxnOp::DropIndex { table, index } => {
                // "If there are multiple databases or multiple tables involved
                // in index optimization, the optimization is processed for all
                // indexes" - it then conflicts with any drop.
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
        },
        // `new_txn_impl.cpp:3769-3857`.
        TxnOp::CreateIndex {
            table,
            index,
            columns,
        } => match previous {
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
        },
        // `new_txn_impl.cpp:3859-3907`.
        TxnOp::DropIndex { table, index } => match previous {
            TxnOp::DropIndex { table: t, index: i } if t == table && i == index => Some(NoRetry),
            TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:3909-3947`.
        TxnOp::DropTable { .. } => match previous {
            TxnOp::DropTable { .. } | TxnOp::DropDatabase { .. }
                if self::conflict_between_drop(this, previous) =>
            {
                Some(NoRetry)
            }
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:4205-4267`.
        TxnOp::RenameTable { old, new, .. } => match previous {
            TxnOp::CreateTable { table, .. } if table == new => Some(NoRetry),
            TxnOp::RenameTable { old: o, .. } if o == old => Some(NoRetry),
            TxnOp::DropTable { .. } if this.same_table(previous) => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if t == old || t == new => Some(Retry),
            // A DML committed under `old` may still be running its bottom half
            // (writing into `tables[old]`) when `RenameTable` takes `batch_gate`.
            // Retry so the in-flight bottom half finishes before `RenameTable`
            // moves `TableEntry` from `old` to `new`.
            TxnOp::Append { table: a }
            | TxnOp::Import { table: a }
            | TxnOp::Delete { table: a, .. }
            | TxnOp::Update { table: a, .. }
                if same_table_or_bare(a, old) =>
            {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:3215-3243`.
        TxnOp::CreateTable { .. } => match previous {
            TxnOp::RenameTable { new: n, .. } if Some(n.as_str()) == this.table() => Some(NoRetry),
            TxnOp::DropDatabase { db } if this.in_db(db) => Some(NoRetry),
            TxnOp::Snapshot { table: Some(t), .. } if Some(t.as_str()) == this.table() => {
                Some(Retry)
            }
            _ => None,
        },
        // `new_txn_impl.cpp:3160-3186`.
        TxnOp::DropDatabase { db } => match previous {
            TxnOp::DropDatabase { db: d } if d == db => Some(NoRetry),
            TxnOp::Snapshot { .. } => None,
            _ => None,
        },
        // `new_txn_impl.cpp:4377-4534`.
        TxnOp::Snapshot { name, .. } => match previous {
            TxnOp::Snapshot { name: n, .. } if n == name => Some(NoRetry),
            TxnOp::Cleanup => Some(Retry),
            _ => None,
        },
        // The reference has no overload of its own for a schema change: the
        // appends, updates, compactions and index creations on the table see it
        // through their rules. Two `ALTER TABLE`s serialise on the catalog.
        //
        // **Append** is the exception, and it has to be: the appending rules
        // above fire only when the append commits *second*. An append that is
        // already in flight - it took its commit ts, wrote its WAL entry with
        // the old column count, and has not finished its bottom half - is
        // invisible to a `DROP`/`ADD COLUMN` that commits after it, and its
        // rows then reach the block buffer at the old width while the catalog
        // has the new one. `AppendInBlock` cannot see that either, so the block
        // is encoded one cell off (`c3` taking the dropped `c2`'s value). The
        // reference closes the window with the block's `unique_lock`
        // (`new_txn_data_impl.cpp:938` vs `:1367`); this port has no block lock,
        // so the schema change retries instead - by the time it runs again the
        // append's bottom is done and the buffer matches the schema it is about
        // to publish. `Retry`, not `NoRetry`: the statement itself is legal.
        TxnOp::AddColumn { table: t } | TxnOp::DropColumn { table: t, .. } => match previous {
            TxnOp::Append { table: a }
            | TxnOp::Import { table: a }
            | TxnOp::Update { table: a, .. }
                if same_table_or_bare(a, t) =>
            {
                Some(Retry)
            }
            // Two schema changes on one table are judged by the catalog, which
            // serialises them; nothing else needs to be caught here.
            _ => None,
        },
        TxnOp::CreateDatabase { .. } | TxnOp::Cleanup | TxnOp::Checkpoint | TxnOp::Other => None,
    }
}

/// The bare table name of a possibly qualified one, so `db.t` and `t` in two
/// different transactions are recognised as the same table.
fn bare_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn same_table_or_bare(a: &str, b: &str) -> bool {
    a == b || (!a.contains('.') && a == bare_name(b)) || (!b.contains('.') && b == bare_name(a))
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
mod tests {
    use super::*;

    fn append(table: &str) -> TxnOp {
        TxnOp::Append {
            table: table.into(),
        }
    }

    fn delete(table: &str, rows: &[u64]) -> TxnOp {
        TxnOp::Delete {
            table: table.into(),
            rows: rows.to_vec(),
        }
    }

    fn update(table: &str, rows: &[u64], segments: &[u32]) -> TxnOp {
        TxnOp::Update {
            table: table.into(),
            rows: rows.to_vec(),
            segments: segments.to_vec(),
        }
    }

    fn compact(table: &str, segments: &[u32]) -> TxnOp {
        TxnOp::Compact {
            table: table.into(),
            segments: segments.to_vec(),
        }
    }

    fn create_index(table: &str, index: &str, columns: &[&str]) -> TxnOp {
        TxnOp::CreateIndex {
            table: table.into(),
            index: index.into(),
            columns: columns.iter().map(|c| (*c).into()).collect(),
        }
    }

    fn drop_index(table: &str, index: &str) -> TxnOp {
        TxnOp::DropIndex {
            table: table.into(),
            index: index.into(),
        }
    }

    fn dump(table: &str, index: &str, segments: &[u32]) -> TxnOp {
        TxnOp::DumpMemIndex {
            table: table.into(),
            index: index.into(),
            segments: segments.to_vec(),
        }
    }

    fn drop_table(db: &str, table: &str) -> TxnOp {
        TxnOp::DropTable {
            db: db.into(),
            table: table.into(),
        }
    }

    fn drop_db(db: &str) -> TxnOp {
        TxnOp::DropDatabase { db: db.into() }
    }

    /// `CreateTableSnapshot` covers one table; `CreateSystemSnapshot` covers
    /// none, which is why the field is optional.
    fn snapshot(name: &str, table: Option<&str>) -> TxnOp {
        TxnOp::Snapshot {
            name: name.into(),
            table: table.map(Into::into),
        }
    }

    /// `new_txn_impl.cpp:3347-3424`: an append is table level - the row range
    /// does not exist yet when the check runs.
    #[test]
    fn append_conflicts_with_schema_and_index_changes_only() {
        let add = TxnOp::AddColumn {
            table: "db.t".into(),
        };
        assert_eq!(
            conflict_between(&append("db.t"), &add),
            Some(Conflict::NoRetry)
        );
        // Symmetric, and `Retry` rather than `NoRetry`: an append already in
        // flight carries the old column count in its WAL entry, so a schema
        // change that commits after it must re-run against the settled buffer
        // (`conflict.rs`'s `AddColumn` arm explains why the port needs this
        // where the reference relies on the block lock).
        assert_eq!(
            conflict_between(&add, &append("db.t")),
            Some(Conflict::Retry)
        );
        // ... and the two sides of a fully qualified name still match.
        assert_eq!(conflict_between(&add, &append("t")), Some(Conflict::Retry));
        // An append on another table is untouched.
        assert_eq!(conflict_between(&add, &append("db.other")), None);

        let index = TxnOp::CreateIndex {
            table: "db.t".into(),
            index: "i".into(),
            columns: vec!["c".into()],
        };
        assert_eq!(
            conflict_between(&append("db.t"), &index),
            Some(Conflict::Retry)
        );
        // `CreateIndex` has the mirrored rule of its own.
        assert_eq!(
            conflict_between(&index, &append("db.t")),
            Some(Conflict::Retry)
        );

        // Another table's schema change is not this append's business.
        let other = TxnOp::AddColumn {
            table: "db.u".into(),
        };
        assert_eq!(conflict_between(&append("db.t"), &other), None);
        // Two appends never conflict: the allocator hands out disjoint ranges.
        assert_eq!(conflict_between(&append("db.t"), &append("db.t")), None);
    }

    /// `new_txn_impl.cpp:4147-4169`: two deletes are row level.
    #[test]
    fn deletes_conflict_only_on_overlapping_rows() {
        assert_eq!(
            conflict_between(&delete("db.t", &[1, 2]), &delete("db.t", &[2, 3])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&delete("db.t", &[1, 2]), &delete("db.t", &[3, 4])),
            None
        );
        let update = TxnOp::Update {
            table: "db.t".into(),
            rows: vec![2],
            segments: vec![0],
        };
        assert_eq!(
            conflict_between(&delete("db.t", &[2]), &update),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&delete("db.t", &[9]), &update), None);
    }

    /// `new_txn_impl.cpp:4336-4341`: two updates conflict on the whole table,
    /// even when the rows are disjoint.
    #[test]
    fn updates_conflict_at_table_level() {
        let a = TxnOp::Update {
            table: "db.t".into(),
            rows: vec![1],
            segments: vec![0],
        };
        let b = TxnOp::Update {
            table: "db.t".into(),
            rows: vec![2],
            segments: vec![0],
        };
        assert_eq!(conflict_between(&a, &b), Some(Conflict::Retry));
    }

    /// `new_txn_impl.cpp:4313-4324`: an update meets a dump only when the
    /// segments overlap.
    #[test]
    fn update_and_dump_conflict_per_segment() {
        let update = TxnOp::Update {
            table: "db.t".into(),
            rows: vec![1],
            segments: vec![2],
        };
        let dump = |segments: &[u32]| TxnOp::DumpMemIndex {
            table: "db.t".into(),
            index: "i".into(),
            segments: segments.to_vec(),
        };
        assert_eq!(
            conflict_between(&update, &dump(&[2])),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&update, &dump(&[3])), None);
    }

    /// `new_txn_impl.cpp:3666-3767`: a compaction conflicts with writes on the
    /// table, and two compactions on one table never both run. The loser picks
    /// its segments again, so it is a retry here.
    #[test]
    fn compaction_is_exclusive_per_table() {
        let compact = TxnOp::Compact {
            table: "db.t".into(),
            segments: vec![0, 1],
        };
        assert_eq!(conflict_between(&compact, &compact), Some(Conflict::Retry));
        let elsewhere = TxnOp::Compact {
            table: "db.t".into(),
            segments: vec![2, 3],
        };
        assert_eq!(
            conflict_between(&compact, &elsewhere),
            Some(Conflict::Retry),
            "segments the other compaction did not touch"
        );
        assert_eq!(
            conflict_between(&compact, &delete("db.t", &[1])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&compact, &append("db.t")),
            None,
            "the reference has no append-vs-compaction rule"
        );
    }

    /// `new_txn_impl.cpp:4089-4098`: two dumps on one directory are
    /// unrecoverable in the reference, a no-retry conflict here.
    #[test]
    fn two_dumps_conflict() {
        let dump = TxnOp::DumpMemIndex {
            table: "db.t".into(),
            index: "i".into(),
            segments: vec![0],
        };
        assert_eq!(conflict_between(&dump, &dump), Some(Conflict::NoRetry));
    }

    #[test]
    fn dumps_of_separate_indexes_can_commit() {
        let dump = |table: &str, index: &str| TxnOp::DumpMemIndex {
            table: table.into(),
            index: index.into(),
            segments: vec![0],
        };
        let a = dump("db.t", "i");
        assert_eq!(conflict_between(&a, &dump("db.t", "j")), None);
        assert_eq!(conflict_between(&a, &dump("db.other", "i")), None);
    }

    /// `new_txn_impl.cpp:3949-4087`: an optimize pass records one entry per
    /// index segment it rewrote, and each rule matches on the entry that names
    /// the object.
    #[test]
    fn an_optimize_pass_conflicts_per_entry() {
        let pass = |entries: &[(&str, &str, u32)]| TxnOp::OptimizeIndex {
            entries: entries
                .iter()
                .map(|(table, index, segment)| OptimizeEntry {
                    table: (*table).into(),
                    index: (*index).into(),
                    segment: *segment,
                    chunk_infos: Vec::new(),
                    deprecate_ids: Vec::new(),
                })
                .collect(),
        };
        let two = pass(&[("db.t", "i1", 0), ("db.t", "i2", 1)]);

        // Two passes never run together, whatever they touch.
        assert_eq!(
            conflict_between(&two, &pass(&[("db.u", "i", 0)])),
            Some(Conflict::Retry)
        );
        // A table the pass touched is a table-level conflict; another is not.
        assert_eq!(
            conflict_between(&two, &append("db.t")),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&two, &append("db.u")), None);

        // A compaction only meets the entry's own segment.
        let compact = |segments: &[u32]| TxnOp::Compact {
            table: "db.t".into(),
            segments: segments.to_vec(),
        };
        assert_eq!(
            conflict_between(&two, &compact(&[1])),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&two, &compact(&[7])), None);
        assert_eq!(
            conflict_between(&compact(&[0]), &two),
            Some(Conflict::Retry),
            "the compaction side matches on the same entry"
        );
        assert_eq!(conflict_between(&compact(&[9]), &two), None);

        // A dump meets the entry that names its index.
        let dump = |index: &str| TxnOp::DumpMemIndex {
            table: "db.t".into(),
            index: index.into(),
            segments: vec![0],
        };
        assert_eq!(conflict_between(&two, &dump("i2")), Some(Conflict::Retry));
        assert_eq!(conflict_between(&two, &dump("i9")), None);

        // A drop of one index conflicts only when the pass touched it - unless
        // the pass spans more than one table, where the reference processes
        // every index and therefore conflicts with any drop.
        let drop_index = |index: &str| TxnOp::DropIndex {
            table: "db.t".into(),
            index: index.into(),
        };
        assert_eq!(
            conflict_between(&two, &drop_index("i1")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(conflict_between(&two, &drop_index("i9")), None);
        let wide = pass(&[("db.t", "i1", 0), ("db.u", "i2", 0)]);
        assert_eq!(
            conflict_between(&wide, &drop_index("i9")),
            Some(Conflict::NoRetry)
        );
    }

    /// `new_txn_impl.cpp:3865-3872`: two drops of an index conflict only when
    /// they name the same table and index; the same name on another table is
    /// another index.
    #[test]
    fn dropping_an_index_conflicts_per_table() {
        let drop_index = |table: &str| TxnOp::DropIndex {
            table: table.into(),
            index: "i".into(),
        };
        assert_eq!(
            conflict_between(&drop_index("db.t1"), &drop_index("db.t1")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&drop_index("db.t1"), &drop_index("db.t2")),
            None
        );
    }

    /// `new_txn_impl.cpp:3909-3947`: dropping a table conflicts with another
    /// drop of it and with dropping its database.
    #[test]
    fn dropping_a_table_conflicts_with_its_database() {
        let drop_table = TxnOp::DropTable {
            db: "db".into(),
            table: "db.t".into(),
        };
        let drop_db = TxnOp::DropDatabase { db: "db".into() };
        assert_eq!(
            conflict_between(&drop_table, &drop_db),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&append("db.t"), &drop_table),
            Some(Conflict::NoRetry)
        );
    }

    /// `new_txn_impl.cpp:3426-3495`: an import carries the append rules
    /// **without** the rename one, because the reference overload has no
    /// `RenameTable` branch.
    #[test]
    fn an_import_conflicts_like_an_append_except_on_rename() {
        let import = TxnOp::Import {
            table: "db.t".into(),
        };
        assert_eq!(
            conflict_between(&import, &create_index("db.t", "i", &["c"])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(
                &import,
                &TxnOp::AddColumn {
                    table: "db.t".into()
                }
            ),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&import, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&import, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&import, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
        // No rename rule on this overload, unlike `Append`.
        let rename = TxnOp::RenameTable {
            db: "db".into(),
            old: "db.t".into(),
            new: "t2".into(),
        };
        assert_eq!(conflict_between(&import, &rename), None);
        assert_eq!(conflict_between(&import, &import), None);
        assert_eq!(
            conflict_between(&import, &create_index("db.u", "i", &["c"])),
            None,
            "another table's index is not this import's business"
        );
    }

    /// `new_txn_impl.cpp:4135-4203`: a delete meets a compaction at table
    /// level, a drop at table level, and a table snapshot; nothing else.
    #[test]
    fn a_delete_meets_compaction_drop_and_snapshot() {
        let rows = delete("db.t", &[1]);
        assert_eq!(
            conflict_between(&rows, &compact("db.t", &[0])),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&rows, &compact("db.u", &[0])), None);
        assert_eq!(
            conflict_between(&rows, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&rows, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&rows, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
        // A system snapshot names no table, so it covers nothing.
        assert_eq!(conflict_between(&rows, &snapshot("s", None)), None);
    }

    /// `new_txn_impl.cpp:4269-4375`: update-vs-schema and update-vs-index are
    /// table level, update-vs-delete is row level.
    #[test]
    fn an_update_meets_schema_index_and_row_level_rules() {
        let rows = update("db.t", &[1], &[0]);
        for schema in [
            TxnOp::AddColumn {
                table: "db.t".into(),
            },
            TxnOp::DropColumn {
                table: "db.t".into(),
                columns: vec!["c".into()],
            },
        ] {
            assert_eq!(
                conflict_between(&rows, &schema),
                Some(Conflict::Retry),
                "{schema:?}"
            );
        }
        assert_eq!(
            conflict_between(&rows, &create_index("db.t", "i", &["c"])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&rows, &drop_index("db.t", "i")),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&rows, &compact("db.t", &[5])),
            Some(Conflict::Retry)
        );
        // Update-vs-delete is the only row-level rule on this side.
        assert_eq!(
            conflict_between(&rows, &delete("db.t", &[1, 2])),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&rows, &delete("db.t", &[7])), None);
        assert_eq!(
            conflict_between(&rows, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&rows, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&rows, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
    }

    /// `new_txn_impl.cpp:3666-3767`: a compaction meets schema changes, index
    /// changes and row writes on the table, plus a table snapshot.
    #[test]
    fn a_compaction_meets_schema_and_snapshot() {
        let compact_one = compact("db.t", &[0, 1]);
        assert_eq!(
            conflict_between(&compact_one, &create_index("db.t", "i", &["c"])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&compact_one, &update("db.t", &[1], &[0])),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&compact_one, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&compact_one, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&compact_one, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&compact_one, &compact("db.u", &[0])),
            None,
            "another table's compaction is a different segment set"
        );
    }

    /// `new_txn_impl.cpp:4089-4098` and the dump overload: a dump conflicts
    /// with a drop of its own index or its table.
    #[test]
    fn a_dump_meets_a_drop_of_its_own_index() {
        let d = dump("db.t", "i", &[0]);
        assert_eq!(
            conflict_between(&d, &drop_index("db.t", "i")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(conflict_between(&d, &drop_index("db.t", "j")), None);
        assert_eq!(
            conflict_between(&d, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&d, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
    }

    /// `new_txn_impl.cpp:3769-3857`: creating an index conflicts with a drop
    /// of one of its columns, with writes, and with a snapshot of the table.
    #[test]
    fn creating_an_index_meets_a_drop_of_its_columns() {
        let index = create_index("db.t", "i", &["c1", "c2"]);
        assert_eq!(
            conflict_between(
                &index,
                &TxnOp::DropColumn {
                    table: "db.t".into(),
                    columns: vec!["c2".into(), "c3".into()],
                }
            ),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(
                &index,
                &TxnOp::DropColumn {
                    table: "db.t".into(),
                    columns: vec!["c3".into()],
                }
            ),
            None,
            "a disjoint column set is not this index's business"
        );
        assert_eq!(
            conflict_between(&index, &create_index("db.t", "i", &["c"])),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&index, &create_index("db.t", "j", &["c"])),
            None
        );
        let import = TxnOp::Import {
            table: "db.t".into(),
        };
        assert_eq!(conflict_between(&index, &import), Some(Conflict::Retry));
        assert_eq!(
            conflict_between(&index, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&index, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&index, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
    }

    /// `new_txn_impl.cpp:3859-3907`: dropping an index meets another drop of
    /// it, its table, its database, and a snapshot of the table.
    #[test]
    fn dropping_an_index_meets_its_table_and_snapshot() {
        let d = drop_index("db.t", "i");
        assert_eq!(
            conflict_between(&d, &drop_index("db.t", "i")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&d, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&d, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&d, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
    }

    /// `new_txn_impl.cpp:4205-4267`: a rename meets another rename from the
    /// same old name, a drop, and a snapshot of either name.
    #[test]
    fn a_rename_meets_a_snapshot_of_either_name() {
        let rename = TxnOp::RenameTable {
            db: "db".into(),
            old: "db.t".into(),
            new: "t2".into(),
        };
        let other = TxnOp::RenameTable {
            db: "db".into(),
            old: "db.t".into(),
            new: "t3".into(),
        };
        assert_eq!(conflict_between(&rename, &other), Some(Conflict::NoRetry));
        assert_eq!(
            conflict_between(&rename, &drop_table("db", "db.t")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&rename, &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        // `new` is the bare name the executor stores, `old` is qualified.
        assert_eq!(
            conflict_between(&rename, &snapshot("s", Some("db.t"))),
            Some(Conflict::Retry)
        );
        // An in-flight DML on `old` forces `RenameTable` to retry so the DML's
        // bottom half finishes before `TableEntry` moves to `new`.
        assert_eq!(
            conflict_between(
                &rename,
                &TxnOp::Append {
                    table: "db.t".into()
                }
            ),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(
                &rename,
                &TxnOp::Append {
                    table: "other_db.t".into()
                }
            ),
            None
        );
        assert_eq!(
            conflict_between(&rename, &snapshot("s", Some("t2"))),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&rename, &snapshot("s", Some("t9"))), None);
    }

    /// `new_txn_impl.cpp:4377-4534`: two snapshots with one name conflict, a
    /// cleanup waits for any snapshot, and database drops serialise on the
    /// name.
    #[test]
    fn snapshots_and_database_drops_serialise_on_the_name() {
        assert_eq!(
            conflict_between(&snapshot("s", None), &snapshot("s", Some("db.t"))),
            Some(Conflict::NoRetry)
        );
        assert_eq!(
            conflict_between(&snapshot("s", None), &snapshot("t", None)),
            None
        );
        assert_eq!(
            conflict_between(&snapshot("s", None), &TxnOp::Cleanup),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(&drop_db("db"), &drop_db("db")),
            Some(Conflict::NoRetry)
        );
        assert_eq!(conflict_between(&drop_db("db"), &drop_db("other")), None);
        // A database drop has no rule against a snapshot.
        assert_eq!(conflict_between(&drop_db("db"), &snapshot("s", None)), None);
    }

    /// The schema-change side only retries an append or an import on the same
    /// table, and matches the bare name of a qualified one.
    #[test]
    fn a_schema_change_retries_an_in_flight_append() {
        let drop_column = TxnOp::DropColumn {
            table: "db.t".into(),
            columns: vec!["c".into()],
        };
        assert_eq!(
            conflict_between(&drop_column, &append("db.t")),
            Some(Conflict::Retry)
        );
        assert_eq!(
            conflict_between(
                &drop_column,
                &TxnOp::Import {
                    table: "db.t".into()
                }
            ),
            Some(Conflict::Retry)
        );
        assert_eq!(conflict_between(&drop_column, &append("db.u")), None);
        // Two schema changes are serialised by the catalog, not here.
        assert_eq!(
            conflict_between(
                &drop_column,
                &TxnOp::AddColumn {
                    table: "db.t".into()
                }
            ),
            None
        );
    }
}
