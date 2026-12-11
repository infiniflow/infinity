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

/// How the passes of [`Engine::compact_picked`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compacted {
    /// A pass committed a merge.
    Merged,
    /// The picker chose nothing.
    NothingPicked,
    /// Every pass found a segment it picked merged by another compaction.
    Stale,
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
    ///
    /// A client's compaction (Thrift `Compact`, REST `PUT …/compact`) runs again
    /// after a retryable conflict, picking and reading its segments afresh: a
    /// `DELETE`, `UPDATE`, index or column change that commits while it reads,
    /// another compaction of the table, or an optimize of one of its segments,
    /// is a reason to read again, not an error for the caller. A conflict
    /// reaches the client only when it is still there after
    /// [`Self::COMPACT_ATTEMPTS`] passes. A compaction that began its
    /// transaction after its read never reported one there, and lost the
    /// change instead: the rows a `DELETE` removed came back, a column change
    /// left the merged rows without it.
    ///
    /// Passes that all find their pick merged by another compaction return
    /// `Ok`: the segments they picked are merged.
    pub async fn compact_table(&self, table: &str) -> Result<()> {
        self.compact_picked(table, Self::compaction_candidates, Self::COMPACT_ATTEMPTS)
            .await
            .map(|_| ())
    }

    /// How many passes a client's [`Self::compact_table`] makes before it
    /// returns a retryable conflict. Each pass reads every source row again.
    pub(crate) const COMPACT_ATTEMPTS: usize = 8;

    /// One pass of [`Self::compact_table`]. The periodic task calls this and
    /// leaves a failed pass to its next tick. `true` when the pass committed a
    /// merge.
    pub(crate) async fn compact_table_once(&self, table: &str) -> Result<bool> {
        self.compact_picked(table, Self::compaction_candidates, 1)
            .await
            .map(|ended| ended == Compacted::Merged)
    }

    /// `NewTxn::Compact`: merge every segment of `table` into one new segment.
    ///
    /// This is the primitive the reference's compaction *tests* drive directly
    /// (`TestTxnCompact` calls `NewTxn::Compact` with explicit segment ids), so
    /// it merges unconditionally — even a single segment, which the manual and
    /// periodic tasks would never choose.
    ///
    /// Passes that all find a segment they picked merged by another
    /// compaction leave more than one segment, so they return a retryable
    /// conflict, as passes that all lose a conflict do.
    pub async fn compact_all_segments(&self, table: &str) -> Result<()> {
        // A table the catalog does not know is an error, not a table with
        // nothing to merge: the allocator's counters outlive a `DROP`.
        self.table_meta(&self.table_key(table))?;
        match self
            .compact_picked(table, Self::written_segments, Self::COMPACT_ATTEMPTS)
            .await?
        {
            Compacted::Stale => Err(Error::TxnConflict(format!(
                "every compaction pass of {table} found a segment it picked merged by another"
            ))),
            Compacted::Merged | Compacted::NothingPicked => Ok(()),
        }
    }

    /// The segments [`Self::compact_all_segments`] merges: every one that holds
    /// a row. An empty one is a claim its statement has not written yet
    /// (`compaction_candidates` skips it for the same reason).
    fn written_segments(&self, table: &str) -> Vec<u32> {
        self.segment_row_counts(table)
            .into_iter()
            .filter(|(_, rows)| *rows > 0)
            .map(|(segment, _)| segment)
            .collect()
    }

    /// Up to `attempts` passes, each merging what `pick` chooses at its start.
    ///
    /// A pass ends without a merge in two ways that are reasons to pick again,
    /// not results: a retryable conflict, and a stale pick - another compaction
    /// merged a picked segment while this one waited for the table's gate
    /// (`compact_segments` returns `false`). A conflict reaches the caller only
    /// when it is still there after the last pass; a stale last pass is
    /// [`Compacted::Stale`], and the caller says what that means for it.
    /// The next pass reads only after the statement it lost to is published:
    /// that statement's WAL record is in by then, and a pass waits for every
    /// record appended before it began (`compact_segments`).
    async fn compact_picked(
        &self,
        table: &str,
        pick: fn(&Self, &str) -> Vec<u32>,
        attempts: usize,
    ) -> Result<Compacted> {
        let mut attempt = 1;
        loop {
            let sources = pick(self, table);
            if sources.is_empty() {
                return Ok(Compacted::NothingPicked);
            }
            let pass: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<bool>> + Send + '_>,
            > = Box::pin(self.compact_segments(table, &sources));
            match pass.await {
                Ok(true) => return Ok(Compacted::Merged),
                Ok(false) | Err(Error::TxnConflict(_)) if attempt < attempts => attempt += 1,
                Ok(false) => return Ok(Compacted::Stale),
                Err(err) => return Err(err),
            }
        }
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
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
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
    pub(crate) fn republish_text_chunks_of(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
        held: &[(u32, String, u64, u64, u64)],
    ) {
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return;
        };
        let set = catalog::layout::SegmentSet {
            db_id: self.database_id_of(&qualified).to_string(),
            table_id: meta.id.to_string(),
            segments: Vec::new(),
        };
        let existing = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &set.db_id,
            &set.table_id,
            &index_id.to_string(),
        )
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
            self.populate_secondary_indexes(table);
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
                crate::engine::state::seal_text_index_gated(&shared).await;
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
        _merged_segment: u32,
        indexes: &[catalog::IndexMeta],
        compact_ts: u64,
    ) {
        // `with_chunk_ts` is a **task**-local scope, so the HNSW rebuild below
        // may await inside it: every task the build spawns inherits `ts`.
        crate::engine::with_chunk_ts(compact_ts, async {
            for im in indexes {
                if crate::is_secondary_kind(&im.index_type)
                    || im.index_type.eq_ignore_ascii_case("FULLTEXT")
                    || im.index_type.eq_ignore_ascii_case("SPANN")
                {
                    continue;
                }
                if im.index_type.eq_ignore_ascii_case("BMP") {
                    // Rebuild the index over the merged rows and seal it: the
                    // seal encodes the image the chunk has to be
                    // (`BMPHandler::SaveToPtr`), and `publish_index_chunks`
                    // writes exactly that.
                    let width = self
                        .table_schema(table)
                        .ok()
                        .and_then(|s| s.iter().position(|c| c == &im.column))
                        .and_then(|i| self.column_types(table).ok()?.get(i).cloned())
                        .map(|ty| crate::sparse_idx_width(&ty));
                    if let Some(width) = width {
                        let _ = self.sparse_index_by_id(table, &im.column, im.id, width);
                    }
                    self.seal_sparse_index(table, im.id).await;
                } else if im.index_type.eq_ignore_ascii_case("HNSW") {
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
                } else if im.index_type.eq_ignore_ascii_case("IVF") {
                    let _ = self.write_ivf_index(table, &im.name).await;
                    let key = self.table_key(table);
                    let mut tables = self.tables.lock().unwrap();
                    if let Some(rows) = tables.get_mut(&key).and_then(|e| e.ivf_mem.get_mut(&im.id))
                    {
                        rows.clear();
                    }
                } else if im.index_type.eq_ignore_ascii_case("PLAID")
                    || im.index_type.eq_ignore_ascii_case("SMVE")
                    || im.index_type.eq_ignore_ascii_case("EMVB")
                {
                    self.seal_multivector_index(table, im.id).await;
                    if im.index_type.eq_ignore_ascii_case("PLAID") {
                        let _ = self.write_plaid_index(table, &im.name).await;
                    }
                }
            }
            // The catalog records: `AddChunkIndexID1` inside the compaction
            // transaction. A BMP chunk is written by the mirror (its `.bmp`
            // spill is merged into one `chunk_N.idx` per segment), so this is
            // where its file and record appear together.
            if let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(table) {
                for im in indexes {
                    if crate::is_secondary_kind(&im.index_type)
                        || im.index_type.eq_ignore_ascii_case("FULLTEXT")
                        || im.index_type.eq_ignore_ascii_case("SPANN")
                    {
                        continue;
                    }
                    let _ = self
                        .publish_index_chunks(table, meta.id, (im.name.as_str(), compact_ts))
                        .await;
                }
            }
        })
        .await;
        // The chunk files are new: reload the readers so the merged segment is
        // served from them instead of the exact scan.
        self.reload_vector_indexes();
    }

    /// Rebuilds the spann trees of the segments this compaction renumbered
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
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return;
        };
        let Ok(indexes) = self.storage.catalog.indexes_of_table(&qualified) else {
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
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return;
        };
        let set = catalog::layout::SegmentSet {
            db_id: self.database_id_of(&qualified).to_string(),
            table_id: meta.id.to_string(),
            segments: Vec::new(),
        };
        let Ok(existing) = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &set.db_id,
            &set.table_id,
            &index_id.to_string(),
        ) else {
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
    ///
    /// `true` when it committed a merge; `false` when a picked segment held no
    /// row any more once it was this pass's turn: another compaction got there
    /// first.
    pub(crate) async fn compact_segments(&self, table: &str, sources: &[u32]) -> Result<bool> {
        // Compaction rewrites segments, so both the manual and the periodic
        // task require `kWritable` (`compaction_process_impl.cpp:270-295`).
        self.ensure_writable()?;
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "picked").await?;
        // One compaction at a time per table, serialized with `RENAME TABLE`
        // too: `_compact` outlives `claim`, so a rename waits until the claim
        // is either committed or dropped under the original name, and a second
        // compaction never begins its transaction before the first finishes.
        let compact_lock = self.compact_lock(table);
        let _compact = compact_lock.lock().await;
        // Phase 1: check that every picked segment still holds rows and claim
        // the merged segment before beginning the transaction or holding the
        // write gates across the history wait.
        //
        // Taking `batch_gate` across the claim excludes any in-flight `COPY`
        // (which allocates its segment before committing and appends its log
        // record afterwards). Running `claim_compaction_segment` inside
        // `between_commits` (`commit_lock`) excludes any mid-commit `INSERT`
        // and seals any unsealed segment:
        // - every `INSERT` that reserved rows below `claim` has already
        //   appended its WAL record (`ts <= last_appended_commit_ts`), and
        // - every `INSERT` or `COPY` from here on allocates above `claim`.
        //
        // Dropping `batch_gate` before `begin_after_history` lets every
        // earlier `INSERT` finish its bottom half and advance `visible_ts`.
        let gate = self.batch_gate(table);
        let claim = {
            let _batch = gate.lock().await;
            // The segments were picked before the lock. Every compaction of
            // this table passes `_compact`, so one that held it while this
            // pass waited has committed, or let its claim go, by now. A picked
            // segment that holds no row any more is the sign: that compaction
            // merged it, or it was a claim nobody wrote - an id the allocator
            // may hand out again, to this very pass's claim, which would then
            // retire its own merged segment. Either way the pick is stale and
            // another pass does the work: no commit, and no conflict with the
            // compaction that went first.
            let live: std::collections::HashSet<u32> = self
                .segment_row_counts(table)
                .into_iter()
                .filter(|(_, rows)| *rows > 0)
                .map(|(segment, _)| segment)
                .collect();
            if !sources.iter().all(|segment| live.contains(segment)) {
                return Ok(false);
            }
            #[cfg(test)]
            crate::engine::statements::park_compaction(table, "pre_claim").await?;
            // The merged segment: one past every id the table has used,
            // retired ones included, and **claimed** in the allocator before a
            // source row is read. An `INSERT` allocates inside its own commit,
            // without the gates this pass holds, so one that commits after
            // this opens the segment after `claim` instead of writing into a
            // source segment or at the merged segment's ids.
            self.txn
                .between_commits(async || self.claim_compaction_segment(table))
                .await?
        };
        let next_seg = claim.segment;
        let sources: std::collections::HashSet<u32> = sources.iter().copied().collect();
        let mut source_ids: Vec<u32> = sources.iter().copied().collect();
        source_ids.sort_unstable();
        // Phase 2: begin the transaction **before** anything below reads a
        // source row, and wait for every commit appended before it to finish
        // its bottom half (no `batch_gate` or `bottom_gate` is held here).
        //
        // That guarantees two things at once:
        // - every `INSERT` that reserved rows below `claim` (including into an
        //   unsealed source segment) has published its rows and stamped its
        //   append record before we read or rebase, and
        // - every `DELETE`/`UPDATE` in our history has published its
        //   tombstones, while any `DELETE`, `UPDATE` or column change that
        //   commits from here on is concurrent and caught by conflict checks.
        let mut t = self.txn.begin_after_history().await;
        // `NewTxn::Compact`: exclusive per table against writes and index DDL.
        // Named as every statement names the table (`db.t`): the rules match
        // tables by name, so the bare name conflicted with nothing.
        t.set_op(TxnOp::Compact {
            table: self.qualified_table(table),
            segments: source_ids.clone(),
        });
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "begun").await?;
        // Phase 3: one write batch at a time per table for the read + commit.
        // A compaction moves every row it merges and drops the buffer entries
        // of the segments it consumed, so it must not interleave with an
        // import's commit or with its block write (a row the compaction
        // cleared but never re-published left the mirror with an empty block).
        let _batch = gate.lock().await;
        // The table's **bottom** gate is taken here and held for the whole
        // pass, not just across the commit. Two steps below read and write the
        // segments this compaction is about to retire - the pre-write of the
        // buffered rows (`write_blocks_bounded_locked`, which requires its caller
        // to hold this gate) and the source-row read - and an append that
        // published rows into a source segment between them would be retired
        // without ever being copied. `EngineTxn` commits take this gate but not
        // `batch_gate`, so the batch gate alone does not exclude them.
        let compact_gate = self.bottom_gate(table);
        let compact_turn = compact_gate.lock().await;
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "gated").await?;
        // Compaction moves rows between segments without changing how many are
        // live, so the counter survives even though the mirror's row-id
        // snapshot does not (it stops matching the moment the first row moves).
        let live_rows = self.live_row_count(table)?;
        self.invalidate_block_mirror(table);
        // This pass moves rows by reading the **block files**. A segment the
        // append buffer still holds rows for has not got all of its rows there
        // yet, so those rows are written first - the reference reads rows out of
        // its blocks too, and it can always do so because `AppendInBlock` puts
        // them there during the commit. Skipping such a segment instead would
        // mean "a compaction right after an insert does nothing", which is what
        // `compact_all_segments`'s callers rely on it not doing.
        if source_ids.iter().any(|s| {
            let tables = self.tables.lock().unwrap();
            tables.get(&self.table_key(table)).is_some_and(|e| {
                (0..e.pending_rows.len()).any(|k| (e.pending_rows.row_id(k) >> 32) as u32 == *s)
            })
        }) {
            // No bound: every buffered row of this table is already committed
            // (a checkpoint's bound only decides which rows the *files* claim),
            // so this writes them all.
            let _ = self.write_blocks_bounded_locked(table, u64::MAX);
        }
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "claimed").await?;
        // The layout the row ids were allocated in, before anything moves: the
        // append log is rebased against it. Only the segments below the claim:
        // every append made before the claim is in them, every later one is in
        // a segment above it (`rebase_appends` keeps those after the merge).
        let layout: Vec<(u32, u64)> = self
            .segment_row_counts(table)
            .into_iter()
            .filter(|(segment, _)| *segment < next_seg)
            .collect();
        // Nothing reserves rows below the claim from here on. Every ordinary
        // `INSERT` below the claim already published during Phase 2, so this
        // safety check only trips if an uncommitted direct reservation (such
        // as `EngineTxn::append`) is still open below the claim: retiring a
        // source segment holding those rows would drop them, and a committed-
        // prefix block write would stop short of the merged segment.
        let below_claim: u64 = layout.iter().map(|(_, rows)| rows).sum();
        let published = self.committed_rows(table, u64::MAX) as u64;
        let reserved = self.append_totals(table).last().copied().unwrap_or(0);
        if published < reserved && published < below_claim {
            return Err(Error::TxnConflict(format!(
                "an append into {table} has not published the rows it reserved below segment {next_seg}"
            )));
        }
        // Only the picked segments' rows move, read one block at a time: a row
        // id names its segment, block and slot, so the walk never materialises
        // the table (compaction moves every row of its sources, and a table
        // scan per moved row would make it quadratic). The order - segment,
        // then offset - is the order the ids were handed out in, which is what
        // keeps the merged segment byte-identical to the reference's.
        let mut rows: Vec<(usize, Vec<u8>)> = Vec::new();
        {
            let mut cursor = self.block_cursor(table)?;
            for (segment, count) in &layout {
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
        }
        // The commit ts each moved row was appended at, run-length encoded over
        // the merged offsets: a statement still reading below this compaction
        // is handed merged ids by the full-text caches and must see exactly
        // the rows it saw in the sources (`MovedSegment`).
        let moved_runs: Vec<(u32, u32, u64)> = {
            let tables = self.tables.lock().unwrap();
            let mut runs: Vec<(u32, u32, u64)> = Vec::new();
            if let Some(entry) = tables.get(&self.table_key(table)) {
                for (i, (seq, _)) in rows.iter().enumerate() {
                    let origin = entry.origin_ts(*seq);
                    match runs.last_mut() {
                        Some((_, end, ts)) if *ts == origin && *end == i as u32 => *end += 1,
                        _ => runs.push((i as u32, i as u32 + 1, origin)),
                    }
                }
            }
            runs
        };
        // The new segment starts at its own row-id base (`segment_id << 32`).
        let base = (next_seg as usize) << 32;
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
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "read").await?;
        // `NewTxnManager::CommitTxn`: conflict check -> `PrepareCommitCompact`
        // -> WAL append+fsync. The reference writes the merged rows into the
        // new blocks while the statement runs and the block `version` +
        // `catalog|seg|`/`catalog|blk|` + `drop|seg|` markers in the prepare
        // phase (`new_txn_data_impl.cpp:2013`), i.e. everything the frame names
        // is on disk before the frame. The port committed first, so a kill in
        // between left the frame and the deprecations durable while the merged
        // segment had no blocks at all - the table came back with those rows
        // gone.
        // Ensure merged block/index-chunk files are durable on the data
        // filesystem before committing the compaction, so a concurrent
        // checkpoint's `txn.flush()` cannot advance `synced` past this commit
        // while its files are still only in the page cache.
        storage::wal::WalManager::sync_dir_fs(&self.dir.join("data")).await?;
        let turn = self.txn.reserve_commit_ts();
        let compact_ts = turn.ts();
        // `compact_turn` (taken at the top of this pass) is still held, which is
        // what makes the commit and the pre-write above one step with respect to
        // every other writer of this table. The callback below is a synchronous
        // `FnOnce` on a runtime worker that already holds the commit turn and
        // `commit_lock`, so it can neither `.await` nor take the gate.
        let tkey = self.table_key(table);
        let rollback_state = std::sync::Mutex::new(None);
        let _compact_ts = self
            .txn
            .commit_at_deferred_no_sync_or_rollback(
                t,
                compact_ts,
                async |_txn| {
                    let store = self.storage.catalog.store();
                    let id_log_keys = [
                        appends_key(&tkey),
                        append_ts_key(&tkey),
                        append_copy_key(&tkey),
                    ];
                    let saved_id_logs: Vec<(Vec<u8>, Option<Vec<u8>>)> = id_log_keys
                        .iter()
                        .map(|k| Ok((k.clone(), store.get(k)?)))
                        .collect::<Result<_>>()?;
                    let mut saved_catalog: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
                    let db_id = self.database_id_of(table);
                    let meta_id = self.storage.catalog.get_table_by_name(table)?.map(|m| m.id);
                    if let Some(table_id) = meta_id {
                        let unsealed_key = storage::catalog::catalog_format::catalog_table_tag_key(
                            &db_id.to_string(),
                            &table_id.to_string(),
                            "unsealed_segment_id",
                        )
                        .into_bytes();
                        // A failed read must stop the prepare before it mutates
                        // anything: `None` here would make the rollback delete a
                        // key that exists.
                        saved_catalog.push((unsealed_key.clone(), store.get(&unsealed_key)?));
                        if !source_ids.is_empty() {
                            let index_ids: Vec<u64> = self
                                .storage
                                .catalog
                                .list_indexes()?
                                .iter()
                                .filter(|im| {
                                    im.table == table || im.table == self.qualified_table(table)
                                })
                                .map(|im| im.id)
                                .collect();
                            let db_s = db_id.to_string();
                            let tbl_s = table_id.to_string();
                            for &seg in &source_ids {
                                for &idx_id in &index_ids {
                                    let pair =
                                        storage::catalog::catalog_format::catalog_index_segment_key(
                                            &db_s,
                                            &tbl_s,
                                            &idx_id.to_string(),
                                            seg,
                                        );
                                    if let Some(v) = store.get(pair.as_bytes())? {
                                        saved_catalog.push((pair.as_bytes().to_vec(), Some(v)));
                                    }
                                    for (k, v) in
                                        store.scan_prefix(format!("{pair}|").as_bytes())?
                                    {
                                        saved_catalog.push((k, Some(v)));
                                    }
                                }
                            }
                        }
                    }
                    let saved_entry = {
                        let mut tables = self.tables.lock().unwrap();
                        let entry = tables.entry(tkey.clone()).or_default();
                        let snap = (
                            entry.row_counter,
                            entry.write_batches,
                            entry.segments.clone(),
                            entry.block_rows.clone(),
                            entry.mirror_rows,
                            entry.live_rows,
                            entry.mirror_dirty,
                            entry.append_totals.clone(),
                            entry.append_ts.clone(),
                            entry.append_copy.clone(),
                            entry.open_appends.clone(),
                            entry.seg_appends.clone(),
                            entry.imports.clone(),
                            entry.pending_rows.clone(),
                            entry.pending_bytes,
                            std::sync::Arc::clone(&entry.moved_segments),
                        );
                        // A writer that allocated after the claim opened a segment
                        // past the merged one and owns the counter now; moving it back
                        // would hand that writer's next rows a new segment for nothing.
                        if !entry
                            .row_counter
                            .is_some_and(|(segment, _, _)| segment > next_seg)
                        {
                            entry.row_counter = Some((next_seg, rows.len() as u32, true));
                        }
                        entry.write_batches = 1;
                        // The merged rows all live in the new segment; their source segment
                        // metas are garbage collected with the old row keys, while the
                        // segments this compaction did not pick keep theirs.
                        entry.segments.retain(|id, _| !sources.contains(id));
                        let seg_appends = std::sync::Arc::make_mut(&mut entry.seg_appends);
                        seg_appends.retain(|id, _| !sources.contains(id));
                        let moved = std::sync::Arc::make_mut(&mut entry.moved_segments);
                        moved.retain(|id, _| !sources.contains(id));
                        if rows.is_empty() {
                            // Nothing to merge: the claimed segment stays empty and is
                            // not listed, as no compaction ever wrote it.
                            entry.segments.remove(&next_seg);
                            seg_appends.remove(&next_seg);
                            moved.remove(&next_seg);
                        } else {
                            entry.segments.insert(
                                next_seg,
                                SegmentEntry {
                                    id: next_seg,
                                    rows: rows.len() as u32,
                                },
                            );
                            seg_appends.insert(next_seg, vec![(0, rows.len() as u32, compact_ts)]);
                            moved.insert(
                                next_seg,
                                crate::blocks::MovedSegment {
                                    compact_ts,
                                    runs: moved_runs.clone(),
                                },
                            );
                        }
                        entry.block_index = None;
                        entry.block_rows = None;
                        entry.live_rows = Some(live_rows);
                        // Every row moved to the merged segment: the files still describe
                        // the source layout until the next checkpoint rewrites them.
                        entry.mirror_dirty = true;
                        snap
                    };
                    *rollback_state.lock().unwrap() =
                        Some((saved_entry, saved_id_logs, saved_catalog));
                    // The merged rows are one append of the compaction transaction: the
                    // reference writes every block of the new segment with that commit ts
                    // as its single `create`. The append log keeps the boundaries of the
                    // segments this compaction did not pick - the mirror lays them out in
                    // segment-id order and reads their block `version` files from the same
                    // log - and drops the merged segments' own boundaries.
                    if !sources.is_empty() {
                        // Read and rewritten under one lock, so a record stamped
                        // meanwhile is not written back unstamped.
                        let rebased = self.with_journals_mut(table, |entry| {
                            let rebased = Self::rebase_append_logs(
                                entry.append_totals.as_deref().unwrap_or(&[]),
                                entry.append_ts.as_deref().unwrap_or(&[]),
                                entry.append_copy.as_deref().unwrap_or(&[]),
                                &layout,
                                &sources,
                                rows.len() as u64,
                                compact_ts,
                            );
                            entry.append_totals = Some(rebased.totals.clone());
                            entry.append_ts = Some(rebased.ts.clone());
                            // A merge writes the new segment's blocks from the merged rows
                            // in one go, like an import: the null bitmap covers exactly
                            // those rows (tail bits of the last byte stay clear).
                            entry.append_copy = Some(rebased.copy.clone());
                            // The statements still waiting to stamp their record
                            // (behind this pass's gates) find it where it is now.
                            for index in entry.open_appends.values_mut() {
                                *index = rebased.moved.get(*index).copied().unwrap_or(usize::MAX);
                            }
                            rebased
                        });
                        let _ = self.write_id_log(&appends_key(&tkey), &rebased.totals);
                        let _ = self.write_id_log(&append_ts_key(&tkey), &rebased.ts);
                        let _ = self.write_id_log(&append_copy_key(&tkey), &rebased.copy);
                        if !rows.is_empty() {
                            // `PopulateIndex` runs inside the compaction transaction too, so the
                            // new segment's chunks carry its ts and cover the whole segment.
                            self.note_import_ts(table, next_seg, compact_ts);
                            self.note_import_rows(table, next_seg, rows.len() as u64);
                        }
                    }
                    // `drop|seg|…` / `drop|idx_seg|…` at the compaction's ts: the source
                    // segments stay on disk until `Cleanup`, and a reader at a later ts
                    // ignores them because of these records.
                    if !source_ids.is_empty() {
                        let table_id =
                            meta_id.ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
                        let index_ids: Vec<u64> = self
                            .storage
                            .catalog
                            .list_indexes()?
                            .iter()
                            .filter(|im| {
                                im.table == table || im.table == self.qualified_table(table)
                            })
                            .map(|im| im.id)
                            .collect();
                        self.storage.catalog.drop_segments(
                            &catalog::layout::SegmentSet {
                                db_id: db_id.to_string(),
                                table_id: table_id.to_string(),
                                segments: Vec::new(),
                            },
                            &index_ids,
                            &source_ids,
                            compact_ts,
                        )?;
                    }
                    // The merged segments' rows are gone with them (they are re-published
                    // under the new segment's ids below); the rows of segments this
                    // compaction did not pick stay in the buffer - clearing all of them
                    // dropped the rows of an import that had committed but whose mirror
                    // write had not run yet, and the next write then found an empty block.
                    {
                        let mut tables = self.tables.lock().unwrap();
                        if let Some(entry) = tables.get_mut(&tkey) {
                            entry.retain_buffered(|(seq, _)| {
                                !sources.contains(&((*seq >> 32) as u32))
                            });
                        }
                    }
                    let merged: Vec<(usize, Vec<u8>)> = rows
                        .iter()
                        .enumerate()
                        .map(|(i, (_, text))| (base + i, text.clone()))
                        .collect();
                    // Same rule as an import: the published rows and the block they
                    // land in are one step, or a checkpoint between them writes a block
                    // whose bitmap coverage came from a journal without these rows.
                    let _held = crate::engine::statements::HeldBottom::enter(&tkey);
                    self.publish_encoded_rows_buffered_only(table, &merged)?;
                    // `PrepareCommitCompact`: the merged segment's blocks and
                    // records belong to the compaction transaction; writing them here
                    // (before the frame) is what makes a kill harmless - the
                    // `drop|seg|…` markers above are in the same pre-frame phase, so
                    // a replay either sees the merged blocks or none of it.
                    if !rows.is_empty() && self.has_block_layout(table) {
                        self.write_blocks_bounded_locked(table, compact_ts)?;
                    }
                    drop(_held);
                    #[cfg(test)]
                    crate::engine::statements::park_compaction(table, "blocks").await?;
                    Ok(())
                },
                || {
                    if let Some((saved_entry, saved_id_logs, saved_catalog)) =
                        rollback_state.lock().unwrap().take()
                    {
                        {
                            let mut tables = self.tables.lock().unwrap();
                            let entry = tables.entry(tkey.clone()).or_default();
                            entry.row_counter = saved_entry.0;
                            entry.write_batches = saved_entry.1;
                            entry.segments = saved_entry.2;
                            entry.block_rows = saved_entry.3;
                            entry.mirror_rows = saved_entry.4;
                            entry.live_rows = saved_entry.5;
                            entry.mirror_dirty = saved_entry.6;
                            entry.append_totals = saved_entry.7;
                            entry.append_ts = saved_entry.8;
                            entry.append_copy = saved_entry.9;
                            entry.open_appends = saved_entry.10;
                            entry.seg_appends = saved_entry.11;
                            entry.imports = saved_entry.12;
                            entry.pending_rows = saved_entry.13;
                            entry.pending_bytes = saved_entry.14;
                            entry.moved_segments = saved_entry.15;
                            entry.block_index = None;
                        }
                        let store = self.storage.catalog.store();
                        for (k, v) in saved_id_logs {
                            match v {
                                Some(bytes) => {
                                    let _ = store.put(k.as_slice(), bytes.as_slice());
                                }
                                None => {
                                    let _ = store.delete(k.as_slice());
                                }
                            }
                        }
                        for (k, v) in saved_catalog {
                            match v {
                                Some(bytes) => {
                                    let _ = store.put(k.as_slice(), bytes.as_slice());
                                }
                                None => {
                                    let _ = store.delete(k.as_slice());
                                }
                            }
                        }
                    }
                    if let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(table) {
                        let db_id = self.database_id_of(table);
                        let seg_dir = self
                            .blocks_root()
                            .join(format!("db_{db_id}/tbl_{}/seg_{next_seg}", meta.id));
                        storage::chunk_store::remove_tree(&seg_dir);
                        let _ = self
                            .prune_catalog_entries_for_ts(Some((db_id, meta.id, next_seg)), |ts| {
                                ts == compact_ts
                            });
                    }
                },
            )
            .await?;
        // `CommitBottomCompact`: the merged rows are visible only once their
        // index entries are in place, so the commit stays unpublished until the
        // rebuild below finishes - `commit_at_deferred_or_rollback` leaves
        // `finish_bottom` to the caller, and the guard is that call, armed the
        // moment the commit is accepted.
        let _visible = BottomGuard::new(&self.txn, compact_ts);
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            claim.commit();
            // Every structure keyed by a row id refers to the old ids now:
            // block-level indexes, the in-memory secondary tails, the full-text
            // inverted index, the sparse documents and the vector buffers.
            entry.secondary.indexes.clear();
            entry.secondary.declared_types.clear();
            entry.secondary.disk.clear();
            // The full-text caches stay; `reindex_compacted_text` below adds
            // the rows this merge moved under their new ids and marks the
            // ids they left as overridden, which the sealed read paths
            // skip before the top-n cut.
            entry.text_epoch = entry.text_epoch.wrapping_add(1);
            let epoch = entry.text_epoch;
            for built in entry.text_built.values_mut() {
                built.0 = epoch;
            }
            entry.built_up_to = 0;
            entry.sparse.clear();
            entry.mv.clear();
            entry.hnsw_mem.clear();
            entry.vector.clear();
            entry.ivf.clear();
            entry.ivf_mem.clear();
            entry.spann.clear();
            entry.spann_mem.clear();
        }
        self.reindex_compacted_text(table, &rows, base, compact_ts)
            .await;
        #[cfg(test)]
        crate::engine::statements::park_compaction(table, "committed").await?;
        drop(compact_turn);
        // The merge renumbered every row, so every index posting now points at
        // a dead row id. Rebuild the declared indexes from the merged rows.
        self.rebuild_indexes()?;
        // The spann tree is row-id keyed, so the merge invalidated it above.
        // Rebuild it from the merged rows now, inside the compaction's bottom
        // half: the commit stays unpublished until it is done, so no query can
        // observe the table between "tree dropped" and "tree rebuilt". The
        // segment set excludes the sources explicitly - they are only dropped
        // at `compact_ts`, and this half still reads below it.
        let live_segments: std::collections::HashSet<u32> = self
            .segment_row_counts(table)
            .into_iter()
            .map(|(segment, _)| segment)
            .filter(|segment| !sources.contains(segment))
            .chain(std::iter::once(next_seg))
            .collect();
        crate::engine::state::with_read_ts_override_async(compact_ts, async {
            self.rebuild_spann_in(table, Some(&live_segments))
        })
        .await?;
        if crate::engine::text_index::ft_trace_enabled(&tkey) {
            let (segments, live_rows) = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(&tkey)
                    .map(|e| (e.segments.keys().copied().collect::<Vec<_>>(), e.live_rows))
                    .unwrap_or_default()
            };
            common::log_info!(
                "[FT] {table} compacted: next_seg={next_seg} merged_rows={} sources={source_ids:?} live_segments={segments:?} live_rows={live_rows:?}",
                rows.len()
            );
        }
        // The reference's compaction runs `PopulateIndex` for the merged
        // segment inside the compaction transaction, so that segment gets its
        // own index chunks and the source segments' chunks are deprecated
        // (`CompactTxnStore::ToWalEntry` -> `WalCmdDumpIndexV2`, `kCompact`).
        // The port reloads only the chunks the catalog lists, so the merged
        // segment's rows would otherwise stay in a memory tail and the old
        // chunks (whose row ids the merge retired) would keep answering.
        self.populate_compacted_indexes(table, next_seg, &source_ids, compact_ts)
            .await;
        // The trees of the merged segments were dropped with the commit (their
        // row ids are gone, §9.8). Rebuild them here instead of waiting for the
        // next checkpoint: the segment is fresh, so its chunk no longer matches
        // its live rows and `publish_index_chunks_of` dumps exactly that one.
        self.rebuild_compacted_spann(table, compact_ts).await;
        // The spann handles and their mem index were just dropped: the byte
        // ledger the watermarks read has to follow, or the table stays charged
        // for a tree nobody holds.
        self.refresh_memindex_charge(table);
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        // The commit is published only when `_visible` drops (end of scope), and
        // until then a query reads at a ts below `compact_ts` - it still sees the
        // source segments (`visible_block_ids`) and can publish an index of the
        // row ids this merge retires. Retire those: from `compact_ts` on, only an
        // index built against the merged layout may be served. The rebuild above
        // runs at `u64::MAX`, so it survives; a build a query started during the
        // merge is refused by `publish_text_index` - either because it started
        // before the epoch bump, or because the `ROW_ID` segments it indexed are
        // the ones this merge retires.
        //
        // Only the caches `reindex_compacted_text` moved onto the new ids carry
        // `compact_ts`; everything else was built from a retired layout. A
        // `built_ts < compact_ts` test is not enough to see that: a statement
        // reads at `current_ts() + 1`, so a build that started while this merge
        // was already running can claim a ts at or above `compact_ts` while it
        // still read the pre-merge rows (`TestParallelFulltextIndexReadWrite`,
        // `column "doctitle" is empty`).
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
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
        if let Ok(list) = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
        {
            for im in list
                .iter()
                .filter(|im| im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            {
                let cached = {
                    let tables = self.tables.lock().unwrap();
                    tables.get(&tkey).is_some_and(|entry| {
                        entry.text.get(&im.id).is_some_and(|_| {
                            entry
                                .text_built
                                .get(&im.id)
                                .is_some_and(|(built_epoch, built_ts)| {
                                    *built_epoch == entry.text_epoch
                                        && *built_ts >= entry.text_min_ts
                                })
                        })
                    })
                };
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
        }
        drop(_batch);
        let sync_err = self.txn.flush_after_commit(compact_ts).await.err();
        drop(_visible);
        if let Some(err) = sync_err {
            return Err(err);
        }
        Ok(true)
    }

    /// `WalCmdCompactV2` for a merge of `sources` into `next_seg`
    /// (`new_txn_data_impl.cpp:753-786`).
    pub(crate) fn compact_command(
        &self,
        table: &str,
        next_seg: u32,
        rows: usize,
        sources: &[u32],
    ) -> Result<storage::WalCmd> {
        let meta = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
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
            let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&im.table) else {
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
            if let Err(e) = self.write_plaid_index(&im.table, &im.name).await {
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
            let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&im.table) else {
                continue;
            };
            let prefixes = self.recovery_prefixes(&im, &meta, false)?;
            let segments = self.segment_row_counts(&im.table);
            // Rows the chains still hold but the table no longer has: a
            // `DELETE` leaves tombstones and a chunk keeps the member, so the
            // reclaimable garbage is `chain - live`, read off the row counts
            // rather than by scanning the delete journal (which is cumulative,
            // and would make every pass rebuild again).
            let live_rows = self.row_count(&im.table).unwrap_or(0) as u64;
            let mut covered_total = 0u64;
            let mut needs_dump = false;
            let mut over_cap = false;
            for (segment, rows) in &segments {
                let Some(dir) = self.spann_chunk_dir(&im.table, &im.name, *segment) else {
                    continue;
                };
                let live = self.live_chunk_files(&im.table, &im.name, *segment, &dir);
                if live.len() > max_open {
                    over_cap = true;
                }
                // Legacy delta records describe cumulative membership. They cannot
                // stand alone; OPTIMIZE replaces the chain with a full snapshot.
                match prefixes.get(segment).copied().unwrap_or(Some(0)) {
                    Some(end) => {
                        covered_total += end;
                        needs_dump |= end != *rows;
                    }
                    None => needs_dump = true,
                }
            }
            // The dead-row test is table-wide: `segment_row_counts` is a high
            // water mark (a delete does not lower it), so per-segment attribution
            // is not available without a scan. One segment's garbage is enough
            // to make a dump worth it, and a rebuild recomputes every segment.
            let dead = covered_total.saturating_sub(live_rows);
            let dead_share = live_rows > 0
                && dead.saturating_mul(100)
                    >= live_rows.saturating_mul(Self::SPANN_DEAD_REBUILD_PERCENT);
            if !needs_dump && !over_cap && !dead_share {
                continue;
            }
            // Publish the replacement before deprecating its sources. A member
            // count alone cannot distinguish a legacy delta from a full snapshot.
            self.publish_index_chunks_forced(&im.table, meta.id, (im.name.as_str(), ts))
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

    /// The checkpoint itself, without the mode gate: [`Self::cleanup`] runs it
    /// on a read-only replica too, where the reference's cleanup task is
    /// allowed (`background_process_impl.cpp:109`).
    /// Bytes of appended-but-unsealed rows the writer may hold.
    pub(crate) fn pending_budget(&self) -> usize {
        self.context
            .pending_budget
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `[storage]`-style knob for [`Self::pending_budget`].
    pub fn set_pending_budget(&self, bytes: usize) {
        self.context
            .pending_budget
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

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
        let mut mark = |name: &str| {
            if profile {
                eprintln!("checkpoint {name}: {:?}", phase.elapsed());
            }
            phase = std::time::Instant::now();
        };
        // The C++ block mirror is the storage of record; a table it cannot
        // write (a column with no block layout) keeps its rows buffered only.
        let mirror = self.flush_blocks(bound_ts).await;
        mark("flush_blocks");
        // Every table's rows are in a block for this bound, so the log below it
        // is reclaimable - `CLEANUP` prunes by the frame alone otherwise, and
        // the rows a previous crash left in the log would go with it. A table
        // the mirror could not encode keeps its rows buffered, so a checkpoint
        // that skipped one does not move this floor.
        if mirror.as_ref().copied().unwrap_or(false) {
            self.mirrored_ts
                .store(bound_ts, std::sync::atomic::Ordering::Relaxed);
        }
        // `EngineOptions::object_dir`: publish this checkpoint's data files as
        // the reference does (`pm|object|` + packed objects).
        if let Some(pm) = self.persistence.as_ref() {
            // `PersistenceManager` holds a `MetaStore` trait object that is not
            // `Send`, so it cannot cross to the blocking pool. It runs inline;
            // a checkpoint is already the one call that owns `flush_lock`, and
            // its cost is the file sweep `flush_blocks` above.
            if let Err(e) = pm.persist_directory() {
                common::log_error!("object dir: persisting failed: {e}");
            }
        }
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
        mark("spann+plaid");
        // The mirror writes the vector/IVF chunks, so reload after it.
        self.reload_vector_indexes();
        mark("reload_vector_indexes");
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
        mark("catalog_rewrite");
        // Make block/chunk files and their directory entries on the data
        // filesystem durable before `txn.flush()` raises `synced` (even when
        // `data/` and `wal/` live on separate filesystems).
        storage::wal::WalManager::sync_dir_fs(&self.dir.join("data")).await?;
        mark("sync_data");
        // The checkpoint's one store flush, at the end as in
        // `NewTxn::Checkpoint` (`kv_store()->Flush()`, `new_txn_impl.cpp:1814`).
        // It covers everything the mirror published - `catalog|seg|…`,
        // `catalog|blk|…`, `idx_seg|`, `idx_chunk|…` and the layout rewrite -
        // and it raises `synced`, the marker the WAL pruning reads. Without it
        // those records stay in the memtable and a `kill -9` discards them: the
        // reference then sees block files whose segment records do not exist.
        self.txn.flush()?;
        mark("store_flush");
        // The checkpoint's other two trees. `data/` alone is not enough for a
        // restart out of the bucket: the catalog holds the tables and the row
        // store holds their rows, so a directory restored from `data/` alone
        // has block files that belong to no table (measured: the table was
        // simply absent after the local files were wiped).
        // Same block: the guard may not cross the upload's await.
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
        // Same block: the guard may not cross the upload's await.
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
    pub(crate) fn show_databases(&self) -> Result<QueryResult> {
        let names = self.storage.catalog.list_databases()?;
        let rows = names
            .iter()
            .map(|name| {
                // `DatabaseInfo::db_entry_dir_` is the directory's name under
                // the data root, not its path, and it carries the database's
                // own id: `default_db` is created at startup, so it is `db_1`
                // even though `db1` sorts before it.
                vec![
                    name.clone(),
                    format!("db_{}", self.database_id(name)),
                    String::new(),
                ]
            })
            .collect();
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
    pub(crate) fn show_tables(&self, db: Option<&str>) -> Result<QueryResult> {
        let db = db
            .map(str::to_string)
            .unwrap_or_else(|| self.current_db.lock().unwrap().clone());
        let mut rows: Vec<Vec<String>> = self
            .storage
            .catalog
            .list_tables()?
            .into_iter()
            .filter(|t| t.name.starts_with(&format!("{db}.")))
            .map(|t| {
                vec![
                    db.clone(),
                    t.name
                        .split_once('.')
                        .map(|(_, n)| n)
                        .unwrap_or(&t.name)
                        .to_string(),
                    t.id.to_string(),
                    t.columns.len().to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    String::new(),
                ]
            })
            .collect();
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
