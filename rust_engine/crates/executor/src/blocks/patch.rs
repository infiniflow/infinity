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

//! Column-level sparse patches for in-place `UPDATE`.
//!
//! An `UPDATE` that only touches columns no index reads may keep every row id
//! and rewrite no row: it records the changed cells in a per-table
//! [`PatchJournal`] and readers overlay them on the decoded block. A
//! checkpoint folds the cells into the block files it rewrites
//! (`write_blocks_mode`), so the journal is bounded by the rows changed since
//! the last checkpoint that covered them.
//!
//! Visibility is the same timestamp rule as the block's `version` file: a cell
//! committed at `ts` is visible at `read_ts` when `ts <= read_ts`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use expression::Value;

use super::Engine;

/// One patched cell: a column of one row carrying the value committed at `ts`.
#[derive(Debug, Clone)]
pub(crate) struct PatchCell {
    pub(crate) column_id: u64,
    pub(crate) ts: u64,
    pub(crate) value: Value,
}

/// Sparse overlay of committed in-place `UPDATE`s, keyed by row id.
#[derive(Debug, Default)]
pub(crate) struct PatchJournal {
    /// Row id -> cells (one per column id, holding the newest committed value).
    rows: HashMap<u64, Vec<PatchCell>>,
    /// Column id -> number of cells holding that column.
    columns: HashMap<u64, usize>,
    cells: usize,
    /// Approximate heap + struct bytes the journal holds, for diagnostics and
    /// memory-pressure decisions.
    bytes: usize,
}

/// Approximate in-memory charge of one cell: its `PatchCell` slot plus any
/// heap payload (a `VARCHAR`/`JSON` value's text). Other patchable scalar
/// values are inline in `Value`.
fn cell_bytes(value: &Value) -> usize {
    let payload = match value {
        Value::Str(s) => s.len(),
        _ => 0,
    };
    std::mem::size_of::<PatchCell>().saturating_add(payload)
}

/// Shared per-table patch journal. Cloned cheaply so a decode fan-out can hold
/// one without the table registry lock.
pub(crate) type PatchHandle = Arc<RwLock<PatchJournal>>;

impl PatchJournal {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cells == 0
    }

    /// Approximate number of bytes the journal holds.
    #[allow(dead_code)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Whether any cell of `column_id` is recorded.
    pub(crate) fn has_column(&self, column_id: u64) -> bool {
        self.columns.get(&column_id).is_some_and(|n| *n > 0)
    }

    /// The newest cell of `(row, column_id)` visible at `read_ts`.
    #[allow(dead_code)]
    pub(crate) fn get(&self, row: u64, column_id: u64, read_ts: u64) -> Option<&Value> {
        let cells = self.rows.get(&row)?;
        cells
            .iter()
            .filter(|c| c.column_id == column_id && c.ts <= read_ts)
            .max_by_key(|c| c.ts)
            .map(|c| &c.value)
    }

    /// The cells of one row (all columns, all timestamps).
    pub(crate) fn row_cells(&self, row: u64) -> Option<&[PatchCell]> {
        self.rows.get(&row).map(Vec::as_slice)
    }

    /// Records `value` for `(row, column_id)` committed at `ts`.
    ///
    /// Every committed version is kept until a checkpoint folds it: a reader
    /// whose `read_ts` lies between two updates of the same cell must still
    /// see the earlier one, not the block's pre-update value. A second record
    /// at the same `ts` replaces the first (a re-applied frame is idempotent).
    pub(crate) fn put(&mut self, row: u64, column_id: u64, value: Value, ts: u64) {
        let cells = self.rows.entry(row).or_default();
        if let Some(cell) = cells
            .iter_mut()
            .find(|c| c.column_id == column_id && c.ts == ts)
        {
            let old = cell_bytes(&cell.value);
            let new = cell_bytes(&value);
            self.bytes = self.bytes.saturating_sub(old).saturating_add(new);
            cell.value = value;
            return;
        }
        self.bytes = self.bytes.saturating_add(cell_bytes(&value));
        cells.push(PatchCell {
            column_id,
            ts,
            value,
        });
        self.cells += 1;
        *self.columns.entry(column_id).or_insert(0) += 1;
    }

    /// The newest timestamp among the cells, `0` when empty.
    #[allow(dead_code)]
    pub(crate) fn max_ts(&self) -> u64 {
        self.rows
            .values()
            .flatten()
            .map(|c| c.ts)
            .max()
            .unwrap_or(0)
    }

    /// Calls `f(row, ts)` for every row that holds a cell at or below `bound`,
    /// with `ts` the newest such cell's timestamp.
    pub(crate) fn for_each_folded(&self, bound: u64, mut f: impl FnMut(u64, u64)) {
        for (row, cells) in &self.rows {
            if let Some(ts) = cells.iter().filter(|c| c.ts <= bound).map(|c| c.ts).max() {
                f(*row, ts);
            }
        }
    }

    /// Removes the cells with `ts <= bound` from `rows` (the rows a block
    /// rewrite has materialised). Returns the number of cells removed.
    pub(crate) fn fold_rows(&mut self, rows: &[u64], bound: u64) -> usize {
        let mut removed = 0usize;
        for row in rows {
            let Some(cells) = self.rows.get_mut(row) else {
                continue;
            };
            let before = cells.len();
            let mut freed = 0usize;
            cells.retain(|c| {
                let keep = c.ts > bound;
                if !keep {
                    freed = freed.saturating_add(cell_bytes(&c.value));
                    if let Some(n) = self.columns.get_mut(&c.column_id) {
                        *n = n.saturating_sub(1);
                    }
                }
                keep
            });
            self.bytes = self.bytes.saturating_sub(freed);
            removed += before - cells.len();
            if cells.is_empty() {
                self.rows.remove(row);
            }
        }
        self.cells = self.cells.saturating_sub(removed);
        self.columns.retain(|_, n| *n > 0);
        removed
    }

    /// Drops every cell whose row id does not satisfy `keep_row` (a segment a
    /// compaction or a drop retired). Returns the number of cells removed.
    pub(crate) fn prune_rows(&mut self, mut keep_row: impl FnMut(u64) -> bool) -> usize {
        // used by reclaim (`Engine::prune_retired_patches`) and tests

        let mut removed = 0usize;
        let mut freed = 0usize;
        self.rows.retain(|row, cells| {
            if keep_row(*row) {
                return true;
            }
            removed += cells.len();
            for c in cells.iter() {
                freed = freed.saturating_add(cell_bytes(&c.value));
                if let Some(n) = self.columns.get_mut(&c.column_id) {
                    *n = n.saturating_sub(1);
                }
            }
            false
        });
        self.bytes = self.bytes.saturating_sub(freed);
        self.cells = self.cells.saturating_sub(removed);
        self.columns.retain(|_, n| *n > 0);
        removed
    }

    #[allow(dead_code)]
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.columns.clear();
        self.cells = 0;
        self.bytes = 0;
    }
}

