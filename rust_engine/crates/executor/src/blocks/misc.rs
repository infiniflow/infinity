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

thread_local! {
    /// Blocks the prefilter skipped, so a test can prove the read happened.
    pub static PRUNED_BLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The ts a deleted block slot carries when the delete's commit ts is unknown.
///
/// `BlockVersion::CheckDelete` hides a slot whose ts is non-zero and not newer
/// than the reader's, so any value in `[1, reader_ts]` works. A settled delete
/// carries its transaction's commit ts (`settle_delete_ts`); only a delete that
/// was never stamped - one the previous process recorded but did not commit, or
/// a row deleted before the ts log existed - falls back to this.
pub(crate) const DELETED_MIRROR_TS: u64 = 1;

/// The mirror rewrite lock of one table.
///
/// A commit re-mirrors its table (`refresh_block_mirror`), so two concurrent
/// writes on the same table would interleave the block writes and the stale
/// directory sweep of the rewrite. The lock is **per table** (plan §5.1/O15):
/// everything the rewrite touches - the table's `seg_*` directories, its
/// `SegmentSet`, its catalog records - is table-scoped, so different tables
/// have nothing to serialise.
///
/// Why not finer: a block write already runs inside the table's bottom gate, so
/// no two writers of one table exist and a block lock would buy nothing; a
/// segment lock would let two writers of one table interleave "write segment A"
/// with "sweep the stale segments", and the sweep's `live` set is computed for
/// the whole table.
///
/// The registry lock is held only long enough to clone the `Arc`; the caller
/// locks the table's mutex **after** releasing it, so the existing order
/// (`tables` -> mirror, never mirror -> `tables`) is preserved.
pub(crate) fn mirror_write_lock(table: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
    let mut map = mirror_lock_map()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(table.to_string())
        .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
        .clone()
}

type MirrorLocks =
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>;

fn mirror_lock_map() -> &'static MirrorLocks {
    static LOCKS: std::sync::OnceLock<MirrorLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Forgets `table`'s mirror lock, so a catalog that creates and drops tables
/// (a test loop, a tenant) does not grow the registry for the life of the
/// process.
pub(crate) fn forget_mirror_write_lock(table: &str) {
    if let Ok(mut locks) = mirror_lock_map().try_lock() {
        locks.remove(table);
    }
}

impl Default for HnswOptions {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construction: 200,
            metric: index::vector::Metric::L2,
            encoding: index::vector::HnswEncoding::Plain,
            lsg: None,
        }
    }
}

/// `column` reordered by `order`.
pub(crate) fn permute_column(column: &ColumnData, order: &[usize]) -> ColumnData {
    column.permute(order)
}

impl PlaidOptions {
    pub(crate) const DEFAULT: Self = Self {
        nbits: 4,
        n_centroids: 0,
        colbertsar: false,
    };
}

impl Default for PlaidOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One numeric bound, in the column's own domain.
#[derive(Clone, Copy)]
pub(crate) enum Num {
    F(f64),
    I(i64),
}

