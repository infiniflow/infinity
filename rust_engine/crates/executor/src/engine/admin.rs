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

use super::*;
use crate::engine::pg_compat::materialization;

fn reserve_display_row(columns: usize, text: usize) -> Result<()> {
    // The values and the columnar result both need room for the text.
    // Each fixed-width field also has room for a formatted integer or label.
    materialization::reserve(
        size_of::<Vec<Value>>()
            .saturating_add(columns.saturating_mul(size_of::<Value>() + 32))
            .saturating_add(text)
            .saturating_mul(2),
    )
}

fn merged_index_skipped(index_type: &str) -> bool {
    crate::is_secondary_kind(index_type)
        || index_type.eq_ignore_ascii_case("FULLTEXT")
        || index_type.eq_ignore_ascii_case("SPANN")
}

fn checkpoint_mark(profile: bool, phase: &mut std::time::Instant, name: &str) {
    super::phase_mark("checkpoint", profile, phase, name);
}

/// Whether a SPANN segment needs a full rebuild: its chain no longer covers
/// the segment's physical extent, it has more live chunks than `max_open`, or
/// its tombstoned rows are at least `dead_percent` of its live rows.
pub(crate) fn spann_segment_needs_rebuild(
    rows: u64,
    prefix: Option<u64>,
    live_chunks: usize,
    dead: u64,
    max_open: usize,
    dead_percent: u64,
) -> bool {
    let gap = match prefix {
        Some(end) => end != rows,
        None => true,
    };
    let over_cap = live_chunks > max_open;
    let dead = dead.min(rows);
    let live = rows.saturating_sub(dead);
    let dead_share = live > 0 && dead.saturating_mul(100) >= live.saturating_mul(dead_percent);
    gap || over_cap || dead_share
}

impl Engine {
    /// The upper bound a checkpoint writes at: the last commit whose bottom half
    /// finished (`NewTxnManager::current_ts_`, the checkpoint's `begin_ts`).
    ///
    /// Everything at or below it is in the block buffer, so a block's rows form
    /// a dense prefix; everything above it belongs to a transaction a reader at
    /// this ts could not see either.
    pub(crate) fn checkpoint_ts(&self) -> u64 {
        self.txn.current_ts()
    }

    /// Merges the segments `NewCompactionAlg` picks into one new segment: their
    /// live rows are re-keyed contiguously from the new segment's base row id,
    /// their tombstones are dropped, and every other segment is left exactly as
    /// it was.
    ///
    /// The reference (`NewTxn::Compact`) writes the merged rows into a fresh
    /// segment whose id is one past the highest existing segment id; the source
    /// segments become garbage that `Cleanup` reclaims. Mirroring that here
    /// keeps the segment ids the reference's fixtures assert (`{2}` after two
    /// imports are compacted, `{3}` after compacting `{2}`, and so on).
    /// `ManualCompactTask` hands `PhysicalCompact` the candidates
    /// `NewCompactionAlg` picked (`physical_compact_impl.cpp:36`). When it
    /// picks nothing the reference opens **no** transaction and leaves the
    /// directory untouched; merging anyway would move every row and spend a
    /// timestamp it never spends.
    pub async fn compact_table(&self, table: &str) -> Result<()> {
        let candidates = self.compaction_candidates(table);
        if candidates.is_empty() {
            return Ok(());
        }
        let built: std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> =
            Box::pin(self.compact_segments(table, &candidates));
        built.await
    }

    /// `NewTxn::Compact`: merge every segment of `table` into one new segment.
    ///
    /// This is the primitive the reference's compaction *tests* drive directly
    /// (`TestTxnCompact` calls `NewTxn::Compact` with explicit segment ids), so
    /// it merges unconditionally — even a single segment, which the manual and
    /// periodic tasks would never choose.
    pub async fn compact_all_segments(&self, table: &str) -> Result<()> {
        let all = self.segment_ids(table).await;
        self.compact_segments(table, &all).await
    }

    /// `NewTxn::OptimizeIndex` for the full-text indexes of `table`
    /// (`new_txn_index_impl.cpp:332-370` → `OptimizeFtIndex`, `:2179-2270`):
    /// merges each index's chunk list into a single
    /// `ft_{base:016x}_{rows:x}` chunk.
    ///
    /// No row moves — this only rewrites the inverted index's files, which is
    /// why the reference calls it from `OptimizeIndex` and not from `Compact`
    /// (`Compact` re-writes indexes from rows instead). Returns how many chunk
    /// merges happened; an index with one chunk costs nothing.
    ///
    /// The gate is a `tokio::sync::Mutex`, so waiting for it has to be an
    /// `.await`. A synchronous wrapper that bridged the wait with
    /// `scheduler::block_on` used to exist and was a deadlock: on a runtime
    /// worker that call is a park/unpark loop holding the worker, and an insert
    /// that owns the gate can only finish on that same worker - the optimizer
    /// then waits for itself (observed as a background optimize that never
    /// returns, with every client of the table stuck behind it).
    /// Public for embedders and the scale probe. **Await it inside the
    /// runtime**: it takes the table's batch gate, which an insert may hold
    /// across its own awaits, so bridging it from a runtime worker with
    /// `block_on` deadlocks (see the note above).
    pub async fn optimize_fulltext_async(&self, table: &str) -> Result<usize> {
        self.ensure_writable()?;
        let gate = self.batch_gate(table);
        let _batch = gate.lock().await;
        self.optimize_fulltext_locked(table).await
    }