/// A snapshot view of a [`PatchJournal`] at one read timestamp.
///
/// `Copy` so it can be handed to every decode entry point without cloning the
/// journal; an empty view is `None` at the call site so a table without patches
/// pays nothing.
#[derive(Clone, Copy)]
pub(crate) struct PatchRead<'a> {
    pub(crate) journal: &'a PatchJournal,
    pub(crate) read_ts: u64,
}

impl<'a> PatchRead<'a> {
    pub(crate) fn new(journal: &'a PatchJournal, read_ts: u64) -> Self {
        Self { journal, read_ts }
    }

    pub(crate) fn has_column(&self, column_id: u64) -> bool {
        self.journal.has_column(column_id)
    }

    pub(crate) fn row(&self, row: u64) -> Option<&'a [PatchCell]> {
        self.journal.row_cells(row)
    }

    pub(crate) fn get(&self, row: u64, column_id: u64) -> Option<&'a Value> {
        let cells = self.row(row)?;
        Self::pick(cells, column_id, self.read_ts)
    }

    /// The newest visible cell of `column_id` in one row's cells.
    pub(crate) fn pick(cells: &'a [PatchCell], column_id: u64, read_ts: u64) -> Option<&'a Value> {
        cells
            .iter()
            .filter(|c| c.column_id == column_id && c.ts <= read_ts)
            .max_by_key(|c| c.ts)
            .map(|c| &c.value)
    }
}

impl Engine {
    /// The table's patch journal (a fresh empty handle for a table the engine
    /// has not registered yet).
    pub(crate) fn patch_handle(&self, table: &str) -> PatchHandle {
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        tables
            .get(&tkey)
            .map(|entry| Arc::clone(&entry.patches))
            .unwrap_or_default()
    }

    /// The timestamp up to which a block rewrite may fold patches into the
    /// file: no reader with an older `read_ts` may still exist, or it would
    /// start seeing the folded value.
    ///
    /// `bound_ts` is the write's own visibility bound; an open transaction's
    /// `begin_ts` caps it too (a statement of that transaction may read at its
    /// snapshot timestamp), and every active read scope in this process caps it
    /// as a statement started before a commit must not see that commit.
    pub(crate) fn patch_fold_ts(&self, bound_ts: u64) -> u64 {
        let mut fold = bound_ts;
        let alive = self.txn.oldest_alive_ts();
        if alive > 0 {
            fold = fold.min(alive);
        }
        if let Some(oldest) = self.oldest_active_read_ts() {
            fold = fold.min(oldest);
        }
        fold
    }