fn vector_run_bounds(ids: &[u64], at: usize) -> (usize, u32, u16) {
    let seq = ids[at];
    let segment = (seq >> 32) as u32;
    let block_no = ((seq & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY as u64) as u16;
    let mut end = at + 1;
    while end < ids.len()
        && (ids[end] >> 32) as u32 == segment
        && ((ids[end] & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY as u64) as u16 == block_no
    {
        end += 1;
    }
    (end, segment, block_no)
}

fn mask_unwanted(values: &mut [Value], wanted_cols: Option<&[usize]>) {
    let Some(cols) = wanted_cols else {
        return;
    };
    for (i, cell) in values.iter_mut().enumerate() {
        if !cols.contains(&i) {
            *cell = Value::Null;
        }
    }
}

fn sorted_block_runs(ids: &[u64]) -> Vec<(u32, u16, Vec<usize>)> {
    let mut sorted: Vec<usize> = ids.iter().map(|id| *id as usize).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs = Vec::new();
    let mut at = 0usize;
    while at < sorted.len() {
        let seq = sorted[at];
        let segment = (seq >> 32) as u32;
        let block_no = ((seq & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY) as u16;
        let mut end = at + 1;
        while end < sorted.len()
            && (sorted[end] >> 32) as u32 == segment
            && ((sorted[end] & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY) as u16 == block_no
        {
            end += 1;
        }
        runs.push((segment, block_no, sorted[at..end].to_vec()));
        at = end;
    }
    runs
}

struct TensorBlockScore<'a> {
    db_id: u64,
    table_id: u64,
    segment: u32,
    block_no: u16,
    rows: Vec<(u64, usize)>,
    col: usize,
    dim: usize,
    query: &'a [Vec<f32>],
    declared: &'a str,
    elem: i32,
    codec: storage::definition::multivector::MultiVectorCodec,
    codebook: Option<&'a storage::definition::multivector::MultiVectorCodebook>,
}

#[allow(clippy::type_complexity)]
fn group_ids_by_block(ids: &[u64]) -> std::collections::BTreeMap<(u32, u16), Vec<(u64, usize)>> {
    // The ids arrive in query order, not row order: group them so each block
    // is mapped once. The slot is the low 32 bits of the row id modulo the
    // block capacity (`ROW_ID = segment << 32 | block * capacity + slot`).
    let mut by_block: std::collections::BTreeMap<(u32, u16), Vec<(u64, usize)>> =
        Default::default();
    for seq in ids {
        let row = (*seq & 0xffff_ffff) as usize;
        by_block
            .entry(((seq >> 32) as u32, (row / DEFAULT_BLOCK_CAPACITY) as u16))
            .or_default()
            .push((*seq, row % DEFAULT_BLOCK_CAPACITY));
    }
    by_block
}

#[allow(clippy::too_many_arguments)]
fn tensor_slot_score(
    slots: &[u8],
    outline: &[u8],
    seq: u64,
    slot: usize,
    version: &storage::definition::format::BlockVersionFile,
    dead: &common::RowBitmap,
    query: &[Vec<f32>],
    dim: usize,
    declared: &str,
    elem: i32,
    codec: storage::definition::multivector::MultiVectorCodec,
    codebook: Option<&storage::definition::multivector::MultiVectorCodebook>,
    scratch: &mut Vec<f32>,
) -> Result<Option<f32>> {
    if version.deleted.stamp(slot) != 0 || dead.contains(seq) {
        return Ok(None);
    }
    let at = slot * 8;
    let Some(bytes) = slots.get(at..at + 8) else {
        return Ok(None);
    };
    let Ok(word) = <[u8; 8]>::try_from(bytes) else {
        return Ok(None);
    };
    let word = u64::from_le_bytes(word);
    let count = (word & 0xffff) as usize;
    let offset = (word >> 16) as usize;
    if count == 0 {
        return Ok(None);
    }
    check_multivector_codebook(declared, Some(codec), count, codebook)?;
    materialization::reserve_elements::<&[f32]>(count)?;
    reserve_tensor_scratch(scratch, count, dim, codec, elem)?;
    Ok(storage::definition::multivector::score_row(
        query, outline, offset, count, dim, elem, codec, codebook, scratch,
    ))
}

fn reserve_tensor_scratch(
    scratch: &mut Vec<f32>,
    count: usize,
    dim: usize,
    codec: storage::definition::multivector::MultiVectorCodec,
    elem: i32,
) -> Result<()> {
    if codec.is_raw() && elem == 6 {
        return Ok(());
    }
    let needed = count.saturating_mul(dim);
    if needed > scratch.capacity() {
        // `score_row` clears and reuses `scratch`, so only the
        // capacity growth beyond the current buffer is a new
        // allocation to charge - not every decoded row.
        let growth = needed - scratch.capacity();
        materialization::reserve_elements::<f32>(growth)?;
        scratch.reserve(needed - scratch.len());
    }
    Ok(())
}

type BlockMap = Arc<std::sync::Mutex<storage::block_index::BlockIndex>>;

pub(crate) struct BlockCursor<'a> {
    pub(crate) engine: &'a Engine,
    /// Fully-qualified table name (`db.table`), the form the row keys use.
    pub(crate) table: String,
    pub(crate) meta: catalog::TableMeta,
    pub(crate) types: Vec<i32>,
    /// `(segment, block)` of the blocks a reader may see.
    pub(crate) visible: std::collections::HashSet<(u32, u16)>,
    /// The block map `visible` came from: a different `Arc` is a writer that
    /// rescanned (`BlockCursor::refresh_visible`), the same one cannot hold a
    /// block the snapshot is missing.
    pub(crate) index: Option<BlockMap>,
    pub(crate) root: PathBuf,
    /// The block last decoded, with the rewrite generation and the `version`
    /// that says which of its slots are live. A later generation means the
    /// files were rewritten (for example by a checkpoint folding patches), so
    /// the cached mapping must be resolved again.
    pub(crate) block: Option<(BlockId, u64, Arc<MappedBlock>)>,
    /// Rows deleted since the last checkpoint, shared with the engine's
    /// journal bitmap rather than copied: `row` asks once per row, and the
    /// per-cursor copy of a `HashSet` was `O(deleted rows)` on every query.
    pub(crate) dead: std::sync::Arc<common::RowBitmap>,
}

/// Receives one block's vectors; returns whether to keep walking.
pub(crate) type VectorBlockSink<'a> = dyn FnMut(&[(u64, Vec<f32>)]) -> bool + 'a;

/// Receives one block's mapped `f32` array, its base row id and the slots to
/// score; returns whether to keep walking.
pub(crate) type F32BlockSink<'a> = dyn FnMut(usize, &[f32], &[usize]) -> bool + 'a;

type CheckedVectors = (Vec<(usize, Vec<f32>)>, bool);

impl<'a> BlockCursor<'a> {
    pub(crate) fn new(engine: &'a Engine, table: &str) -> Result<Self> {
        let table = engine.qualified_table(table);
        let meta = engine
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "a column of '{table}' has no C++ block layout, so its rows are not in blocks"
                ))
            })?;
        let index = engine.block_index_for(&table);
        let visible = engine
            .visible_block_ids(&table)
            .into_iter()
            .map(|id| (id.segment_id, id.block_id))
            .collect();
        let dead = engine
            .tombstone_set_at(&table, crate::read_ts())
            .unwrap_or_default();
        Ok(Self {
            engine,
            table,
            meta,
            types,
            visible,
            index,
            root: engine.blocks_root(),
            block: None,
            dead,
        })
    }

    /// Re-reads the visible blocks and the delete journal, if the writer rescanned
    /// its block map since this cursor was created.
    ///
    /// The block writer moves rows from the append buffer into a block **without**
    /// any ordering against a reader: it writes the block's files and only then
    /// retires the buffered copies, so a cursor that snapshotted the block set
    /// before that write sees neither the buffer's row nor the block that now
    /// holds it. A full-text hit list lands exactly there - a compaction renumbers
    /// the postings under a statement that started before the merge, and the
    /// merged rows are the ids the cache names. Re-reading the set is what turns
    /// the miss back into a hit.
    ///
    /// The block writer replaces the table's map with a fresh `Arc` once its files
    /// are on disk (`write_blocks_mode_with`), so an unchanged `Arc` means no
    /// block can have been added: the answer stays short and nothing is rescanned.
    fn refresh_visible(&mut self) -> bool {
        let Some(index) = self.engine.block_index_for(&self.table) else {
            return false;
        };
        if self
            .index
            .as_ref()
            .is_some_and(|seen| Arc::ptr_eq(seen, &index))
        {
            return false;
        }
        self.visible = self
            .engine
            .visible_block_ids(&self.table)
            .into_iter()
            .map(|id| (id.segment_id, id.block_id))
            .collect();
        self.dead = self
            .engine
            .tombstone_set_at(&self.table, crate::read_ts())
            .unwrap_or_default();
        self.index = Some(index);
        self.block = None;
        true
    }

    /// Whether the cursor may read this block, asked for a row that the append
    /// buffer no longer holds. Only a block set read after the buffer is sure to
    /// name the block a checkpoint moved the row to.
    fn names_block(&mut self, segment: u32, block: u16) -> bool {
        self.visible.contains(&(segment, block))
            || (self.refresh_visible() && self.visible.contains(&(segment, block)))
    }

    /// Whether the blocks were listed again since `listed`, by the pass itself
    /// ([`Self::names_block`]) or by this call.
    fn relisted_since(&mut self, listed: Option<&BlockMap>) -> bool {
        self.refresh_visible();
        match (listed, &self.index) {
            (Some(listed), Some(index)) => !Arc::ptr_eq(listed, index),
            (listed, index) => listed.is_some() != index.is_some(),
        }
    }

    /// Many rows at once, in id order.
    ///
    /// The ids are grouped by block and each block is decoded once, instead of
    /// once per row: a 5k-row `UPDATE` names 5k ids that all live in one block,
    /// and decoding the block per id was most of its scan.
    ///
    /// A short answer is retried once against a fresh block set (see
    /// [`Self::refresh_visible`]), for a block that could not be decoded.
    /// Returns the cached block for `id`, re-resolving it when the block's
    /// rewrite generation moved (a patch fold or any other rewrite replaced
    /// the files under the cached mapping).
    fn ensure_block(&mut self, id: BlockId) -> Option<Arc<MappedBlock>> {
        for _ in 0..8 {
            let generation = self.engine.block_generation(id);
            if let Some((cached, seen, block)) = &self.block {
                if *cached == id && *seen == generation {
                    return Some(Arc::clone(block));
                }
            }
            let block = self.engine.block_map(&self.table, &self.root, id).ok()?;
            let after = self.engine.block_generation(id);
            if after != generation {
                // A rewrite landed while mapping: do not cache an old mapping
                // under the new generation; retry against the fresh generation.
                continue;
            }
            self.block = Some((id, after, Arc::clone(&block)));
            return Some(block);
        }
        // Continuous rewrites: return an uncached mapping rather than risking
        // a stale mapping cached under a generation it did not observe.
        let block = self.engine.block_map(&self.table, &self.root, id).ok()?;
        self.block = None;
        Some(block)
    }

    /// Reads `ids`, decoding only `wanted_cols` when given (leaving other slots
    /// as `Value::Null` so column indices stay aligned with the table schema).
    pub(crate) fn rows_wanted_cols(
        &mut self,
        ids: &[u64],
        wanted_cols: Option<&[usize]>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let mut complete = true;
        let listed = self.index.clone();
        let mut out = self.rows_of(ids, wanted_cols, &mut complete)?;
        if !complete && self.relisted_since(listed.as_ref()) {
            out = self.rows_of(ids, wanted_cols, &mut complete)?;
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_block_rows(
        &self,
        id: BlockId,
        version: &storage::definition::format::BlockVersionFile,
        columns: &dyn storage::definition::format::BlockColumns,
        journal: &crate::blocks::patch::PatchJournal,
        read_ts: u64,
        wanted_cols: Option<&[usize]>,
        wanted: Option<&std::collections::HashSet<usize>>,
    ) -> Result<
        std::result::Result<
            crate::blocks::engine::DecodedRows,
            crate::blocks::engine::DecodeFailure,
        >,
    > {
        let patch = (!journal.is_empty()).then(|| PatchRead::new(journal, read_ts));
        let codebooks = self.engine.resolve_column_codebooks(
            id.db_id,
            id.table_id,
            &self.meta.ids,
            &self.meta.types,
        )?;
        Ok(Engine::decode_rows_of_values(
            &crate::blocks::engine::RowDecodeSpec {
                ids: &self.meta.ids,
                type_text: &self.meta.types,
                types: &self.types,
                codebooks: &codebooks,
                id,
                version,
                columns,
                wanted: wanted_cols,
                null_probe: &[],
            },
            None,
            wanted,
            patch,
        ))
    }

    /// [`Self::rows`] against the snapshot the cursor holds. `complete` says every
    /// id was accounted for (decoded, buffered, or deleted).
    fn rows_of(
        &mut self,
        ids: &[u64],
        wanted_cols: Option<&[usize]>,
        complete: &mut bool,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let mut out: Vec<(usize, Vec<Value>)> = Vec::with_capacity(ids.len());
        for (segment, block_no, run) in sorted_block_runs(ids) {
            self.collect_run_rows(segment, block_no, run, wanted_cols, complete, &mut out)?;
        }
        out.sort_by_key(|(seq, _)| *seq);
        Ok(out)
    }

    /// Drains the buffered rows of one block run into `out`, then hands the
    /// rest of the run to [`Self::decode_run_rows`].
    fn collect_run_rows(
        &mut self,
        segment: u32,
        block_no: u16,
        run: Vec<usize>,
        wanted_cols: Option<&[usize]>,
        complete: &mut bool,
        out: &mut Vec<(usize, Vec<Value>)>,
    ) -> Result<()> {
        // The buffer is consulted once for the whole run, not per row.
        let live: std::collections::HashSet<usize> = run
            .into_iter()
            .filter(|seq| !self.dead.contains(*seq as u64))
            .collect();
        let mut pending = self.engine.buffered_rows_for(&self.table, &live)?;
        let mut wanted: std::collections::HashSet<usize> = Default::default();
        for seq in &live {
            let Some(mut values) = pending.remove(seq) else {
                wanted.insert(*seq);
                continue;
            };
            mask_unwanted(&mut values, wanted_cols);
            out.push((*seq, values));
        }
        if wanted.is_empty() {
            return Ok(());
        }
        self.decode_run_rows(segment, block_no, wanted, wanted_cols, complete, out)
    }

    fn decode_run_rows(
        &mut self,
        segment: u32,
        block_no: u16,
        mut wanted: std::collections::HashSet<usize>,
        wanted_cols: Option<&[usize]>,
        complete: &mut bool,
        out: &mut Vec<(usize, Vec<Value>)>,
    ) -> Result<()> {
        if !self.names_block(segment, block_no) {
            *complete = false;
            return Ok(());
        }
        let id = BlockId {
            db_id: self.engine.database_id_of(&self.table),
            table_id: self.meta.id,
            segment_id: segment,
            block_id: block_no,
        };
        // Match the checkpoint's fold lock order: take the patch read
        // guard before resolving the block mapping, so a fold cannot
        // replace the mapping and remove the overlaid cells between them.
        let read_ts = crate::read_ts();
        let patch_handle = self.engine.patch_handle(&self.table);
        let patch_guard = patch_handle.read().unwrap();
        let Some(block) = self.ensure_block(id) else {
            *complete = false;
            return Ok(());
        };
        let version = block.version();
        // The same snapshot visibility as the projected scan:
        // `BlockVersion::Delete` hides a slot only when its delete committed
        // at or before `read_ts`, and a slot created after `read_ts` does not
        // exist yet for this reader.
        let created_at = Engine::created_at(version, read_ts);
        wanted.retain(|seq| {
            let slot = (*seq & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY;
            Engine::slot_visible(version, slot, created_at, read_ts)
        });
        if wanted.is_empty() {
            return Ok(());
        }
        let rows = match self.decode_block_rows(
            id,
            version,
            block.as_ref(),
            &patch_guard,
            read_ts,
            wanted_cols,
            Some(&wanted),
        )? {
            Ok(rows) => rows,
            Err(crate::blocks::engine::DecodeFailure::Undecodable) => {
                crate::engine::pg_compat::materialization::check_active()?;
                *complete = false;
                return Ok(());
            }
            Err(crate::blocks::engine::DecodeFailure::Codebook(error)) => return Err(error),
        };
        if rows.len() < wanted.len() {
            *complete = false;
        }
        out.extend(rows);
        Ok(())
    }

    /// The embedding column of `ids` as `f32`, one decode per block the ids
    /// touch: [`Self::rows`] for the one caller that wants numbers rather than
    /// the row's text form (the exact rescoring of a vector query).
    ///
    /// A row the append buffer holds has no block bytes, so its cell is parsed
    /// from the text it was written as - the same value, just not yet mirrored.
    pub(crate) fn vectors(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        ids: &[u64],
    ) -> Result<Vec<(usize, Vec<f32>)>> {
        self.vectors_checked(col, dim, element_type, ids)
            .map(|(out, _)| out)
    }

    /// [`Self::vectors`] plus whether every requested live non-NULL vector was
    /// actually read. `Ok(None)` NULL slots are valid skips; a missing block,
    /// a decode failure or a malformed buffered cell leaves `complete == false`
    /// so a publisher can refuse to advance its covered prefix.
    pub(crate) fn vectors_checked(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        ids: &[u64],
    ) -> Result<CheckedVectors> {
        let mut complete = true;
        let listed = self.index.clone();
        let mut out = self.vectors_of(col, dim, element_type, ids, &mut complete)?;
        if !complete && self.relisted_since(listed.as_ref()) {
            complete = true;
            out = self.vectors_of(col, dim, element_type, ids, &mut complete)?;
        }
        Ok((out, complete))
    }

    /// The exact dense scan's zero-allocation walk: every visible `f32` row of
    /// the column, handed to `each` as its **mapped bytes** (`dim` little-endian
    /// `f32`), block by block.
    ///
    /// Unlike [`Self::for_each_block_vector`] this never builds a `Vec<f32>` per
    /// row: the caller scores straight out of the mapping. The profile put that
    /// copy at 64% of a SIFT 1M scan. The caller must treat `row` as
    /// `chunks_exact(4).map(f32::from_le_bytes)`.
    ///
    /// `each(seq, row)` returns whether to keep walking. Rows still in the
    /// append buffer have no block bytes, so they are handed to `each_buffered`
    /// as decoded `f32` after the blocks - a table with no checkpoint yet is
    /// entirely this case.
    pub(crate) fn for_each_block_f32(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        // `(base, floats, slots)`: the block's `f32` array and the slots to
        // score, handed over once per block rather than once per row, so the
        // caller's loop is one call per 8192 rows instead of 8192.
        each_block: &mut F32BlockSink<'_>,
    ) -> Result<()> {
        if element_type != 6 {
            return Ok(());
        }
        // The cursor already holds the visible set and the block index from
        // construction: asking the engine again re-reads the catalog (RocksDB)
        // and re-locks the index, per query, for a list the cursor has.
        let blocks: Vec<storage::definition::format::BlockId> = match &self.index {
            Some(index) => {
                let index = index.lock().unwrap();
                index
                    .metas()
                    .filter(|meta| {
                        self.visible
                            .contains(&(meta.id.segment_id, meta.id.block_id))
                    })
                    .map(|meta| meta.id)
                    .collect()
            }
            None => Vec::new(),
        };
        let has_dead = !self.dead.is_empty();
        for id in blocks {
            if !self.visible.contains(&(id.segment_id, id.block_id)) {
                continue;
            }
            let Some(block) = self.ensure_block(id) else {
                break;
            };
            let column = crate::blocks::engine::EmbeddingColumn {
                declared: &self.meta.types,
                storage: &self.types,
                col,
                dim,
                element_type,
            };
            let version = block.version();
            let base =
                ((id.segment_id as usize) << 32) | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY);

            let Some((body, slots)) =
                self.engine
                    .block_f32_body(&self.meta.ids, column, version, block.as_ref())
            else {
                break;
            };

            // The block's data region typed as `f32` in place: a row is then a
            // slice of that array, which is what the SIMD kernel takes.
            let Some(floats) = storage::mapped::f32_slice(body) else {
                break;
            };
            // The block's visible slots are already decided (`block_f32_body`
            // drops the version's deleted ones); `dead` is the uncheckpointed
            // delete log, filtered here so the caller sees one clean block.
            let kept: Vec<usize> = if has_dead {
                slots
                    .into_iter()
                    .filter(|slot| !self.dead.contains((base + *slot) as u64))
                    .collect()
            } else {
                slots
            };
            if !kept.is_empty() && !each_block(base, floats, &kept) {
                return Ok(());
            }
        }
        for (seq, cell) in self.engine.pending_vector_cells(&self.table, col, None)? {
            if self.dead.contains(seq as u64) {
                continue;
            }
            let Some(vector) = cell.into_vector(element_type == 0) else {
                continue;
            };
            if vector.len() == dim && !each_block(seq, &vector, &[0]) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// `MaxSim` for the rows `ids` name, scored straight out of the column's
    /// blocks: one decode per block the ids touch, no text round trip.
    ///
    /// This is what lets the multi-vector index keep only the row ids it
    /// published instead of its own copy of the vectors (the `.mvec` segment
    /// files it used to write): the column already holds them, and a row's
    /// tokens are one `&[f32]` slice of the block's outline.
    pub(crate) fn tensor_scores(
        &mut self,
        col: usize,
        dim: usize,
        query: &[Vec<f32>],
        ids: &[u64],
        out: &mut Vec<(u64, f32)>,
    ) -> Result<()> {
        if dim == 0 || ids.is_empty() {
            return Ok(());
        }
        materialization::reserve_elements::<((u32, u16), Vec<(u64, usize)>)>(ids.len())?;
        materialization::reserve_elements::<(u64, usize)>(ids.len())?;
        materialization::reserve_elements::<u64>(ids.len())?;
        let by_block = group_ids_by_block(ids);
        let db_id = self.engine.database_id_of(&self.table);
        let table_id = self.meta.id;
        // The column's declared type carries its storage codec (`RAW` by
        // default). Reranking reads the outline through that codec: a compact
        // row decodes to `f32` once into `scratch`, and a raw `FLOAT` row is
        // still borrowed in place.
        let declared = self.meta.types.get(col).map(String::as_str).unwrap_or("");
        let (_, _, elem) = tensor_shape(declared).unwrap_or((14, dim, 6));
        let codec =
            storage::definition::multivector::codec_of_type_text(declared).unwrap_or_default();
        let codebook = self
            .engine
            .column_codebook(&self.meta, db_id, col, declared)?;
        let mut scratch: Vec<f32> = Vec::new();
        let mut answered: std::collections::HashSet<u64> =
            std::collections::HashSet::with_capacity(ids.len());
        for ((segment, block_no), rows) in by_block {
            self.tensor_block_scores(
                TensorBlockScore {
                    db_id,
                    table_id,
                    segment,
                    block_no,
                    rows,
                    col,
                    dim,
                    query,
                    declared,
                    elem,
                    codec,
                    codebook: codebook.as_deref(),
                },
                &mut scratch,
                out,
                &mut answered,
            )?;
        }
        // Rows a commit appended since the last checkpoint have no block bytes:
        // their cell is parsed from the text it was written as, the same value
        // the seal will one day write into a block.
        materialization::reserve_elements::<usize>(ids.len())?;
        let missing: std::collections::HashSet<usize> = ids
            .iter()
            .copied()
            .filter(|seq| !answered.contains(seq))
            .map(|seq| seq as usize)
            .collect();
        self.score_buffered_tensors(&missing, col, dim, query, out)
    }

    #[allow(clippy::too_many_arguments)]
    fn tensor_block_scores(
        &self,
        spec: TensorBlockScore<'_>,
        scratch: &mut Vec<f32>,
        out: &mut Vec<(u64, f32)>,
        answered: &mut std::collections::HashSet<u64>,
    ) -> Result<()> {
        let TensorBlockScore {
            db_id,
            table_id,
            segment,
            block_no,
            rows,
            col,
            dim,
            query,
            declared,
            elem,
            codec,
            codebook,
        } = spec;
        if !self.visible.contains(&(segment, block_no)) {
            return Ok(());
        }
        let id = BlockId {
            db_id,
            table_id,
            segment_id: segment,
            block_id: block_no,
        };
        let Ok(block) = self.engine.block_map(&self.table, &self.root, id) else {
            return Ok(());
        };
        let version = block.version();
        let tensor = crate::blocks::engine::TensorColumn {
            declared: &self.meta.types,
            storage: &self.types,
            col,
        };
        let Some((slots, outline, _live)) =
            self.engine
                .block_tensor_body(&self.meta.ids, tensor, version, block.as_ref())
        else {
            return Ok(());
        };
        for (seq, slot) in rows {
            let Some(score) = tensor_slot_score(
                slots,
                outline,
                seq,
                slot,
                version,
                self.dead.as_ref(),
                query,
                dim,
                declared,
                elem,
                codec,
                codebook,
                scratch,
            )?
            else {
                continue;
            };
            out.push((seq, score));
            answered.insert(seq);
        }
        Ok(())
    }

    fn score_buffered_tensors(
        &self,
        missing: &std::collections::HashSet<usize>,
        col: usize,
        dim: usize,
        query: &[Vec<f32>],
        out: &mut Vec<(u64, f32)>,
    ) -> Result<()> {
        if missing.is_empty() {
            return Ok(());
        }
        materialization::reserve_elements::<(usize, Vec<Value>)>(missing.len())?;
        let buffered = self.engine.buffered_rows_for(&self.table, missing)?;
        materialization::reserve_elements::<(usize, Vec<Value>)>(buffered.len())?;
        let mut buffered: Vec<_> = buffered.into_iter().collect();
        buffered.sort_unstable_by_key(|(seq, _)| *seq);
        for (row, values) in buffered {
            let seq = row as u64;
            if self.dead.contains(seq) {
                continue;
            }
            let Some(Value::Str(text)) = values.get(col) else {
                continue;
            };
            let Some(doc) = crate::engine::state::parse_multivector_query_doc(text, dim)? else {
                continue;
            };
            out.push((seq, storage::simd::maxsim_f32(query, &doc)));
        }
        Ok(())
    }

    /// One **block** of the embedding column at a time, as `f32`.
    ///
    /// [`Self::vectors`] materialises the whole column before returning, which
    /// on SIFT 1M is 512 MB of payload plus a `Vec` header per row - and an
    /// index build only ever needs the vectors it is inserting right now. This
    /// hands the caller one block (at most `DEFAULT_BLOCK_CAPACITY` rows),
    /// decodes it, and the caller drops it before the next arrives.
    ///
    /// Rows that are only in the append buffer (no block file yet) come last,
    /// as one batch, parsed from the text they were written as - which is what
    /// a build over a table smaller than one block consists of entirely.
    ///
    /// `each` returns whether to keep walking.
    ///
    /// `only_segment` is what `CREATE INDEX` uses: it builds one graph per
    /// `ROW_ID` segment, so each segment's task must see only its own rows -
    /// reading the whole column in every task would multiply the work by the
    /// segment count. For the restart's "only the rows this index is missing",
    /// see [`Self::vectors_by_block_of_wanted`].
    pub(crate) fn vectors_by_block_of(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        only_segment: Option<u32>,
        each: &mut VectorBlockSink<'_>,
    ) -> Result<()> {
        self.vectors_by_block_of_wanted(col, dim, element_type, only_segment, None, each)
    }

    /// [`Self::vectors_by_block_of`] restricted further to `only_rows`.
    ///
    /// A restart fills a vector index's gap by reading one vector per row the
    /// index does not cover, and those rows can be a few thousand out of tens of
    /// millions. Walking `live_row_ids` looks at every block of the column to
    /// find them, so the cost was the table's and not the gap's: on the 8.4 M row
    /// soak a restart decoded the whole embedding column (768 dims, ~26 GB of
    /// payload) to fill a gap of a few thousand rows, and it is the only startup
    /// cost that grew with the table rather than with the gap.
    ///
    /// With `only_rows` the walk is bounded by the ids asked for and the blocks
    /// they live in. The caller owns the guarantee that they are live ids: the
    /// gap is computed as live ids minus the range the chunks cover, and the
    /// `dead` filter below drops any that are not.
    pub(crate) fn vectors_by_block_of_wanted(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        only_segment: Option<u32>,
        only_rows: Option<&[u64]>,
        each: &mut VectorBlockSink<'_>,
    ) -> Result<()> {
        let ids = self.vector_walk_ids(only_segment, only_rows);
        let mut buffered: Vec<u64> = Vec::new();
        let mut at = 0usize;
        while at < ids.len() {
            let (end, segment, block_no) = vector_run_bounds(&ids, at);
            let run = &ids[at..end];
            at = end;
            if !self.collect_block_vectors(
                run,
                segment,
                block_no,
                col,
                dim,
                element_type,
                &mut buffered,
                each,
            )? {
                break;
            }
        }
        self.emit_buffered_vectors(&buffered, col, dim, each)
    }

    fn vector_walk_ids(&self, only_segment: Option<u32>, only_rows: Option<&[u64]>) -> Vec<u64> {
        match only_rows {
            Some(rows) => {
                // Sorted and deduped: the loop below groups consecutive ids that
                // share a block, so an unsorted list would open and decode the
                // same block more than once.
                let mut want: Vec<u64> = rows
                    .iter()
                    .copied()
                    .filter(|seq| only_segment.is_none_or(|only| (seq >> 32) as u32 == only))
                    .collect();
                want.sort_unstable();
                want.dedup();
                want
            }
            None => self
                .engine
                .live_row_ids(&self.table)
                .into_iter()
                .map(|s| s as u64)
                .filter(|seq| only_segment.is_none_or(|only| (seq >> 32) as u32 == only))
                .collect(),
        }
    }

    /// Decodes one block of `run`'s rows, buffering the append-only ones for
    /// the final batch. Returns whether the walk may continue: an unreadable
    /// block stops it so the caller keeps a prefix rather than holes.
    #[allow(clippy::too_many_arguments)]
    fn collect_block_vectors(
        &mut self,
        run: &[u64],
        segment: u32,
        block_no: u16,
        col: usize,
        dim: usize,
        element_type: i32,
        buffered: &mut Vec<u64>,
        each: &mut VectorBlockSink<'_>,
    ) -> Result<bool> {
        let live: std::collections::HashSet<usize> = run
            .iter()
            .copied()
            .filter(|s| !self.dead.contains(*s))
            .map(|s| s as usize)
            .collect();
        if live.is_empty() {
            return Ok(true);
        }
        // A row the append buffer holds has no block bytes; it is collected
        // for the final batch instead of being looked for in the block.
        let pending = self.engine.buffered_row_ids_for(&self.table, &live);
        let mut wanted: std::collections::HashSet<usize> = Default::default();
        for seq in &live {
            if pending.contains(seq) {
                buffered.push(*seq as u64);
            } else {
                wanted.insert(*seq);
            }
        }
        if wanted.is_empty() {
            return Ok(true);
        }
        let block_id = BlockId {
            db_id: self.engine.database_id_of(&self.table),
            table_id: self.meta.id,
            segment_id: segment,
            block_id: block_no,
        };
        let Ok(block) = self.engine.block_map(&self.table, &self.root, block_id) else {
            // The block is not readable, so the rows after it cannot be
            // indexed either: stopping leaves a prefix rather than holes.
            return Ok(false);
        };
        let version = block.version();
        let mut wanted_vec: Vec<usize> = wanted.iter().copied().collect();
        wanted_vec.sort_unstable();
        let Some(rows) = Engine::decode_vectors_of_block(
            &self.meta.ids,
            crate::blocks::engine::EmbeddingColumn {
                declared: &self.meta.types,
                storage: &self.types,
                col,
                dim,
                element_type,
            },
            block_id,
            version,
            block.as_ref(),
            Some(&wanted_vec),
        ) else {
            return Ok(false);
        };
        if rows.is_empty() {
            return Ok(true);
        }
        let batch: Vec<(u64, Vec<f32>)> = rows.into_iter().map(|(s, v)| (s as u64, v)).collect();
        Ok(each(&batch))
    }

    fn emit_buffered_vectors(
        &self,
        buffered: &[u64],
        col: usize,
        dim: usize,
        each: &mut VectorBlockSink<'_>,
    ) -> Result<()> {
        if buffered.is_empty() {
            return Ok(());
        }
        let wanted: std::collections::HashSet<usize> =
            buffered.iter().map(|s| *s as usize).collect();
        let mut batch: Vec<_> = self
            .engine
            .pending_vector_cells(&self.table, col, Some(&wanted))?
            .into_iter()
            .filter_map(|(seq, cell)| {
                let vector = cell.into_vector(false)?;
                (vector.len() == dim).then_some((seq as u64, vector))
            })
            .collect();
        batch.sort_by_key(|(seq, _)| *seq);
        if !batch.is_empty() {
            each(&batch);
        }
        Ok(())
    }

    /// [`Self::vectors`] against the snapshot the cursor holds; the walk is the
    /// one [`Self::rows_of`] does, with the cell decoded as `f32` instead of
    /// rendered to text.
    fn vectors_of(
        &mut self,
        col: usize,
        dim: usize,
        element_type: i32,
        ids: &[u64],
        complete: &mut bool,
    ) -> Result<Vec<(usize, Vec<f32>)>> {
        let mut out: Vec<(usize, Vec<f32>)> = Vec::with_capacity(ids.len());
        for (segment, block_no, run) in sorted_block_runs(ids) {
            let live: std::collections::HashSet<usize> = run
                .into_iter()
                .filter(|seq| !self.dead.contains(*seq as u64))
                .collect();
            let mut wanted = live;
            let pending = self
                .engine
                .pending_vector_cells(&self.table, col, Some(&wanted))?;
            for (seq, cell) in pending {
                wanted.remove(&seq);
                match cell.into_vector_checked(element_type == 0) {
                    Ok(Some(vector)) if vector.len() == dim => out.push((seq, vector)),
                    // A NULL slot is valid and contributes no vector; an
                    // unreadable/wrong-width value is a read failure.
                    Ok(None) => {}
                    _ => *complete = false,
                }
            }
            if wanted.is_empty() {
                continue;
            }
            if !self.names_block(segment, block_no) {
                *complete = false;
                continue;
            }
            let id = BlockId {
                db_id: self.engine.database_id_of(&self.table),
                table_id: self.meta.id,
                segment_id: segment,
                block_id: block_no,
            };
            let Some(block) = self.ensure_block(id) else {
                *complete = false;
                continue;
            };
            let version = block.version();
            wanted.retain(|seq| {
                let slot = (*seq & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY;
                version.deleted.stamp(slot) == 0
            });
            if wanted.is_empty() {
                continue;
            }
            let mut wanted_vec: Vec<usize> = wanted.iter().copied().collect();
            wanted_vec.sort_unstable();
            let mut decode_failed = false;
            let Some(rows) = Engine::decode_vectors_of_block_checked(
                &self.meta.ids,
                crate::blocks::engine::EmbeddingColumn {
                    declared: &self.meta.types,
                    storage: &self.types,
                    col,
                    dim,
                    element_type,
                },
                id,
                version,
                block.as_ref(),
                Some(&wanted_vec),
                &mut decode_failed,
            ) else {
                *complete = false;
                continue;
            };
            if decode_failed {
                *complete = false;
            }
            out.extend(rows);
        }
        out.sort_by_key(|(seq, _)| *seq);
        Ok(out)
    }

    /// The stored text of `seq`, ready to be written back under another id, or
    ///
    /// Buffer first: a row written after the last checkpoint is in the append
    /// buffer. A row the blocks hold is re-encoded through the same text form
    /// `restore_blocks` uses, so a compaction moves exactly what a restart
    /// would rebuild.
    pub(crate) fn row(&mut self, seq: usize) -> Result<Option<Vec<u8>>> {
        // A delete the mirror has not written yet lives in the table's delete
        // log (`note_deleted_ids`); the block's `version` has it afterwards.
        // One set for the whole cursor: this runs once per row.
        if self.dead.contains(seq as u64) {
            return Ok(None);
        }
        if let Some(values) = self.engine.pending_row(&self.table, seq) {
            let literals: Vec<Literal> = values
                .iter()
                .map(|v| Literal::Str(mirror_cell_text(v)))
                .collect();
            return Ok(Some(
                self.engine
                    .encode_row_stored(&self.table, &literals, &self.meta.types)?
                    .into_bytes(),
            ));
        }
        let segment = (seq >> 32) as u32;
        let offset = (seq as u64 & 0xffff_ffff) as usize;
        let block = (offset / DEFAULT_BLOCK_CAPACITY) as u16;
        let slot = offset % DEFAULT_BLOCK_CAPACITY;
        if !self.names_block(segment, block) {
            return Ok(None);
        }
        let id = BlockId {
            db_id: self.engine.database_id_of(&self.table),
            table_id: self.meta.id,
            segment_id: segment,
            block_id: block,
        };
        let patch_handle = self.engine.patch_handle(&self.table);
        let patch_guard = patch_handle.read().unwrap();
        let Some(block) = self.ensure_block(id) else {
            return Ok(None);
        };
        let read_ts = crate::read_ts();
        let version = block.version();
        if version.deleted.stamp(slot) != 0 {
            return Ok(None);
        }
        // Decode only the slot this call asked for. The full-block decode this
        // used to do materialised 8192 rows (text column included) to return a
        // handful of search hits, which was the query path's largest cost.
        let wanted: std::collections::HashSet<usize> = [seq].into_iter().collect();
        let rows = match self.decode_block_rows(
            id,
            version,
            block.as_ref(),
            &patch_guard,
            read_ts,
            None,
            Some(&wanted),
        )? {
            Ok(rows) => rows,
            Err(crate::blocks::engine::DecodeFailure::Undecodable) => return Ok(None),
            Err(crate::blocks::engine::DecodeFailure::Codebook(error)) => return Err(error),
        };
        let Some((_, cell_values)) = rows.first() else {
            return Ok(None);
        };
        let cells: Vec<String> = cell_values.iter().map(mirror_cell_text).collect();
        let literals: Vec<Literal> = cells.iter().map(|c| Literal::Str(c.clone())).collect();
        Ok(Some(
            self.engine
                .encode_row_stored(&self.table, &literals, &self.meta.types)?
                .into_bytes(),
        ))
    }
}

#[cfg(test)]
#[path = "misc_tests_ut.rs"]
mod tests;