    /// The body [`Self::optimize_fulltext_async`] runs: the gate is held.
    async fn optimize_fulltext_locked(&self, table: &str) -> Result<usize> {
        let key = self.table_key(table);
        // **The catalog is the input**, exactly as in the reference: a merge
        // reads `SegmentIndexMeta`'s chunk ids (`OptimizeFtIndex`,
        // `new_txn_index_impl.cpp:2193-2245`) and never a memory index. Walking
        // only the cached indexes left every index of a process that had not
        // answered a query on the column yet unmerged - a reopened engine kept
        // its chunk list fragmented for good, because nothing but a `MATCH` or a
        // `filter_fulltext` ever loads the cache.
        let catalog_indexes: Vec<(u64, String)> = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            .map(|im| (im.id, im.column))
            .collect();
        if catalog_indexes.is_empty() {
            return Ok(0);
        }
        // Clone the handles while the `tables` guard is held, then drop it before
        // taking any index write lock. `text_index_for` takes `tables` first and
        // the index second, so waiting for an index lock with `tables` held is the
        // reverse order and can deadlock a concurrent seal or query.
        let cached: Vec<(u64, SharedTextIndex)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&key)
                .map(|entry| entry.text.iter().map(|(id, v)| (*id, v.clone())).collect())
                .unwrap_or_default()
        };
        // A merge is the only point at which the postings of a deleted row can
        // be reclaimed (a chunk is immutable once published), so it takes the
        // table's deleted rows with it.
        let deleted = self.tombstone_set(table)?;
        if crate::engine::text_index::ft_trace_enabled(&self.table_key(table)) {
            common::log_info!(
                "[FT] optimize_fulltext_locked {table} indexes={} cached={}",
                catalog_indexes.len(),
                cached.len()
            );
        }
        let mut merges = 0;
        for (index_id, column) in catalog_indexes {
            let shared = cached
                .iter()
                .find(|(id, _)| *id == index_id)
                .map(|(_, shared)| shared.clone());
            match shared {
                Some(index) => {
                    // The merge rewrites whole chunks and fsyncs every file it
                    // writes, which `optimize_text_index_unlocked` already
                    // moves to the blocking pool (`TextIndex::merge_runs`) on
                    // its own - wrapping it again would hand a blocking thread
                    // to a function whose job is to wait for one.
                    let done = crate::engine::state::optimize_text_index_unlocked(&index, &deleted)
                        .await?;
                    if done == 0 {
                        continue;
                    }
                    merges += done;
                    if crate::engine::text_index::ft_trace_enabled(&self.table_key(table)) {
                        common::log_info!(
                            "[FT] {table}.{column} optimize merged {done}, republishing records"
                        );
                    }
                    // The merge replaced chunks: the catalog's chunk list is what
                    // a reader maps, so it has to name the merged chunk and stop
                    // naming the sources the merge deleted (`OptimizeFtIndex` ->
                    // `RemoveChunkIDs`).
                    self.republish_text_chunks(table, index_id, &column).await;
                }
                None => {
                    // No cache entry: map the chunk list from the catalog, merge
                    // it, and publish the result. Nothing is loaded back into
                    // `tables`, so an optimize tick over a large catalog does not
                    // turn into a resident index per column.
                    let Some(root) = self.fulltext_index_root_of(table, index_id) else {
                        continue;
                    };
                    let chunks = self.fulltext_catalog_chunks_of(table, index_id)?;
                    if chunks.len() < 2 {
                        continue;
                    }
                    let dir = root.to_string_lossy().into_owned();
                    // The merge itself is the blocking part, and it is moved
                    // to the pool inside `merge_text_index_from_catalog` (the
                    // `TextIndex::merge_runs` call); wrapping it again would
                    // hand a blocking thread to a function that waits on one.
                    let (done, held): (usize, Vec<crate::engine::text_index::HeldTextChunk>) =
                        crate::engine::state::merge_text_index_from_catalog(
                            &dir, &chunks, &deleted,
                        )
                        .await?;
                    if done == 0 || held.is_empty() {
                        continue;
                    }
                    merges += done;
                    if crate::engine::text_index::ft_trace_enabled(&self.table_key(table)) {
                        common::log_info!(
                            "[FT] {table}.{column} optimize merged {done} (uncached), \
                             republishing records"
                        );
                    }
                    self.republish_text_chunks_of(table, index_id, &column, &held);
                }
            }
        }
        Ok(merges)
    }

    /// Rewrites one full-text index's chunk records from the chunks it holds
    /// now.
    ///
    /// A merge retires its sources and writes one new chunk, so the record list
    /// has to be replaced: `RemoveChunkIDs` + `AddNewChunkIndex1`, exactly what
    /// `OptimizeFtIndex` does. The replacement is built **from the catalog**:
    /// a chunk whose `base_name` already has a record keeps its id, and only a
    /// chunk no record names yet (the merged one) takes the id
    /// `GetAndSetNextChunkID` hands out. Counting files instead would name the
    /// merged chunk after the first source's id and hand that id out twice.
    pub(crate) async fn republish_text_chunks(&self, table: &str, index_id: u64, column: &str) {
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.table_meta_lookup(&qualified) else {
            return;
        };
        if crate::engine::text_index::ft_trace_enabled(&qualified) {
            common::log_info!(
                "[FT] republish {qualified}.{column} idx={index_id} tbl={}",
                meta.id
            );
        }
        let key = self.table_key(&qualified);
        // The handle is cloned out of `tables` and the guard dropped before the
        // index is awaited: a `std::sync::MutexGuard` may not cross an await.
        let shared = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&key)
                .and_then(|entry| entry.text.get(&index_id).cloned())
        };
        let held: Vec<(u32, String, u64, u64, u64)> = match shared {
            Some(shared) => {
                let index = shared.read().await;
                index
                    .reader
                    .segments
                    .iter()
                    .map(|s: &crate::engine::text_index::SealedSegment| {
                        let base_row_id = s.reader.base_row_id();
                        (
                            (base_row_id >> 32) as u32,
                            s.reader.base_name().to_string(),
                            base_row_id,
                            u64::from(s.docs),
                            s.total_len,
                        )
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        self.republish_text_chunks_of(&qualified, index_id, column, &held);
    }

    /// [`Self::republish_text_chunks`] with the chunk list the merge produced,
    /// for a merge that ran on an index **not** held in the cache
    /// ([`crate::engine::state::merge_text_index_from_catalog`]).
    ///
    /// `held` is `(segment, base_name, base_row_id, row_count, term_count)` per
    /// chunk the index holds now.
    fn table_segment_set(&self, table: &str) -> Option<(String, catalog::layout::SegmentSet)> {
        let qualified = self.qualified_table(table);
        let meta = self.table_meta_lookup(&qualified).ok().flatten()?;
        let set = catalog::layout::SegmentSet {
            db_id: self.database_id_of(&qualified).to_string(),
            table_id: meta.id.to_string(),
            segments: Vec::new(),
        };
        Some((qualified, set))
    }

    pub(crate) fn republish_text_chunks_of(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
        held: &[(u32, String, u64, u64, u64)],
    ) {
        let Some((qualified, set)) = self.table_segment_set(table) else {
            return;
        };
        let existing = self
            .read_index_chunks_of(&set.db_id, &set.table_id, &index_id.to_string())
            .unwrap_or_default();
        // The ids each surviving `base_name` already owns; only a chunk no
        // record names (the merged one) takes a fresh id from the counter.
        //
        // The counter is **per segment** (`SegmentIndexMeta::next_chunk_id`), so
        // it is read lazily for the segment being allocated: taking segment 0's
        // value and handing it to every segment restarts a segment that had
        // already used 0..19 at 0, and the new chunk overwrote one of its
        // files.
        let mut next_by_segment: std::collections::HashMap<u32, u32> = Default::default();
        let mut by_base: std::collections::HashMap<String, u32> = Default::default();
        for (_, chunks) in &existing {
            for (id, info) in chunks {
                if !info.base_name.is_empty() {
                    by_base.insert(info.base_name.clone(), *id as u32);
                }
            }
        }
        let mut per_segment: std::collections::BTreeMap<u32, Vec<catalog::layout::IndexChunk>> =
            Default::default();
        let ts = self.txn.current_ts().max(1);
        for (segment, base_name, base_row_id, row_count, term_count) in held {
            let chunk_id = match by_base.get(base_name) {
                Some(id) => *id,
                None => {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        next_by_segment.entry(*segment)
                    {
                        // Taken once per segment, atomically: `next_by_segment`
                        // then hands out consecutive ids without touching the
                        // catalog again.
                        let Ok(first) = self.storage.catalog.take_next_chunk_id(
                            &set.db_id,
                            &set.table_id,
                            index_id,
                            *segment,
                        ) else {
                            continue;
                        };
                        slot.insert(first);
                    }
                    let next = next_by_segment.get_mut(segment).expect("just inserted");
                    let id = *next;
                    *next += 1;
                    id
                }
            };
            per_segment
                .entry(*segment)
                .or_default()
                .push(catalog::layout::IndexChunk {
                    chunk_id,
                    base_name: base_name.clone(),
                    base_row_id: *base_row_id,
                    row_count: *row_count,
                    term_count: *term_count,
                    index_size: 0,
                    commit_ts: ts,
                });
        }
        // The segments the merge emptied keep no chunks at all
        // (`RemoveChunkIDs` on the last one).
        let mut segments: std::collections::BTreeSet<u32> =
            existing.iter().map(|(s, _)| *s).collect();
        segments.extend(per_segment.keys().copied());
        for segment in segments {
            let chunks = per_segment.remove(&segment).unwrap_or_default();
            if let Err(error) = catalog::layout::replace_segment_chunks(
                self.storage.catalog.store().as_ref(),
                &set,
                index_id,
                segment,
                &chunks,
            ) {
                common::log_warn!(
                    "[FT] republish {qualified}.{column} idx {index_id} seg {segment}: {error}"
                );
            }
        }
    }

    /// `PopulateIndex(…, DumpIndexCause::kCompact)` for every index after a
    /// merge: the merged segment gets its own chunk and the chunks of the
    /// source segments leave the index's list.
    ///
    /// The reader maps the catalog's chunk list, so a source segment's chunk
    /// (whose row ids the merge retired) must stop being listed; leaving it in
    /// would map postings onto rows nothing owns, and a query over them answers
    /// with rows the fetch cannot resolve. This is the reference's
    /// `CompactTxnStore::deprecate_ids_in_segments_` (`base_txn_store_impl.cpp`
    /// `ToWalEntry`, `kCompact`).
    async fn populate_compacted_indexes(
        &self,
        table: &str,
        merged_segment: u32,
        sources: &[u32],
        compact_ts: u64,
    ) {
        #[cfg(test)]
        crate::engine::statements::run_compaction_window_hook(table, "records");
        // Every record this pass writes carries the compaction's ts
        // (`PopulateIndex(…, kCompact)` runs inside the transaction, so
        // `current_ts()` - still the previous commit here - is not it).
        crate::engine::with_chunk_ts(compact_ts, async {
            let table = table.to_owned();
            let _ = self
                .flush_leaf(move |engine| {
                    engine.populate_secondary_indexes(&table);
                    Ok(())
                })
                .await;
        })
        .await;
        let qualified = self.qualified_table(table);
        let Ok(indexes) = self.storage.catalog.indexes_of_table(&qualified) else {
            return;
        };
        let key = self.table_key(&qualified);
        for im in indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("FULLTEXT"))
        {
            // Build the merged segment's chunk from its rows, then drop every
            // other segment's chunks.
            // A block, not a temporary chain: the `std::sync::MutexGuard` from
            // `tables.lock()` lives until the end of the enclosing statement,
            // and this statement is inside an `async fn` that awaits below - a
            // guard alive at any await point makes the future non-`Send`.
            let shared = {
                let tables = self.tables.lock().unwrap();
                tables.get(&key).and_then(|e| e.text.get(&im.id).cloned())
            };
            let Some(shared) = shared else {
                continue;
            };
            // The whole publish - the merged chunk's files, its record and the
            // records of the segments this compaction retired - under one gate:
            // a build that loaded the chunk list in between would map a layout
            // that is torn in two (`Engine::with_text_dir_gate`).
            let sources_owned: Vec<u32> = sources.to_vec();
            Self::with_text_dir_gate(&shared, async {
                let _ = crate::engine::state::seal_text_index_gated(&shared).await;
                self.rewrite_text_chunk_segments(&qualified, im.id, merged_segment, &sources_owned);
            })
            .await;
            // The record is written **separately** and with the compaction's
            // ts: `record_sealed_text_chunks_of_at` takes an explicit value
            // because `current_ts()` is still the previous commit while the
            // compaction transaction is open (`AddChunkIndexID1` under
            // `kStarted` stores what the commit resolves).
            self.record_sealed_text_chunks_at(&qualified, &im.column, Some(compact_ts))
                .await;
            // `reindex_compacted_text` already sealed and recorded the merged
            // chunk, under `current_ts()`; a record that exists keeps the ts it
            // was written with, so the merged segment's id is restamped here.
            let _ = self.stamp_chunk_ts_of(&qualified, &im.name, compact_ts, |segment, _, _| {
                segment == merged_segment
            });
        }
        // The **other** kinds: `PopulateIndex(…, kCompact)` calls the same
        // per-kind builders the import does, so the merged segment gets a chunk
        // from HNSW, IVF, BMP and the multi-vector indexes too
        // (`new_txn_data_impl.cpp:808`). Without them a query over the merged
        // segment fell back to the exact scan for every kind but full-text and
        // secondary - and the segment's directory had no chunk to publish.
        self.populate_merged_segment_indexes(&qualified, merged_segment, &indexes, compact_ts)
            .await;
    }

    /// `PopulateIndex` for the kinds that rebuild a whole segment from its
    /// blocks: HNSW, IVF, BMP and the multi-vector family.
    ///
    /// `PopulateIndex(…, kCompact)` runs these inside the compaction
    /// transaction (`new_txn_data_impl.cpp:808`), so the merged segment's chunk
    /// carries the compaction's ts. The port's compaction renumbers every row,
    /// so the memory forms of these indexes were dropped with the old layout
    /// (`entry.hnsw_mem.clear()` and friends) - the merged chunk can only come
    /// from a rebuild, which is what each builder does.
    async fn populate_merged_segment_indexes(
        &self,
        table: &str,
        merged_segment: u32,
        indexes: &[catalog::IndexMeta],
        compact_ts: u64,
    ) {
        // `with_chunk_ts` is a **task**-local scope, so the HNSW rebuild below
        // may await inside it: every task the build spawns inherits `ts`.
        crate::engine::with_chunk_ts(compact_ts, async {
            for im in indexes {
                self.populate_merged_index(table, im, compact_ts).await;
            }
            // The catalog records: `AddChunkIndexID1` inside the compaction
            // transaction. A BMP chunk is written by the mirror (its `.bmp`
            // spill is merged into one `chunk_N.idx` per segment), so this is
            // where its file and record appear together.
            self.publish_merged_chunks(table, indexes, compact_ts).await;
        })
        .await;
        let _ = merged_segment;
        // The chunk files are new: reload the readers so the merged segment is
        // served from them instead of the exact scan.
        self.reload_vector_indexes();
    }

    async fn populate_merged_index(&self, table: &str, im: &catalog::IndexMeta, compact_ts: u64) {
        if merged_index_skipped(&im.index_type) {
            return;
        }
        if im.index_type.eq_ignore_ascii_case("BMP") {
            self.populate_merged_bmp_index(table, im, compact_ts).await;
        } else if im.index_type.eq_ignore_ascii_case("HNSW") {
            self.populate_merged_hnsw_index(table, im).await;
        } else if im.index_type.eq_ignore_ascii_case("IVF") {
            self.populate_merged_ivf_index(table, im).await;
        } else if super::index_build::is_multivector_kind(&im.index_type) {
            let _ = self
                .seal_index_tail(table, im, None, Some(compact_ts), false)
                .await;
        }
    }

    async fn populate_merged_bmp_index(
        &self,
        table: &str,
        im: &catalog::IndexMeta,
        compact_ts: u64,
    ) {
        // Rebuild the index over the merged rows and seal it: the
        // seal encodes the image the chunk has to be
        // (`BMPHandler::SaveToPtr`), and `publish_index_chunks`
        // writes exactly that.
        let width = self.sparse_width_of_named(table, &im.column);
        if let Some(width) = width {
            let _ = self.sparse_index_by_id(table, &im.column, im.id, width);
        }
        let _ = self
            .seal_index_tail(table, im, None, Some(compact_ts), false)
            .await;
    }

    async fn populate_merged_hnsw_index(&self, table: &str, im: &catalog::IndexMeta) {
        // `PopulateIndex(…, kCompact)` rebuilds the merged segment
        // and dumps its chunk, all inside the transaction.
        let _ = self
            .build_hnsw_index_of(table, &im.column, Some(im.id))
            .await;
        // `build_hnsw_index_of` above rebuilt **every** segment's
        // graph, so this dump covers all of them and the whole
        // index may be released (`None` = all).
        let _ = self.dump_hnsw_index(table, &im.name).await;
        self.release_hnsw_memory(table, im.id, None);
    }

    async fn populate_merged_ivf_index(&self, table: &str, im: &catalog::IndexMeta) {
        let _ = self.write_ivf_index(table, &im.name).await;
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        if let Some(rows) = tables.get_mut(&key).and_then(|e| e.ivf_mem.get_mut(&im.id)) {
            rows.clear();
        }
    }

    async fn publish_merged_chunks(
        &self,
        table: &str,
        indexes: &[catalog::IndexMeta],
        compact_ts: u64,
    ) {
        let Ok(Some(meta)) = self.table_meta_lookup(table) else {
            return;
        };
        for im in indexes {
            if merged_index_skipped(&im.index_type) {
                continue;
            }
            let _ = self
                .publish_index_chunks(table, meta.id, (im.name.as_str(), compact_ts))
                .await;
        }
    }

    /// Rebuilds the spann trees of the segments this compaction renumbered    /// Rebuilds the spann trees of the segments this compaction renumbered
    /// (`docs/SPANN_DESIGN.md` §9.8).
    ///
    /// The commit dropped every handle, because a tree names
    /// `segment << 32 | offset` and a merge renumbers the rows - keeping one
    /// answers with the wrong row, not just a stale one. Without this pass the
    /// index would stay flat until the next checkpoint; `publish_index_chunks`
    /// only dumps a segment whose chunk no longer matches its live rows, so the
    /// untouched segments keep their chunks and only the merged one is built.
    ///
    /// The handle is reloaded right away: `spann_lazy_load` is the same path a
    /// restart takes, and a failure there is not fatal - the query falls back
    /// to the exact scan.
    async fn rebuild_compacted_spann(&self, table: &str, ts: u64) {
        let Some((_, meta, indexes)) = self.qualified_table_meta_and_indexes(table) else {
            return;
        };
        for im in indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("SPANN"))
        {
            if let Err(e) = self
                .publish_index_chunks(&im.table, meta.id, (im.name.as_str(), ts))
                .await
            {
                common::log_warn!("[SPANN] rebuild {} after compaction: {e}", im.name);
                continue;
            }
            self.spann_lazy_load(table, im.id).await;
        }
    }

    /// Keeps `merged_segment`'s chunks and drops the ones the compaction
    /// actually retired.
    ///
    /// `sources` is what the compaction merged, not "every segment but the
    /// merged one": `compact_segments` can be asked for a subset, and removing
    /// an untouched segment's records left its live rows with no registered
    /// postings.
    fn rewrite_text_chunk_segments(
        &self,
        table: &str,
        index_id: u64,
        merged_segment: u32,
        sources: &[u32],
    ) {
        let Some((qualified, set)) = self.table_segment_set(table) else {
            return;
        };
        let Ok(existing) =
            self.read_index_chunks_of(&set.db_id, &set.table_id, &index_id.to_string())
        else {
            return;
        };
        for (segment, chunks) in existing {
            if segment == merged_segment || chunks.is_empty() || !sources.contains(&segment) {
                continue;
            }
            // `RemoveChunkIDs` on a source segment: the chunk files stay until
            // `Cleanup`, but the reader no longer sees them.
            if let Err(error) = catalog::layout::replace_segment_chunks(
                self.storage.catalog.store().as_ref(),
                &set,
                index_id,
                segment,
                &[],
            ) {
                common::log_warn!("[FT] compact {qualified} idx {index_id} seg {segment}: {error}");
            }
        }
    }

    /// [`Self::optimize_fulltext_async`] for every open table — the full-text
    /// half of an optimize tick (`OptimizationProcessor` → `OptimizeAllIndexes`).
    pub(crate) async fn optimize_all_fulltext_indexes_async(&self) -> Result<usize> {
        let keys: Vec<String> = {
            let tables = self.tables.lock().unwrap();
            tables.keys().cloned().collect()
        };
        let mut merges = 0;
        for key in keys {
            merges += self.optimize_fulltext_async(&key).await?;
        }
        Ok(merges)
    }

    /// `NewTxn::Compact(db, table, segment_ids)`: merge exactly `sources` into
    /// one new segment and leave every other segment alone.
    ///
    /// The reference passes the ids `NewCompactionAlg` picked - at most
    /// `DBT_COMPACTION_M` (4) of them - so a table with more than four live
    /// segments keeps the rest: only the four become deprecated and the merged
    /// segment takes the next id after **every** segment, not after the picked
    /// ones (`SystemCache::ApplySegmentIDs`).
    pub(crate) async fn compact_segments(&self, table: &str, sources: &[u32]) -> Result<()> {
        let table = table.to_string();
        let sources = sources.to_vec();
        self.run_admitted(move |engine| Box::pin(engine.compact_segments_owned(table, sources)))
            .await
    }

    async fn compact_segments_owned(&self, table: String, sources: Vec<u32>) -> Result<()> {
        let table: &str = &table;
        let sources: &[u32] = &sources;
        // Compaction rewrites segments, so both the manual and the periodic
        // task require `kWritable` (`compaction_process_impl.cpp:270-295`).
        self.ensure_writable()?;
        // A `DELETE` takes neither of the two gates below. A row it is about to
        // mark would be copied as a live one, under an id the `DELETE` does not
        // name. First, so that no INSERT waits while a long `DELETE` ends. A
        // running COPY ends before that: a `DELETE` need not wait for it.
        let allocation = self.import_gate(table);
        drop(allocation.read().await);
        let deletes = self.delete_gate(table);
        let _deletes = deletes.write().await;
        // INSERT and UPDATE reserve row IDs before joining the batch gate.
        // Exclude those reservations while choosing and publishing the merged
        // segment, in the same lock order as COPY (import, batch, bottom).
        let _exclusive = allocation.write().await;
        // One write batch at a time per table: a compaction moves every row it
        // merges and drops the buffer entries of the segments it consumed, so
        // it must not interleave with an import's commit or with its block
        // write (a row the compaction cleared but never re-published left the
        // mirror with an empty block).
        let gate = self.batch_gate(table);
        let _batch = gate.lock().await;
        // The table's **bottom** gate is taken here and held for the whole
        // pass, not just across the commit. Two steps below read and write the
        // segments this compaction is about to retire - the pre-write of the
        // buffered rows (`write_blocks_bounded_locked`, which requires its caller
        // to hold this gate) and the source-row read - and an append that
        // published rows into a source segment between them would be retired
        // without ever being copied. `EngineTxn` commits take this gate but not
        // `batch_gate`, so the batch gate alone does not exclude them.
        let compact_turn = std::sync::Arc::new(self.bottom_gate(table).lock_owned().await);
        self.compact_segments_locked(table, sources, compact_turn)
            .await
    }

    async fn compact_segments_locked(
        &self,
        table: &str,
        sources: &[u32],
        compact_turn: std::sync::Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<()> {
        // Compaction moves rows between segments without changing how many are
        // live, so the counter survives even though the mirror's row-id
        // snapshot does not (it stops matching the moment the first row moves).
        let live_rows = self.live_row_count(table)?;
        self.invalidate_block_mirror(table);
        let sources: std::collections::HashSet<u32> = sources.iter().copied().collect();
        let mut source_ids: Vec<u32> = sources.iter().copied().collect();
        source_ids.sort_unstable();
        // This pass moves rows by reading the **block files**. A segment the
        // append buffer still holds rows for has not got all of its rows there
        // yet, so those rows are written first - the reference reads rows out of
        // its blocks too, and it can always do so because `AppendInBlock` puts
        // them there during the commit. Skipping such a segment instead would
        // mean "a compaction right after an insert does nothing", which is what
        // `compact_all_segments`'s callers rely on it not doing.
        self.flush_compaction_pending_sources(table, &source_ids, &compact_turn)
            .await?;
        // The layout the row ids were allocated in, before anything moves:
        // `next_seg` counts from every segment, and the append log is rebased
        // against it.
        let layout = self.segment_row_counts(table);
        // One past every id the table has used, retired ones included.
        let next_seg = self.next_segment_id(table);
        // Only the picked segments' rows move, read one block at a time: a row
        // id names its segment, block and slot, so the walk never materialises
        // the table (compaction moves every row of its sources, and a table
        // scan per moved row would make it quadratic). The order - segment,
        // then offset - is the order the ids were handed out in, which is what
        // keeps the merged segment byte-identical to the reference's.
        let rows = self.collect_compaction_rows(table, &layout, &sources)?;
        // The new segment starts at its own row-id base (`segment_id << 32`).
        let base = (next_seg as usize) << 32;
        // Renumber through the transaction so WAL replay reproduces the
        // compacted state: a row moved from `old` to its destination also
        // leaves a tombstone for `old`, otherwise replay would resurrect it.
        let mut t = self.txn.begin();
        // `NewTxn::Compact`: exclusive per table against writes and index DDL.
        t.set_op(TxnOp::Compact {
            table: table.to_string(),
            segments: source_ids.clone(),
        });
        // `CompactTxnStore::ToWalEntry`: one `CompactV2` command carrying the
        // merged segment and the deprecated ids, instead of the row moves
        // (`new_txn_data_impl.cpp:753`), followed by the compaction's own
        // `DumpIndexV2` per index (`:502`; `CompactTxnStore` leaves the
        // `table_key` empty, so the port does too).
        let mut cmds = vec![self.compact_command(table, next_seg, rows.len(), &source_ids)?];
        cmds.extend(
            self.dump_index_commands(table, next_seg, rows.len(), "")
                .await?,
        );
        t.set_typed_commands(cmds);
        // `NewTxnManager::CommitTxn`: conflict check -> `PrepareCommitCompact`
        // -> WAL append+fsync. The reference writes the merged rows into the
        // new blocks while the statement runs and the block `version` +
        // `catalog|seg|`/`catalog|blk|` + `drop|seg|` markers in the prepare
        // phase (`new_txn_data_impl.cpp:2013`), i.e. everything the frame names
        // is on disk before the frame. The port committed first, so a kill in
        // between left the frame and the deprecations durable while the merged
        // segment had no blocks at all - the table came back with those rows
        // gone.
        let turn = self.txn.reserve_commit_ts();
        let compact_ts = turn.ts();
        // Keep `compact_turn` through block publication and WAL append so the
        // source and merged segments stay ordered with other table writers.
        let (_, durability) = self
            .txn
            .commit_at_deferred_with(t, compact_ts, async |_txn| {
                self.record_compact_relocation(table, &rows, base, compact_ts);
                self.reset_compacted_table_state(table, &sources, next_seg, rows.len(), live_rows);
                if !rows.is_empty() {
                    self.rebase_compaction_appends(
                        table,
                        next_seg,
                        &layout,
                        &sources,
                        rows.len(),
                        compact_ts,
                    )?;
                }
                if !source_ids.is_empty() {
                    self.drop_compaction_sources(table, &source_ids, compact_ts)?;
                }
                self.retain_compacted_buffer_rows(table, &sources);
                self.publish_compacted_rows(
                    table,
                    &rows,
                    base,
                    compact_ts,
                    std::sync::Arc::clone(&compact_turn),
                )
                .await
            })
            .await?;
        drop(compact_turn);
        let completed = self
            .finish_compaction_post_commit(
                table,
                next_seg,
                rows.len(),
                &source_ids,
                &sources,
                compact_ts,
            )
            .await?;
        self.prune_compact_relocations(table);
        if !completed {
            durability?;
            return Ok(());
        }
        durability?;
        // The merged segment now holds every moved row's patched values; cells
        // keyed by the retired source row ids are no longer needed (unless an
        // older reader still pins them, which the prune checks).
        self.prune_retired_patch_cells();
        Ok(())
    }

    async fn finish_compaction_post_commit(
        &self,
        table: &str,
        next_seg: u32,
        row_count: usize,
        source_ids: &[u32],
        sources: &std::collections::HashSet<u32>,
        compact_ts: u64,
    ) -> Result<bool> {
        // `CommitBottomCompact`: the merged rows are visible only once their
        // index entries are in place, so the commit stays unpublished until the
        // rebuild below finishes - `commit_at_deferred_with` leaves
        // `finish_bottom` to the caller.
        let _visible = BottomGuard::new(&self.txn, compact_ts);
        self.rebuild_compacted_indexes(table, next_seg, sources)
            .await?;
        let live_segments = self.compacted_live_segments(table, sources, next_seg);
        self.rebuild_spann_in(table, Some(&live_segments))?;
        self.log_compaction_summary(table, next_seg, row_count, source_ids);
        self.populate_compacted_indexes(table, next_seg, source_ids, compact_ts)
            .await;
        self.rebuild_compacted_spann(table, compact_ts).await;
        self.refresh_memindex_charge(table);
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        self.retire_stale_text_caches(table, compact_ts);
        Ok(self.rebuild_missing_text_caches(table).await)
    }

    async fn flush_compaction_pending_sources(
        &self,
        table: &str,
        source_ids: &[u32],
        compact_turn: &std::sync::Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<()> {
        // No bound: every buffered row of this table is already committed
        // (a checkpoint's bound only decides which rows the *files* claim),
        // so this writes them all.
        if !self.compact_sources_have_pending(table, source_ids) {
            return Ok(());
        }
        let table = table.to_owned();
        let writing = std::sync::Arc::clone(compact_turn);
        self.flush_leaf(move |engine| {
            let _writing = writing;
            engine.write_blocks_bounded_locked(&table, u64::MAX)
        })
        .await
        .map(|_| ())
    }

    fn compact_sources_have_pending(&self, table: &str, source_ids: &[u32]) -> bool {
        source_ids.iter().any(|s| {
            let tables = self.tables.lock().unwrap();
            tables.get(&self.table_key(table)).is_some_and(|e| {
                (0..e.pending_rows.len()).any(|k| (e.pending_rows.row_id(k) >> 32) as u32 == *s)
            })
        })
    }

    fn collect_compaction_rows(
        &self,
        table: &str,
        layout: &[(u32, u64)],
        sources: &std::collections::HashSet<u32>,
    ) -> Result<Vec<(usize, Vec<u8>)>> {
        let mut rows: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut cursor = self.block_cursor(table)?;
        for (segment, count) in layout {
            if !sources.contains(segment) {
                continue;
            }
            for offset in 0..*count {
                let seq = ((*segment as usize) << 32) | offset as usize;
                if let Some(text) = cursor.row(seq)? {
                    rows.push((seq, text));
                }
            }
        }
        Ok(rows)
    }

    fn record_compact_relocation(
        &self,
        table: &str,
        rows: &[(usize, Vec<u8>)],
        base: usize,
        layout_ts: u64,
    ) {
        if rows.is_empty() {
            return;
        }
        let old_ids: Vec<usize> = rows.iter().map(|(seq, _)| *seq).collect();
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        tables.entry(key).or_default().compact_relocations.push(
            crate::engine::state::CompactRelocation {
                layout_ts,
                base,
                old_ids,
            },
        );
    }

    /// Drops relocation batches no statement can need any more: a read whose
    /// snapshot is at or after a batch's `layout_ts` sees the merged segment's
    /// blocks directly.
    fn prune_compact_relocations(&self, table: &str) {
        // A statement that starts now reads here. It is before the merge while
        // an older commit of another table is not visible yet.
        let mut oldest = self.txn.current_ts() + 1;
        if let Some(ts) = self.oldest_active_read_ts() {
            oldest = oldest.min(ts);
        }
        let alive = self.txn.oldest_alive_ts();
        if alive != 0 {
            oldest = oldest.min(alive);
        }
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&key) else {
            return;
        };
        entry
            .compact_relocations
            .retain(|batch| batch.layout_ts > oldest);
    }

    fn reset_compacted_table_state(
        &self,
        table: &str,
        sources: &std::collections::HashSet<u32>,
        next_seg: u32,
        row_count: usize,
        live_rows: usize,
    ) {
        // Drop every source position that no compacted row reuses. The
        // destination positions are exactly `[base, base + rows.len())`; every
        // other key inside a merged segment is an old copy (including rows
        // deleted before the compaction that therefore never appear in `rows`)
        // and must go, or a later scan would see it again. Rows of segments
        // that were not merged stay where they are.
        let key = self.table_key(table);
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key).or_default();
            entry.row_counter = Some((next_seg, row_count as u32, true));
            entry.write_batches = 1;
            // The merged rows all live in the new segment; their source segment
            // metas are garbage collected with the old row keys, while the
            // segments this compaction did not pick keep theirs.
            entry.segments.retain(|id, _| !sources.contains(id));
            if row_count > 0 {
                entry.segments.insert(
                    next_seg,
                    SegmentEntry {
                        id: next_seg,
                        rows: row_count as u32,
                    },
                );
            }
            // Every structure keyed by a row id refers to the old ids now:
            // block-level indexes, the in-memory secondary tails, the full-text
            // inverted index, the sparse documents and the vector buffers.
            entry.secondary.indexes.clear();
            entry.secondary.declared_types.clear();
            entry.secondary.disk.clear();
            // The full-text caches stay. Dropping them handed the next
            // `MATCH` a full rebuild of the column, and a table that keeps
            // taking writes is compacted every couple of minutes: on tens
            // of thousands of rows that build outlives the next compaction,
            // so its publish was refused and the build retried - one query
            // blocked for the whole 20 minute gate
            // (`TestParallelFulltextIndexReadWrite`, on the query after
            // its writers stopped). `reindex_compacted_text` below adds
            // the rows this merge moved under their new ids and marks the
            // ids they left as overridden, which the sealed read paths
            // skip before the top-n cut.
            entry.text_epoch = entry.text_epoch.wrapping_add(1);
            // A build that is running right now read the ids this
            // compaction renumbers: publishing it later would leave the
            // table's `MATCH` postings pointing at segments the merge just
            // dropped, so the bump makes its publish a no-op. The caches
            // kept above are re-stamped on the new epoch: their postings
            // still name rows a reader below `compact_ts` can fetch, and
            // `reindex_compacted_text` moves them before this commit is
            // published.
            let epoch = entry.text_epoch;
            for built in entry.text_built.values_mut() {
                built.0 = epoch;
            }
            // The merge **renumbers** rows, so a watermark stated in the
            // old ids says nothing about the new layout - the ids it
            // names were retired and their rows now carry higher ones.
            // Clearing it makes the next write take its batch instead of
            // skipping it, which is what a renumbered table needs.
            entry.built_up_to = 0;
            entry.sparse.clear();
            entry.mv.clear();
            entry.hnsw_mem.clear();
            entry.vector.clear();
            entry.ivf.clear();
            entry.ivf_mem.clear();
            // A spann tree is keyed by row id, and the merge renumbers
            // every row: the handle is not "a few stale entries" but a
            // wrong answer. Drop it here; the rebuild right after the
            // commit (`rebuild_spann_in`) refills the tree from the
            // merged rows.
            entry.spann.clear();
            entry.spann_mem.clear();
            entry.block_index = None;
            entry.block_rows = None;
            entry.live_rows = Some(live_rows);
            // Every row moved to the merged segment: the files still describe
            // the source layout until the next checkpoint rewrites them.
            entry.mirror_dirty = true;
        }
    }

    fn rebase_compaction_appends(
        &self,
        table: &str,
        next_seg: u32,
        layout: &[(u32, u64)],
        sources: &std::collections::HashSet<u32>,
        row_count: usize,
        compact_ts: u64,
    ) -> Result<()> {
        // The merged rows are one append of the compaction transaction: the
        // reference writes every block of the new segment with that commit ts
        // as its single `create`. The append log keeps the boundaries of the
        // segments this compaction did not pick - the mirror lays them out in
        // segment-id order and reads their block `version` files from the same
        // log - and drops the merged segments' own boundaries.
        let totals = self.rebase_appends(table, layout, sources, row_count as u64, compact_ts);
        let tkey = self.table_key(table);
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            entry.append_totals = Some(totals.0.clone());
            entry.append_ts = Some(totals.1.clone());
            // A merge writes the new segment's blocks from the merged rows
            // in one go, like an import: the null bitmap covers exactly
            // those rows (tail bits of the last byte stay clear).
            entry.append_copy = Some(totals.2.clone());
        }
        let _ = self.write_id_log(&appends_key(&tkey), &totals.0);
        let _ = self.write_id_log(&append_ts_key(&tkey), &totals.1);
        let _ = self.write_id_log(&append_copy_key(&tkey), &totals.2);
        // `PopulateIndex` runs inside the compaction transaction too, so the
        // new segment's chunks carry its ts and cover the whole segment.
        self.note_import_ts(table, next_seg, compact_ts);
        self.note_import_rows(table, next_seg, row_count as u64);
        Ok(())
    }

    fn drop_compaction_sources(
        &self,
        table: &str,
        source_ids: &[u32],
        compact_ts: u64,
    ) -> Result<()> {
        // `drop|seg|…` / `drop|idx_seg|…` at the compaction's ts: the source
        // segments stay on disk until `Cleanup`, and a reader at a later ts
        // ignores them because of these records.
        let db_id = self.database_id_of(table);
        let table_id = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .map(|m| m.id)
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_ids: Vec<u64> = self
            .storage
            .catalog
            .list_indexes()?
            .iter()
            .filter(|im| im.table == table || im.table == self.qualified_table(table))
            .map(|im| im.id)
            .collect();
        self.storage.catalog.drop_segments(
            &catalog::layout::SegmentSet {
                db_id: db_id.to_string(),
                table_id: table_id.to_string(),
                segments: Vec::new(),
            },
            &index_ids,
            source_ids,
            compact_ts,
        )?;
        Ok(())
    }

    fn retain_compacted_buffer_rows(&self, table: &str, sources: &std::collections::HashSet<u32>) {
        // The merged rows are the new segment's blocks: the compaction is the
        // one commit whose rows move, so they are handed to the block writer
        // after `drop|seg|…` - before it, the rewrite would delete the source
        // segment directories the reference keeps until `Cleanup`.
        // The merge renumbers every row: whatever the append buffer held for
        // the source segments is gone with them.
        // The merged segments' rows are gone with them (they are re-published
        // under the new segment's ids below); the rows of segments this
        // compaction did not pick stay in the buffer - clearing all of them
        // dropped the rows of an import that had committed but whose mirror
        // write had not run yet, and the next write then found an empty block.
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        if let Some(entry) = tables.get_mut(&tkey) {
            entry.retain_buffered(|seq| !sources.contains(&((seq >> 32) as u32)));
        }
    }

    async fn publish_compacted_rows(
        &self,
        table: &str,
        rows: &[(usize, Vec<u8>)],
        base: usize,
        compact_ts: u64,
        compact_turn: std::sync::Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<()> {
        let merged: Vec<(usize, Vec<u8>)> = rows
            .iter()
            .enumerate()
            .map(|(i, (_, text))| (base + i, text.clone()))
            .collect();
        // Same rule as an import: the published rows and the block they
        // land in are one step, or a checkpoint between them writes a block
        // whose bitmap coverage came from a journal without these rows.
        let key = self.table_key(table);
        crate::engine::statements::HeldBottom::scope(&key, async {
            self.publish_encoded_rows(table, &merged)?;
            self.reindex_compacted_text(table, rows, base, compact_ts)
                .await;
            // The Compact frame refers to the new blocks by location.
            // Finish their writes before the WAL can publish that frame.
            if !rows.is_empty() && self.has_block_layout(table) {
                let table = table.to_owned();
                let writing = std::sync::Arc::clone(&compact_turn);
                self.flush_leaf(move |engine| {
                    let _writing = writing;
                    engine.write_blocks_bounded_locked(&table, compact_ts)
                })
                .await?;
            }
            Ok(())
        })
        .await
    }

    async fn rebuild_compacted_indexes(
        &self,
        table: &str,
        _next_seg: u32,
        _sources: &std::collections::HashSet<u32>,
    ) -> Result<()> {
        // The merge renumbered every row, so every index posting now points at
        // a dead row id. Rebuild the declared indexes from the merged rows.
        self.invalidate_index_caches(Some(table));
        for index in self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))?
        {
            self.flush_leaf(move |engine| engine.rebuild_index(&index))
                .await?;
        }
        Ok(())
    }

    fn compacted_live_segments(
        &self,
        table: &str,
        sources: &std::collections::HashSet<u32>,
        next_seg: u32,
    ) -> std::collections::HashSet<u32> {
        // The spann tree is row-id keyed, so the merge invalidated it above.
        // Rebuild it from the merged rows now, inside the compaction's bottom
        // half: the commit stays unpublished until it is done, so no query can
        // observe the table between "tree dropped" and "tree rebuilt". The
        // segment set excludes the sources explicitly - they are only dropped
        // at `compact_ts`, and this half still reads below it.
        self.segment_row_counts(table)
            .into_iter()
            .map(|(segment, _)| segment)
            .filter(|segment| !sources.contains(segment))
            .chain(std::iter::once(next_seg))
            .collect()
    }

    fn log_compaction_summary(
        &self,
        table: &str,
        next_seg: u32,
        row_count: usize,
        source_ids: &[u32],
    ) {
        if !crate::engine::text_index::ft_trace_enabled(&self.table_key(table)) {
            return;
        }
        let (segments, live_rows) = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&self.table_key(table))
                .map(|e| (e.segments.keys().copied().collect::<Vec<_>>(), e.live_rows))
                .unwrap_or_default()
        };
        common::log_info!(
            "[FT] {table} compacted: next_seg={next_seg} merged_rows={row_count} sources={source_ids:?} live_segments={segments:?} live_rows={live_rows:?}"
        );
    }

    fn retire_stale_text_caches(&self, table: &str, compact_ts: u64) {
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey).or_default();
        entry.text_min_ts = entry.text_min_ts.max(compact_ts);
        let stale: Vec<u64> = entry
            .text_built
            .iter()
            .filter(|(_, (_, built_ts))| *built_ts < entry.text_min_ts)
            .map(|(index_id, _)| *index_id)
            .collect();
        for index_id in &stale {
            entry.text.remove(index_id);
            entry.text_built.remove(index_id);
            // A cache dropped for being older than the visible layout takes
            // the table-wide promise with it.
            entry.built_up_to = 0;
        }
    }

    async fn rebuild_missing_text_caches(&self, table: &str) -> bool {
        // Every full-text index the table declares that this process does not
        // hold a usable cache for is built **here**, inside the compaction's
        // bottom half.
        //
        // Read the other way round, that is the rule a query follows: it takes
        // the cache and never builds one, so an index with none has to be
        // rebuilt by a writer. The compaction is one - it renumbers every row,
        // which is why the caches above were retired - and doing it here means
        // the commit is still unpublished (`_visible` is alive), so no statement
        // can observe the gap between "retired" and "rebuilt".
        //
        // The set is every full-text index the catalog lists, not just the ones
        // this pass dropped: a cache the process never had (a table whose first
        // statement after open is a compaction, a load that failed) needs the
        // same answer.
        let Ok(list) = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
        else {
            return false;
        };
        let tkey = self.table_key(table);
        for im in list
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("FULLTEXT"))
        {
            let cached = self.text_cache_current(&tkey, &im.id);
            if cached {
                continue;
            }
            let tokenizer = self.index_tokenizer(table, &im.column);
            // Best effort: a build that fails here leaves the column on the
            // exact scan, which is the state a failed index is in everywhere
            // else too.
            let _ = self
                .text_index_build(table, im.id, &im.column, tokenizer)
                .await;
        }
        true
    }

    fn text_cache_current(&self, tkey: &str, index_id: &u64) -> bool {
        let tables = self.tables.lock().unwrap();
        tables.get(tkey).is_some_and(|entry| {
            entry.text.get(index_id).is_some_and(|_| {
                entry
                    .text_built
                    .get(index_id)
                    .is_some_and(|(built_epoch, built_ts)| {
                        *built_epoch == entry.text_epoch && *built_ts >= entry.text_min_ts
                    })
            })
        })
    }

    /// `WalCmdCompactV2` for a merge of `sources` into `next_seg`    /// `WalCmdCompactV2` for a merge of `sources` into `next_seg`
    /// (`new_txn_data_impl.cpp:753-786`).
    pub(crate) fn compact_command(
        &self,
        table: &str,
        next_seg: u32,
        rows: usize,
        sources: &[u32],
    ) -> Result<storage::WalCmd> {
        let meta = self.table_meta(table)?;
        let (db_name, table_name) = split_table_name(table);
        let mut indexes: Vec<(u64, String)> = self
            .storage
            .catalog
            .list_indexes()?
            .iter()
            .filter(|im| im.table == table || im.table == self.qualified_table(table))
            .map(|im| (im.id, im.name.clone()))
            .collect();
        indexes.sort();
        Ok(storage::WalCmd::Compact {
            db_name,
            db_id: self.database_id_of(table).to_string(),
            table_name,
            table_id: meta.id.to_string(),
            index_names: indexes.iter().map(|(_, name)| name.clone()).collect(),
            index_ids: indexes.iter().map(|(id, _)| id.to_string()).collect(),
            // `CompactTxnStore::ToWalEntry` reads `segment_infos_`, the copy
            // taken *before* the per-block/per-segment counts were filled in
            // (`new_txn_data_impl.cpp:758` vs `:766`), so the reference's
            // command carries 0 there. Replay ignores them (it commits the
            // segment and its block ids), so the port writes 0 too.
            new_segment_infos: vec![self.wal_segment_info(
                next_seg,
                rows,
                meta.columns.len(),
                false,
            )],
            deprecated_segment_ids: sources.to_vec(),
        })
    }

    /// Writes (or refreshes) the chunk of every spann index.
    ///
    /// `index_delta_mode = rebuild`: the chunk always describes the whole column
    /// at `ts`, so a checkpoint can produce it without a tail and without
    /// knowing which rows changed. A failure is not fatal to the checkpoint —
    /// the index then answers from its previous chunk, and a query whose rows it
    /// does not cover falls back to the exact scan.
    pub(crate) async fn publish_spann_chunks(&self, ts: u64) {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return;
        };
        for im in indexes {
            if !im.index_type.eq_ignore_ascii_case("SPANN") {
                continue;
            }
            let Ok(Some(meta)) = self.table_meta_lookup(&im.table) else {
                continue;
            };
            let _ = self
                .publish_index_chunks(&im.table, meta.id, (im.name.as_str(), ts))
                .await;
        }
    }

    /// Publishes the PLAID mirror of every multi-vector index this process has
    /// built, so the chunks on disk cover the rows the checkpoint just wrote.
    ///
    /// PLAID is **rebuild-mode**: its chunk is a snapshot of the column, and
    /// before this only a `DumpMemIndex`-style transaction wrote one. A table
    /// loaded by an import therefore left chunks covering the rows of the last
    /// dump, and the first query after the import rebuilt the whole index - a
    /// full row scan plus centroid training over every token vector, on the read
    /// path. Measured on a 62 k-unit table: past the 120 s RPC timeout, so the
    /// query failed, and the client that timed out then desynchronised
    /// (`Select: out of order sequence response` for every later call).
    ///
    /// The checkpoint is where this belongs, for the same reason SPANN uses it
    /// (§9.4): the blocks are final, the write path is already the expensive
    /// one, and the query path then only reads. `write_plaid_index` appends one
    /// chunk per dump and shares the first chunk's centroids, so a checkpoint
    /// that appended little writes little.
    ///
    /// Best effort: a column whose index was never built in this process has
    /// nothing to publish, and a failure here leaves the previous chunks in
    /// place - `read_plaid_index` compares their document count with the rows it
    /// can read and falls back to a rebuild when they disagree.
    pub(crate) async fn publish_plaid_chunks(&self) {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return;
        };
        for im in indexes {
            if !im.index_type.eq_ignore_ascii_case("PLAID") {
                continue;
            }
            let Ok(index_id) = self.index_position(&im.table, &im.name) else {
                continue;
            };
            let Some(shared) = self.cached_multivector_index(&im.table, index_id as u64) else {
                continue;
            };
            // A tail below the chunk target waits for the dump that creates the
            // chunk and folds it (`fold_dumped_mirror`): publishing a stub here
            // would leave a tiny chunk nothing folds, and inflate the chain the
            // reader has to merge on every load.
            let target = self.plaid_chunk_target_rows();
            {
                let Ok(index) = shared.read() else {
                    continue;
                };
                // A mirror written before the row list existed can never be
                // loaded again once a row is deleted (see
                // `write_plaid_index`), so an index that has been built has to
                // be published once even with an empty tail. Only a built index:
                // a checkpoint on a table nothing has queried must not start a
                // full build here.
                let stale_layout =
                    index.plaid.is_some() && self.plaid_chunk_rows(&im.table, &im.name).is_none();
                if index.tail.len() < target && !stale_layout {
                    continue;
                }
            }
            {
                let Ok(mut index) = shared.write() else {
                    continue;
                };
                // `PlaidIndexInMem::BuildIndex` (or its incremental form): the
                // buffered rows are encoded against the centroids the index
                // already holds and the buffer is released. There is nothing to
                // `seal` - a PLAID column's chunk is the index, written by
                // `write_plaid_index` from the rows below.
                index.build_plaid();
            }
            if let Err(e) = self
                .seal_index_tail(&im.table, &im, None, None, false)
                .await
            {
                common::log_warn!("plaid publish {}: {e}", im.name);
            }
        }
    }

    /// SPANN's optimize pass (§18, P5).
    ///
    /// The index is rebuild-mode, so "merge" is "dump once and keep one chunk":
    ///
    /// 1. **uncovered rows first** - a segment whose newest chunk no longer
    ///    matches its live rows is dumped, which is also what clears that
    ///    segment's rows from the mem index;
    /// 2. then fold - a segment left with more than one live chunk keeps only the
    ///    newest. A rebuild-mode chunk covers the *whole* segment, so every older
    ///    one is strictly subsumed; `max_open_chunks_per_index` decides when a
    ///    pass is worth running when nothing needs a dump (a crash between the
    ///    commit and the deprecation leaves extra chunks behind).
    ///
    /// It runs after [`Self::optimize_index_chunks`], not inside that
    /// transaction: a spann dump publishes its chunk records through the catalog
    /// itself, and folding it into the same `DumpIndex` command would write the
    /// record twice.
    pub(crate) async fn optimize_spann_indexes(&self, ts: u64) -> Result<()> {
        let max_open = self.max_open_chunks_per_index();
        for im in self.storage.catalog.list_indexes()? {
            if !im.index_type.eq_ignore_ascii_case("SPANN") {
                continue;
            }
            let Ok(Some(meta)) = self.table_meta_lookup(&im.table) else {
                continue;
            };
            let prefixes = self.recovery_prefixes(&im, &meta, false)?;
            let segments = self.segment_row_counts(&im.table);
            // Per-segment dead rows from the delete journal: a tombstone names
            // its segment in the high 32 bits. Only segments whose dead share
            // is over the threshold need rebuilding; one segment with garbage
            // no longer forces every segment's tree to be re-trained.
            let deleted = self.tombstone_set(&im.table).unwrap_or_default();
            let mut dead_by_segment: std::collections::HashMap<u32, u64> =
                std::collections::HashMap::new();
            let extent_of: std::collections::HashMap<u32, u64> = segments.iter().copied().collect();
            for id in deleted.iter() {
                let segment = (id >> 32) as u32;
                let offset = id & 0xffff_ffff;
                if extent_of.get(&segment).is_some_and(|rows| offset < *rows) {
                    *dead_by_segment.entry(segment).or_default() += 1;
                }
            }
            let mut affected: std::collections::HashSet<u32> = Default::default();
            for (segment, rows) in &segments {
                // Legacy delta records describe cumulative membership. They cannot
                // stand alone; OPTIMIZE replaces the chain with a full snapshot.
                let prefix = prefixes.get(segment).copied().unwrap_or(Some(0));
                let live_chunks = self
                    .spann_chunk_dir(&im.table, &im.name, *segment)
                    .map(|dir| {
                        self.live_chunk_files(&im.table, &im.name, *segment, &dir)
                            .len()
                    })
                    .unwrap_or(0);
                let dead = dead_by_segment.get(segment).copied().unwrap_or(0);
                if spann_segment_needs_rebuild(
                    *rows,
                    prefix,
                    live_chunks,
                    dead,
                    max_open,
                    Self::SPANN_DEAD_REBUILD_PERCENT,
                ) {
                    affected.insert(*segment);
                }
            }
            if affected.is_empty() {
                continue;
            }
            // Publish the replacement before deprecating its sources. A member
            // count alone cannot distinguish a legacy delta from a full snapshot.
            self.publish_index_chunks_for_segments(
                &im.table,
                meta.id,
                (im.name.as_str(), ts),
                &affected,
            )
            .await?;
        }
        Ok(())
    }

    /// Drops the clean pages of every index mapping, so RSS tracks live
    /// structures rather than the page cache (C++ `BufferManager::Flush` drops
    /// the clean pages it wrote back).
    ///
    /// Through the mapping registry rather than the directory: the walk it
    /// replaced opened every file under `fulltext`/`multivector`/`sparse`/
    /// `secondary`/`secondary_low` on every checkpoint, and `fadvise` on an
    /// already-mapped file does not drop the pages the mapping holds.
    pub(crate) fn drop_index_caches(&self) {
        storage::mapped::release_mapped_pages(usize::MAX);
    }

    // The checkpoint itself, without the mode gate: [`Self::cleanup`] runs it
    // on a read-only replica too, where the reference's cleanup task is
    // allowed (`background_process_impl.cpp:109`).
    // Bytes of appended-but-unsealed rows the writer may hold.
    context_load_scalar!(pending_budget, pending_budget, usize);

    // `[storage]`-style knob for [`Self::pending_budget`].
    context_store_scalar!(set_pending_budget, pending_budget, usize);

    /// Checkpoints when the table's append buffer passes its budget.
    ///
    /// `TableEntry::pending_rows` holds the parsed values of every row a commit
    /// appended since the last checkpoint - it is the only copy the writer keeps,
    /// and nothing bounds it: the reference flushes it from a *timer*, so a bulk
    /// import that outruns the timer holds the table (measured: 400k x 1536d,
    /// 8.6 GiB of RSS for a 2.3 GiB column, no checkpoint in between). The write
    /// path is the only place that knows it is outrunning the timer, so it seals
    /// by itself here.
    ///
    /// Called **after** the commit returned, with no bottom gate held: a
    /// checkpoint takes `flush_lock` and then waits for that gate, which is the
    /// cycle `dump_secondary_over_capacity_blocking` documents.
    pub(crate) async fn seal_pending_over_budget(&self, table: &str) {
        let budget = self.pending_budget();
        if budget == 0 {
            return;
        }
        let pending = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&self.table_key(table))
                .map(|entry| entry.pending_bytes)
                .unwrap_or(0)
        };
        if pending <= budget {
            return;
        }
        // Best effort: the statement already committed, so a failure cannot be
        // reported as its error - the rows stay buffered and the next write or
        // the periodic checkpoint retries.
        if let Err(err) = self.flush_storage().await {
            common::log_info!("checkpoint after the append buffer passed its budget: {err}");
        }
    }

    pub(crate) async fn flush_storage(&self) -> Result<()> {
        self.run_admitted(|engine| Box::pin(engine.flush_storage_owned()))
            .await
    }

    fn persist_checkpoint_objects(&self) {
        // `EngineOptions::object_dir`: publish this checkpoint's data files as
        // the reference does (`pm|object|` + packed objects).
        let Some(pm) = self.persistence.as_ref() else {
            return;
        };
        // `PersistenceManager` holds a `MetaStore` trait object that is not
        // `Send`, so it cannot cross to the blocking pool. It runs inline;
        // a checkpoint is already the one call that owns `flush_lock`, and
        // its cost is the file sweep `flush_blocks` above.
        if let Err(e) = pm.persist_directory() {
            common::log_error!("object dir: persisting failed: {e}");
        }
    }

    async fn flush_storage_owned(&self) -> Result<()> {
        // One checkpoint at a time: the block mirror is rewritten in place. This
        // used to be `flush_lock` for writing, which a dump also has to exclude -
        // holding it across the whole mirror rewrite made every bottom-half dump
        // either block (the commit -> flush_lock / checkpoint -> bottom-gate
        // cycle) or skip for the rewrite's whole length. `checkpoint_lock` only
        // separates two checkpoints; `flush_lock` below covers the publication,
        // which is the part a dump shares files with.
        let _checkpoint = crate::engine::statements::lock_or_report(
            &self.storage.checkpoint_lock,
            "checkpoint: checkpoint_lock",
        )
        .await;
        // `NewTxn::Checkpoint`: the blocks are written at this transaction's
        // `begin_ts`, so only rows of transactions that already finished reach
        // the files. The frame's payload is what the store flush covers, which
        // is this same bound plus anything that committed while the mirror ran
        // (see the frame at the end of this function).
        //
        // Named `bound_ts` at the block writer: it is the **visibility bound**
        // of the mirror, not this transaction's own ts (which a checkpoint does
        // not have - it writes rows other transactions committed).
        let bound_ts = self.checkpoint_ts();
        // The checkpoint **does not** dump the memory indexes: C++
        // `NewTxn::CheckpointTable` only flushes blocks, and a memory index
        // keeps its rows until a `DumpMemIndex` transaction seals them. The
        // tail is therefore still in memory after a checkpoint and is
        // reconstructed from the chunk gap on the next open
        // (`recover_mem_index`).
        //
        // The memory indexes still need a bound on a long import; that is
        // `reclaim_unsealed_memory` (under memory pressure) and the per-batch
        // capacity dumps, not this function.
        // `INFINITY_PROFILE_OPEN=1` also times the checkpoint's phases: a
        // checkpoint that crosses a client's RPC timeout is invisible otherwise,
        // and it is the write path's one long step.
        let profile = std::env::var_os("INFINITY_PROFILE_OPEN").is_some();
        let mut phase = std::time::Instant::now();
        let ckpt_start = phase;
        // The C++ block mirror is the storage of record; a table it cannot
        // write (a column with no block layout) keeps its rows buffered only.
        let mirror = self.flush_blocks(bound_ts).await;
        checkpoint_mark(profile, &mut phase, "flush_blocks");
        // Every table's rows are in a block for this bound, so the log below it
        // is reclaimable - `CLEANUP` prunes by the frame alone otherwise, and
        // the rows a previous crash left in the log would go with it. A table
        // the mirror could not encode keeps its rows buffered, so a checkpoint
        // that skipped one does not move this floor.
        if mirror.as_ref().copied().unwrap_or(false) {
            let mirrored = self
                .min_table_patch_floor()
                .map_or(bound_ts, |floor| bound_ts.min(floor));
            self.mirrored_ts
                .store(mirrored, std::sync::atomic::Ordering::Relaxed);
        }
        // `EngineOptions::object_dir`: publish this checkpoint's data files as
        // the reference does (`pm|object|` + packed objects).
        self.persist_checkpoint_objects();
        // From here on the checkpoint **publishes index chunks**, which is the
        // one step a dump shares files with (both write `chunk_{id}.idx`). The
        // write half is taken only for this step, not for the mirror rewrite
        // above, so a dump reached from a commit's bottom half never waits on a
        // checkpoint's block writes.
        let _publish = crate::engine::statements::lock_or_report_write(
            &self.storage.flush_lock,
            "checkpoint: flush_lock write (publish)",
        )
        .await;
        // spann is a **rebuild-mode** index (`docs/SPANN_DESIGN.md` §9.4): its
        // chunk is a snapshot of the whole column, so the checkpoint — after the
        // blocks are final — is the natural place to refresh it. There is no
        // memory tail to seal, which is why it does not wait for a
        // `DumpMemIndex`.
        self.publish_spann_chunks(bound_ts).await;
        // PLAID is rebuild-mode as well, and its snapshot was the one nothing
        // refreshed: the next process paid for it on its first query.
        self.publish_plaid_chunks().await;
        checkpoint_mark(profile, &mut phase, "spann+plaid");
        // The mirror writes the vector/IVF chunks, so reload after it.
        self.reload_vector_indexes();
        checkpoint_mark(profile, &mut phase, "reload_vector_indexes");
        // Bound the page cache the way the reference's buffer manager does:
        // segment files are written back and their clean pages dropped, so RSS
        // tracks live structures rather than file cache.
        self.drop_index_caches();
        // With `storage_type = "minio"` the C++-format data files are mirrored
        // into the bucket; the catalog and the row store follow at the end of
        // the checkpoint, once they are flushed.
        // Cloned out in a block: the `std::sync::MutexGuard` from `lock()` lives
        // to the end of its statement, and this statement spans an await.
        let client = {
            let guard = self.context.object_store.lock().unwrap();
            guard.clone()
        };
        if let Some(client) = client {
            let root = self.dir.join("data");
            // An S3 client is synchronous (plain TCP, optional rustls): the
            // upload is blocking I/O, so it goes to the blocking pool.
            crate::scheduler::scheduler()
                .spawn_blocking(move || {
                    let _ = storage::s3::sync_tree(&client, &root, "data");
                })
                .await;
        }
        mirror?;
        checkpoint_mark(profile, &mut phase, "catalog_rewrite");
        // The checkpoint's one store flush, at the end as in
        // `NewTxn::Checkpoint` (`kv_store()->Flush()`, `new_txn_impl.cpp:1814`).
        // It covers everything the mirror published - `catalog|seg|…`,
        // `catalog|blk|…`, `idx_seg|`, `idx_chunk|…` and the layout rewrite -
        // and it raises `synced`, the marker the WAL pruning reads. Without it
        // those records stay in the memtable and a `kill -9` discards them: the
        // reference then sees block files whose segment records do not exist.
        self.txn.flush().await?;
        checkpoint_mark(profile, &mut phase, "store_flush");
        // The checkpoint's other two trees. `data/` alone is not enough for a
        // restart out of the bucket: the catalog holds the tables and the row
        // store holds their rows, so a directory restored from `data/` alone
        // has block files that belong to no table (measured: the table was
        // simply absent after the local files were wiped).
        // Same block: the guard may not cross the upload's await.
        self.upload_catalog_tree().await?;
        // The frame goes last, once every file it claims is on disk: the block
        // mirror, the index chunks and the store are all written and flushed
        // above, so a power loss either keeps the frame together with its data
        // or loses it and reopens at the previous checkpoint.
        //
        // `NewTxn::Checkpoint` commits after the files are written, and the
        // frame names what the files hold. Writing the frame before the flush
        // would let a `kill -9` keep a frame claiming records the SSTs do not
        // have; naming the ts frozen at the *start* of the checkpoint would
        // under-claim - the SST is written at the end, so it also holds a
        // commit that landed while the mirror ran, and the replay would then
        // redo it (measured: a replayed `DROP COLUMN` of an already dropped
        // column aborted the open).
        self.txn.append_checkpoint_flushed().await?;
        self.txn.rotate_wal_if_large().await?;
        self.txn.sync_wal().await?;
        // The checkpoint is where the delta-maintained total is checked against
        // a full scan (plan 4.2): it also absorbs any path that changed a tail
        // without refreshing.
        self.recompute_memindex_total();
        if profile {
            common::log_info!("checkpoint total: {:?}", ckpt_start.elapsed());
        }
        Ok(())
    }

    /// C++: a checkpoint with object storage — persist locally, then mirror the
    /// catalog and row store next to the C++-format `data` tree that
    /// [`Self::flush`] already uploads. No-op upload when no store is bound.
    pub async fn checkpoint_to_object_store(&self) -> Result<()> {
        self.flush().await?;
        self.upload_catalog_tree().await?;
        Ok(())
    }

    async fn upload_catalog_tree(&self) -> Result<()> {
        let client = {
            let guard = self.context.object_store.lock().unwrap();
            guard.clone()
        };
        if let Some(client) = client {
            let root = self.dir.join("catalog");
            crate::scheduler::scheduler()
                .spawn_blocking(move || storage::s3::sync_tree(&client, &root, "catalog"))
                .await?;
        }
        Ok(())
    }

    /// `SHOW VARIABLE` at the given scope.
    ///
    /// C++: `Infinity::ShowVariable` (`src/main/infinity_impl.cpp:311`). The
    /// value set follows `PhysicalShow::ExecuteShowGlobalVariable` /
    /// `ExecuteShowSessionVariable`; an unknown name is `NoSysVar`, as the
    /// reference's `default:` arm reports.
    pub fn show_variable(&self, name: &str, scope: variables::SetScope) -> Result<QueryResult> {
        let key = name.to_ascii_lowercase();
        let value = match scope {
            variables::SetScope::Global => {
                let var = variables::GlobalVariable::from_name(&key)
                    .ok_or_else(|| Error::Invalid(format!("No system variable: {key}")))?;
                self.global_variable_value(var)?
            }
            variables::SetScope::Session => {
                let var = variables::SessionVariable::from_name(&key)
                    .ok_or_else(|| Error::Invalid(format!("No system variable: {key}")))?;
                self.session_variable_value(var)
                    .ok_or_else(|| Error::Invalid(format!("No system variable: {key}")))?
            }
        };
        Ok(QueryResult::values(
            vec!["value".to_string()],
            vec![vec![Value::Str(value)]],
        ))
    }

    /// Tasks queued or running on the attached `BGTaskProcessor`; `0` when the
    /// engine has none (no background work can be in flight).
    pub(crate) fn bg_task_count(&self) -> usize {
        self.bg_processor
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.running_task_count())
            .unwrap_or(0)
    }

    /// `SHOW DATABASES`: `<database, dir, comment>`, as
    /// `PhysicalShow::ExecuteShowDatabases` (`physical_show_databases_impl.cpp`).
    pub(crate) async fn show_databases(&self) -> Result<QueryResult> {
        let databases = if let Some(mut databases) = self
            .read_bounded_display_catalog(catalog::layout::read_databases)
            .await?
        {
            if databases.iter().all(|(_, name)| name != "default_db") {
                databases.push((1, "default_db".into()));
            }
            databases.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            databases
        } else {
            self.storage
                .catalog
                .list_databases()?
                .into_iter()
                .map(|name| (self.database_id(&name), name))
                .collect()
        };
        let mut rows = Vec::new();
        for (id, name) in databases {
            reserve_display_row(3, name.len())?;
            // The directory includes the database's own id, even when its
            // name sorts before `default_db`.
            rows.push(vec![name, format!("db_{id}"), String::new()]);
        }
        Ok(QueryResult::values(
            vec![
                "database".to_string(),
                "dir".to_string(),
                "comment".to_string(),
            ],
            text_rows(rows),
        ))
    }

    /// `SHOW TABLES [FROM <db>]`: the reference's eight columns
    /// (`physical_show_tables_impl.cpp`). The Rust catalog tracks neither a
    /// create timestamp nor per-table block counts, so those report `0`.
    pub(crate) async fn show_tables(&self, db: Option<&str>) -> Result<QueryResult> {
        let db = db.map(str::to_string).unwrap_or_else(|| {
            if materialization::active() {
                self.db()
            } else {
                self.current_db.lock().unwrap().clone()
            }
        });
        let target = db.clone();
        let tables = self
            .read_bounded_display_catalog(move |store| {
                catalog::layout::read_tables_of_db(store, &target)
            })
            .await?;
        let mut rows = Vec::new();
        let mut push = |name: &str, id: u64, column_count: usize| -> Result<()> {
            reserve_display_row(8, db.len().saturating_add(name.len()))?;
            rows.push(vec![
                db.clone(),
                name.to_string(),
                id.to_string(),
                column_count.to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                String::new(),
            ]);
            Ok(())
        };
        if let Some(tables) = tables {
            for t in tables {
                push(&t.table_name, t.table_id, t.columns.len())?;
            }
        } else {
            let prefix = format!("{db}.");
            for t in self.storage.catalog.list_tables()? {
                if t.name.starts_with(&prefix) {
                    let name = t.name.split_once('.').map_or(t.name.as_str(), |(_, n)| n);
                    push(name, t.id, t.columns.len())?;
                }
            }
        }
        rows.sort_by(|a, b| a[1].cmp(&b[1]));
        Ok(QueryResult::values(
            vec![
                "database".to_string(),
                "table".to_string(),
                "id".to_string(),
                "column_count".to_string(),
                "segment_count".to_string(),
                "block_count".to_string(),
                "create_ts".to_string(),
                "comment".to_string(),
            ],
            text_rows(rows),
        ))
    }

    pub(crate) async fn display_table_meta(&self, table: &str) -> Result<catalog::TableMeta> {
        let db = self.db();
        let (db, name) = table.split_once('.').unwrap_or((&db, table));
        let (db, name) = (db.to_owned(), name.to_owned());
        let meta = match self
            .read_bounded_display_catalog(move |store| {
                catalog::layout::read_table(store, &db, &name)
            })
            .await?
        {
            Some(layout) => layout.as_ref().map(catalog::layout::table_meta_of),
            None => self.table_meta_lookup(table)?,
        };
        meta.ok_or_else(|| Error::NotFound(format!("table '{table}'")))
    }

    pub(crate) async fn table_column_display_rows(&self, table: &str) -> Result<Vec<Vec<Value>>> {
        let meta = self.display_table_meta(table).await?;
        let mut rows = Vec::new();
        for (i, name) in meta.columns.into_iter().enumerate() {
            let ty = meta.types.get(i).map_or("", String::as_str);
            let default = meta.defaults.get(i).and_then(Option::as_ref);
            let comment = meta.comments.get(i).and_then(Option::as_ref);
            if materialization::active() {
                let default_bytes = default.map_or(0, |text| {
                    if is_sparse_type(ty) {
                        // Formatting sparse float pairs can expand abbreviated numbers.
                        text.len()
                            .saturating_add(text.split(',').count().saturating_mul(384))
                    } else {
                        text.len()
                    }
                });
                reserve_display_row(
                    4,
                    name.len()
                        .saturating_add(ty.len())
                        .saturating_add(default_bytes)
                        .saturating_add(comment.map_or(0, String::len)),
                )?;
            }
            rows.push(vec![
                Value::Str(name),
                Value::Str(describe_type(ty)),
                Value::Str(render_column_default(default, ty)),
                Value::Str(comment.cloned().unwrap_or_else(|| "(empty)".to_string())),
            ]);
        }
        Ok(rows)
    }

    async fn read_bounded_display_catalog<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn storage::MetaStore) -> Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        if !materialization::active() {
            return Ok(None);
        }
        let bytes = materialization::CATALOG_BYTES;
        materialization::reserve(bytes)?;
        let store = Arc::clone(self.storage.catalog.store());
        crate::scheduler()
            .spawn_blocking(move || read(store.read_snapshot(bytes)?.as_ref()))
            .await
            .map(Some)
    }

    /// Rotates and prunes the WAL without touching the KV store. Called by the
    /// periodic checkpoint loop so a slow `flush` cannot let the log grow
    /// unbounded; only fsynced records are dropped.
    ///
    /// In production the periodic trigger awaits this directly
    /// (`engine::tasks`); the `#[cfg(test)]` name below is only the spelling the
    /// tests use for one tick by hand. Both are async - a synchronous adapter
    /// could only be a `block_on`, and there is nothing left to bridge.
    #[cfg(test)]
    pub async fn checkpoint_wal(&self) {
        self.checkpoint_wal_async().await;
    }

    /// Rotates and prunes the WAL without touching the KV store.
    pub(crate) async fn checkpoint_wal_async(&self) {
        let _ = self
            .run_admitted(|engine| Box::pin(engine.checkpoint_wal_owned()))
            .await;
    }

    async fn checkpoint_wal_owned(&self) -> Result<()> {
        // The reference's checkpoint appends a `kNewCheckpoint` entry and then
        // drops everything up to it. The entry is what makes the directory
        // readable by the reference (`GetReplayEntries` takes
        // `max_checkpoint_ts` from it and refuses a writable directory without
        // one); truncating alone leaves an empty log, which it also rejects.
        //
        // The frame may only claim what a store flush has already made durable.
        // Nothing here writes blocks or an SST: a DDL committed since the last
        // `flush` lives in the RocksDB memtable (catalog writes carry no log)
        // and a row lives in the block buffer, so a frame that named the clock
        // would hide both from the next replay - the entries that recreate them
        // sit below the floor. Measured: `test_alter_simple` lost its table
        // after a restart that killed the process between this frame and the
        // `flush` that follows it.
        let _ = self.txn.append_checkpoint_flushed().await;
        // A checkpoint keeps its sealed segment; `Cleanup` reclaims it, as in
        // `WalManager::Cleanup`.
        let _ = self.txn.rotate_wal_if_large().await;
        // The frame claims only records a flush covered, so it may be synced on
        // its own.
        let _ = self.txn.sync_wal().await;
        Ok(())
    }

    /// Runs the reference's optimize pass over the index mirrors: a mirror
    /// whose newest chunk does not cover every live row gets a merged chunk.
    ///
    /// Test-only name for [`Self::optimize_indexes_async`]: production submits
    /// the work to the background processor, which awaits that one.
    #[cfg(test)]
    pub async fn optimize_indexes(&self) -> Result<()> {
        self.optimize_indexes_async().await
    }

    /// The async body of [`Self::optimize_indexes`].
    pub async fn optimize_indexes_async(&self) -> Result<()> {
        // The optimize task only runs on a writable node
        // (`optimization_process_impl.cpp:174-185`).
        self.ensure_writable()?;
        // An optimize rewrites every index chunk, which allocates on top of
        // whatever the ingest already holds. It is a write for the purpose of
        // the ceiling: admitting it while over the critical watermark is how a
        // process that was merely close to the ceiling goes over it.
        self.admit_statement().await?;
        // An optimize rewrites the index chunks; a dump that was staged before
        // it no longer matches the index state.
        self.index_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.optimize_index_chunks().await?;
        // SPANN is rebuild-mode: its optimize is a dump plus a fold, and until
        // this call it had no branch at all - the doc's "OPTIMIZE INDEX does
        // nothing for spann" was literally true.
        let ts = self.checkpoint_ts();
        self.optimize_spann_indexes(ts).await
    }
}