    /// Registers one active statement read at `ts`; the guard unregisters on
    /// drop. `u64::MAX` (no read scope) is not recorded.
    pub(crate) fn begin_read(&self, ts: u64) -> crate::engine::state::ActiveReadGuard {
        crate::engine::state::ActiveReadGuard::enter(Arc::clone(&self.inner.active_reads), ts)
    }

    /// The oldest `read_ts` a live statement of this engine holds.
    pub(crate) fn oldest_active_read_ts(&self) -> Option<u64> {
        self.inner
            .active_reads
            .lock()
            .ok()
            .and_then(|reads| reads.keys().next().copied())
    }

    /// Records committed patch cells in the table's journal at `ts`.
    ///
    /// Runs in the commit's bottom half (under the table's bottom gate), so the
    /// block writer never folds a cell that is not yet visible.
    pub(crate) fn note_patched_cells(&self, table: &str, cells: &[(u64, u64, Value)], ts: u64) {
        if cells.is_empty() {
            return;
        }
        let tkey = self.table_key(table);
        let handle = {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            Arc::clone(&entry.patches)
        };
        let journal_bytes = {
            let mut journal = handle.write().unwrap();
            for (row, column_id, value) in cells {
                journal.put(*row, *column_id, value.clone(), ts);
            }
            journal.bytes()
        };
        let mut tables = self.tables.lock().unwrap();
        if let Some(entry) = tables.get_mut(&tkey) {
            entry.note_write();
        }
        drop(tables);
        // Over the configured journal budget, ask the memory governor for a
        // reclaim pass: its unsealed dump rewrites the affected blocks (folding
        // the cells that the safe watermark allows) instead of waiting for the
        // next periodic checkpoint.
        if journal_bytes > 0 && journal_bytes >= self.patch_memory_budget() {
            self.context
                .unsealed_reclaim_requested
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Removes the cells with `ts <= bound` from `rows`, after their block was
    /// rewritten with the patched values.
    pub(crate) fn fold_patches(&self, table: &str, rows: &[u64], bound: u64) -> usize {
        if rows.is_empty() {
            return 0;
        }
        let handle = self.patch_handle(table);
        let folded = handle.write().unwrap().fold_rows(rows, bound);
        folded
    }

    /// Runs `f` with the table's patch overlay at `read_ts`, or `None` when the
    /// journal is empty (a table without patches pays no per-cell lookup).
    pub(crate) fn with_patch_view<R>(
        &self,
        table: &str,
        read_ts: u64,
        f: impl FnOnce(Option<PatchRead<'_>>) -> R,
    ) -> R {
        let handle = self.patch_handle(table);
        let guard = handle.read().unwrap();
        let view = (!guard.is_empty()).then(|| PatchRead::new(&guard, read_ts));
        f(view)
    }

    /// Number of recorded patch cells of `table` (tests and diagnostics).
    #[cfg(test)]
    pub(crate) fn patch_cell_count(&self, table: &str) -> usize {
        self.patch_handle(table).read().unwrap().cells
    }

    /// Approximate bytes held by `table`'s patch journal (diagnostics/tests).
    #[cfg(test)]
    pub(crate) fn patch_bytes(&self, table: &str) -> usize {
        self.patch_handle(table).read().unwrap().bytes()
    }

    /// Drops patch cells whose row id belongs to a segment no longer live in
    /// its table (a compaction moved every row into a new segment and the old
    /// segment's files are being reclaimed, or were already reclaimed). The
    /// new segment's block files already carry the materialised cells.
    pub(crate) fn prune_retired_patch_cells(&self) {
        // A reader still on an old snapshot may need a retired segment's
        // journal cell (the rows moved to a new segment under new ids): keep
        // every retired cell until no statement or transaction can read one.
        if self.oldest_active_read_ts().is_some() || self.txn.oldest_alive_ts() != 0 {
            return;
        }
        let tables = self.tables.lock().unwrap();
        for entry in tables.values() {
            if entry.segments.is_empty() {
                continue;
            }
            let live: std::collections::HashSet<u32> = entry.segments.keys().copied().collect();
            let mut journal = entry.patches.write().unwrap();
            if journal.is_empty() {
                continue;
            }
            journal.prune_rows(|row| live.contains(&((row >> 32) as u32)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_follows_commit_ts() {
        let mut j = PatchJournal::new();
        j.put(7, 100, Value::Int(1), 10);
        j.put(7, 100, Value::Int(2), 20);
        assert_eq!(j.get(7, 100, 5), None);
        assert_eq!(j.get(7, 100, 10), Some(&Value::Int(1)));
        assert_eq!(j.get(7, 100, 19), Some(&Value::Int(1)));
        assert_eq!(j.get(7, 100, 20), Some(&Value::Int(2)));
        // Another column of the same row is independent.
        assert_eq!(j.get(7, 101, 20), None);
        // Another row is independent.
        assert_eq!(j.get(8, 100, 20), None);
    }

    #[test]
    fn a_later_update_of_the_same_cell_keeps_the_earlier_version() {
        let mut j = PatchJournal::new();
        j.put(3, 9, Value::Int(1), 10);
        j.put(3, 9, Value::Int(2), 20);
        // A reader between the two commits sees the first update, and one at
        // the second commit's ts sees the second.
        assert_eq!(j.get(3, 9, 15), Some(&Value::Int(1)));
        assert_eq!(j.get(3, 9, 20), Some(&Value::Int(2)));
        // A re-applied frame (same ts) replaces rather than duplicates.
        j.put(3, 9, Value::Int(2), 20);
        assert_eq!(j.row_cells(3).unwrap().len(), 2);
        assert_eq!(j.max_ts(), 20);

        // 100 updates keep 100 versions until a fold collapses them to one.
        let mut j = PatchJournal::new();
        for k in 1..=100u64 {
            j.put(3, 9, Value::Int(k as i64), k * 2);
        }
        assert_eq!(j.row_cells(3).unwrap().len(), 100);
        assert_eq!(j.max_ts(), 200);
        assert_eq!(j.get(3, 9, u64::MAX), Some(&Value::Int(100)));
        assert_eq!(j.fold_rows(&[3], 198), 99);
        assert_eq!(j.row_cells(3).unwrap().len(), 1);
        assert_eq!(j.get(3, 9, 198), None);
        assert_eq!(j.get(3, 9, u64::MAX), Some(&Value::Int(100)));
    }

    #[test]
    fn fold_keeps_cells_newer_than_the_watermark() {
        let mut j = PatchJournal::new();
        j.put(1, 5, Value::Int(10), 4);
        j.put(2, 5, Value::Int(20), 8);
        let mut folded = Vec::new();
        j.for_each_folded(5, |row, ts| folded.push((row, ts)));
        assert_eq!(folded, vec![(1, 4)]);
        assert_eq!(j.fold_rows(&[1, 2], 5), 1);
        assert_eq!(j.get(1, 5, u64::MAX), None);
        assert_eq!(j.get(2, 5, u64::MAX), Some(&Value::Int(20)));
        assert!(j.has_column(5));
        assert_eq!(j.fold_rows(&[2], 5), 0);
        assert_eq!(j.fold_rows(&[2], 8), 1);
        assert!(j.is_empty());
        assert!(!j.has_column(5));
    }

    #[test]
    fn bytes_follow_puts_replacements_and_folds() {
        let mut j = PatchJournal::new();
        assert_eq!(j.bytes(), 0);
        let one = cell_bytes(&Value::Int(1));
        j.put(1, 5, Value::Int(1), 10);
        assert_eq!(j.bytes(), one);
        // A same-ts replacement swaps the charge, not adds it.
        j.put(1, 5, Value::Str("abcdef".into()), 10);
        let long = cell_bytes(&Value::Str("abcdef".into()));
        assert_eq!(j.bytes(), long);
        j.put(1, 5, Value::Str("ab".into()), 10);
        let short = cell_bytes(&Value::Str("ab".into()));
        assert_eq!(j.bytes(), short);
        assert!(long > short && short > 0);
        // A new version adds; folding it frees exactly its charge.
        j.put(2, 5, Value::Int(3), 20);
        assert_eq!(j.bytes(), short + one);
        assert_eq!(j.fold_rows(&[2], 20), 1);
        assert_eq!(j.bytes(), short);
        assert_eq!(j.prune_rows(|row| row == 99), 1);
        assert_eq!(j.bytes(), 0);
        assert_eq!(j.bytes(), 0);
        j.put(4, 5, Value::Int(1), 30);
        assert!(j.bytes() > 0);
        j.clear();
        assert_eq!(j.bytes(), 0);
    }

    #[test]
    fn prune_drops_retired_segments() {
        let mut j = PatchJournal::new();
        j.put((1u64 << 32) | 3, 1, Value::Int(1), 6);
        j.put((2u64 << 32) | 4, 1, Value::Int(2), 8);
        assert_eq!(j.prune_rows(|row| row >> 32 == 2), 1);
        assert_eq!(j.get((1u64 << 32) | 3, 1, u64::MAX), None);
        assert_eq!(j.get((2u64 << 32) | 4, 1, u64::MAX), Some(&Value::Int(2)));
        assert_eq!(j.max_ts(), 8);
    }
}
