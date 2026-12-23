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
use catalog::IndexMeta;
use index::maintain::IndexMaintainer;

/// Table-level facts a secondary index's coverage check needs, computed once
/// per table for one open.
///
/// Every secondary index of a table asked for them for itself:
/// `segment_row_counts` reads each segment's block `version`, and `row_count`
/// walks the same files again. The table cannot change while `rebuild_indexes`
/// runs (it is before either front end accepts a query), so one answer per
/// table is exact - and each index still judges coverage against its **own**
/// chunk offsets (`chunk_prefix`).
#[derive(Default)]
pub(super) struct SecondaryFacts {
    extents: std::collections::HashMap<u32, u64>,
    reserved: u64,
    rows: usize,
}

pub(super) type SecondaryFactsCache = std::collections::HashMap<String, SecondaryFacts>;

/// How long one index may spend in [`Engine::recover_mem_index`] before the
/// startup log names it.
///
/// The walk is per index and the whole of it is worth a line only when it is
/// slow: an index whose chunks cover every row costs a catalog read and stays
/// quiet, and one that has to fill a gap says how many rows it filled and how
/// long it took. Without a threshold a 40-table database would log 40 lines on
/// every start to report that nothing happened.
const SLOW_INDEX_RECOVERY_MS: u128 = 20;

/// End offset of the continuous chunk prefix. An invalid segment has no
/// recoverable tail. Offsets are checked before adding the chunk length.
pub(crate) fn chunk_prefix(
    segment: u32,
    entries: &mut [(u64, catalog::layout::ChunkInfo)],
    extent: u64,
) -> std::result::Result<u64, String> {
    entries.sort_unstable_by_key(|(_, info)| info.base_row_id);
    let mut end = 0;
    for (id, chunk) in entries {
        let base = chunk.base_row_id;
        let offset = u64::from(base as u32);
        if base >> 32 != u64::from(segment)
            || offset != end
            || chunk.row_count == 0
            || chunk.row_count > extent.min(1u64 << 32).saturating_sub(offset)
        {
            return Err(format!("chunk {id} has base {base} and length {}, expected segment {segment} offset {end} within {extent} slots", chunk.row_count));
        }
        end += chunk.row_count;
    }
    Ok(end)
}

/// A secondary chunk opened with the reader for the layout it actually has.
///
/// An index's layout follows its own `CARDINALITY` option, but a database a
/// previous build wrote can name chunks of the other layout under the same
/// index. Recovery and the optimize merge therefore decode a chunk with the
/// expected reader first and the other one on fallback, and publish it under
/// the layout that actually opened the file.
enum SecondaryChunkReader {
    Low(std::sync::Arc<storage::secondary_lowcard::LowCardReader>),
    Disk(std::sync::Arc<storage::secondary_segment::SecondarySegmentReader>),
}

fn open_secondary_chunk(
    path: &std::path::Path,
    kind: storage::secondary_segment::KeyKind,
    prefer_low: bool,
) -> Option<SecondaryChunkReader> {
    use storage::secondary_lowcard::LowCardReader;
    use storage::secondary_segment::SecondarySegmentReader;
    if prefer_low {
        match LowCardReader::open_with_kind(path, kind) {
            Ok(reader) => Some(SecondaryChunkReader::Low(std::sync::Arc::new(reader))),
            Err(_) => SecondarySegmentReader::open_with_kind(path, kind)
                .ok()
                .map(|reader| SecondaryChunkReader::Disk(std::sync::Arc::new(reader))),
        }
    } else {
        match SecondarySegmentReader::open_with_kind(path, kind) {
            Ok(reader) => Some(SecondaryChunkReader::Disk(std::sync::Arc::new(reader))),
            Err(_) => LowCardReader::open_with_kind(path, kind)
                .ok()
                .map(|reader| SecondaryChunkReader::Low(std::sync::Arc::new(reader))),
        }
    }
}

/// Which offsets of one segment a secondary index's readable chunks cover.
///
/// `intervals` are the half-open `[start, end)` spans of the immutable chunk
/// records that opened; a gap is any row not inside one of them. `prefix_end`
/// is the contiguous tiling from offset 0 and only decides whether a gap scan
/// is needed at all.
struct SecondaryChunkCoverage {
    prefix_end: u64,
    intervals: Vec<(u64, u64)>,
}

/// Whether a segment's derived chunk records tile it contiguously from offset
/// 0. Anything else (a leading hole, an interior hole or an overlap) cannot be
/// published as the segment's chunk list: the next recovery would reject it.
fn chunks_cover_prefix_from_zero(segment: u32, chunks: &[catalog::layout::IndexChunk]) -> bool {
    let mut spans: Vec<(u64, u64)> = chunks
        .iter()
        .map(|chunk| {
            let span = if chunk.term_count == 0 {
                chunk.row_count
            } else {
                chunk.term_count
            };
            (chunk.base_row_id, span)
        })
        .collect();
    spans.sort_unstable_by_key(|(base, _)| *base);
    let mut end = 0u64;
    for (base, span) in spans {
        let offset = u64::from(base as u32);
        if base >> 32 != u64::from(segment) || offset != end || span == 0 {
            return false;
        }
        end += span;
    }
    true
}

/// A low-cardinality chunk's postings as `(key, offset)` pairs, the shape a
/// high-cardinality chunk and its merger use. `None` when the chunk holds
/// variable-length `Bytes` keys: a PGM chunk has no representation for them,
/// and dropping them silently would lose those rows.
fn lowcard_pairs(
    reader: &storage::secondary_lowcard::LowCardReader,
) -> Option<Vec<(storage::secondary_segment::Key, u32)>> {
    use storage::secondary_lowcard::LowCardKey;
    let mut pairs = Vec::new();
    for i in 0..reader.len() {
        match reader.key_at(i) {
            Some(LowCardKey::Fixed(key)) => {
                for offset in reader.lookup(key) {
                    pairs.push((key, offset));
                }
            }
            Some(LowCardKey::Bytes(_)) => return None,
            None => continue,
        }
    }
    Some(pairs)
}

/// One registered tail and a fixed scan boundary for all segments of a build.
struct SecondaryBuild {
    table: String,
    index_id: u64,
    col_idx: usize,
    functional: Option<FunctionalIndex>,
    declared: String,
    low_card: bool,
    disk: SecondaryDiskChunks,
    low: SecondaryLowChunks,
    meta: Vec<(u64, usize)>,
    /// Fresh read snapshot sampled together with the stale-mark epoch.
    read_ts: u64,
}

/// One secondary index column's readers, snapshotted under the table lock so
/// that the key lookups run without holding it: the sealed PGM chunks, the
/// sealed low-cardinality (roaring) chunks, the in-memory tail written since the
/// last dump, the tails a dump has frozen but not yet registered, and the
/// column's declared type - the one the writer encoded the tail's keys with.
struct SecondarySnapshot {
    index_id: u64,
    generation: u64,
    disk: Option<SecondaryDiskChunks>,
    low: Option<SecondaryLowChunks>,
    tail: Option<Arc<SecondaryIndex>>,
    declared: Option<String>,
    sealing: Vec<Arc<index::SealedTail>>,
}

/// What a probe of one index's in-memory tail found.
///
/// The third state exists because half the families keep their tail behind a
/// lock a query may hold, and a `try_lock` cannot tell "empty" from "busy".
/// Reading contention as empty is what silently cleared an unsealed mark and
/// dropped an index-only table out of the reclaim candidate set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailState {
    HasRows,
    Empty,
    Unknown,
}

impl TailState {
    fn of(has_rows: bool) -> Self {
        if has_rows {
            Self::HasRows
        } else {
            Self::Empty
        }
    }
}

#[cfg(test)]
type AnalyzerFillHook = Box<dyn FnOnce(&Engine)>;

#[cfg(test)]
thread_local! {
    /// Runs inside [`Engine::hydrate_analyzers`] after it read the catalog and
    /// before it fills the maps. The tests use it to land a DDL in exactly that
    /// window, which is otherwise a race.
    static ANALYZER_FILL_HOOK: std::cell::RefCell<Option<AnalyzerFillHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs [`ANALYZER_FILL_HOOK`] for this thread; it runs once.
#[cfg(test)]
pub(crate) fn set_analyzer_fill_hook(hook: AnalyzerFillHook) {
    ANALYZER_FILL_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

#[cfg(test)]
type SecondaryBuildBoundaryHook = Box<dyn FnOnce(&Engine, &str, u64, u32, u64)>;

#[cfg(test)]
thread_local! {
    /// Runs after a restricted secondary build sealed its target segment's
    /// chunk and before the covered tail prefix is removed. The tests use it
    /// to append a row to that same segment past the frozen build range.
    static SECONDARY_BUILD_BOUNDARY_HOOK: std::cell::RefCell<Option<SecondaryBuildBoundaryHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_secondary_build_boundary_hook(hook: SecondaryBuildBoundaryHook) {
    SECONDARY_BUILD_BOUNDARY_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

#[cfg(test)]
thread_local! {
    /// How many of the next catalog reads of [`Engine::try_hydrate_analyzers`]
    /// on this thread fail, as a storage error would.
    static ANALYZER_READ_FAILS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Fails the next `count` analyzer fills' catalog reads on this thread.
#[cfg(test)]
pub(crate) fn fail_analyzer_reads(count: u32) {
    ANALYZER_READ_FAILS.with(|fails| fails.set(count));
}

/// The concurrency budget of one startup recovery. Table tasks share the seal
/// gate and the encode-worker cap; online paths read no budget and keep their
/// original scheduling and encoding strategy.
#[derive(Clone)]
pub(crate) struct RecoveryBudget {
    pub(crate) table_workers: usize,
    pub(crate) seal_gate: std::sync::Arc<tokio::sync::Semaphore>,
    pub(crate) encode_workers: usize,
}

impl RecoveryBudget {
    fn new(table_workers: usize, seal_workers: usize, encode_workers: usize) -> Self {
        Self {
            table_workers: table_workers.max(1),
            seal_gate: std::sync::Arc::new(tokio::sync::Semaphore::new(seal_workers.max(1))),
            encode_workers: encode_workers.max(1),
        }
    }
}

tokio::task_local! {
    pub(crate) static RECOVER_BUDGET: RecoveryBudget;
}

pub(crate) fn recovery_budget() -> Option<RecoveryBudget> {
    RECOVER_BUDGET.try_with(|budget| budget.clone()).ok()
}

/// Whether an integer bound can be answered by the ordered key exactly the way
/// the row predicate compares it. The predicate converts both sides to `f64`,
/// so integer keys at or above `2^53` can round onto the same `f64` as a
/// neighbouring key and must be left to predicate evaluation; narrow integer
/// columns also cannot hold values outside their own key width without
/// wrapping the cast `integer_secondary_key` performs.
fn integer_key_matches_predicate(declared: &str, value: i64) -> bool {
    if value.unsigned_abs() >= (1u64 << 53) {
        return false;
    }
    match secondary_key_kind(declared) {
        KeyKind::I8 => i8::try_from(value).is_ok(),
        KeyKind::I16 => i16::try_from(value).is_ok(),
        KeyKind::I32 => i32::try_from(value).is_ok(),
        _ => true,
    }
}

/// A hashed text column stores the literal's own text as its key. Only text
/// (and bool, which the predicate renders as text) bounds compare that way;
/// numeric literals are coerced against the cell by the predicate.
fn text_index_bound_matches_predicate(value: &Value) -> bool {
    matches!(value, Value::Str(_) | Value::Bool(_))
}

impl Engine {
    /// Invalidates the vector caches before reading their mirrors again.
    pub(crate) fn invalidate_index_caches(&self, table: Option<&str>) {
        let key = table.map(|name| self.table_key(name));
        let mut tables = self.tables.lock().unwrap();
        let invalidate = |entry: &mut crate::engine::TableEntry| {
            entry.hnsw_topup = true;
            entry.vector.clear();
            entry.ivf.clear();
            entry.ivf_mem.clear();
        };
        if let Some(key) = key {
            tables.get_mut(&key).into_iter().for_each(invalidate);
        } else {
            tables.values_mut().for_each(invalidate);
        }
    }

    /// Opens one declared index's mirrors and fills its recoverable gaps.
    pub(crate) fn rebuild_index(&self, im: &IndexMeta) -> Result<()> {
        self.rebuild_index_with_facts(im, None)
    }

    pub(super) fn rebuild_index_with_facts(
        &self,
        im: &IndexMeta,
        facts: Option<&mut SecondaryFactsCache>,
    ) -> Result<()> {
        let profile = std::env::var_os("INFINITY_PROFILE_OPEN").is_some();
        let started = std::time::Instant::now();
        if (im.index_type.eq_ignore_ascii_case("BMP")
            || im.index_type.eq_ignore_ascii_case("SPARSE"))
            && !self.can_recover_whole_index(im)?
        {
            return Ok(());
        }
        if is_secondary_kind(&im.index_type) {
            let function = self.functional_from_meta(im);
            if let Some(function) = &function {
                self.register_functional_index(
                    &im.table,
                    &im.column,
                    &function.base,
                    &function.func,
                    &function.returns,
                );
            }
            self.load_secondary_index(im, function.as_ref(), facts)?;
        }
        // A vector index's persisted HNSW graph, loaded so the search path
        // can walk it (best-effort: a table without a mirror just brute
        // forces).
        if im.index_type.eq_ignore_ascii_case("HNSW") {
            let segments = self.load_vector_indexes(&im.table, &im.name);
            if !segments.is_empty() {
                let tkey = self.table_key(&im.table);
                self.tables
                    .lock()
                    .unwrap()
                    .entry(tkey)
                    .or_default()
                    .vector
                    .insert(im.id, segments.into_iter().map(Arc::new).collect());
            }
        }
        // A BMP index maps its chunks and rebuilds its tail from the rows
        // they do not cover, like a secondary index: without this the
        // registry has no entry after a reopen, so the write hook
        // (`update_sparse_indexes`) has nothing to feed and the next
        // `DumpIndex` seals an empty tail - which is why the second run of
        // a mutated table produced no second chunk.
        if (im.index_type.eq_ignore_ascii_case("BMP")
            || im.index_type.eq_ignore_ascii_case("SPARSE"))
            && self
                .table_schema(&im.table)?
                .iter()
                .any(|c| c == &im.column)
        {
            let width = self
                .table_schema(&im.table)
                .ok()
                .and_then(|s| s.iter().position(|c| c == &im.column))
                .and_then(|i| self.column_types(&im.table).ok()?.get(i).cloned())
                .map(|ty| sparse_idx_width(&ty));
            if let Some(width) = width {
                let _ = self.sparse_index_by_id(&im.table, &im.column, im.id, width);
            }
        }
        if im.index_type.eq_ignore_ascii_case("IVF") {
            let segments = self.load_ivf_indexes(&im.table, &im.name);
            let tkey = self.table_key(&im.table);
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey).or_default();
            entry.ivf_mem.entry(im.id).or_default();
            if !segments.is_empty() {
                entry
                    .ivf
                    .insert(im.id, segments.into_iter().map(Arc::new).collect());
            }
        }
        if profile {
            common::log_info!(
                "rebuild index {} ({}) on {}: {:?}",
                im.name,
                im.index_type,
                im.column,
                started.elapsed()
            );
        }
        Ok(())
    }

    /// Marks a secondary index's coverage unproven so queries scan and a
    /// later restricted install or reload cannot certify it.
    fn mark_secondary_coverage_incomplete(&self, table: &str, index_id: u64) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        entry.secondary.coverage_incomplete.insert(index_id);
        entry.secondary.incomplete.insert(index_id);
    }

    /// Maps a secondary index's published chunks and indexes the rows they do
    /// not cover.
    ///
    /// The catalog's `idx_chunk|…|chunk_info` records carry each chunk's
    /// `base_row_id` and `row_count`, so the covered ranges are known without
    /// reading a single row; only the gaps are scanned (the reference's
    /// `CountMemIndexGapInSegment` + `AppendIndex`).
    fn load_secondary_index(
        &self,
        im: &IndexMeta,
        function: Option<&FunctionalIndex>,
        facts: Option<&mut SecondaryFactsCache>,
    ) -> Result<()> {
        let table = self.qualified_table(&im.table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table)? else {
            return Ok(());
        };
        let column = function.map_or(&im.column, |f| &f.base);
        let Some(ci) = meta.columns.iter().position(|c| c == column) else {
            return Ok(());
        };
        // A hand-written record without an id has no directory of its own:
        // there is nothing to map, so the old full build is the only answer.
        if im.id == 0 {
            return self.build_index(&table, &im.column);
        }
        let db_id = self.database_id_of(&table).to_string();
        let table_id = meta.id.to_string();
        let ty = function
            .map(|f| f.returns.clone())
            .or_else(|| meta.types.get(ci).cloned())
            .unwrap_or_default();
        let kind = secondary_key_kind(&ty);
        let is_low = self.secondary_low_cardinality(&table, im.id, &ty);
        let dir = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{table_id}/idx_{}", im.id));
        let chunks = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id,
            &table_id,
            &im.id.to_string(),
        )?;
        let mut disk = Vec::new();
        let mut low = Vec::new();
        let mut chunk_meta = Vec::new();
        // Table-level facts. The startup path shares one computation per table
        // across the whole sweep; the online path reads fresh and propagates
        // row-count errors (a compaction mid-flight on another table means no
        // table can be assumed to share this one's snapshot).
        let read_facts = || -> Result<SecondaryFacts> {
            let extents: HashMap<u32, u64> = self.segment_row_counts(&table).into_iter().collect();
            let reserved = extents.values().copied().sum();
            let rows = self.row_count(&table)?;
            Ok(SecondaryFacts {
                extents,
                reserved,
                rows,
            })
        };
        let local;
        let facts: &SecondaryFacts = match facts {
            Some(cache) => match cache.entry(table.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(read_facts()?),
            },
            None => {
                local = read_facts()?;
                &local
            }
        };
        let mut prefixes = HashMap::new();
        for (segment, entries) in chunks {
            let extent = facts.extents.get(&segment).copied().unwrap_or(0);
            let mut records = entries;
            records.sort_unstable_by_key(|(_, info)| info.base_row_id);
            let mut readable = Vec::new();
            let mut damaged = None;
            for (chunk_id, mut info) in records {
                let span = info.secondary_span();
                let path = dir.join(format!("seg_{segment}/chunk_{chunk_id}.idx"));
                // An older chunk can carry the other layout. Try the expected
                // reader, then fall back; register it under the layout that
                // actually opened the file.
                let Some(reader) = open_secondary_chunk(&path, kind, is_low) else {
                    // An unreadable chunk is a gap, not a damaged list: the
                    // readers that opened stay published and the rows past the
                    // gap are reindexed from the blocks. Its stale record is
                    // deliberately excluded from the structural validation
                    // below: after the gap is re-sealed, that record's range
                    // would otherwise overlap the new chunk and withhold the
                    // whole index on the next open.
                    common::log_error!(
                        "mem index recovery: {table}.{} segment {segment} cannot read {}; reindexing its rows",
                        im.name,
                        path.display()
                    );
                    continue;
                };
                let base = info.base_row_id;
                let first = u64::from(base as u32);
                if base >> 32 != u64::from(segment)
                    || span == 0
                    || span > extent.min(1u64 << 32).saturating_sub(first)
                {
                    damaged = Some((chunk_id, base, span));
                    break;
                }
                let offsets = match &reader {
                    SecondaryChunkReader::Low(reader) => reader.offsets(),
                    SecondaryChunkReader::Disk(reader) => reader.offsets(),
                };
                if let Some(offset) = offsets
                    .into_iter()
                    .map(u64::from)
                    .find(|&offset| offset < first || offset - first >= span)
                {
                    common::log_error!("mem index recovery: {table}.{} segment {segment}: chunk {chunk_id} offset {offset} outside base {first}, length {span}; skipping index", im.name);
                    self.mark_secondary_coverage_incomplete(&table, im.id);
                    return Ok(());
                }
                match &reader {
                    SecondaryChunkReader::Low(reader) => {
                        low.push((u64::from(segment) << 32, std::sync::Arc::clone(reader)));
                    }
                    SecondaryChunkReader::Disk(reader) => {
                        disk.push((u64::from(segment) << 32, std::sync::Arc::clone(reader)));
                    }
                }
                chunk_meta.push((info.base_row_id, info.row_count as usize));
                info.row_count = span;
                readable.push((chunk_id, info));
            }
            // The readable chunks' own spans are the coverage the gap index
            // must respect: a readable chunk after an unreadable one still
            // covers its rows, so those rows must not be re-indexed into the
            // tail (doing so duplicates their postings and makes the next
            // dump's chunk overlap this one).
            readable.sort_unstable_by_key(|(_, info)| info.base_row_id);
            if damaged.is_none() {
                let mut end = 0u64;
                for (chunk_id, info) in &readable {
                    let base = info.base_row_id;
                    let offset = u64::from(base as u32);
                    if offset < end {
                        damaged = Some((*chunk_id, base, info.row_count));
                        break;
                    }
                    end = offset + info.row_count;
                }
            }
            if let Some((id, base, span)) = damaged {
                common::log_error!(
                    "mem index recovery: {table}.{} segment {segment}: chunk {id} has base {base} and length {span} within {extent} slots; skipping segment",
                    im.name
                );
                prefixes.insert(segment, None);
                continue;
            }
            let mut prefix_end = 0u64;
            let mut intervals = Vec::with_capacity(readable.len());
            for (_, info) in &readable {
                let offset = u64::from(info.base_row_id as u32);
                if offset == prefix_end {
                    prefix_end += info.row_count;
                }
                intervals.push((offset, offset + info.row_count));
            }
            prefixes.insert(
                segment,
                Some(SecondaryChunkCoverage {
                    prefix_end,
                    intervals,
                }),
            );
        }
        // Predicate lookups use this reader for the whole table. If a
        // segment is invalid, leave the reader unpublished so queries scan.
        if prefixes.values().any(Option::is_none) {
            self.mark_secondary_coverage_incomplete(&table, im.id);
            return Ok(());
        }
        {
            let key = self.table_key(&table);
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key).or_default();
            // Publish whichever layouts the chunks actually have; a mixed set
            // can contain both after falling back on an older chunk.
            entry.secondary.low.insert(im.id, low);
            entry.secondary.disk.insert(im.id, disk);
            entry.secondary.chunk_meta.insert(im.id, chunk_meta);
            entry.secondary.disk_backed.insert(im.id);
            // The ordered key domain of the column: the gap rows below are
            // encoded with it, and so is the query. Without it the two would
            // use different encodings and never meet.
            entry
                .secondary
                .declared_types
                .insert(im.id, ty.trim().to_ascii_uppercase());
            // The memory tail needs an entry *even when it starts empty*: the
            // per-row insert hook and `dump_index` both look the index up in
            // this map, so without it a reopened table never indexes the rows
            // written after the restart and their dump finds nothing to seal.
            entry.secondary.indexes.entry(im.id).or_default();
            // A patch committed earlier changed a column this index reads and
            // may have left its chunks/tail inexact: keep skipping the index
            // until a full rebuild clears the mark.
            let marker = dir.join("stale_postings");
            let marker_present = if marker.is_file() {
                true
            } else {
                match storage::chunk_store::chunk_store().read(&marker) {
                    Ok(_) => true,
                    // Only a genuinely absent marker means the index is fresh;
                    // an I/O or decode error must leave it stale (skipped) so
                    // stale postings can never be trusted.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        common::log_warn!(
                            "stale marker check failed for {table}.{}: {e}; treating as stale",
                            im.column
                        );
                        true
                    }
                }
            };
            if marker_present {
                entry.secondary.stale.insert(im.id);
            }
        }
        // The rows no chunk covers go into the memory tail; the normal
        // capacity/quota rules dump them later.
        //
        // The set of rows is taken from the stored rows themselves, not from
        // `segment_row_counts`: that one counts what the **blocks** hold, and a
        // row appended after the last checkpoint lives only in the append
        // buffer - it is exactly the "gap" this has to index.
        let live = facts.rows as u64;
        if live > facts.reserved
            || facts.extents.iter().any(|(segment, rows)| {
                prefixes
                    .get(segment)
                    .and_then(|coverage| coverage.as_ref())
                    .map_or(0, |coverage| coverage.prefix_end)
                    < *rows
            })
        {
            self.index_secondary_gap(&table, im.id, ci, &prefixes, function);
        }
        Ok(())
    }

    /// Index only the rows no readable chunk of their segment covers.
    ///
    /// A plain index reads **one column** for the gap (`fetch_column_from`);
    /// only a functional index needs the whole row to evaluate its expression.
    /// The covered set is still judged per index: `prefixes` comes from this
    /// index's own chunks.
    fn index_secondary_gap(
        &self,
        table: &str,
        index_id: u64,
        ci: usize,
        prefixes: &HashMap<u32, Option<SecondaryChunkCoverage>>,
        function: Option<&FunctionalIndex>,
    ) {
        let tkey = self.table_key(table);
        let declared = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .and_then(|entry| entry.secondary.declared_types.get(&index_id).cloned())
                .unwrap_or_default()
        };
        let tail_keys = TailKeys::new(&declared);
        let covered = |seq: usize| -> bool {
            let segment = (seq as u64 >> 32) as u32;
            let offset = seq as u64 & 0xffff_ffff;
            match prefixes.get(&segment) {
                // A damaged segment withholds its readers; the exact scan
                // answers and every row is left alone here.
                Some(None) => true,
                Some(Some(coverage)) => coverage
                    .intervals
                    .iter()
                    .any(|(start, end)| offset >= *start && offset < *end),
                // No chunk of this segment opened: every row is a gap.
                None => false,
            }
        };
        if let Some(f) = function {
            let Ok(fetched) = self.fetch_rows_with_ids_projected_all(table, ci) else {
                return;
            };
            for (seq, row) in fetched {
                if covered(seq) {
                    continue;
                }
                let computed = functional_value(&f.func, ci, &row).unwrap_or(Value::Null);
                self.insert_gap_row(&tkey, index_id, seq, &computed, &tail_keys);
            }
        } else {
            let Ok(fetched) = self.fetch_column_from(table, ci, 0) else {
                return;
            };
            for (seq, value) in fetched {
                if covered(seq) {
                    continue;
                }
                self.insert_gap_row(&tkey, index_id, seq, &value, &tail_keys);
            }
        }
    }

    /// One row of a secondary gap into the index it belongs to.
    ///
    /// The key is the **ordered** encoding of the value
    /// (`ConvertToOrderedType`), the same one the per-row hook writes: a raw
    /// text key would never match a key the query encodes.
    fn insert_gap_row(
        &self,
        tkey: &str,
        index_id: u64,
        seq: usize,
        value: &Value,
        tail_keys: &TailKeys,
    ) {
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(tkey) else {
            return;
        };
        let Some(index) = entry.secondary.indexes.get(&index_id) else {
            return;
        };
        let index = Arc::clone(index);
        drop(tables);
        let keys = tail_keys.of(value);
        if keys.is_empty() {
            index.note_unindexed(seq as u64);
        }
        for key in keys {
            index.insert(&key, seq as u64);
        }
    }

    /// Loads **one** index into this process, the way the open walk would.
    ///
    /// A statement that creates indexes inside its own transaction - a snapshot
    /// restore is the one that does - has to leave every one of them loaded: a
    /// query reads the registered index and never builds one, so an index that
    /// is only in the catalog would make the first `MATCH` on the restored table
    /// fail (`test_basic_snapshot_*`).
    ///
    /// Best effort: a build that fails leaves that column on the exact scan,
    /// which is the state a failed index is in everywhere else too.
    pub(crate) async fn recover_index_of(
        &self,
        table: &str,
        index_name: &str,
        column: &str,
        kind: &str,
    ) {
        let table = self.qualified_table(table);
        let kind = kind.trim();
        if crate::engine::types::is_secondary_kind(kind) {
            // The chunk chain + the gap rows; `build_index` is this path.
            let column = column.to_owned();
            let _ = self
                .flush_leaf(move |engine| engine.build_index(&table, &column))
                .await;
            return;
        }
        if kind.eq_ignore_ascii_case("BMP") || kind.eq_ignore_ascii_case("SPARSE") {
            let Some(width) = self
                .table_schema(&table)
                .ok()
                .and_then(|schema| schema.iter().position(|c| c == column))
                .and_then(|i| self.column_types(&table).ok()?.get(i).cloned())
                .map(|ty| sparse_idx_width(&ty))
            else {
                return;
            };
            let Some(id) = self.index_id_named(&table, index_name) else {
                return;
            };
            let _ = self.sparse_index_by_id(&table, column, id, width);
            return;
        }
        if is_multivector_kind(kind) {
            let Some(dims) = self
                .table_schema(&table)
                .ok()
                .and_then(|schema| schema.iter().position(|c| c == column))
                .and_then(|i| self.column_types(&table).ok()?.get(i).cloned())
                .and_then(|ty| crate::type_dim(&ty))
            else {
                return;
            };
            if dims == 0 {
                return;
            }
            let Some(id) = self.index_id_named(&table, index_name) else {
                return;
            };
            let _ = self.multivector_index_by_id(&table, column, id, dims).await;
            return;
        }
        if kind.eq_ignore_ascii_case("FULLTEXT") {
            // With the record's own tokenizer, as `recover_mem_index` does:
            // the column's is the one a plain `MATCH` resolves to, which gave
            // every other `FULLTEXT` index of the column that index's postings.
            let tokenizer = self.index_tokenizer(&table, column);
            if let Some(id) = self.index_id_named(&table, index_name) {
                let _ = self
                    .text_index_with_tokenizer_of_id(&table, id, column, tokenizer)
                    .await;
            }
        }
    }

    /// The catalog id of the index called `index_name` on `table`.
    fn index_id_named(&self, table: &str, index_name: &str) -> Option<u64> {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .find(|im| im.name == index_name)
            .map(|im| im.id)
    }

    /// `NewTxn::RecoverMemIndex`: rebuilds every index's memory state from the
    /// rows its sealed chunks do not cover.
    ///
    /// A checkpoint only flushes blocks (`NewTxn::CheckpointTable`); a memory
    /// index keeps its rows until a dump transaction seals them
    /// (`DumpMemIndex`). After a restart the reference walks every segment's
    /// blocks against the chunk coverage (`CountMemIndexGapInSegment`) and
    /// appends only the rows no chunk covers (`AppendIndex`), so the tail comes
    /// back without re-indexing the table.
    ///
    /// **Every kind does that here.** The walk used to leave two of them to
    /// somebody else - a multi-vector index was registered empty for the first
    /// search to fill, and a secondary index's gap was filled by
    /// `rebuild_indexes` - which made "is this table's memory state complete"
    /// unanswerable at one place, and the answer is what the table-wide
    /// watermark needs.
    #[cfg(test)]
    pub(crate) async fn recover_mem_index(&self) -> Result<()> {
        self.recover_mem_index_for(None, None).await
    }

    /// [`Self::recover_mem_index`] restricted to the indexes one caller hands
    /// in, so startup recovery can run tables as independent tasks.
    /// `provided` is the table's slice of the startup list, already grouped and
    /// in catalog order; only the serial entry reads the catalog again.
    async fn recover_mem_index_for(
        &self,
        provided: Option<Vec<IndexMeta>>,
        budget: Option<RecoveryBudget>,
    ) -> Result<()> {
        let indexes: Vec<IndexMeta> = match provided {
            Some(list) => list,
            None => self.storage.catalog.list_indexes()?,
        };
        match budget {
            Some(budget) => {
                RECOVER_BUDGET
                    .scope(budget, self.recover_table_body(indexes))
                    .await
            }
            None => self.recover_table_body(indexes).await,
        }
    }

    async fn recover_table_body(&self, indexes: Vec<IndexMeta>) -> Result<()> {
        if indexes.is_empty() {
            return Ok(());
        }
        // A gap the data cannot express (a column that is not a decodable
        // vector, options this build cannot parse) is left unfilled and the
        // query path scans those rows exactly (`knn_scan`'s uncovered set).
        // There is deliberately **no time budget** here: stopping halfway
        // through leaves an index that is neither recovered nor honestly
        // incomplete, and the next open has no way to tell which half it got.
        let started = std::time::Instant::now();
        // The startup cost, reported in one line at the end. A restart used to
        // log nothing about which step spent the time: the four walks
        // (`recover_block_floors`, `recover_into_floors`, `rebuild_indexes`,
        // this one) had no clocks between them, so a 4 s restart could only be
        // guessed at.
        let mut mounted = 0usize;
        let mut filled_rows = 0usize;
        // Per table, `(indexes this walk saw, of those it can vouch for)`.
        //
        // `built_up_to` is a promise about **every** index of the table, so it
        // is written only where the two agree (see the tail of this function).
        // Counted per table, not once for the whole walk: two tables are two
        // promises, and one table's undecodable column must not hold back an
        // unrelated table that came up complete.
        let mut walked: std::collections::HashMap<String, (usize, usize)> = Default::default();
        // The id list `row_ids_including_deleted` builds is a property of the
        // **table**, not of an index, and it is the one part of this walk that is
        // linear in the table rather than in the gap: it mmaps every block to add
        // up `created` and materialises every id. A table with six indexes - the
        // shape `docs/checkpoint.md` §8.2 item 2 accepts - used to pay for it six
        // times. One entry per table, dropped when the walk ends.
        let mut table_rows: std::collections::HashMap<String, std::sync::Arc<Vec<usize>>> =
            std::collections::HashMap::new();
        for meta in indexes {
            let index_started = std::time::Instant::now();
            let kind = meta.index_type.trim();
            let table = self.qualified_table(&meta.table);
            let Some(table_meta) = self.storage.catalog.get_table_by_name(&table)? else {
                continue;
            };
            let Some(ci) = table_meta.columns.iter().position(|c| c == &meta.column) else {
                continue;
            };
            // A multi-vector index's memory state is rebuilt from the **gap**
            // between the blocks and its chunks - the same walk FULLTEXT uses -
            // not registered empty and left for the first query to fill.
            //
            // Registering it empty made the load a read-path job: a query
            // loaded the chunks and buffered the rows past them (measured: 248 s
            // and 8.4 GiB for one query over 62 k units), and until then the
            // table's rows were outside its memory index. That also meant the
            // table-wide watermark could not cover a table with one of these -
            // nothing here knew whether the rows were in it.
            //
            // `multivector_index_by_id` is that loader: it maps every chunk the
            // catalog lists and puts exactly the rows no chunk covers into the
            // tail. Calling it here makes the recovery do the work once, at
            // open, for every table, instead of once per process per column on
            // the first search.
            if is_multivector_kind(kind) {
                walked.entry(table.clone()).or_default().0 += 1;
                if !self
                    .recovery_prefixes(&meta, &table_meta, false)?
                    .values()
                    .all(Option::is_some)
                {
                    continue;
                }
                let Some(dims) = table_meta.types.get(ci).and_then(|ty| type_dim(ty)) else {
                    continue;
                };
                if dims == 0 {
                    // Not a decodable multi-vector column: nothing to index, and
                    // no watermark - a writer must not skip rows this index can
                    // never hold.
                    continue;
                }
                Box::pin(self.multivector_index_by_id(&table, &meta.column, meta.id, dims)).await?;
                mounted += 1;
                walked.entry(table.clone()).or_default().1 += 1;
                let elapsed = index_started.elapsed().as_millis();
                if elapsed >= SLOW_INDEX_RECOVERY_MS {
                    common::log_info!(
                        "mem index recovery: {table}.{} ({kind}) filled its gap in {elapsed} ms",
                        meta.name
                    );
                }
                continue;
            }
            // A secondary index and a sparse one each map their chunks and put
            // exactly the rows no chunk covers into their memory tail:
            // `load_secondary_index` and `sparse_index_by_id` are that walk, and
            // `rebuild_indexes` runs both before this one. Doing it again here
            // would append the gap twice, so this walk only **vouches** for
            // them - and only when the earlier walk left them cached, which is
            // its record that it ran. A secondary index whose load failed leaves
            // no entry, and then the table gets no watermark.
            let sparse = kind.eq_ignore_ascii_case("BMP") || kind.eq_ignore_ascii_case("SPARSE");
            if is_secondary_kind(kind) || sparse {
                walked.entry(table.clone()).or_default().0 += 1;
                let cached = {
                    let tables = self.tables.lock().unwrap();
                    tables.get(&self.table_key(&table)).is_some_and(|entry| {
                        if sparse {
                            entry.sparse.contains_key(&meta.id)
                        } else {
                            entry.secondary.indexes.contains_key(&meta.id)
                        }
                    })
                };
                if cached {
                    walked.entry(table.clone()).or_default().1 += 1;
                }
                continue;
            }
            walked.entry(table.clone()).or_default().0 += 1;
            // A full-text index is built here **whether or not** its chunks
            // already cover every row. `NewTxn::RecoverMemIndex` creates the
            // segment's memory index at startup for every index it walks, and
            // that object is what a later `AppendIndex` appends to: without it
            // the write path finds no cached index, `update_text_indexes_batch`
            // silently indexes nothing, and the next `DumpIndex` sees an empty
            // tail and writes no chunk - so the rows written after the restart
            // never reach a chunk (measured: 210 rows in the table, the only
            // chunk still the 100 rows the first process dumped).
            //
            // `text_index_with_tokenizer_of_id` maps the sealed chunks and
            // re-indexes only from the first row they do not cover, so this
            // costs the gap and not the table. For a record with no sealed
            // chunk, such as an index created on an empty table and not
            // dumped since, the gap is the whole table.
            if kind.eq_ignore_ascii_case("FULLTEXT") {
                // By the record's id: a column may carry several `FULLTEXT`
                // indexes, and resolving by column loaded, for each of them,
                // the one a plain `MATCH` resolves to (the first by name that
                // is not sparse-gram), so the others failed as "not loaded".
                if !self
                    .recovery_prefixes(&meta, &table_meta, false)?
                    .values()
                    .all(Option::is_some)
                {
                    continue;
                }
                let tokenizer = self.index_tokenizer(&table, &meta.column);
                self.text_index_with_tokenizer_of_id(&table, meta.id, &meta.column, tokenizer)
                    .await?;
                mounted += 1;
                walked.entry(table.clone()).or_default().1 += 1;
                let elapsed = index_started.elapsed().as_millis();
                if elapsed >= SLOW_INDEX_RECOVERY_MS {
                    common::log_info!(
                        "mem index recovery: {table}.{} (FULLTEXT) mounted and re-tokenised \
                         its gap in {elapsed} ms",
                        meta.name
                    );
                }
                continue;
            }
            let prefixes = self.recovery_prefixes(&meta, &table_meta, true)?;
            let valid = prefixes.values().all(Option::is_some);
            if kind.eq_ignore_ascii_case("HNSW") {
                let mut tables = self.tables.lock().unwrap();
                let entry = tables.entry(self.table_key(&table)).or_default();
                if valid {
                    entry.invalid_hnsw_coverage.remove(&meta.id);
                } else {
                    entry.invalid_hnsw_coverage.insert(meta.id);
                }
            }
            let rows = match table_rows.get(&table) {
                Some(rows) => std::sync::Arc::clone(rows),
                None => {
                    let rows = std::sync::Arc::new(self.row_ids_including_deleted(&table)?);
                    table_rows.insert(table.clone(), std::sync::Arc::clone(&rows));
                    rows
                }
            };
            let gap: Vec<usize> = rows
                .iter()
                .copied()
                .filter(|&row| {
                    let prefix = prefixes
                        .get(&((row as u64 >> 32) as u32))
                        .copied()
                        .unwrap_or(Some(0));
                    prefix.is_some_and(|end| u64::from(row as u32) >= end)
                })
                .collect();
            if gap.is_empty() {
                // Delta empty: the chunks already hold every block row, so this
                // index covers the table. It counts towards the table-wide
                // watermark, but only together with every other index of it.
                walked.entry(table.clone()).or_default().1 += usize::from(valid);
                continue;
            }
            // Only the missing rows are read, and only this index's column:
            // the recovery needs one vector per gap row, not the rows.
            let declared = table_meta
                .types
                .get(ci)
                .map(String::as_str)
                .unwrap_or_default();
            if kind.eq_ignore_ascii_case("HNSW") {
                // Only this record's graph: the rows this index is missing are
                // not necessarily missing from the other HNSW index on the
                // column. The gap rows are read **one column at a time** and
                // appended in batches, so a recovery costs the missing rows
                // and not the table.
                let segments = self.hnsw_mem_segments_of(&table, &meta.column, Some(meta.id))?;
                let shape = crate::blocks::embedding_shape(declared);
                let Some((dim, element_type)) = shape.filter(|(dim, _)| *dim > 0) else {
                    // The same shape as SPANN's warning: without a decodable
                    // vector there is nothing to insert, and the rows stay
                    // outside the graph where every query scans them exactly.
                    common::log_warn!(
                        "mem index recovery: {table}.{} (HNSW) column {} is not stored \
                         as a decodable vector; the {} uncovered row(s) wait for a rebuild",
                        meta.name,
                        meta.column,
                        gap.len()
                    );
                    // Data the index can never hold: this is its final answer, and
                    // holding the watermark back for it would make every write
                    // re-feed the batch for ever.
                    walked.entry(table.clone()).or_default().1 += usize::from(valid);
                    continue;
                };
                let mut cursor = self.block_cursor(&table)?;
                let ids: Vec<u64> = gap.iter().map(|seq| *seq as u64).collect();
                let mut filled = 0usize;
                // The cursor hands out batches through a **synchronous**
                // callback, and `insert_batch` is async (its bucket fan-out is
                // awaited on the blocking pool). Collect first, insert after -
                // the same shape `build_hnsw_segment` uses.
                let mut batches: Vec<Vec<(u64, Vec<f32>)>> = Vec::new();
                // `only_rows` bounds the walk to the gap: without it the cursor
                // reads every block of the column and the filter below throws all
                // but the missing rows away (see `vectors_by_block_of_wanted`).
                cursor.vectors_by_block_of_wanted(
                    ci,
                    dim,
                    element_type,
                    None,
                    Some(&ids),
                    &mut |batch| {
                        let rows: Vec<(u64, Vec<f32>)> = batch
                            .iter()
                            .filter(|(_, v)| !v.is_empty())
                            .map(|(seq, v)| (*seq, v.clone()))
                            .collect();
                        if !rows.is_empty() {
                            filled += rows.len();
                            batches.push(rows);
                        }
                        true
                    },
                )?;
                for rows in batches {
                    let mut by_segment: std::collections::HashMap<u32, Vec<_>> = Default::default();
                    for row in rows {
                        by_segment
                            .entry((row.0 >> 32) as u32)
                            .or_default()
                            .push(row);
                    }
                    for mem in &segments {
                        let mut graph = std::sync::Arc::clone(mem).lock_owned().await;
                        let Some(mut fit) = by_segment.remove(&graph.segment) else {
                            continue;
                        };
                        fit.retain(|(_, vector)| vector.len() == graph.dims);
                        // Parallel buckets can strand nodes after reciprocal
                        // links are pruned. Build each graph serially off the
                        // runtime worker while other tables recover.
                        crate::scheduler::scheduler()
                            .spawn_blocking(move || graph.insert_recovery_batch(fit))
                            .await;
                    }
                }
                mounted += 1;
                filled_rows += filled;
                walked.entry(table.clone()).or_default().1 += usize::from(valid);
                let elapsed = index_started.elapsed().as_millis();
                if elapsed >= SLOW_INDEX_RECOVERY_MS {
                    common::log_info!(
                        "mem index recovery: {table}.{} (HNSW) filled {filled} uncovered \
                         row(s) in {elapsed} ms",
                        meta.name
                    );
                }
            } else if kind.eq_ignore_ascii_case("IVF") {
                let recovered = self.read_vector_gap(&table, ci, declared, &gap)?;
                if !recovered.is_empty() {
                    let recovered_rows = recovered.len() as u64;
                    let mut tables = self.tables.lock().unwrap();
                    let entry = tables.entry(self.table_key(&table)).or_default();
                    // The recovered rows are an index tail with no write behind
                    // them, so nothing else raises the mark. Without it the
                    // sweep skips this table (empty append buffer, every mark
                    // zero) and the rows stay in memory outside the quota until
                    // the table is written again.
                    entry.bump_unsealed(meta.id, recovered_rows);
                    entry.ivf_mem.entry(meta.id).or_default().extend(recovered);
                    mounted += 1;
                    filled_rows += recovered_rows as usize;
                    walked.entry(table.clone()).or_default().1 += usize::from(valid);
                    let elapsed = index_started.elapsed().as_millis();
                    if elapsed >= SLOW_INDEX_RECOVERY_MS {
                        common::log_info!(
                            "mem index recovery: {table}.{} (IVF) filled {recovered_rows} \
                             uncovered row(s) in {elapsed} ms",
                            meta.name
                        );
                    }
                } else {
                    // Nothing decodable came back for rows the chunks do not
                    // cover. Saying so is the difference between "recovered" and
                    // "the tail is empty and every query scans these rows" - the
                    // same reason SPANN's three ways out are warnings.
                    common::log_warn!(
                        "mem index recovery: {table}.{} (IVF) read no vector for the {} \
                         uncovered row(s); they stay outside the index and are scanned exactly \
                         per query",
                        meta.name,
                        gap.len()
                    );
                }
            } else if kind.eq_ignore_ascii_case("SPANN") {
                // The first query maps the chunk chain. Its tail must already
                // cover the gap, including any rows just restored from the WAL.
                let dims = type_dim(declared).unwrap_or(0);
                if dims == 0 {
                    common::log_warn!(
                        "mem index recovery: {table}.{} (SPANN) cannot read column {} \
                         as a vector of known width; the {} uncovered row(s) stay outside the \
                         index and are scanned exactly per query",
                        meta.name,
                        meta.column,
                        gap.len()
                    );
                    // Data the index can never hold: this is its final answer, and
                    // holding the watermark back for it would make every write
                    // re-feed the batch for ever.
                    walked.entry(table.clone()).or_default().1 += usize::from(valid);
                    continue;
                }
                let Ok(opts) = crate::spann_mem::options_from(&meta.options) else {
                    common::log_warn!(
                        "mem index recovery: {table}.{} (SPANN) has options this build \
                         cannot parse; the {} uncovered row(s) stay outside the index and are \
                         scanned exactly per query",
                        meta.name,
                        gap.len()
                    );
                    // Data the index can never hold: this is its final answer, and
                    // holding the watermark back for it would make every write
                    // re-feed the batch for ever.
                    walked.entry(table.clone()).or_default().1 += usize::from(valid);
                    continue;
                };
                let recovered = self.read_vector_gap(&table, ci, declared, &gap)?;
                if recovered.is_empty() {
                    common::log_warn!(
                        "mem index recovery: {table}.{} (SPANN) read no vector for the \
                         {} uncovered row(s); they stay outside the index and are scanned \
                         exactly per query",
                        meta.name,
                        gap.len()
                    );
                    // Data the index can never hold: this is its final answer, and
                    // holding the watermark back for it would make every write
                    // re-feed the batch for ever.
                    walked.entry(table.clone()).or_default().1 += usize::from(valid);
                    continue;
                }
                let mut tables = self.tables.lock().unwrap();
                let entry = tables.entry(self.table_key(&table)).or_default();
                let tail = entry.spann_mem.entry(meta.id).or_insert_with(|| {
                    crate::spann_mem::SpannTail::new_with_source(
                        dims,
                        opts.clone(),
                        table.clone(),
                        ci,
                    )
                    .expect("a tail over a validated dimension")
                });
                let mut held = 0u64;
                for (seq, vector) in &recovered {
                    if tail.insert(*seq, vector).is_ok() {
                        held += 1;
                    }
                }
                // Same reason as IVF's mark: these rows are an index tail with
                // no write behind them, and an empty mark would keep the table
                // out of the sweep's candidate set.
                entry.bump_unsealed(meta.id, held);
                mounted += 1;
                filled_rows += held as usize;
                walked.entry(table.clone()).or_default().1 += usize::from(valid);
                let elapsed = index_started.elapsed().as_millis();
                if elapsed >= SLOW_INDEX_RECOVERY_MS {
                    common::log_info!(
                        "mem index recovery: {table}.{} (SPANN) filled {held} uncovered \
                         row(s) in {elapsed} ms",
                        meta.name
                    );
                }
            }
        }
        if mounted > 0 && std::env::var_os("INFINITY_PROFILE_OPEN").is_some() {
            common::log_info!(
                "mem index recovery: {mounted} index(es), {filled_rows} uncovered row(s) \
                 filled, {:?} in this walk",
                started.elapsed()
            );
        }
        // One promise per table, written only where every index this walk saw
        // on it can be vouched for. Every kind now recovers its gap the same
        // way - the rows the blocks hold minus the rows its chunks cover - so a
        // table is covered exactly when each of its indexes was loaded (or
        // already was) and none of them could not be expressed (a column that
        // is not a decodable vector, options this build cannot parse).
        for (table, (seen, vouched)) in &walked {
            if *seen > 0 && seen == vouched {
                self.note_built_up_to_unsealed_end(table);
            }
        }
        Ok(())
    }

    /// One task per table, bounded by the startup budget. Each table keeps its
    /// own index order; the table's watermark is updated by its own
    /// `recover_table_body` before the task returns. On the first error no new
    /// table is started, but every already-started table future is drained
    /// before the error is returned.
    pub(crate) async fn recover_mem_index_parallel(&self) -> Result<()> {
        let budget = RecoveryBudget::new(4, 4, 4);
        let all = self.storage.catalog.list_indexes()?;
        let mut groups: std::collections::HashMap<String, Vec<IndexMeta>> = Default::default();
        for im in all {
            groups
                .entry(self.qualified_table(&im.table))
                .or_default()
                .push(im);
        }
        let mut tables: Vec<(String, Vec<IndexMeta>)> = groups.into_iter().collect();
        tables.sort_by(|a, b| a.0.cmp(&b.0));
        index::parallel::try_for_each_async_scoped(
            tables,
            budget.table_workers,
            |(_table, indexes)| self.recover_mem_index_for(Some(indexes), Some(budget.clone())),
        )
        .await
    }

    /// Read the live vectors in an IVF or SPANN coverage gap, including buffered WAL rows.
    fn read_vector_gap(
        &self,
        table: &str,
        column: usize,
        declared: &str,
        gap: &[usize],
    ) -> Result<Vec<(u64, Vec<f32>)>> {
        let ids: Vec<u64> = gap.iter().map(|&seq| seq as u64).collect();
        let mut cursor = self.block_cursor(table)?;
        if let Some((dim, element_type)) = crate::blocks::embedding_shape(declared) {
            if dim == 0 {
                return Ok(Vec::new());
            }
            return Ok(cursor
                .vectors(column, dim, element_type, &ids)?
                .into_iter()
                .map(|(seq, vector)| (seq as u64, vector))
                .collect());
        }
        // Tensor columns use their text representation. Project the indexed column
        // and keep the row IDs returned by the cursor, which skips deleted rows.
        let dims = type_dim(declared).unwrap_or(0);
        let mut recovered = Vec::new();
        for (seq, cells) in cursor.rows_wanted_cols(&ids, Some(&[column]))? {
            let Some(cell) = cells.get(column) else {
                continue;
            };
            let vector = parse_vec_f32(&cell.to_slt_string());
            if !vector.is_empty() && (dims == 0 || vector.len() == dims) {
                recovered.push((seq as u64, vector));
            }
        }
        Ok(recovered)
    }

    // These readers build a table-wide index. Publishing a partially populated
    // reader would make an indexed predicate silently omit the skipped segment.
    fn can_recover_whole_index(&self, index: &IndexMeta) -> Result<bool> {
        let Some(table) = self.storage.catalog.get_table_by_name(&index.table)? else {
            return Ok(false);
        };
        Ok(self
            .recovery_prefixes(index, &table, false)?
            .values()
            .all(Option::is_some))
    }

    pub(crate) fn recovery_prefixes(
        &self,
        index: &IndexMeta,
        table: &catalog::TableMeta,
        check_labels: bool,
    ) -> Result<HashMap<u32, Option<u64>>> {
        let db = self.database_id_of(&index.table).to_string();
        let table_id = table.id.to_string();
        let index_id = index.id.to_string();
        let store = self.storage.catalog.store();
        let chunks = match catalog::layout::read_index_coverage(
            store.as_ref(),
            &db,
            &table_id,
            &index_id,
        )? {
            Some(chunks) => chunks,
            None => catalog::layout::read_index_chunks(store.as_ref(), &db, &table_id, &index_id)?,
        };
        let extents: HashMap<_, _> = self.segment_row_counts(&index.table).into_iter().collect();
        let mut prefixes = HashMap::new();
        for (segment, mut entries) in self.readable_chunks(&index.table, index.id, chunks) {
            if is_secondary_kind(&index.index_type) {
                for (_, info) in &mut entries {
                    info.row_count = info.secondary_span();
                }
            }
            let extent = extents.get(&segment).copied().unwrap_or(0);
            let checked = chunk_prefix(segment, &mut entries, extent).and_then(|end| {
                if check_labels
                    && end < extent
                    && (index.index_type.eq_ignore_ascii_case("IVF")
                        || index.index_type.eq_ignore_ascii_case("HNSW"))
                {
                    // An older dump could store the vector count in place of the
                    // physical span. Before re-indexing its apparent tail, check
                    // that the chunk does not already contain those row labels.
                    let dir = self.index_segment_dir(&index.table, index.id, segment);
                    for (id, info) in &entries {
                        let path = dir.join(format!("chunk_{id}.idx"));
                        let start = u64::from(info.base_row_id as u32);
                        let span = start..start + info.row_count;
                        let outside = if index.index_type.eq_ignore_ascii_case("HNSW") {
                            let file = storage::chunk_store::chunk_store()
                                .open(&path)
                                .map_err(|e| e.to_string())?;
                            let chunk = self
                                .read_hnsw_chunk_parts(&index.table, &index.name, file.as_ref())
                                .ok_or_else(|| format!("unreadable chunk {id}"))?;
                            chunk
                                .labels
                                .iter()
                                .copied()
                                .find(|off| !span.contains(&u64::from(*off)))
                        } else {
                            let options = self.ivf_storage_option(&index.table, &index.name);
                            let chunk = Self::open_ivf_chunk(&path, &options)
                                .ok_or_else(|| format!("unreadable chunk {id}"))?;
                            chunk
                                .offsets()
                                .into_iter()
                                .find(|off| !span.contains(&u64::from(*off)))
                        };
                        if let Some(offset) = outside {
                            return Err(format!(
                                "chunk {id} offset {offset} outside declared range {span:?}"
                            ));
                        }
                    }
                }
                Ok(end)
            });
            let prefix = match checked {
                Ok(end) => Some(end),
                Err(reason) => {
                    common::log_error!("mem index recovery: {}.{} ({}) segment {segment}: {reason}; skipping segment", index.table, index.name, index.index_type);
                    // The original contract is read-only here: this function is
                    // called from online maintenance too (HNSW dump, IVF write,
                    // secondary merge, admin optimize), and rewriting catalog
                    // records from a checker would race those writers. A broken
                    // list skips the index for this run; the durable repair
                    // belongs to the write path (chunk recording), which is
                    // ordered by the index's own write gate.
                    None
                }
            };
            prefixes.insert(segment, prefix);
        }
        Ok(prefixes)
    }

    /// The chunk records whose file is actually on disk.
    ///
    /// Every gap computation in [`Self::recover_mem_index`] reads the
    /// **records**, so a record that outlives its file makes an index look
    /// complete while the rows it named are unreadable - and a query then has
    /// neither a chunk nor a tail to answer them from
    /// (`docs/checkpoint.md` §7.4). Treating such a record as absent turns that
    /// into what every kind already handles: a gap that lands in the tail.
    ///
    /// Full-text chunks use the named dictionary, postings and length files.
    pub(crate) fn readable_chunks(
        &self,
        table: &str,
        index_id: u64,
        chunks: Vec<catalog::layout::SegmentIndex>,
    ) -> Vec<catalog::layout::SegmentIndex> {
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return chunks;
        };
        let root = self.blocks_root().join(format!(
            "db_{}/tbl_{}",
            self.database_id_of(&qualified),
            meta.id
        ));
        let mut out = Vec::with_capacity(chunks.len());
        for (segment, entries) in chunks {
            let dir = root.join(format!("idx_{index_id}/seg_{segment}"));
            let kept: Vec<(u64, catalog::layout::ChunkInfo)> = entries
                .into_iter()
                .filter(|(chunk_id, info)| {
                    let present = if info.base_name.is_empty() {
                        dir.join(format!("chunk_{chunk_id}.idx")).is_file()
                    } else {
                        ["dic", "pos", "len"].iter().all(|suffix| {
                            dir.join(format!("{}.{suffix}", info.base_name)).is_file()
                        })
                    };
                    if present {
                        return true;
                    }
                    common::log_error!(
                        "recover: {qualified} index {index_id} segment {segment} chunk \
                         {chunk_id} has a record but no file; treating it as a gap"
                    );
                    false
                })
                .collect();
            out.push((segment, kept));
        }
        out
    }

    pub(crate) fn build_index(&self, table: &str, column: &str) -> Result<()> {
        // Only the column's **secondary** records: an index id is unique per
        // table, so the BMP/HNSW/... ids on the same column are not this
        // registry's entries.
        let ids = self.secondary_index_ids_on_column(table, column);
        for id in ids {
            self.build_index_of(table, column, id)?;
        }
        Ok(())
    }

    /// Builds one secondary index's chunks from the rows, under `index_id`.
    ///
    /// The tail, the chunk readers and the chunk metadata all belong to that
    /// catalog record (the reference's per-`MemIndex` object), so a column with
    /// two secondary indexes builds two independent sets.
    pub(crate) fn build_index_of(&self, table: &str, column: &str, index_id: u64) -> Result<()> {
        self.build_index_of_segment(table, column, index_id, None)
    }

    /// [`Self::build_index_of`] restricted to one `ROW_ID` segment.
    ///
    /// The reference's `PopulateIndex` is handed a `SegmentMeta` and builds only
    /// that segment (`PopulateSecondaryIndexInner` reads its blocks), so an
    /// import writes one chunk for the segment it just filled and never
    /// re-chunks the earlier ones. The port's build scans the table, so the
    /// restriction has to be stated - without it the second `COPY` of a table
    /// wrote a second chunk for every earlier segment.
    pub(crate) fn build_index_of_segment(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
        only_segment: Option<u32>,
    ) -> Result<()> {
        self.build_index_of_segment_at(table, column, index_id, only_segment, None)
    }

    /// [`Self::build_index_of_segment`] with an explicit snapshot timestamp:
    /// an import's populate step reads rows stamped with its commit ts while
    /// `current_ts` has not moved yet, so it passes that ts here.
    pub(crate) fn build_index_of_segment_at(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
        only_segment: Option<u32>,
        read_ts_override: Option<u64>,
    ) -> Result<()> {
        let (build_epoch, build_read_ts, pending_at_build) =
            self.patch_build_snapshot_with_read_ts(table, read_ts_override);
        let (mut build, spans, readers_were_incomplete) =
            self.start_secondary_build(table, column, index_id, build_read_ts, only_segment)?;
        let mut built_target_range: Option<(u32, u64)> = None;
        for (segment, slots) in spans {
            if only_segment.is_none_or(|id| id == segment) {
                if let Err(error) = self.build_secondary_segment(&mut build, segment, slots) {
                    // COPY rows can carry stored defaults absent from the staged
                    // literals, so a preserved tail is not proof of coverage.
                    let key = self.table_key(table);
                    if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
                        entry.secondary.coverage_incomplete.insert(index_id);
                        entry.secondary.incomplete.insert(index_id);
                    }
                    return Err(error);
                }
                if only_segment == Some(segment) {
                    let built_chunk = if build.low_card {
                        build
                            .meta
                            .iter()
                            .any(|(base, _)| (*base >> 32) == u64::from(segment))
                    } else {
                        build
                            .disk
                            .iter()
                            .any(|(base, _)| (*base >> 32) == u64::from(segment))
                    };
                    if built_chunk {
                        built_target_range = Some((segment, slots));
                    }
                }
            }
        }
        // A restricted build replaces only its target segment's frozen row
        // range `0..slots`. Rows of other segments and rows appended to the
        // same segment past that range stay in the memory tail; only the
        // covered prefix leaves the tail now that its chunk is sealed. That
        // prefix is covered by the build snapshot: COPY claims a fresh segment
        // exclusively (`begin_import`) and stamps every row with its import ts
        // (`ts <= build_read_ts`), while other restricted builds snapshot
        // `current_ts + 1` after committed rows have entered the tail; rows
        // appended afterwards lie past the frozen `slots`.
        if let Some((segment, covered_slots)) = built_target_range {
            #[cfg(test)]
            if let Some(hook) = SECONDARY_BUILD_BOUNDARY_HOOK.with(|slot| slot.borrow_mut().take())
            {
                hook(self, table, index_id, segment, covered_slots);
            }
            self.remove_secondary_tail_prefix(table, index_id, segment, covered_slots);
        }
        if only_segment.is_none() {
            // Like the async full-build path, install the complete readers we
            // just built. A DDL rename's new name is still staged here, so an
            // authoritative catalog reload cannot resolve that name yet.
            self.install_secondary_build(build, None);
        } else if !build.low_card {
            // Re-open the catalog's chunks with layout fallback so an older
            // bitmap chunk in a mixed-format index stays published beside the
            // new PGM chunk, and a chunk that cannot open still keeps the
            // index incomplete for scan fallback.
            self.reload_secondary_chunks(
                table,
                index_id,
                secondary_key_kind(&build.declared),
                false,
            );
        } else if readers_were_incomplete {
            // A previous reload failed or coverage was unproven: re-open every
            // catalog-listed chunk before clearing `incomplete`. A normal COPY
            // whose existing readers were complete only installs this segment's
            // reader, avoiding a disk re-open of every earlier chunk.
            self.reload_secondary_chunks(
                table,
                index_id,
                secondary_key_kind(&build.declared),
                true,
            );
        } else {
            self.install_secondary_build(build, only_segment);
        }
        // A build over every segment replaces the index from the rows (which
        // already carry the patched values), so its postings are exact again
        // unless a patch marked/committed while this build was reading.
        if only_segment.is_none() {
            self.clear_secondary_index_stale_if_snapshot(
                table,
                index_id,
                build_epoch,
                build_read_ts,
                pending_at_build,
            );
        }
        Ok(())
    }

    fn remove_secondary_tail_prefix(
        &self,
        table: &str,
        index_id: u64,
        segment: u32,
        end_offset: u64,
    ) {
        let key = self.table_key(table);
        let index = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|entry| entry.secondary.indexes.get(&index_id))
            .cloned();
        if let Some(index) = index {
            index.remove_segment_prefix(segment, end_offset);
        }
    }

    /// The DDL task retains the table guard while each job writes at most one
    /// segment. Install the accumulated readers together, after the last job.
    pub(crate) async fn build_secondary_index(
        &self,
        table: String,
        column: String,
        index_id: u64,
    ) -> Result<()> {
        let scheduler = crate::scheduler::scheduler();
        let engine = self.clone_owned();
        let clear_table = table.clone();
        let (build_epoch, build_read_ts, pending_at_build) = self.patch_build_snapshot(&table);
        let (mut build, spans, _) = scheduler
            .spawn_blocking(move || {
                engine.start_secondary_build(&table, &column, index_id, build_read_ts, None)
            })
            .await?;
        for (segment, slots) in spans {
            let engine = self.clone_owned();
            build = scheduler
                .spawn_blocking(move || {
                    engine.build_secondary_segment(&mut build, segment, slots)?;
                    Ok::<_, Error>(build)
                })
                .await?;
        }
        self.install_secondary_build(build, None);
        self.clear_secondary_index_stale_if_snapshot(
            &clear_table,
            index_id,
            build_epoch,
            build_read_ts,
            pending_at_build,
        );
        Ok(())
    }

    /// Publishes a secondary build. An import's per-segment rebuild replaces
    /// only that segment's low-cardinality readers and metadata; a full build
    /// replaces the whole set.
    fn install_secondary_build(&self, build: SecondaryBuild, only_segment: Option<u32>) {
        let key = self.table_key(&build.table);
        let mut tables = self.tables.lock().unwrap();
        let secondary = &mut tables.entry(key).or_default().secondary;
        let full = only_segment.is_none();
        if full {
            secondary.coverage_incomplete.remove(&build.index_id);
            secondary.incomplete.remove(&build.index_id);
        } else if !secondary.coverage_incomplete.contains(&build.index_id) {
            secondary.incomplete.remove(&build.index_id);
        }
        if build.low_card {
            let readers = secondary.low.entry(build.index_id).or_default();
            let meta = secondary.chunk_meta.entry(build.index_id).or_default();
            if let Some(segment) = only_segment {
                // An import rebuilds one segment. Its new chunk supersedes that
                // segment's readers and metadata, but the other segments still
                // answer from the chunks they published earlier. Replacing the
                // whole map here made rows from those segments disappear from
                // low-cardinality lookups.
                let segment = u64::from(segment);
                readers.retain(|(base, _)| *base >> 32 != segment);
                meta.retain(|(base, _)| *base >> 32 != segment);
            } else {
                readers.clear();
                meta.clear();
            }
            readers.extend(build.low);
            meta.extend(build.meta);
        } else {
            secondary.disk.insert(build.index_id, build.disk);
            secondary.chunk_meta.insert(build.index_id, build.meta);
        }
    }

    fn start_secondary_build(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
        read_ts: u64,
        only_segment: Option<u32>,
    ) -> Result<(SecondaryBuild, std::collections::BTreeMap<u32, u64>, bool)> {
        // Every secondary column has a chunk form, so the build only reads the
        // indexed column (not the wide vectors in the same row): `index_lookup`
        // merges the chunks with the in-memory tail.
        let tkey = self.table_key(table);
        // A functional index's `column` is its expression: the rows are read
        // from the base column, and the key domain is the function's return type
        // (`IndexSecondaryFunctional::GetFuncReturnType`).
        let functional = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .and_then(|e| e.secondary.functional.get(column).cloned())
        };
        let (col_idx, type_upper) =
            self.storage
                .catalog
                .with_cached_table(table, |meta| -> Result<(usize, String)> {
                    match &functional {
                        Some(f) => {
                            let pos = meta.columns.iter().position(|c| c == &f.base).ok_or_else(
                                || Error::Invalid(format!("unknown column '{}'", f.base)),
                            )?;
                            Ok((pos, f.returns.clone()))
                        }
                        None => {
                            let pos =
                                meta.columns
                                    .iter()
                                    .position(|c| c == column)
                                    .ok_or_else(|| {
                                        Error::Invalid(format!("unknown column '{column}'"))
                                    })?;
                            let ty = meta
                                .types
                                .get(pos)
                                .map(|t| t.trim().to_ascii_uppercase())
                                .unwrap_or_default();
                            Ok((pos, ty))
                        }
                    }
                })?
                .ok_or_else(|| Error::NotFound(format!("table '{table}'")))??;
        // Freeze the physical extent of each segment once. A reopened table
        // can have gaps in its segment IDs, and unflushed slots exist only
        // in the pending buffer. Register one tail for writes beyond these
        // extents before dispatching any segment scan.
        let mut spans: std::collections::BTreeMap<u32, u64> =
            self.block_segment_row_counts(table).into_iter().collect();
        for seq in self.pending_row_ids(table) {
            let slots = spans.entry((seq >> 32) as u32).or_default();
            *slots = (*slots).max(u64::from(seq as u32) + 1);
        }
        let readers_were_incomplete;
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey).or_default();
            let has_readers = entry.secondary.low.contains_key(&index_id)
                || entry.secondary.disk.contains_key(&index_id);
            let has_tail = entry.secondary.indexes.contains_key(&index_id);
            readers_were_incomplete = entry.secondary.incomplete.contains(&index_id)
                || entry.secondary.coverage_incomplete.contains(&index_id)
                || !has_readers
                || !has_tail;
            entry.secondary.disk_backed.insert(index_id);
            entry.secondary.build_generation = entry.secondary.build_generation.wrapping_add(1);
            entry.secondary.incomplete.insert(index_id);
            // Recovery can accept a legacy PGM chunk for a low-declared index
            // and register it in `disk`. A restricted build only rewrites one
            // segment, so dropping every PGM reader here would silently drop
            // the other segments' rows from indexed lookups. A full build
            // still replaces the whole set from the rows.
            if let Some(segment) = only_segment {
                let segment = u64::from(segment);
                if let Some(readers) = entry.secondary.disk.get_mut(&index_id) {
                    readers.retain(|(base, _)| *base >> 32 != segment);
                }
            } else {
                entry.secondary.disk.remove(&index_id);
            }
            entry
                .secondary
                .declared_types
                .insert(index_id, type_upper.clone());
            // A full build re-reads every row the chunks are about to cover,
            // so it starts from an empty tail; keeping what was there would
            // double those entries. A restricted build only replaces its target
            // segment's chunk, so the other segments' memory entries must stay.
            // A row committed *while* the build runs lands in the tail through
            // the write hook (it is registered before the scan for exactly that
            // reason).
            if only_segment.is_none() {
                entry.secondary.coverage_incomplete.insert(index_id);
                entry
                    .secondary
                    .indexes
                    .insert(index_id, Arc::new(SecondaryIndex::new()));
            } else {
                entry
                    .secondary
                    .indexes
                    .entry(index_id)
                    .or_insert_with(|| Arc::new(SecondaryIndex::new()));
            }
        }
        let low_card = self.secondary_low_cardinality(table, index_id, &type_upper);
        let build = SecondaryBuild {
            table: table.to_owned(),
            index_id,
            col_idx,
            functional,
            declared: type_upper,
            low_card,
            disk: Vec::new(),
            low: Vec::new(),
            meta: Vec::new(),
            read_ts,
        };
        Ok((build, spans, readers_were_incomplete))
    }

    fn build_secondary_segment(
        &self,
        build: &mut SecondaryBuild,
        segment: u32,
        slots: u64,
    ) -> Result<()> {
        #[cfg(test)]
        if FAIL_SECONDARY_BUILD_SEGMENT.with(|flag| flag.replace(false)) {
            return Err(Error::Storage(
                "injected secondary segment build failure".into(),
            ));
        }
        if slots == 0 {
            return Ok(());
        }
        let table = build.table.as_str();
        let index_id = build.index_id;
        let col_idx = build.col_idx;
        let functional = &build.functional;
        let type_upper = build.declared.as_str();
        let low_card = build.low_card;
        let tkey = self.table_key(table);
        // One row's indexed value: the cell itself, or `func(cell)` for a
        // functional index. A NULL has no key (`InsertInner` skips it).
        let evaluate = |row: &[Value]| -> Option<Value> {
            let value = match functional {
                Some(f) => functional_value(&f.func, col_idx, row)?,
                None => row.get(col_idx)?.clone(),
            };
            (!matches!(value, Value::Null)).then_some(value)
        };
        // `TINYINT`/`SMALLINT`/`BIGINT` are integral but do not start with
        // `INT`, and a functional index contributes its *return* type here
        // (`abs(c1)` over an integer is a `BIGINT`), so the classification asks
        // the key domain, which knows every spelling. The key width cannot make
        // this call: an integer and a date both encode to an `I64` key, and only
        // the declared type says which branch - integer encoding or
        // `temporal_key` - builds it. Sending the integers to the temporal
        // branch is what left `tinyint` chunks empty.
        let int_column = key_domain(type_upper) == KeyDomain::Integer;
        let key_kind = secondary_key_kind(type_upper);
        let spans =
            std::collections::BTreeMap::from([(u64::from(segment), (0, (slots - 1) as u32))]);
        let keyed: std::collections::HashSet<u64>;
        let start = (segment as usize) << 32;
        let read_ts = build.read_ts;
        let rows = crate::engine::state::with_pool_read_ts(read_ts, || {
            self.fetch_rows_with_ids_projected_in(table, col_idx, start..start + slots as usize)
        })?;
        if low_card {
            // `SecondaryIndexDataLowCardinalityT`: unique keys, each with one
            // bitmap of segment offsets (`secondary_index_data_impl.cpp:284`).
            // BOOL and JSON are always low (`NewSecondaryIndexInMem`), and
            // `WITH (cardinality='low')` asks for it on any other type.
            let mut grouped: HashMap<u64, std::collections::BTreeMap<Vec<u8>, Vec<u32>>> =
                HashMap::new();
            for (seq, row) in rows {
                let Some(value) = evaluate(&row) else {
                    continue;
                };
                let text = match &value {
                    Value::Str(s) => s.clone(),
                    other => other.to_slt_string(),
                };
                // A JSON document contributes one key per flattened term; every
                // other column contributes exactly one.
                let raw_keys: Vec<Vec<u8>> = if key_kind == KeyKind::Bytes {
                    storage::json_index::flatten_json_terms(&text)
                        .into_iter()
                        .map(String::into_bytes)
                        .collect()
                } else {
                    value_to_key(type_upper, &value)
                };
                for raw in raw_keys {
                    grouped
                        .entry((seq as u64) >> 32)
                        .or_default()
                        .entry(raw)
                        .or_default()
                        .push((seq as u64 & 0xffff_ffff) as u32);
                }
            }
            keyed = grouped.keys().copied().collect();
            let (readers, meta, written) =
                self.write_secondary_low_chunks(table, index_id, key_kind, grouped, &spans);
            if !keyed.is_empty() && !written {
                return Err(Error::Storage(format!(
                    "index {index_id} could not publish segment {segment}"
                )));
            }
            build.low.extend(readers);
            build.meta.extend(meta);
        } else if int_column {
            let mut by_segment: HashMap<u64, Vec<(Key, u32)>> = HashMap::new();
            for (seq, row) in rows {
                let Some(Value::Int(v)) = evaluate(&row) else {
                    continue;
                };
                let ordered = integer_secondary_key(type_upper, v);
                by_segment
                    .entry((seq as u64) >> 32)
                    .or_default()
                    .push((ordered, (seq as u64 & 0xffff_ffff) as u32));
            }
            keyed = by_segment.keys().copied().collect();
            build.disk.extend(
                self.write_secondary_pgm_chunks(table, index_id, key_kind, by_segment, &spans),
            );
        } else if key_kind != KeyKind::U64 {
            // FLOAT/DOUBLE keep the raw value ordered, like the reference's
            // `KeepOrderedSelf` (`secondary_index_data.cppm:38`): a 4-byte f32
            // or an 8-byte f64, compared as a float. DATE/TIME and
            // DATETIME/TIMESTAMP are the `ConvertToOrderedI32`/`I64` kinds: the
            // ordered day (or day+second) count, also raw.
            let mut by_segment: HashMap<u64, Vec<(Key, u32)>> = HashMap::new();
            for (seq, row) in rows {
                let key = match key_kind {
                    KeyKind::F32 | KeyKind::F64 => {
                        match evaluate(&row).and_then(|v| float_secondary_key(type_upper, &v)) {
                            Some(key) => key,
                            None => continue,
                        }
                    }
                    _ => {
                        let text = match evaluate(&row) {
                            Some(Value::Str(s)) => s,
                            Some(other) => other.to_slt_string(),
                            None => continue,
                        };
                        let Some(value) = temporal_key(type_upper, &text) else {
                            continue;
                        };
                        if key_kind == KeyKind::I32 {
                            Key::I32(value as i32)
                        } else {
                            Key::I64(value)
                        }
                    }
                };
                by_segment
                    .entry((seq as u64) >> 32)
                    .or_default()
                    .push((key, (seq as u64 & 0xffff_ffff) as u32));
            }
            keyed = by_segment.keys().copied().collect();
            build.disk.extend(
                self.write_secondary_pgm_chunks(table, index_id, key_kind, by_segment, &spans),
            );
        } else {
            // VARCHAR (and JSON) keys are hashed to u64, exactly like the
            // reference's `std::hash<std::string_view>` (`ConvertToOrderedKeyValue`).
            let mut by_segment: HashMap<u64, Vec<(Key, u32)>> = HashMap::new();
            for (seq, row) in rows {
                let Some(value) = evaluate(&row) else {
                    continue;
                };
                let ordered = storage::secondary_segment::hash_varchar(&value.to_slt_string());
                by_segment
                    .entry((seq as u64) >> 32)
                    .or_default()
                    .push((Key::U64(ordered), (seq as u64 & 0xffff_ffff) as u32));
            }
            keyed = by_segment.keys().copied().collect();
            build.disk.extend(self.write_secondary_pgm_chunks(
                table,
                index_id,
                KeyKind::U64,
                by_segment,
                &spans,
            ));
        }
        if !low_card && !keyed.is_empty() {
            if let Some((base, reader)) =
                build.disk.last().filter(|(base, _)| *base == start as u64)
            {
                build.meta.push((*base, reader.row_count()));
            } else {
                return Err(Error::Storage(format!(
                    "index {index_id} could not publish segment {segment}"
                )));
            }
        }
        // A segment without a key has no file yet. Carry its physical slots into
        // the first dump that has a key to publish.
        let tables = self.tables.lock().unwrap();
        if let Some(tail) = tables
            .get(&tkey)
            .and_then(|entry| entry.secondary.indexes.get(&index_id))
        {
            for (segment, (_, last)) in spans {
                if !keyed.contains(&segment) {
                    tail.note_unindexed(segment << 32);
                    tail.note_unindexed((segment << 32) + u64::from(last));
                }
            }
        }
        // The tail registered before the scan is deliberately left alone: it
        // holds every row the write hook saw while the chunks above were being
        // written, and replacing it here would drop exactly those rows.
        Ok(())
    }

    /// Loads the newest spann chunk of every live segment of `index`.
    ///
    /// A chunk is **one segment's tree** and a checkpoint publishes a new one
    /// per segment, so the highest `chunk_*.idx` id the catalog lists for a
    /// segment is that segment's index and the older ids are superseded. This
    /// is the same rule the HNSW loader applies, and the same one
    /// `publish_index_chunks` maintains; nothing here reads a directory.
    pub(crate) fn load_spann_index(
        &self,
        table: &str,
        index: &str,
        options: &[(String, String)],
    ) -> Option<std::sync::Arc<crate::spann_mem::SpannHandle>> {
        let table = self.qualified_table(table);
        let opts = crate::spann_mem::options_from(options).ok()?;
        let meta = self
            .storage
            .catalog
            .indexes_of_table(&table)
            .ok()?
            .into_iter()
            .find(|im| im.name == index && im.index_type.eq_ignore_ascii_case("SPANN"))?;
        if self.spann_dims_of(&table, &meta.column) == 0 {
            return None;
        }
        let table_meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let db_id = self.database_id_of(&table);
        let layers = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &table_meta.id.to_string(),
            &meta.id.to_string(),
        )
        .ok()?;
        let extents: std::collections::HashMap<u32, u64> = self
            .spann_probe_segment_extents(&table)
            .into_iter()
            .collect();
        let root = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{}/idx_{}", table_meta.id, meta.id));
        // A segment's chain is all-or-nothing. A delta chunk's pages may edge
        // into an older layer; loading only the layers that parsed would leave
        // a tree whose ancestors or children silently vanished, which a
        // count-based coverage check can mistake for complete when a delete
        // balanced the count. Refuse the segment instead - its rows become
        // uncovered and the exact scan answers them until a rebuild.
        let mut chains: Vec<std::sync::Arc<crate::spann_mem::FileChain>> = Vec::new();
        for (segment, mut entries) in layers {
            if entries.is_empty() {
                continue;
            }
            let extent = extents.get(&segment).copied().unwrap_or(0);
            // The catalog's chunk records are the manifest: their contiguous
            // `[base_row_id, base_row_id + row_count)` spans give the segment
            // prefix this tree covers. A record whose span is not contiguous or
            // lies outside the segment is not trusted.
            let covered = match chunk_prefix(segment, &mut entries, extent) {
                Ok(covered) if covered > 0 => covered,
                _ => continue,
            };
            // Open newest first, and any layer that fails rejects the segment.
            entries.sort_unstable_by_key(|(id, _)| std::cmp::Reverse(*id));
            let mut opened: Vec<std::sync::Arc<storage::knn_index::spann::FileIndex>> =
                Vec::with_capacity(entries.len());
            let mut complete = true;
            for (chunk_id, info) in &entries {
                // SPANN chunks are single files with an empty `base_name`; a
                // full-text-style base name is a different index kind.
                if !info.base_name.is_empty() {
                    complete = false;
                    break;
                }
                let path = root.join(format!("seg_{segment}/chunk_{chunk_id}.idx"));
                match storage::knn_index::spann::FileIndex::open(&path, &opts) {
                    Ok(chunk) if chunk.segment() == segment => {
                        opened.push(std::sync::Arc::new(chunk));
                    }
                    _ => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete || opened.is_empty() {
                continue;
            }
            let chain = storage::knn_index::spann::ChunkChain::from_layers(opened, &opts);
            // The root (key 0, allocated first) must resolve and every child
            // edge must name a key some layer holds. Both walk the directory
            // only (partitions, not rows), so they are affordable at load.
            if chain.meta(index::spann::ROOT_KEY).is_none() || !chain.dangling().is_empty() {
                common::log_warn!(
                    "spann: segment {segment} of '{table}' has an incomplete chunk chain; falling back to the exact scan"
                );
                continue;
            }
            chains.push(std::sync::Arc::new(crate::spann_mem::FileChain {
                chain: std::sync::Arc::new(chain),
                covered,
            }));
        }
        if chains.is_empty() {
            return None;
        }
        Some(std::sync::Arc::new(crate::spann_mem::SpannHandle::File(
            chains,
        )))
    }

    /// Lazily loads a spann index the first time a query needs it.
    ///
    /// The query path is the only thing that knows an index is wanted, and it is
    /// also the only place that must not answer from a stale tree, so a restart
    /// resolves on the first query instead of at open (`docs/SPANN_DESIGN.md`
    /// §6).
    pub(crate) async fn spann_lazy_load(
        &self,
        table: &str,
        index_id: u64,
    ) -> Option<std::sync::Arc<crate::spann_mem::SpannHandle>> {
        let meta = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .find(|im| im.id == index_id && im.index_type.eq_ignore_ascii_case("SPANN"))?;
        // Mapping each chunk and verifying its sections is bounded but real I/O
        // plus one CRC per section: on a runtime worker it parks the statement
        // behind a file read (AGENTS.md §7.2). Run it on the blocking pool.
        let tree = match self.engine_handle() {
            Some(engine) => {
                let table = meta.table.clone();
                let name = meta.name.clone();
                let options = meta.options.clone();
                crate::scheduler::scheduler()
                    .spawn_blocking(move || engine.load_spann_index(&table, &name, &options))
                    .await?
            }
            None => self.load_spann_index(&meta.table, &meta.name, &meta.options)?,
        };
        self.tables
            .lock()
            .unwrap()
            .entry(self.table_key(table))
            .or_default()
            .spann
            .insert(index_id, tree.clone());
        // A chunk-backed tree owns no heap (`SpannHandle::mem_usage` is 0 for it),
        // so this only matters if the loader ever hands back a built one - but the
        // charge is what the watermarks read, and it should never be stale.
        self.refresh_memindex_charge(table);
        Some(tree)
    }

    /// Reloads the HNSW/SPANN/IVF chunk readers after new chunks were written,
    /// so a query in the same process sees what `flush()` just mirrored.
    pub(crate) fn reload_vector_indexes(&self) {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return;
        };
        // The reference has one buffer budget shared by every index; give each
        // HNSW index an equal share so the total stays within it.
        let hnsw_count = indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("HNSW"))
            .count()
            .max(1);
        for im in &indexes {
            self.reload_vector_index_meta(im, hnsw_count);
        }
    }

    /// Reloads the HNSW/SPANN/IVF chunk readers for a single table.
    pub(crate) fn reload_vector_indexes_for(&self, table: &str) {
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return;
        };
        let has_vector = indexes.iter().any(|im| {
            im.index_type.eq_ignore_ascii_case("HNSW")
                || im.index_type.eq_ignore_ascii_case("SPANN")
                || im.index_type.eq_ignore_ascii_case("IVF")
        });
        if !has_vector {
            return;
        }
        let hnsw_count = indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("HNSW"))
            .count()
            .max(1);
        for im in &indexes {
            self.reload_vector_index_meta(im, hnsw_count);
        }
    }

    /// Reloads the chunk reader for one vector index (`HNSW`, `SPANN`, or `IVF`).
    pub(crate) fn reload_vector_index_for(&self, im: &catalog::IndexMeta) {
        if !(im.index_type.eq_ignore_ascii_case("HNSW")
            || im.index_type.eq_ignore_ascii_case("SPANN")
            || im.index_type.eq_ignore_ascii_case("IVF"))
        {
            return;
        }
        let hnsw_count = self.tables.lock().unwrap().len().max(1);
        self.reload_vector_index_meta(im, hnsw_count);
    }

    fn reload_vector_index_meta(&self, im: &catalog::IndexMeta, hnsw_count: usize) {
        {
            if im.index_type.eq_ignore_ascii_case("HNSW") {
                // Reconcile with the live chunk set and the buffer budget:
                // cleanup deletes the chunks a merged graph replaced, a rewrite
                // under the same id changes the file stamp, and the decoded
                // graphs must stay within `[buffer] buffer_manager_size` (the
                // reference's buffer manager). Without this a long import grows
                // without bound. Partial coverage is safe: `knn_candidates`
                // falls back to the exact scan when labels do not cover a row.
                let stamps = self.hnsw_chunk_stamps(&im.table, &im.name);
                if stamps.is_empty() {
                    return;
                }
                let budget = self
                    .context
                    .hnsw_budget
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .max(1)
                    / hnsw_count;
                let tkey = self.table_key(&im.table);
                let (mut total, have, kept) = {
                    let mut tables = self.tables.lock().unwrap();
                    let list = tables
                        .entry(tkey.clone())
                        .or_default()
                        .vector
                        .entry(im.id)
                        .or_default();
                    // One reader per chunk. A chunk twice in this list makes
                    // every count over it wrong, and `KnnCandidateScan::
                    // all_covered` reads such a count as "the index covers the
                    // table" (`knn_scan.rs`): the doubled chunk hides the rows
                    // of a chunk that is *not* loaded, and nothing answers for
                    // them - neither the graph nor the exact scan. The append
                    // below keeps that invariant too; this also cleans up a
                    // list an earlier concurrent reload left doubled.
                    let mut seen: std::collections::HashSet<u64> = Default::default();
                    list.retain(|s| {
                        stamps.get(&s.chunk_id).is_some_and(|st| *st == s.stamp)
                            && seen.insert(s.chunk_id)
                    });
                    let total: usize = list.iter().map(|s| s.bytes).sum();
                    let have: std::collections::HashSet<u64> =
                        list.iter().map(|s| s.chunk_id).collect();
                    (total, have, list.len())
                };
                // Newest chunks first: they hold the rows written since the
                // last merge, which are the ones a fresh scan needs most.
                let mut missing: Vec<u64> = stamps
                    .keys()
                    .copied()
                    .filter(|id| !have.contains(id))
                    .collect();
                missing.sort_unstable_by(|a, b| b.cmp(a));
                let mut loaded = Vec::new();
                for id in missing {
                    if total >= budget && kept + loaded.len() > 0 {
                        break;
                    }
                    if let Some(index) = self.load_vector_index_chunk(&im.table, &im.name, id) {
                        total += index.bytes;
                        loaded.push(Arc::new(index));
                    }
                    if materialization::check_active().is_err() {
                        return;
                    }
                }
                if !loaded.is_empty() {
                    let mut tables = self.tables.lock().unwrap();
                    let list = tables
                        .entry(tkey)
                        .or_default()
                        .vector
                        .entry(im.id)
                        .or_default();
                    // Decoding a chunk happens outside the table lock, so a
                    // second reload that started while this one was decoding
                    // sees the same `missing` set and decodes the same chunks.
                    // Appending both would put **two** readers of one
                    // `chunk_N.idx` in the list, and every count over the list
                    // (`KnnCandidateScan::all_covered` sums the labels of every
                    // segment) then counts that chunk's rows twice: the probe
                    // declares the table covered while a chunk it never loaded
                    // is not, and the rows behind the missing chunk are
                    // answered by neither the graph nor the exact scan.
                    let mut present: std::collections::HashSet<u64> =
                        list.iter().map(|s| s.chunk_id).collect();
                    for index in loaded {
                        if present.insert(index.chunk_id) {
                            list.push(index);
                        }
                    }
                }
                // Still over budget (or the budget shrank): evict the largest
                // decoded graphs, which frees the most memory.
                if total > budget {
                    let mut tables = self.tables.lock().unwrap();
                    let list = tables
                        .entry(self.table_key(&im.table))
                        .or_default()
                        .vector
                        .entry(im.id)
                        .or_default();
                    list.sort_by_key(|s| std::cmp::Reverse(s.bytes));
                    while total > budget && list.len() > 1 {
                        let gone = list.pop().unwrap();
                        total = total.saturating_sub(gone.bytes);
                    }
                }
            } else if im.index_type.eq_ignore_ascii_case("SPANN") {
                // One chunk per segment, newest per segment is that segment's
                // tree; a superseded id is already out of the catalog's list
                // (`docs/SPANN_DESIGN.md` §9.4).
                if let Some(tree) = self.load_spann_index(&im.table, &im.name, &im.options) {
                    let tkey = self.table_key(&im.table);
                    self.tables
                        .lock()
                        .unwrap()
                        .entry(tkey)
                        .or_default()
                        .spann
                        .insert(im.id, tree);
                }
            } else if im.index_type.eq_ignore_ascii_case("IVF") {
                let segments = self.load_ivf_indexes(&im.table, &im.name);
                if !segments.is_empty() && materialization::check_active().is_ok() {
                    let tkey = self.table_key(&im.table);
                    self.tables
                        .lock()
                        .unwrap()
                        .entry(tkey)
                        .or_default()
                        .ivf
                        .insert(im.id, segments.into_iter().map(Arc::new).collect());
                }
            }
        }
    }

    /// The catalog state a `DumpMemIndex` transaction must still see at commit
    /// (C++ `TableMeta` / `TableIndexMeta` versions).
    pub(crate) fn dump_version(&self, table: &str, index: &str) -> Result<DumpVersion> {
        let table = self.table_key(table);
        let table_meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_meta = self
            .storage
            .catalog
            .indexes_of_table(&table)?
            .into_iter()
            .find(|im| im.name == index)
            .ok_or_else(|| Error::NotFound(format!("index '{index}' on '{table}'")))?;
        Ok(DumpVersion {
            table: table_meta,
            index: index_meta,
            optimize_epoch: self.index_epoch.load(std::sync::atomic::Ordering::SeqCst),
        })
    }

    /// Whether `index` still holds rows in its memory tail.
    ///
    /// `NewTxn::DumpMemIndex` skips before it opens a transaction when the
    /// memory index is empty, so an explicit dump of an index whose checkpoint
    /// already published everything spends no commit ts and writes no WAL
    /// entry.
    ///
    /// Three states, because the probe cannot always answer: HNSW's rows sit
    /// behind a `tokio::sync::Mutex` and the full-text tail behind a
    /// `tokio::RwLock`, and this runs on paths that must not park (a query may
    /// hold either). A `try_lock` failure means **Unknown**, not "empty": a
    /// query holding the lock is exactly the state a table that needs
    /// reclaiming is in, so reading contention as "nothing to dump" would clear
    /// the unsealed mark and drop the table out of the candidate set until its
    /// next write.
    pub(crate) fn index_has_memory_tail(&self, table: &str, meta: &IndexMeta) -> TailState {
        let key = self.table_key(table);
        let kind = meta.index_type.trim();
        // Every branch clones the handle out of `tables` and locks it only
        // after the map is released: a scan holds one of these guards while it
        // waits for `tables` (see `Engine::text_index_for`), so locking an
        // index under `tables` would close that cycle.
        if is_secondary_kind(kind) {
            let tables = self.tables.lock().unwrap();
            return tables
                .get(&key)
                .and_then(|e| e.secondary.indexes.get(&meta.id))
                .map(|i| TailState::of(i.approx_bytes() > 0))
                .unwrap_or(TailState::Empty);
        }
        if kind.eq_ignore_ascii_case("HNSW") {
            let mems: Vec<_> = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(&key)
                    .map(|e| {
                        e.hnsw_mem
                            .iter()
                            .filter(|((id, _), _)| *id == meta.id)
                            .map(|(_, m)| std::sync::Arc::clone(m))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            // Any segment's memory form holding rows means this index still has
            // something to dump. A locked graph is unknown, not empty.
            let mut state = TailState::Empty;
            for m in &mems {
                match m.try_lock() {
                    Ok(g) if !g.is_empty() => return TailState::HasRows,
                    Ok(_) => {}
                    Err(_) => state = TailState::Unknown,
                }
            }
            return state;
        }
        if kind.eq_ignore_ascii_case("IVF") {
            let tables = self.tables.lock().unwrap();
            return tables
                .get(&key)
                .and_then(|e| e.ivf_mem.get(&meta.id))
                .map(|rows| TailState::of(!rows.is_empty()))
                .unwrap_or(TailState::Empty);
        }
        if kind.eq_ignore_ascii_case("FULLTEXT") {
            let text = {
                let tables = self.tables.lock().unwrap();
                tables.get(&key).and_then(|e| e.text.get(&meta.id).cloned())
            };
            return match text.as_ref().map(|t| t.try_read()) {
                Some(Ok(g)) => TailState::of(g.mem.pending_docs() > 0 || g.inflight.is_some()),
                // A writer holds the tail: its rows are not visible to us, so
                // the honest answer is "unknown".
                Some(Err(_)) => TailState::Unknown,
                None => TailState::Empty,
            };
        }
        if kind.eq_ignore_ascii_case("BMP") {
            let sparse = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(&key)
                    .and_then(|e| e.sparse.get(&meta.id).cloned())
            };
            // Two things count as "something to dump": the write-time tail, and
            // a tail an earlier `seal` froze into memory. The seal no longer
            // writes a `.bmp` file (`SparseIndex::seal` builds the reader from
            // the bytes it encodes), so the published-chunk sweep below cannot
            // see it - without this a second dump of the same index would find
            // nothing to do and the chunk the first seal froze would never be
            // written.
            return match sparse.as_ref().map(|s| s.read()) {
                Some(Ok(g)) => TailState::of(!g.tail.is_empty() || !g.sealed.is_empty()),
                // A blocked `std::sync::RwLock` here is a writer mid-insert:
                // unknown, not empty (`AGENTS.md` §7.2 also forbids waiting).
                Some(Err(_)) => TailState::Unknown,
                None => TailState::Empty,
            };
        }
        if kind.eq_ignore_ascii_case("PLAID")
            || kind.eq_ignore_ascii_case("SMVE")
            || kind.eq_ignore_ascii_case("EMVB")
            || kind.eq_ignore_ascii_case("MULTIVECTOR")
        {
            let mv = {
                let tables = self.tables.lock().unwrap();
                tables.get(&key).and_then(|e| e.mv.get(&meta.id).cloned())
            };
            return match mv.as_ref().map(|m| m.try_read()) {
                Some(Ok(g)) => TailState::of(!g.tail.is_empty()),
                Some(Err(_)) => TailState::Unknown,
                None => TailState::Empty,
            };
        }
        // A SPANN dump is **not** driven by a memory tail: `spann_build_in` reads
        // the column and builds the tree from the rows, so `CREATE INDEX` over a
        // table with no `spann_mem` tail at all still has to dump (that is how
        // the index is materialised at creation - `query.rs` calls
        // `dump_index_transaction` as soon as the catalog entry exists).
        // `HasRows` is therefore the honest answer, and `dump_every_table_index`
        // keeps that from costing anything: it drops an index whose
        // `index_memory_bytes` is 0, and `index_memory_bytes` has a SPANN branch
        // that counts the tail and a `Memory`-form handle.
        TailState::HasRows
    }

    /// Whether `index` has a **frozen** tail: entries a dump took but could not
    /// publish, still in `secondary.sealing`.
    ///
    /// Those rows are readable (readers merge the frozen tails) but not
    /// reclaimable, and its live tail is new rows, so only a dump that counts
    /// this state can ever publish them again.
    fn index_has_frozen_tail(&self, table: &str, meta: &IndexMeta) -> bool {
        let key = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        tables
            .get(&key)
            .and_then(|e| e.secondary.sealing.get(&meta.id))
            .is_some_and(|list| !list.is_empty())
    }

    /// Whether the index has chunk files the catalog does not record yet.
    ///
    /// The checkpoint mirrors an index's chunk files but has no commit ts to
    /// name them with (`write_index_segments` drops a record whose ts is
    /// unknown), so a chunk the mirror wrote stays unpublished until a dump
    /// publishes it. A dump must not be skipped in that state even when the
    /// memory tail is empty - it is the transaction that gives the chunk its ts.
    fn index_has_unpublished_chunks(&self, table: &str, meta: &IndexMeta) -> bool {
        if meta.index_type.eq_ignore_ascii_case("FULLTEXT") {
            let key = self.table_key(table);
            let shared = self
                .tables
                .lock()
                .unwrap()
                .get(&key)
                .and_then(|entry| entry.text.get(&meta.id).cloned());
            return shared.is_some_and(|shared| {
                shared
                    .try_read()
                    .is_ok_and(|index| !index.unrecorded.is_empty())
            });
        }
        let Ok(Some(table_meta)) = self.storage.catalog.get_table_by_name(table) else {
            return false;
        };
        let db_id = self.database_id_of(table).to_string();
        let table_id = table_meta.id.to_string();
        let index_id = meta.id.to_string();
        let Ok(records) = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id,
            &table_id,
            &index_id,
        ) else {
            return false;
        };
        let recorded: usize = records.iter().map(|(_, chunks)| chunks.len()).sum();
        let root = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{table_id}/idx_{index_id}"));
        let Ok(segments) = std::fs::read_dir(&root) else {
            return false;
        };
        let mut files = 0usize;
        for segment in segments.flatten() {
            let Ok(entries) = std::fs::read_dir(segment.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("chunk_") && name.ends_with(".idx") {
                    files += 1;
                }
            }
        }
        files > recorded
    }

    /// The highest row id of `table`'s **unsealed segment**, when it holds any
    /// row.
    ///
    /// The reference keeps exactly one unsealed segment per table - the one an
    /// `APPEND`/`UPDATE` is filling - and `TableEntry::row_counter` is its
    /// `(segment, next offset, sealed)`. It is not necessarily the table's
    /// highest-numbered segment: an `IMPORT` that follows an `APPEND` opens a
    /// **newer, sealed** segment above it, and appends then continue in the
    /// older unsealed one. So the "last row of the table" is the wrong bound for
    /// a writer's batch, while this is the right one.
    ///
    /// `None` when the seg is fresh (`offset == 0`) or nothing has been written.
    pub(crate) fn unsealed_segment_max_row(&self, table: &str) -> Option<u64> {
        let (seg, off, _) = self
            .tables
            .lock()
            .unwrap()
            .get(&self.table_key(table))
            .and_then(|entry| entry.row_counter)?;
        (off > 0).then(|| ((seg as u64) << 32) | u64::from(off - 1))
    }

    /// Records that `table`'s indexes now hold every row up to its unsealed
    /// segment's end, by clamping [`TableEntry::built_up_to`] to that id.
    ///
    /// Clamped, not assigned: the caller writes it once per walk, but a later
    /// walk may find a shorter unsealed segment (a compaction renumbers rows, a
    /// segment seals), and a value that only ever falls can only make a writer
    /// add a batch it did not need to.
    fn note_built_up_to_unsealed_end(&self, table: &str) {
        let Some(end) = self.unsealed_segment_max_row(table) else {
            return;
        };
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(self.table_key(table)).or_default();
        entry.built_up_to = if entry.built_up_to == 0 {
            end
        } else {
            entry.built_up_to.min(end)
        };
    }

    /// Whether rows on disk are not covered by any chunk of this index yet.
    ///
    /// Only the kinds whose chunk is a **whole-segment dump** can answer this
    /// cheaply: PLAID keeps one chunk per document range, and IVF one per
    /// segment, so the chunk's `row_count` sums to the segment's rows once
    /// everything is dumped. A row count above that sum is the reference's
    /// non-empty `MemIndex` (`DumpMemIndex` dumps it, an empty one is skipped).
    async fn index_has_uncovered_rows(&self, table: &str, meta: &IndexMeta) -> bool {
        if !meta.index_type.eq_ignore_ascii_case("PLAID")
            && !meta.index_type.eq_ignore_ascii_case("IVF")
        {
            return false;
        }
        let Ok(Some(table_meta)) = self.storage.catalog.get_table_by_name(table) else {
            return false;
        };
        let db_id = self.database_id_of(table).to_string();
        let table_id = table_meta.id.to_string();
        let index_id = meta.id.to_string();
        let Ok(records) = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id,
            &table_id,
            &index_id,
        ) else {
            return false;
        };
        let mut covered: std::collections::BTreeMap<u32, u64> = Default::default();
        for (segment, chunks) in records {
            for (_, info) in chunks {
                *covered.entry(segment).or_default() += info.row_count;
            }
        }
        // The rows an index of this kind would dump: the **parseable** ones,
        // which is exactly what the chunk writer counts (`column_docs` for
        // PLAID, `column_vectors` for IVF). The table's row count would be an
        // upper bound only, and a column of NULL/tensor-invalid cells would
        // make every dump look necessary.
        let rows = if meta.index_type.eq_ignore_ascii_case("PLAID") {
            // Only the count is needed, and a tensor cell exists exactly when
            // its slot holds a non-empty tensor - rendering every row to answer
            // "how many documents" cost ~66 s on a 62 k-row table
            // (`tensor_row_ids` reads the slot word and the null bitmap).
            let Some(ci) = self
                .table_schema(table)
                .ok()
                .and_then(|s| s.iter().position(|c| c == &meta.column))
            else {
                return false;
            };
            self.tensor_doc_count(table, ci)
        } else {
            // IVF: the writer's coverage is `column_vectors`, which skips a
            // NULL or unparseable cell. Comparing against the table's row count
            // instead left `rows > total` true forever on a column with one such
            // row, so every quota sweep re-opened a dump transaction, spent a
            // commit ts and took the exclusive flush lock to write nothing.
            self.column_vectors(table, &meta.column, None)
                .await
                .map(|rows| rows.len() as u64)
                .unwrap_or(0)
        };
        let total: u64 = covered.values().sum();
        rows > total
    }

    /// The `DumpIndex` RPC: C++ `NewTxn::DumpMemIndex` inside a transaction of
    /// its own (`DumpIndexProcessor::DoDump` opens one with
    /// `BeginTxnShared(…, kDumpMemIndex)`).
    ///
    /// `NewTxn::DumpMemIndex` returns before it opens that transaction when the
    /// memory index has nothing new ("skipped dumping MemIndex … since it
    /// doesn't exist"), so an empty dump spends no commit ts and writes no WAL
    /// entry. Otherwise the tail is sealed **inside** the transaction, so the
    /// chunk it writes carries this statement's ts, exactly like the
    /// reference's `DumpMemIndexTxnStore`.
    /// Claims the right to open a `DumpMemIndex` transaction for one index.
    ///
    /// `None` when another dump already holds it. The claim is released when the
    /// guard drops, so an early return or a failure cannot leave an index
    /// permanently un-dumpable.
    pub(crate) fn claim_dump_slot(&self, version: &DumpVersion) -> Option<DumpSlotGuard<'_>> {
        // Keyed by the **qualified name**: table ids are per database, so an id
        // pair shared by `default_db.t` and `db2.t` would make one database's
        // dump block the other's.
        let key = (version.table.name.clone(), version.index.id);
        let mut inflight = self.storage.dumps_in_flight.lock().unwrap();
        if !inflight.insert(key.clone()) {
            return None;
        }
        Some(DumpSlotGuard {
            storage: &self.storage,
            key,
        })
    }

    pub async fn dump_index_transaction(&self, table: &str, index: &str) -> Result<()> {
        let table = table.to_string();
        let index = index.to_string();
        self.run_admitted(move |engine| {
            Box::pin(async move { engine.dump_index_transaction_owned(&table, &index).await })
        })
        .await
    }

    async fn dump_index_transaction_owned(&self, table: &str, index: &str) -> Result<()> {
        let version = self.dump_version(table, index)?;
        let table = self.qualified_table(table);
        // An `IMPORT` in flight owns its index tails: its rows belong to a
        // segment it is still filling, and a chunk sealed over part of it would
        // split the segment's coverage (`populate_import_indexes` explains why
        // that must not happen).
        //
        // The marker is **not** "uncommitted rows" - an import commits before it
        // inserts into the tails (`import_literal_rows`), and what stays open is
        // the statement's index population. What makes the check sound is the
        // order it shares with the staging guard: `stage_import` takes
        // `flush_lock` to raise the marker, and the flag is **re-read under that
        // same lock** below, immediately before the seal. Reading it here can
        // only skip a dump early; it cannot let one through, since the decisive
        // read happens with the import excluded.
        if self.has_staging_import(&table) {
            return Ok(());
        }
        // **One `DumpMemIndex` per index at a time.**
        //
        // A second one is a `NoRetry` conflict in the matrix - the reference
        // calls the pair `UnrecoverableError("There should be no concurrent dump
        // txns.")` - so a background sweep that overlaps a client's `DumpIndex`
        // fails the client's statement. The registration is a claim, not a wait:
        // waiting would close the `dump_gate -> flush_lock -> bottom gate` cycle
        // against a capacity dump's `bottom gate -> dump_gate`, which is why this
        // is a set and not another mutex.
        //
        // A skipped dump costs nothing: the tail stays in memory, readers merge
        // it, and the holder (or the next round) writes the same rows.
        let _inflight = match self.claim_dump_slot(&version) {
            Some(guard) => guard,
            None => return Ok(()),
        };
        // The reference skips a dump when the memory index has nothing new
        // ("skipped dumping MemIndex … since it doesn't exist"). Three states
        // count as "something new": a non-empty memory tail; a chunk file the
        // catalog does not record yet; and - for the kinds whose chunk is a
        // *whole-segment* dump (PLAID/IVF/multi-vector) - rows on disk that no
        // chunk covers yet, which is the state a table is in right after an
        // insert and before the first query has rebuilt the memory index.
        //
        // `Unknown` (a query holds the tail's lock) is treated as "something
        // new": the seal is the only way those rows leave memory, and skipping
        // it would strand them until the next write.
        // A frozen tail from a run whose chunk write failed counts as
        // "something new" too. Its entries are readable (readers merge
        // `sealing`), so without this the dump would skip and they could never
        // be published: the live tail is new rows, not those.
        if self.index_has_memory_tail(&table, &version.index) == TailState::Empty
            && !self.index_has_frozen_tail(&table, &version.index)
            && !self.index_has_unpublished_chunks(&table, &version.index)
            && !self.index_has_uncovered_rows(&table, &version.index).await
        {
            return Ok(());
        }
        // **Non-blocking when this task already owns the table's bottom.**
        // `HeldBottom` is set by `run_commit_bottom`, and the capacity dumps
        // an insert runs after its batch (`dump_sparse_and_multivector_over_
        // capacity`) reach this function from inside that bottom half.
        // `Engine::flush_table` takes `flush_lock` **for writing first** and
        // only then asks for the table's bottom gate, so blocking on the
        // read here closes the cycle commit -> flush_lock, checkpoint ->
        // bottom gate: both park with no error and no timeout. The lane hit
        // exactly that - three writers idle on their first `INSERT` of the
        // round while the flusher sat on its first `FLUSH DATA`, for the
        // whole 480 s. `dump_secondary_over_capacity_blocking` documents the
        // same trap and takes `try_read` for it. A skipped dump is
        // harmless: the tail stays in memory (the rows are in the blocks
        // and the WAL, and readers merge the tail), the next insert after
        // the checkpoint retries, and a later dump writes the same rows.
        //
        // The lock is decided **before** the commit ts is reserved: the skip
        // returned below has published nothing, so it must not spend one - the
        // reference's empty dump ("skipped dumping MemIndex ... since it
        // doesn't exist", `NewTxn::DumpMemIndex`) spends none either.
        // `flush_lock` now covers only a checkpoint's chunk publication, not its
        // block mirror, so this excludes a few milliseconds rather than a whole
        // rewrite. It is still `try_read` and not `read`: the caller is inside a
        // commit's bottom half, and blocking there while a checkpoint waits for
        // that same table's bottom gate is the cycle this lock exists to avoid.
        // A skip costs one dump interval; the tail stays in memory and the next
        // dump writes the same rows.
        let early = match self.storage.flush_lock.try_read() {
            Ok(guard) => Some(guard),
            Err(_) => return Ok(()),
        };
        let turn = self.txn.reserve_commit_ts();
        let ts = turn.ts();
        // The reference writes the chunk files and their catalog records inside
        // the dump transaction. The port seals this index's tail into its spill
        // files and then mirrors them into the C++ chunk layout, so the command
        // below names what it published and replay re-creates exactly those
        // records with this ts. The checkpoint publishes the same files, so it
        // takes the same lock.
        {
            // The seal writes this index's whole spill/chunk file set; that is
            // the blocking leaf, and it runs on the blocking pool while the
            // lock is held.
            //
            // **Read, not write**: what this guard has to exclude is the
            // checkpoint's own chunk publication (`publish_spann_chunks`,
            // `publish_plaid_chunks`), and those take the lock for writing. It
            // used to be exclusive so that two dumps of one index could not pick
            // the same file name - both counted the files on disk to choose a
            // path. That race is gone at its cause: the id now comes from
            // `take_next_chunk_id`, which bumps a counter under a lock and in one
            // atomic batch, so two dumps get different ids without excluding
            // each other (`docs/MAP_MANAGER_PLAN.md` §13.3). A read lock is what
            // lets two different indexes of one bulk FLUSH seal concurrently -
            // which the checkpoint's shared lock already allows.
            let _serial = match early {
                Some(guard) => guard,
                None => {
                    crate::engine::statements::lock_or_report_read(
                        &self.storage.flush_lock,
                        "index dump: flush_lock read",
                    )
                    .await
                }
            };
            // The decisive read, with imports excluded: `stage_import` holds
            // this lock to raise the marker, so a marker that is absent here
            // cannot appear before the seal finishes.
            if self.has_staging_import(&table) {
                return Ok(());
            }
            let (seal_table, seal_index) = (table.clone(), version.index.clone());
            // The seal is async itself (it awaits the chunk writes), so it runs
            // on this task instead of being handed to the blocking pool: a
            // blocking-pool job cannot `.await`, and wrapping an async body in
            // one would only put the file writes behind a second thread.
            crate::engine::with_chunk_ts(
                ts,
                self.seal_index_tail(&seal_table, &seal_index, None, None, true),
            )
            .await?;
            if let Some(meta) = self.storage.catalog.get_table_by_name(&table)? {
                self.publish_index_chunks(&table, meta.id, (index, ts))
                    .await?;
            }
            // The chunk this dump wrote is what a reader must now map: reload
            // the HNSW/IVF/SPANN reader for this index so the next query reads
            // the chunk instead of a stale in-memory build. Skip eager reload
            // under memory pressure — `knn_candidates` reloads on demand.
            if self.memory_pressure() == crate::memory::Pressure::Ok {
                self.reload_vector_index_for(&version.index);
            }
        }
        let mut dump_txn = self.txn.begin();
        // Conflict with a competing dump of this index; other indexes publish
        // independent chunks and WAL commands.
        dump_txn.set_op(TxnOp::DumpMemIndex {
            table: table.to_string(),
            index: index.to_string(),
            segments: self.segment_ids(&table).await,
        });
        // `DumpMemIndexTxnStore::ToWalEntry`: the chunks this dump seals ride in
        // the transaction's own `DumpIndex` command, so replay re-creates their
        // `idx_chunk|…` records with this frame's commit ts
        // (`LoadFlushedChunkIndex1`). Without the command a directory killed
        // after the dump reopens with the value the last checkpoint published.
        let commands = self.dump_index_commands_for(&table, index)?;
        if !commands.is_empty() {
            dump_txn.set_typed_commands(commands);
        }
        self.txn.commit_at(dump_txn, ts).await?;
        // `CommitBottom` of the dump transaction, on the table's worker: the
        // dump ts record, the chunk stamps, the checkpoint cover and the
        // sealed chunk write.
        let bottom_table = self.table_key(&table);
        let shard_key = bottom_table.clone();
        let index_name = index.to_string();
        let secondary = is_secondary_kind(&version.index.index_type);
        self.run_commit_bottom(&shard_key, move |engine: &Engine| {
            Box::pin(async move {
                // A checkpoint mirrors the chunk layer again and would compute the
                // ts of every chunk from this value (`publish_index_chunks`).
                engine.storage.catalog.store().put(
                    &crate::dump_ts_key(&bottom_table, &index_name),
                    &ts.to_le_bytes(),
                )?;
                // The chunk record the reference writes in this transaction
                // (`AddChunkIndexID1`): the chunks already published for the index
                // now belong to `ts`.
                engine.stamp_chunk_ts(&bottom_table, &index_name, ts)?;
                if secondary {
                    engine.dump_index(&bottom_table, &index_name).await?;
                }
                Ok(())
            })
        })
        .await?;
        self.fold_dumped_mirror(&table, index).await
    }

    /// Folds a PLAID mirror this dump grew past `max_open_chunks_per_index`.
    ///
    /// The reference leaves the merge to the periodic optimize trigger
    /// (`OptimizationProcessor`). A server runs that trigger; an embedder and a
    /// `--maintenance` server do not - there every dump left one more chunk
    /// behind, and `read_plaid_index` has to merge the whole chain onto the heap
    /// on **every** load (a single chunk is mapped instead). Folding from the
    /// dump is what keeps that from happening without the background task.
    ///
    /// Under the cap this is a no-op: a few chunks are cheaper to append than to
    /// rewrite, and the trigger still folds them later.
    async fn fold_dumped_mirror(&self, table: &str, index: &str) -> Result<()> {
        let table = self.qualified_table(table);
        // Only PLAID keeps an append-only chain; every other kind has its own
        // fold (`optimize_merges_secondary_chunks`, the HNSW merge), and asking
        // `plaid_mirror` about an `INTEGER` column's secondary index is an
        // error, not an empty chain.
        let Some(im) = self.storage.catalog.index_by_name(&table, index)? else {
            return Ok(());
        };
        if !im.index_type.eq_ignore_ascii_case("PLAID") {
            return Ok(());
        }
        // Cheap first: chunk headers and the merge manifest, no chunk decoded.
        // The plan is what decides - over the cap, or one chunk small enough that
        // folding it pays for itself - and an empty plan must not start the pass
        // that rewrites the mirror.
        let Ok(candidates) = self.plaid_fold_candidates(&table, index) else {
            return Ok(());
        };
        if candidates.plan.is_empty() {
            return Ok(());
        }
        self.optimize_index_chunks().await
    }

    /// The `DumpIndex` payload of an explicit dump
    /// (`DumpMemIndexTxnStore::ToWalEntry`): one command per segment with the
    /// chunks it seals.
    ///
    /// The reference writes the chunk records inside the dump transaction, so
    /// the frame's commit ts is the value they carry. The port mirrors the
    /// chunk layer, so the caller publishes this index just before the commit
    /// and the command names the records that publish wrote; replay rewrites
    /// exactly those with this transaction's ts. A segment with no chunk files
    /// to publish has nothing to name either, so it contributes nothing.
    ///
    /// Nothing is deprecated: the dump re-publishes the chunks a checkpoint
    /// already mirrored instead of replacing them, and a `deprecate_ids` entry
    /// would leave a `drop|idx_chunk` marker the reference never has.
    fn dump_index_commands_for(&self, table: &str, index: &str) -> Result<Vec<storage::WalCmd>> {
        let table = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table)? else {
            return Ok(Vec::new());
        };
        let index_id = self.index_position(&table, index)?;
        let db_id = self.database_id_of(&table).to_string();
        let table_id = meta.id.to_string();
        let (db_name, table_name) = split_table_name(&table);
        let table_key = self.table_key(&table);
        let mut out = Vec::new();
        for (segment, chunks) in catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id,
            &table_id,
            &index_id.to_string(),
        )? {
            if chunks.is_empty() {
                continue;
            }
            let chunk_infos: Vec<storage::wal_entry::WalChunkIndexInfo> = chunks
                .iter()
                .map(|(chunk_id, info)| storage::wal_entry::WalChunkIndexInfo {
                    chunk_id: *chunk_id as u32,
                    base_name: info.base_name.clone(),
                    base_row_id: storage::wal_entry::WalRowId::from_u64(info.base_row_id),
                    row_count: info.row_count as u32,
                    term_count: info.term_count as u32,
                    index_size: info.index_size as u32,
                    deprecate_ts: u64::MAX,
                })
                .collect();
            out.push(storage::WalCmd::DumpIndex {
                db_name: db_name.clone(),
                db_id: db_id.clone(),
                table_name: table_name.clone(),
                table_id: table_id.clone(),
                index_name: index.to_string(),
                index_id: index_id.to_string(),
                segment_id: segment,
                chunk_infos,
                deprecate_ids: Vec::new(),
                table_key: table_key.clone(),
            });
        }
        Ok(out)
    }

    /// Index construction is best effort after Import append. Write a
    /// separate dump frame naming only chunks that were actually published.
    pub(crate) async fn log_imported_index_chunks(
        &self,
        table: &str,
        segments: &[u32],
    ) -> Result<()> {
        let mut indexes = self.storage.catalog.indexes_of_table(table)?;
        indexes.sort_by_key(|im| im.id);
        let catalog_key = self.table_catalog_key(table)?;
        let mut commands = Vec::new();
        for index in indexes {
            for mut cmd in self.dump_index_commands_for(table, &index.name)? {
                match &mut cmd {
                    storage::WalCmd::DumpIndex {
                        segment_id,
                        table_key,
                        ..
                    } if segments.contains(segment_id) => {
                        table_key.clone_from(&catalog_key);
                        commands.push(cmd);
                    }
                    _ => {}
                }
            }
        }
        if !commands.is_empty() {
            let mut txn = self.txn.begin();
            txn.set_typed_commands(commands);
            self.txn.commit(txn).await?;
        }
        Ok(())
    }

    /// Applies one `DumpMemIndex`: seals the target index's memory tail.
    pub async fn dump_index(&self, table: &str, index: &str) -> Result<()> {
        let version = self.dump_version(table, index)?;
        if is_secondary_kind(&version.index.index_type) {
            // `seal_index_tail` seals without re-taking `flush_lock`: the dump
            // transaction already holds it, and `seal_secondary_index` (the
            // locking form) would self-deadlock from here.
            return self
                .seal_index_tail(table, &version.index, None, None, false)
                .await;
        }
        Err(Error::Invalid(format!(
            "DumpMemIndex is not supported for index type '{}'",
            version.index.index_type
        )))
    }

    /// `PopulateIndex(…, DumpIndexCause::kImport)` for **every** index of the
    /// table, one segment at a time, inside the import transaction
    /// (`new_txn_data_impl.cpp:368-386`).
    ///
    /// The reference calls it at the end of `NewTxn::Import`, after the rows are
    /// in the segment's blocks and before the transaction commits, so a `COPY`
    /// leaves each index with a chunk that covers exactly the segment it wrote -
    /// with the import's own commit ts, and **one** chunk per index per segment
    /// (`PopulateFtIndexInner` dumps once per `mem_index_capacity` rows, the
    /// others once per segment). Nothing here waits for a dump transaction, a
    /// quota breach or a capacity trigger: those are the *append* path's
    /// triggers, and firing them mid-import splits an index's chunks at
    /// whatever batch boundary the writer happened to reach.
    ///
    /// `ts` is the import's commit ts, which is the value every chunk record
    /// this writes carries (the reference records them inside the transaction).
    ///
    /// The caller holds the table's bottom gate, so no append can publish a row
    /// behind this. Failures are swallowed per index: the rows are already
    /// committed and readable, and a missing chunk only costs the query its
    /// index (it falls back to the exact scan).
    pub(crate) async fn populate_import_indexes(&self, table: &str, segments: &[u32], ts: u64) {
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return;
        };
        let Ok(indexes) = self.storage.catalog.indexes_of_table(&qualified) else {
            return;
        };
        if indexes.is_empty() || segments.is_empty() {
            return;
        }
        // No `flush_lock`: the caller holds the table's bottom gate and the
        // import has not published yet, so no dump/checkpoint can be running
        // against these indexes (both of those take the gate for the write).
        // One seal per index, not one per (index, segment): the sealers walk
        // the table's segments themselves (`write_hnsw_chunk` and
        // `write_ivf_index` write one chunk per segment, `seal_text_index`
        // writes the tail it holds), so looping over segments sealed the same
        // tail again for every one of them and produced two chunks starting at
        // the same row.
        // Every record the fillers below write carries the import's ts: they
        // run inside its transaction, before `current_ts()` moves
        // (`AddChunkIndexID1` under `kStarted` stores what the commit resolves).
        crate::engine::with_chunk_ts(ts, async {
            for im in &indexes {
                // The chunk ids the index already listed: only the ones this import
                // writes get its ts. Each import is its own `AddChunkIndexID1`, so
                // the records of the earlier ones keep the ts of the transaction
                // that wrote them; stamping the whole family made every chunk of
                // the table claim the newest import's ts.
                let before: std::collections::HashSet<(u32, u64)> =
                    catalog::layout::read_index_chunks(
                        self.storage.catalog.store().as_ref(),
                        &self.database_id_of(&qualified).to_string(),
                        &meta.id.to_string(),
                        &im.id.to_string(),
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .flat_map(|(segment, chunks)| {
                        chunks.into_iter().map(move |(id, _)| (segment, id))
                    })
                    .collect();
                if let Err(error) = self.populate_one_index(&qualified, im, segments, ts).await {
                    common::log_warn!("COPY index {} on {qualified}: {error}", im.name);
                    continue;
                }
                // `AddChunkIndexID1` inside the transaction names the chunks the
                // seal above wrote, stamped with the import's own commit ts (the
                // reference records them under `kStarted` and resolves the value at
                // commit). This is the same publish the explicit dump performs, so
                // an index needs no second dump to become readable.
                if let Err(error) = self
                    .publish_index_chunks(&qualified, meta.id, (im.name.as_str(), ts))
                    .await
                {
                    common::log_warn!("COPY index {} on {qualified}: {error}", im.name);
                    continue;
                }
                let _ = self.stamp_chunk_ts_of(&qualified, &im.name, ts, |segment, id, _| {
                    !before.contains(&(segment, id))
                });
            }
        })
        .await;
        // The chunk files are on disk; the readers map them on the next query.
        self.reload_vector_indexes_for(&qualified);
    }

    /// One index of [`Self::populate_import_indexes`].
    ///
    /// It is the seal a `DumpMemIndex` performs, not a rebuild from the blocks:
    /// the staging loop already fed every index's memory form (`insert_secondary_keys`,
    /// `update_text_indexes_batch`, `note_hnsw_insert`, `update_sparse_indexes`,
    /// `note_ivf_insert`), which is exactly the state the reference's
    /// `MemIndex` is in when `PopulateIndex` runs. Rebuilding here fed the
    /// same rows a second time - a doubled HNSW graph (7059584 bytes where the
    /// reference writes 3527104) and a second secondary chunk.
    async fn populate_one_index(
        &self,
        table: &str,
        im: &IndexMeta,
        segments: &[u32],
        ts: u64,
    ) -> Result<()> {
        self.seal_index_tail(table, im, Some(segments), Some(ts), false)
            .await
    }

    /// Seals one index's memory tail into its spill/chunk files, in the form
    /// its kind dumps it: a secondary tail becomes `seg_{s}_tail{n}.idx`, a
    /// full-text tail `ft_{first_row:016x}.*`, a BMP tail its `.bmp` chunk, an
    /// HNSW memory graph a `chunk_{id}.idx`, and IVF rewrites its per-segment
    /// `chunk_0.idx`.
    ///
    /// A multi-vector tail writes **no file**: its chunk is the list of row ids
    /// it published, and the vectors stay in the column's blocks.
    ///
    /// The dump transaction calls this before `publish_index_chunks`, so the
    /// chunks it publishes are the ones this statement sealed and carry its
    /// commit ts.
    pub(crate) async fn seal_index_tail(
        &self,
        table: &str,
        meta: &IndexMeta,
        import_segments: Option<&[u32]>,
        chunk_ts: Option<u64>,
        refresh_multivector_cache: bool,
    ) -> Result<()> {
        let table = self.qualified_table(table);
        if is_secondary_kind(&meta.index_type) {
            if let Some(segments) = import_segments {
                // `PopulateSecondaryIndexInner` is handed one `SegmentMeta` and
                // builds only that segment's blocks (`new_txn_data_impl.cpp:376`),
                // so an import chunks exactly the segments it wrote. Keeping this
                // in the common seal entry makes Secondary follow the same
                // dispatch path as every other index family.
                let ts = chunk_ts.ok_or_else(|| {
                    Error::Invalid("Secondary import sealing requires a chunk timestamp".into())
                })?;
                let index_id = meta.id;
                for &segment in segments {
                    let table = table.clone();
                    let column = meta.column.clone();
                    self.flush_leaf(move |engine| {
                        engine.build_index_of_segment_at(
                            &table,
                            &column,
                            index_id,
                            Some(segment),
                            Some(ts),
                        )
                    })
                    .await?;
                }
                crate::engine::reclaim::trim_allocator_async().await;
                self.sync_unsealed_mark(&table, meta);
                return Ok(());
            }
            // The dump transaction already holds `flush_lock`, so this takes the
            // body directly instead of re-locking.
            let table = table.clone();
            let id = meta.id;
            let _ = self
                .flush_leaf(move |engine| engine.seal_secondary_tail_blocking(&table, id))
                .await;
        } else if meta.index_type.eq_ignore_ascii_case("FULLTEXT") {
            self.seal_text_index_at(&table, meta.id, chunk_ts).await?;
        } else if meta.index_type.eq_ignore_ascii_case("BMP")
            || meta.index_type.eq_ignore_ascii_case("SPARSE")
        {
            self.seal_sparse_index(&table, meta.id).await;
        } else if meta.index_type.eq_ignore_ascii_case("HNSW") {
            // The rewrites say which segments reached a chunk; the graphs of the
            // rest must stay, or the rows only they hold are lost.
            if let Ok((_, rewrites)) = self.write_hnsw_chunk(&table, &meta.name, true, false).await
            {
                let done: std::collections::HashSet<u32> =
                    rewrites.iter().map(|r| r.segment).collect();
                if !done.is_empty() {
                    self.release_hnsw_memory(&table, meta.id, Some(&done));
                }
            }
        } else if meta.index_type.eq_ignore_ascii_case("IVF") {
            // A `DumpIndex` seals the segment's memory tail, not a fresh
            // whole-segment snapshot (`DumpMemIndex` -> `DumpSegmentMemIndex`).
            if let Err(error) = self.write_ivf_tail(&table, &meta.name).await {
                common::log_error!("IVF dump: {table}.{}: {error}", meta.name);
            }
        } else if meta.index_type.eq_ignore_ascii_case("PLAID") {
            // `DumpSegmentMemIndex`'s `kPLAID` case: the chunk is the index
            // (`PlaidIndexInMem::Dump`), written from the rows in one new chunk
            // under the id the dump transaction's `GetAndSetNextChunkID` handed
            // out. The checkpoint writes blocks only, so this is the one place
            // the chunk appears - and the only writer, as in the reference: a
            // load used to append here too, which left a chunk nothing had
            // recorded.
            //
            // No raw-token file beside it, and none for any other multi-vector
            // kind either: the chunk *is* the index, and an uncoded column is
            // scored from its blocks.
            let chunks_before = self.catalog_index_files(&table, meta.id).len();
            if let Some(ts) = chunk_ts {
                crate::engine::with_chunk_ts(ts, self.write_plaid_index(&table, &meta.name))
                    .await?;
            } else {
                self.write_plaid_index(&table, &meta.name).await?;
            }
            if refresh_multivector_cache
                && self.catalog_index_files(&table, meta.id).len() != chunks_before
            {
                self.invalidate_multivector_index(&table, meta.id);
                let Some(dims) = self
                    .table_schema(&table)
                    .ok()
                    .and_then(|schema| schema.iter().position(|c| c == &meta.column))
                    .and_then(|i| self.column_types(&table).ok()?.get(i).cloned())
                    .and_then(|ty| crate::type_dim(&ty))
                else {
                    return Err(Error::Invalid(format!(
                        "PLAID index '{}' has an undecodable column",
                        meta.name
                    )));
                };
                Box::pin(self.multivector_index_by_id(&table, &meta.column, meta.id, dims)).await?;
            }
        } else if meta.index_type.eq_ignore_ascii_case("SMVE")
            || meta.index_type.eq_ignore_ascii_case("EMVB")
            || meta.index_type.eq_ignore_ascii_case("MULTIVECTOR")
        {
            self.seal_multivector_index(&table, meta.id).await;
        }
        // Every arm above builds a segment-sized transient (posting batches, a
        // graph, a codeword table). Hand it back on the thread that built it;
        // the periodic trigger only fires every checkpoint interval, so without
        // this the peak of a dump stays resident until then (and on macOS,
        // forever).
        storage::trim_allocator();
        // Re-derive the index's unsealed mark from the index itself rather than
        // tracking which arm released what: this is the one place every dump
        // passes through, and it already holds the locks the probe needs. A mark
        // left non-zero after a successful dump would keep the table in the
        // reclaim candidate set for ever; one zeroed while rows remain would
        // strand those rows in memory, which is worse. Asking the index makes
        // both impossible.
        self.sync_unsealed_mark(&table, meta);
        Ok(())
    }

    fn seal_secondary_tail_blocking(&self, table: &str, index_id: u64) -> Result<()> {
        self.seal_secondary_indexes_of(table, index_id);
        Ok(())
    }

    /// Sets one index's unsealed mark to what the index actually holds, and
    /// returns what the probe saw.
    ///
    /// Called from the dump path only (after a seal), where the index's own
    /// locks are already part of the operation; the per-tick candidate scan
    /// never calls this. `dump_table` calls it once per index as well, because
    /// `dump_index_transaction` skips its seal when the tail is already empty -
    /// and that skip is the case where the mark most needs clearing.
    ///
    /// The return value is what lets a caller tell "this index really is empty
    /// now" (`Empty`) from "the probe could not look" (`Unknown`). A caller
    /// that treats the two alike would stop retrying a tail a query was merely
    /// holding.
    pub(crate) fn sync_unsealed_mark(&self, table: &str, meta: &IndexMeta) -> TailState {
        let holds = self.index_has_memory_tail(table, meta);
        let key = self.table_key(table);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
            match holds {
                TailState::HasRows => {
                    // Keep it non-zero without claiming a row count we do not
                    // have: the mark is a "has data" flag to the candidate scan.
                    if entry
                        .unsealed_marks
                        .get(&meta.id)
                        .map(|m| m.load(std::sync::atomic::Ordering::Relaxed))
                        .unwrap_or(0)
                        == 0
                    {
                        entry.bump_unsealed(meta.id, 1);
                    }
                }
                TailState::Empty => entry.clear_unsealed(meta.id),
                // The probe could not look (a query holds the graph or the
                // text tail). Clearing here would drop an index-only table out
                // of the candidate set until its next write, so the mark keeps
                // its previous value and the next round asks again.
                TailState::Unknown => {}
            }
        }
        holds
    }

    /// Drops one multi-vector index's cached instance so the next query
    /// rebuilds or reloads it from the chunks the dump just wrote.
    /// [`Self::invalidate_multivector_index`] by index name, for a test that
    /// drives the same window a dump leaves.
    #[cfg(debug_assertions)]
    pub fn invalidate_multivector_index_for_test(&self, table: &str, index: &str) {
        let id = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()
            .and_then(|indexes| indexes.into_iter().find(|im| im.name == index))
            .map(|im| im.id);
        if let Some(id) = id {
            self.invalidate_multivector_index(table, id);
        }
    }

    fn invalidate_multivector_index(&self, table: &str, index_id: u64) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        if let Some(entry) = tables.get_mut(&key) {
            entry.mv.remove(&index_id);
        }
    }

    /// Releases the memory graphs an index's dump just sealed.
    ///
    /// Keyed by index id, so two HNSW indexes on one column own two graphs and
    /// the first dump cannot starve the second (`MemIndex` identity is
    /// `(index_id, segment)` in the reference).
    ///
    /// `sealed` names the segments that reached a chunk file; `None` means the
    /// caller rewrote every segment (`PopulateIndex(…, kCompact)` rebuilds the
    /// graph before its dump). Clearing the whole index regardless was wrong: a
    /// segment `write_hnsw_chunk` skipped - its graph was locked by a reader, or
    /// its recorded chunk already looked like it covered the segment - kept its
    /// rows nowhere else once this cleared it.
    pub(crate) fn release_hnsw_memory(
        &self,
        table: &str,
        index_id: u64,
        sealed: Option<&std::collections::HashSet<u32>>,
    ) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        if let Some(e) = tables.get_mut(&key) {
            // Which segments this index held **before** the retain below drops
            // the ones that reached a chunk. The charge is per index, so it may
            // only go to zero once every segment that had rows is in a chunk -
            // and after the retain the sealed ones are gone, so asking then
            // would always answer "none left" and zero the charge while an
            // unsealed graph still holds rows.
            let held: Vec<u32> = e
                .hnsw_mem
                .keys()
                .filter(|(id, _)| *id == index_id)
                .map(|(_, seg)| *seg)
                .collect();
            let all_sealed = sealed.is_some_and(|done| held.iter().all(|seg| done.contains(seg)));
            e.hnsw_mem.retain(|(id, seg), _| {
                *id != index_id || sealed.is_some_and(|done| !done.contains(seg))
            });
            // `sealed == None` means the caller rewrote every segment, so the
            // whole index is covered by construction.
            if all_sealed || sealed.is_none() {
                e.index_pending_bytes.insert(index_id, 0);
            }
            e.hnsw_topup = true;
        }
    }
    /// (`ft_{first_row:016x}.{dic,pos,len,row}`).
    ///
    /// The write runs with the column's lock released
    /// ([`crate::engine::state::seal_text_index_gated`]): a dump must not make
    /// every query on the column wait for the segment's fsync. The caller holds
    /// `flush_lock`, which serialises dumps and checkpoints but is never taken
    /// on the query path.
    ///
    /// An import seals inside its own transaction, before it has been applied,
    /// so its chunks must carry the import's commit ts rather than
    /// `current_ts()` (`PopulateIndex` -> `AddNewChunkIndex1` under
    /// `kStarted`). The append path passes `None`.
    pub(crate) async fn seal_text_index_at(
        &self,
        table: &str,
        index_id: u64,
        ts: Option<u64>,
    ) -> Result<()> {
        let key = self.table_key(table);
        let shared = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|entry| entry.text.get(&index_id).cloned());
        if let Some(shared) = shared {
            // Files and record together, or a build in between sees the chunks
            // without the record and writes over them (`with_text_dir_gate`).
            Self::with_text_dir_gate(&shared, async {
                crate::engine::state::seal_text_index_gated(&shared).await?;
                self.record_sealed_text_chunks_of_at(table, index_id, ts)
                    .await;
                Ok::<(), Error>(())
            })
            .await?;
        }
        Ok(())
    }

    /// Seals every full-text index of `table` that has reached
    /// `mem_index_capacity` rows.
    ///
    /// This is the reference's in-loop dump: `PopulateFtIndexInner` inserts one
    /// block at a time and, after each, checks
    /// `memory_indexer->GetRowCount() >= mem_index_capacity`, dumps, and starts
    /// a new memory indexer (`new_txn_index_impl.cpp:1400-1425`). An import
    /// therefore leaves one chunk per full capacity worth of rows, and the
    /// chunk boundaries depend only on the row count. Sealing a single time
    /// once the statement ended produced one merged chunk instead, so the same
    /// file laid out differently from the reference's.
    ///
    /// Called from the import's staging loop; `capacity == 0` (the option
    /// turns the trigger off) leaves the whole tail for the end-of-import seal.
    pub(crate) async fn seal_text_over_capacity(&self, table: &str) {
        let capacity = self.memindex_capacity();
        if capacity == 0 {
            return;
        }
        let key = self.table_key(table);
        let full: Vec<(u64, SharedTextIndex)> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| {
                entry
                    .text
                    .iter()
                    .map(|(id, shared)| (*id, shared.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (index_id, shared) in full {
            let reached = {
                let index = shared.read().await;
                index.should_seal(capacity)
            };
            if !reached {
                continue;
            }
            let _ = self.seal_text_index_at(table, index_id, None).await;
        }
    }

    /// Runs `publish` with the index directory's write gate held
    /// ([`crate::engine::text_index::dir_gate`]).
    ///
    /// For the paths that publish a chunk's **files and its catalog record** as
    /// one step. A seal is only reachable through its record
    /// (`Engine::record_sealed_text_chunks`), so a build that loaded the chunk
    /// list between the two would not see the chunk, re-index those rows from the
    /// blocks and write the same `ft_{base_row_id}` name - narrower, if the block
    /// boundary falls earlier, which is a lost chunk after the next reopen.
    ///
    /// The gate is cloned out of the instance before it is taken, so no index
    /// lock is held while waiting, and this must not be called while holding
    /// `tables`, the catalog or an index lock: `gate -> {index, tables,
    /// catalog}` is the only nesting the text index introduces.
    pub(crate) async fn with_text_dir_gate<R, F>(shared: &SharedTextIndex, publish: F) -> R
    where
        F: std::future::Future<Output = R> + Send,
        R: Send,
    {
        let (gate, dir) = {
            let index = shared.read().await;
            (index.gate.clone(), index.dir.clone())
        };
        // The gate is `tokio::sync::Mutex`: the publish awaits for its whole
        // span, so the guard has to be one that may cross an await. Taken
        // through `lock_or_report` so a stall names this site as the holder -
        // a bare `lock()` left the watchdog reporting `holder=None`, which
        // says nothing about who kept a build waiting.
        let _serial = crate::engine::statements::lock_or_report(
            &gate,
            &format!("text dir gate {dir} (seal/publish)"),
        )
        .await;
        publish.await
    }

    /// [`Self::with_text_dir_gate`] that **skips** instead of waiting when the
    /// gate is already held, for a caller whose work is optional.
    ///
    /// The append path's capacity seal is exactly that caller: its chunk is a
    /// convenience (the next dump writes the same rows from the same tail), so
    /// queueing it behind a full-column rebuild or an optimize merge turns an
    /// ordinary `INSERT` into a statement-long wait for something it does not
    /// need. The guard is returned so the caller holds the gate for its own
    /// publish; `None` means "somebody else is writing this directory, skip".
    ///
    /// Same nesting rule as [`Self::with_text_dir_gate`]:
    /// `gate -> {index, tables, catalog}`, never the reverse.
    pub(crate) async fn try_text_dir_gate(
        shared: &SharedTextIndex,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let gate = {
            let index = shared.read().await;
            index.gate.clone()
        };
        gate.try_lock_owned().ok()
    }

    /// Writes the catalog record for every chunk `column` sealed and has not
    /// recorded yet (`NewCatalog::AddNewChunkIndex1`).
    ///
    /// The record is the reader's whole input: `TextIndex::load_sealed_scoped`
    /// walks the catalog and never lists a directory, like the reference's
    /// `ColumnIndexReader::Open`. A seal runs on write paths that hold no
    /// catalog handle, so `TextIndex::complete_seal` queues the chunk and this
    /// turns it into a record. The chunk id is the one the catalog says comes
    /// next (`SegmentIndexMeta::GetAndSetNextChunkID`), never a count of files.
    pub(crate) async fn record_sealed_text_chunks(&self, table: &str, column: &str) {
        // No explicit ts: `record_sealed_text_chunks_of_at` falls back to
        // `chunk_commit_ts`, which honours an enclosing `with_chunk_ts`.
        self.record_sealed_text_chunks_at(table, column, None).await;
    }

    /// [`Self::record_sealed_text_chunks`] with an explicit chunk ts.
    ///
    /// An import records its chunks **inside** the transaction
    /// (`NewTxn::Import` -> `PopulateIndex`), so they carry its commit ts -
    /// which is not yet `current_ts()` at that moment (the transaction has not
    /// been applied). The append path passes `None` and takes `current_ts`.
    pub(crate) async fn record_sealed_text_chunks_at(
        &self,
        table: &str,
        column: &str,
        ts: Option<u64>,
    ) {
        for index_id in self.fulltext_index_ids(table, column) {
            self.record_sealed_text_chunks_of_at(table, index_id, ts)
                .await;
        }
    }

    /// Every full-text index id on `column`.
    fn fulltext_index_ids(&self, table: &str, column: &str) -> Vec<u64> {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .filter(|im| im.column == column && im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            .map(|im| im.id)
            .filter(|id| *id > 0)
            .collect()
    }

    /// [`Self::record_sealed_text_chunks`] for one specific index.
    /// [`Self::record_sealed_text_chunks_at`] for one index, with an explicit
    /// chunk ts (`None` takes `current_ts`).
    pub(crate) async fn record_sealed_text_chunks_of_at(
        &self,
        table: &str,
        index_id: u64,
        ts: Option<u64>,
    ) {
        let key = self.table_key(table);
        let shared = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|entry| entry.text.get(&index_id).cloned());
        let Some(shared) = shared else {
            return;
        };
        let sealed: Vec<crate::engine::text_index::SealedChunk> = {
            let mut index = shared.write().await;
            std::mem::take(&mut index.unrecorded)
        };
        if sealed.is_empty() {
            return;
        }
        let qualified = self.qualified_table(table);
        let Ok(Some(table_meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return;
        };
        let set = catalog::layout::SegmentSet {
            db_id: self.database_id_of(&qualified).to_string(),
            table_id: table_meta.id.to_string(),
            segments: Vec::new(),
        };
        // A chunk name **is** its identity (`ft_{base_row_id}`), so one name can
        // only ever have one record. The same file is sealed under a name more
        // than once - a build that re-indexed rows past the recorded chunks seals
        // the range a concurrent writer seals a moment later, a retried seal
        // rewrites its own - and a second record makes `load_sealed_scoped` map
        // one file twice. The documents are then counted twice, and `total_docs`
        // (the number the cache's reuse guard compares against `live_rows`) stops
        // being the number of rows the index can answer for: a cache that is
        // short one document passes the guard and `MATCH` answers short for good,
        // with nothing on disk looking wrong. `republish_text_chunks` already
        // resolves a name to its existing id for the same reason.
        let recorded: std::collections::HashSet<String> = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &set.db_id,
            &set.table_id,
            &index_id.to_string(),
        )
        .unwrap_or_default()
        .into_iter()
        .flat_map(|(_, chunks)| chunks)
        .filter(|(_, info)| !info.base_name.is_empty())
        .map(|(_, info)| info.base_name)
        .collect();
        // The `TextIndex` *is* this index's `MemIndex` (the registry is keyed
        // by index id), so its queue holds exactly the chunks it sealed - no
        // second index's records are written, and no files are copied into
        // another directory.
        for chunk in &sealed {
            if recorded.contains(&chunk.base_name) {
                continue;
            }
            // Take the id **and** raise the counter in one batch: reading it
            // here and appending below let two recorders of one index read the
            // same value and publish two chunks under one id
            // (`append_index_chunk` overwrites, it does not reject).
            let Ok(chunk_id) = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id,
                chunk.segment,
            ) else {
                continue;
            };
            let record = catalog::layout::IndexChunk {
                chunk_id,
                base_name: chunk.base_name.clone(),
                base_row_id: chunk.base_row_id,
                row_count: chunk.row_count,
                term_count: self.text_chunk_term_count(
                    &qualified,
                    table_meta.id,
                    index_id,
                    chunk.segment,
                    &chunk.base_name,
                ),
                index_size: 0,
                commit_ts: ts.unwrap_or_else(|| chunk_commit_ts(self)),
            };
            let index = catalog::layout::IndexSegment {
                index_id,
                segment_id: chunk.segment,
                chunks: vec![record.clone()],
            };
            let _ = self
                .storage
                .catalog
                .append_index_chunk(&set, &index, &record);
        }
    }

    /// The `.len` file's token total, which `ChunkIndexMetaInfo::term_count_`
    /// records (`MemoryIndexer::GetDocTermCount`).
    fn text_chunk_term_count(
        &self,
        qualified: &str,
        table_id: u64,
        index_id: u64,
        segment: u32,
        base_name: &str,
    ) -> u64 {
        let dir = self
            .blocks_root()
            .join(storage::definition::format::segment_index_dir(
                self.database_id_of(qualified),
                table_id,
                index_id,
                segment,
            ));
        let len_file = storage::invertedindex::format::fulltext_chunk_file(
            &dir.to_string_lossy(),
            base_name,
            storage::invertedindex::format::FULLTEXT_LENGTH_SUFFIX,
        );
        match storage::chunk_store::chunk_store().read(std::path::Path::new(&len_file)) {
            Ok(bytes) if bytes.len() % 4 == 0 => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as u64)
                .sum(),
            _ => 0,
        }
    }

    /// Every chunk file the catalog lists for `table`'s index `index_id`, in
    /// chunk order: `(segment, chunk_id, path)`.
    ///
    /// The read side of the reference's `GetChunkIDs1`: a reader maps exactly
    /// the chunks the catalog names, so a file that is on disk but not recorded
    /// (a merge's superseded source, a leftover from a crash) is never opened.
    pub(crate) fn catalog_index_files(
        &self,
        table: &str,
        index_id: u64,
    ) -> Vec<(u32, u64, std::path::PathBuf)> {
        let qualified = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&qualified) else {
            return Vec::new();
        };
        self.catalog_index_files_at(self.database_id_of(&qualified), meta.id, index_id)
            .unwrap_or_default()
    }

    pub(crate) fn try_catalog_index_files(
        &self,
        table: &str,
        index_id: u64,
    ) -> Result<Vec<(u32, u64, std::path::PathBuf)>> {
        #[cfg(test)]
        if FAIL_SECONDARY_ENUMERATION.with(|flag| flag.replace(false)) {
            return Err(Error::Storage(
                "injected secondary catalog enumeration failure".into(),
            ));
        }
        let qualified = self.qualified_table(table);
        #[cfg(test)]
        if FAIL_SECONDARY_IDENTITY.with(|flag| flag.replace(false)) {
            return Err(Error::Storage(
                "injected secondary identity resolution failure".into(),
            ));
        }
        // Certification must use the catalog's authoritative namespace, never
        // the best-effort list-position/default-id fallback used elsewhere.
        let (db_id, table_id, _) = self
            .storage
            .catalog
            .table_record_cached(&qualified)?
            .ok_or_else(|| Error::NotFound(format!("table identity {qualified}")))?;
        self.catalog_index_files_at(db_id, table_id, index_id)
    }

    fn catalog_index_files_at(
        &self,
        db_id: u64,
        table_id: u64,
        index_id: u64,
    ) -> Result<Vec<(u32, u64, std::path::PathBuf)>> {
        let layers = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &table_id.to_string(),
            &index_id.to_string(),
        )?;
        let root = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{table_id}/idx_{index_id}"));
        let mut out = Vec::new();
        for (segment, chunks) in layers {
            for (chunk_id, info) in chunks {
                let path = if info.base_name.is_empty() {
                    root.join(format!("seg_{segment}/chunk_{chunk_id}.idx"))
                } else {
                    root.join(format!(
                        "seg_{segment}/{}{}",
                        info.base_name,
                        storage::invertedindex::format::FULLTEXT_DICT_SUFFIX
                    ))
                };
                out.push((segment, chunk_id, path));
            }
        }
        Ok(out)
    }

    /// `idx_{index_id}/seg_{segment}` under the table's data root.
    pub(crate) fn index_segment_dir(
        &self,
        table: &str,
        index_id: u64,
        segment: u32,
    ) -> std::path::PathBuf {
        let qualified = self.qualified_table(table);
        let Some(meta) = self
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .ok()
            .flatten()
        else {
            return std::path::PathBuf::new();
        };
        self.blocks_root()
            .join(storage::definition::format::segment_index_dir(
                self.database_id_of(&qualified),
                meta.id,
                index_id,
                segment,
            ))
    }

    /// Records one chunk a writer just put on disk (`AddNewChunkIndex1`).
    ///
    /// The record is the reader's whole input: `live_chunk_files` and
    /// `load_sealed` walk the catalog's chunk list and never list a directory.
    /// A driver that writes a chunk itself (PLAID/IVF/index dumps) therefore has
    /// to publish its record in the same step, under the id
    /// [`catalog::Catalog::take_next_chunk_id`] handed out.
    pub(crate) fn record_chunk(
        &self,
        set: &catalog::layout::SegmentSet,
        chunk: RecordedChunk,
    ) -> Result<()> {
        let RecordedChunk {
            index_id,
            chunk_id,
            segment,
            base_row_id,
            row_count,
            index_size,
        } = chunk;
        let record = catalog::layout::IndexChunk {
            chunk_id,
            base_name: String::new(),
            base_row_id,
            row_count,
            term_count: 0,
            index_size,
            commit_ts: chunk_commit_ts(self),
        };
        let index = catalog::layout::IndexSegment {
            index_id,
            segment_id: segment,
            chunks: vec![record.clone()],
        };
        self.storage
            .catalog
            .append_index_chunk(set, &index, &record)?;
        Ok(())
    }

    /// Seals every spill-backed secondary tail.
    ///
    /// Sealing writes chunk files, renames them into place and drops the tail
    /// they came from, operations a concurrent dump, capacity-triggered seal or
    /// merge would race on, so every path that seals takes `flush_lock`
    /// **exclusively** - the same one the checkpoint and the dump transaction
    /// hold. A read lock would let two seals run together and pick the same
    /// chunk path for one segment.
    /// The sealing body for **one** catalog record, for a caller that already
    /// holds `flush_lock`.
    pub(crate) fn seal_secondary_indexes_of(&self, table: &str, index_id: u64) {
        self.seal_secondary_indexes_filtered_of(Some((table, index_id)));
    }

    /// The sealing body, for a caller that already holds `flush_lock`: the dump
    /// transaction seals under it and then publishes the chunks, so it must not
    /// take the (non-reentrant) lock again.
    pub(crate) fn seal_secondary_indexes_filtered_of(&self, only: Option<(&str, u64)>) {
        // `only` names one **index record** (the dump transaction's target).
        // Without it every record the catalog lists is sealed, one at a time:
        // two indexes on one column hold two tails (`MemIndex` is keyed by
        // `index_id`), so a per-column loop would seal the first and leave the
        // second with nothing to write.
        let (catalog_indexes, wanted): (Vec<catalog::IndexMeta>, Vec<(String, u64)>) = match only {
            Some((table, index_id)) => {
                let Ok(list) = self.storage.catalog.indexes_of_table(table) else {
                    return;
                };
                let wanted = list
                    .iter()
                    .filter(|im| im.id == index_id)
                    .map(|im| (self.table_key(&im.table), im.id))
                    .collect();
                (list, wanted)
            }
            None => {
                let backed: Vec<(String, Vec<u64>)> = {
                    let tables = self.tables.lock().unwrap();
                    tables
                        .iter()
                        .filter(|(_, e)| !e.secondary.indexes.is_empty())
                        .map(|(t, e)| (t.clone(), e.secondary.indexes.keys().copied().collect()))
                        .collect()
                };
                let mut list = Vec::new();
                let mut wanted = Vec::new();
                for (t, ids) in backed {
                    let Ok(t_indexes) = self.storage.catalog.indexes_of_table(&t) else {
                        continue;
                    };
                    for im in &t_indexes {
                        if is_secondary_kind(&im.index_type) && ids.contains(&im.id) {
                            wanted.push((self.table_key(&im.table), im.id));
                        }
                    }
                    list.extend(t_indexes);
                }
                (list, wanted)
            }
        };
        for (tkey, index_id) in wanted {
            // By table **and** id: an index id is unique within its table, not
            // across the catalog, so two tables that both hold index 1 must not
            // resolve to the same record - the seal would then write one
            // table's chunks under the other's directory.
            let Some(im) = catalog_indexes
                .iter()
                .find(|im| im.id == index_id && self.table_key(&im.table) == tkey)
            else {
                continue;
            };
            // The key type is what the writer recorded beside the tail
            // (`declared_types`), and a functional index records the function's
            // return type there (`IndexSecondaryFunctional::GetFuncReturnType`):
            // `sqrt(c1)` stores doubles while `c1` is an integer. Sealing with
            // the catalog's base-column type decoded such keys at the wrong
            // width and emptied the range as soon as `DUMP INDEX` retired the
            // memory tail. Read it under the lock that guards the tail; the
            // schema lookup is only for a tail written before the map existed.
            let declared = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(&tkey)
                    .and_then(|e| e.secondary.declared_types.get(&index_id).cloned())
            };
            let ty = match declared {
                Some(ty) => ty.trim().to_ascii_uppercase(),
                None => {
                    let Ok(schema) = self.table_schema(&im.table) else {
                        continue;
                    };
                    let Ok(types) = self.column_types(&im.table) else {
                        continue;
                    };
                    match schema.iter().position(|c| c == &im.column) {
                        Some(ci) => types
                            .get(ci)
                            .map(|t| t.trim().to_ascii_uppercase())
                            .unwrap_or_default(),
                        None => continue,
                    }
                }
            };
            let low_card = self.secondary_low_cardinality(&im.table, im.id, &ty);
            let tail_kind = secondary_key_kind(&ty);
            // Frozen tails an earlier attempt could not finish come first: a
            // failed segment keeps its tail in `sealing` (readable, but not
            // reclaimable), and only this loop can ever retry it - the live
            // tail below is new rows, not those. Retiring them here is what
            // makes the retry terminate.
            // `seal` empties the tail, and the chunk below only becomes visible
            // after it is written; the frozen entries stay in `sealing`, where
            // readers merge them, so the window in between loses no row.
            let pending = {
                let mut tables = self.tables.lock().unwrap();
                let Some(entry) = tables.get_mut(&tkey) else {
                    continue;
                };
                let Some(index) = entry.secondary.indexes.get(&index_id) else {
                    continue;
                };
                let frozen = index.seal().into_segments();
                if !frozen.is_empty() {
                    // A pre-seal probe owns old readers/sealing but shares this
                    // now-empty tail. Invalidate it under the snapshot lock.
                    entry.secondary.build_generation =
                        entry.secondary.build_generation.wrapping_add(1);
                }
                let pending = entry.secondary.sealing.entry(index_id).or_default();
                pending.extend(frozen.into_iter().map(Arc::new));
                pending.clone()
            };
            let mut failed_segments = std::collections::HashSet::new();
            for frozen in pending {
                let segment = *frozen
                    .bounds()
                    .first_key_value()
                    .expect("nonempty frozen segment")
                    .0;
                if !failed_segments.contains(&segment)
                    && !self.write_frozen_secondary_tail(
                        &tkey, &im.table, index_id, low_card, tail_kind, &frozen,
                    )
                {
                    failed_segments.insert(segment);
                }
            }
        }
    }

    /// Writes one frozen secondary tail into its chunk files and publishes the
    /// readers.
    ///
    /// The tail leaves `secondary.sealing` **only** when every segment's chunk
    /// was written and opened. A failed segment keeps it: retiring it would
    /// drop those rows out of every read (no chunk covers them) and the entries
    /// would be gone, so no later round could retry them. The retry itself is
    /// [`Self::seal_secondary_indexes_filtered_of`]'s first step, which walks
    /// whatever is still in `sealing`.
    fn write_frozen_secondary_tail(
        &self,
        tkey: &str,
        table: &str,
        index_id: u64,
        low_card: bool,
        tail_kind: KeyKind,
        sealed: &Arc<index::SealedTail>,
    ) -> bool {
        let tkey = tkey.to_string();
        {
            let tail = sealed.entries();
            // `ChunkIndexMetaInfo`: the first row id in the dump and its row
            // count. Recorded per dump (one chunk per seal call).
            let base = tail
                .iter()
                .flat_map(|(_, ids)| ids.iter())
                .min()
                .copied()
                .unwrap_or(0);
            // `ChunkIndexMetaInfo::row_count_` counts **data rows**, not entries
            // (`SecondaryIndexInMemT::GetRowCount`): a JSON row contributes one
            // entry per flattened term but one row.
            let row_count = {
                let mut ids: Vec<u64> = tail
                    .iter()
                    .flat_map(|(_, ids)| ids.iter().copied())
                    .collect();
                ids.sort_unstable();
                ids.dedup();
                ids.len()
            };
            if !low_card {
                let mut by_segment: HashMap<u64, Vec<(Key, u32)>> = HashMap::new();
                for (raw_key, ids) in &tail {
                    // The tail was written in the column's ordered encoding
                    // (`Key::ordered_bytes`), which is exactly the domain the
                    // chunk stores, so a dump decodes instead of parsing text.
                    let Some(ordered) = Key::from_ordered_bytes(tail_kind, raw_key) else {
                        continue;
                    };
                    for id in ids {
                        by_segment
                            .entry(id >> 32)
                            .or_default()
                            .push((ordered, (*id & 0xffff_ffff) as u32));
                    }
                }
                let set = self.index_segment_set(table);
                let mut readers = Vec::new();
                // Whether **every** segment's chunk reached a readable file.
                // One failed segment means the frozen tail must stay where it
                // is: retiring it would drop those rows out of every read (the
                // chunk that should cover them does not exist), and the next
                // round could not retry because the entries are gone.
                let mut all_written = !by_segment.is_empty();
                for (segment, mut entries) in by_segment.into_iter() {
                    entries.sort_by(|a, b| a.0.order(&b.0));
                    // The chunk id comes from the catalog's counter
                    // (`GetAndSetNextChunkID`), never from a count of files.
                    let Ok(next) = self.storage.catalog.take_next_chunk_id(
                        &set.db_id,
                        &set.table_id,
                        index_id,
                        segment as u32,
                    ) else {
                        all_written = false;
                        continue;
                    };
                    let seg_dir = self.index_segment_dir(table, index_id, segment as u32);
                    if storage::format::create_dir_all_synced(&seg_dir).is_err() {
                        all_written = false;
                        continue;
                    }
                    let path = seg_dir.join(format!("chunk_{next}.idx"));
                    if storage::secondary_segment::write_secondary_segment_typed(
                        &path, tail_kind, &entries,
                    )
                    .is_err()
                    {
                        all_written = false;
                        continue;
                    }
                    let Ok(reader) =
                        storage::secondary_segment::SecondarySegmentReader::open_with_kind(
                            &path, tail_kind,
                        )
                    else {
                        all_written = false;
                        continue;
                    };
                    // `ChunkIndexMetaInfo::base_row_id_` is the **first row**
                    // this dump's memory index holds, not the segment's base: a
                    // segment dumped twice has two chunks and the second starts
                    // where the first ended (100 here, not 0).
                    let (first, last) = sealed.bounds()[&segment];
                    let record = catalog::layout::IndexChunk {
                        chunk_id: next,
                        base_name: String::new(),
                        base_row_id: (segment << 32) | u64::from(first),
                        row_count: entries.len() as u64,
                        term_count: catalog::layout::secondary_span_hint(
                            entries.len() as u64,
                            u64::from(last) + 1 - u64::from(first),
                        ),
                        index_size: 0,
                        // `current_ts()` is still the previous commit while an
                        // import's transaction is open; the import supplies its
                        // ts through `with_chunk_ts`.
                        commit_ts: chunk_commit_ts(self),
                    };
                    let index = catalog::layout::IndexSegment {
                        index_id,
                        segment_id: segment as u32,
                        chunks: vec![record.clone()],
                    };
                    if let Err(error) = self
                        .storage
                        .catalog
                        .append_index_chunk(&set, &index, &record)
                    {
                        common::log_error!(
                            "secondary dump: {table} index {index_id} segment {segment}: {error}"
                        );
                        all_written = false;
                        continue;
                    }
                    readers.push((segment << 32, Arc::new(reader)));
                }
                {
                    let mut tables = self.tables.lock().unwrap();
                    let entry = tables.entry(tkey.clone()).or_default();
                    entry
                        .secondary
                        .disk
                        .entry(index_id)
                        .or_default()
                        .extend(readers);
                    if all_written {
                        entry
                            .secondary
                            .chunk_meta
                            .entry(index_id)
                            .or_default()
                            .push((base, row_count));
                        // The chunk now covers the frozen entries, atomically
                        // with the readers above: a reader either sees the chunk
                        // or the frozen tail. Only when **every** segment made
                        // it - a partial write keeps the tail so the rows stay
                        // readable and the next round retries them.
                        if let Some(pending) = entry.secondary.sealing.get_mut(&index_id) {
                            pending.retain(|tail| !Arc::ptr_eq(tail, sealed));
                        }
                    }
                }
                all_written
            } else {
                // `SecondaryIndexDataLowCardinalityT::InsertData`: one bitmap of
                // segment offsets per unique key. A dump feeds it the tail's
                // grouped keys, one chunk file per segment.
                let mut grouped: HashMap<u64, std::collections::BTreeMap<Vec<u8>, Vec<u32>>> =
                    HashMap::new();
                for (raw_key, ids) in &tail {
                    for id in ids {
                        grouped
                            .entry(id >> 32)
                            .or_default()
                            .entry(raw_key.clone())
                            .or_default()
                            .push((*id & 0xffff_ffff) as u32);
                    }
                }
                let (readers, meta, all_written) = self.write_secondary_low_chunks(
                    table,
                    index_id,
                    tail_kind,
                    grouped,
                    sealed.bounds(),
                );
                let mut tables = self.tables.lock().unwrap();
                let entry = tables.entry(tkey.clone()).or_default();
                entry
                    .secondary
                    .low
                    .entry(index_id)
                    .or_default()
                    .extend(readers);
                if all_written {
                    entry
                        .secondary
                        .chunk_meta
                        .entry(index_id)
                        .or_default()
                        .extend(meta);
                    entry
                        .secondary
                        .chunk_meta
                        .entry(index_id)
                        .or_default()
                        .push((base, row_count));
                    // Atomic with the readers above: a reader sees either the
                    // chunk or the frozen tail. A segment that failed keeps the
                    // tail readable and retryable.
                    if let Some(pending) = entry.secondary.sealing.get_mut(&index_id) {
                        pending.retain(|frozen| !Arc::ptr_eq(frozen, sealed));
                    }
                }
                all_written
            }
        }
    }

    /// Total bytes buffered by every in-memory index form. The unified budget
    /// covers full-text, HNSW, sparse, multi-vector and secondary tails.
    /// Bytes one table's in-memory index forms hold right now.
    ///
    /// This is the accounting the quota compares against, so it covers every
    /// family a dump can release: full-text, sparse (raw tail, tail `BmpAlg`
    /// and pending images), multi-vector, secondary, the HNSW charge and the
    /// IVF rows. BMP chunks themselves are mapped and their pages are OS page
    /// cache, not heap; a dump swaps the transient flat reader for the mapped
    /// one (and the tail index is dropped on seal). PLAID, SMVE and the EMVB
    /// tail are deliberately not counted (they are whole-column objects whose
    /// `seal` only clears `tail`, so counting them would keep the engine over
    /// the limit forever; SMVE has its own heap budget instead, capped at a
    /// quarter of the cgroup limit when one is set).
    /// [`Self::memindex_bytes_of`], or `None` when an index lock is held by
    /// someone else and the figure would be an under-count.
    ///
    /// The probes below are `try_lock` / `try_read` (they must not block: a scan
    /// holds one of these guards while it waits for `tables`). A failed probe
    /// used to contribute **0**, which is not "empty" but "unknown" - and
    /// `refresh_memindex_charge` wrote that 0 into the table's charge and
    /// subtracted the whole difference from the engine-wide total, so a single
    /// contended read under-counted `index_tails` permanently.
    pub(crate) fn memindex_bytes_probe(&self, tkey: &str) -> Option<usize> {
        self.memindex_bytes_inner(tkey, false)
    }

    /// Bytes one table's in-memory index forms hold right now, with an
    /// unreadable index counted as zero.
    ///
    /// Use [`Self::memindex_bytes_probe`] when the figure feeds a running total:
    /// this one cannot tell "no rows" from "could not look".
    pub(crate) fn memindex_bytes_of(&self, tkey: &str) -> usize {
        self.memindex_bytes_inner(tkey, true).unwrap_or(0)
    }

    /// `strict == false` returns `None` as soon as a probe cannot look;
    /// `strict == true` counts it as zero.
    fn memindex_bytes_inner(&self, tkey: &str, tolerant: bool) -> Option<usize> {
        // The `Arc`s are cloned out of `tables` before any index is locked: a
        // scan holds one of these read guards while it fetches rows, and that
        // fetch needs `tables`, so locking an index under `tables` closes the
        // cycle `Engine::text_index_for` documents.
        let (text, sparse, mv, hnsw, charged) = {
            let tables = self.tables.lock().unwrap();
            let Some(e) = tables.get(tkey) else {
                return Some(0);
            };
            // The graphs are locked *after* `tables` is dropped: a scan holds one of
            // them while it waits for `tables` (`Engine::text_index_for`).
            let hnsw: Vec<(
                usize,
                Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>,
            )> = e
                .hnsw_mem
                .iter()
                .map(|((id, _), graph)| {
                    (
                        e.index_pending_bytes.get(id).copied().unwrap_or(0),
                        graph.clone(),
                    )
                })
                .collect();
            (
                e.text.values().cloned().collect::<Vec<_>>(),
                e.sparse.values().cloned().collect::<Vec<_>>(),
                e.mv.values().cloned().collect::<Vec<_>>(),
                hnsw,
                // `index_pending_bytes` covers HNSW only through its own ids, which
                // are accounted below (the larger of the two figures, never the sum:
                // they are two estimates of one graph).
                e.index_pending_bytes
                    .iter()
                    .filter(|(id, _)| !e.hnsw_mem.keys().any(|(i, _)| i == *id))
                    .map(|(_, bytes)| *bytes)
                    .sum::<usize>()
                    + e.secondary
                        .indexes
                        .values()
                        .map(|index| index.approx_bytes())
                        .sum::<usize>()
                    + e.ivf_mem
                        .values()
                        .map(|rows| {
                            rows.first()
                                .map(|(_, v)| rows.len() * v.len() * std::mem::size_of::<f32>())
                                .unwrap_or(0)
                        })
                        .sum::<usize>()
                    // §9.2's mem index is rows the spill ledger has to see: it
                    // holds `id + vector` per pending row until a dump folds them
                    // into the tree, and the row-count bound only caps it at
                    // `max_partition_size × 64` rows - 8 MiB at 1536d, which is
                    // small, but "small" is not "free" when the watermarks are
                    // computed from this number.
                    + e.spann_mem
                        .values()
                        .map(|tail| tail.mem_usage())
                        .sum::<usize>()
                    // The published trees themselves: centroids, member codes and
                    // - with `encode = none` - the member vectors (`SpannIndex::
                    // mem_usage`). A chunk-backed handle owns only its header and
                    // reports 0, its slots being page cache.
                    + e.spann
                        .values()
                        .map(|handle| handle.mem_usage())
                        .sum::<usize>(),
            )
        };
        let mut total = 0usize;
        for (charge, graph) in hnsw {
            // Two estimates of one graph: the write path's per-insert charge and the
            // graph's own size. Neither is complete - a `CREATE INDEX` build charges
            // nothing, and a seal shrinks the graph without the charge following - so
            // the larger is the honest figure. Adding them double counts.
            let size = match graph.try_lock() {
                Ok(g) => g.mem_usage(),
                Err(_) if tolerant => 0,
                Err(_) => return None,
            };
            total += charge.max(size);
        }
        for idx in text {
            match idx.try_read() {
                Ok(g) => total += g.mem.mem_used(),
                Err(_) if tolerant => {}
                Err(_) => return None,
            }
        }
        for idx in sparse {
            match idx.read() {
                Ok(g) => match g.memory_bytes_try() {
                    Some(bytes) => total += bytes,
                    None if tolerant => {}
                    None => return None,
                },
                Err(_) if tolerant => {}
                Err(_) => return None,
            }
        }
        for idx in mv {
            match idx.read() {
                Ok(g) => total += g.tail_bytes,
                Err(_) if tolerant => {}
                Err(_) => return None,
            }
        }
        Some(total + charged)
    }

    /// Moves the process-wide total by `table`'s change and remembers the new
    /// charge on the table. Call it after anything that grows or shrinks this
    /// table's memory indexes.
    pub(crate) fn refresh_memindex_charge(&self, table: &str) {
        let tkey = self.table_key(table);
        // A probe that could not look returns `None`, and this must **not** fold
        // that into the total: it used to arrive as 0, which subtracted the
        // table's whole charge and left `index_tails` under-counted for the rest
        // of the process. The cached charge stays until a probe can read it.
        let Some(now) = self.memindex_bytes_probe(&tkey) else {
            return;
        };
        let prev = {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey).or_default();
            std::mem::replace(&mut entry.memindex_bytes, now)
        };
        match now.cmp(&prev) {
            std::cmp::Ordering::Greater => self
                .context
                .memindex_total
                .fetch_add(now - prev, std::sync::atomic::Ordering::Relaxed),
            std::cmp::Ordering::Less => self
                .context
                .memindex_total
                .fetch_sub(prev - now, std::sync::atomic::Ordering::Relaxed),
            std::cmp::Ordering::Equal => 0,
        };
    }

    /// Recomputes every table's charge from scratch and rewrites the total.
    ///
    /// The checkpoint does this once per run. It is also the safety net for a
    /// path that changed a tail without refreshing: the number a quota check
    /// reads is never older than the last checkpoint.
    pub(crate) fn recompute_memindex_total(&self) -> usize {
        let keys: Vec<String> = self.tables.lock().unwrap().keys().cloned().collect();
        let mut total = 0usize;
        for key in keys {
            // Probe **before** taking `tables`: the probe locks it itself, and a
            // `std::sync::Mutex` is not re-entrant.
            //
            // A table whose index is locked right now keeps its previous charge
            // rather than a zero: the sweep must not read "busy" as "empty".
            let now = match self.memindex_bytes_probe(&key) {
                Some(now) => {
                    let mut tables = self.tables.lock().unwrap();
                    if let Some(entry) = tables.get_mut(&key) {
                        entry.memindex_bytes = now;
                    }
                    now
                }
                None => self
                    .tables
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map(|e| e.memindex_bytes)
                    .unwrap_or(0),
            };
            total += now;
        }
        self.context
            .memindex_total
            .store(total, std::sync::atomic::Ordering::Relaxed);
        total
    }

    /// Subtracts one table's charge from the engine-wide total.
    ///
    /// [`Self::recompute_memindex_total`] walks every table, which is what
    /// dropping a table used to do - a thousand `DROP TABLE`s against a
    /// thousand tables is a thousand full walks. The table's own charge is
    /// already accounted for, so dropping it only has to take it back out.
    pub(crate) fn release_memindex_bytes(&self, bytes: usize) {
        if bytes > 0 {
            self.context
                .memindex_total
                .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Bytes the append buffers hold across every table.
    ///
    /// The row half of the unsealed ledger - `memindex_bytes` is the other half,
    /// and a reclaim plan reports both so it can say which of the two it is
    /// looking at: a dump moves both, but only the buffers hold decoded
    /// `Value`s, which is the expensive shape.
    pub(crate) fn row_buffer_bytes(&self) -> u64 {
        let entries: Vec<(usize, crate::blocks::PatchHandle)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .values()
                .map(|entry| {
                    (
                        entry.pending_unsealed_bytes(),
                        std::sync::Arc::clone(&entry.patches),
                    )
                })
                .collect()
        };
        entries
            .into_iter()
            .map(|(pending, patches)| {
                let patch_bytes = patches.read().map(|journal| journal.bytes()).unwrap_or(0);
                pending.saturating_add(patch_bytes) as u64
            })
            .sum()
    }

    /// Bytes held by decoded block `version`s and column payload copies.
    ///
    /// `MappedBlock` keeps its bytes in the mapping (`heap_bytes() == 0` since
    /// the version sections moved into the mapping), so this reports what the
    /// block cache charges beyond page cache - currently nothing, which is the
    /// point of reporting it: a non-zero figure would mean a copy came back.
    pub(crate) fn decoded_block_bytes(&self) -> u64 {
        let maps = self.context.block_maps.lock().unwrap();
        maps.blocks().map(|block| block.heap_bytes() as u64).sum()
    }

    /// Heap bytes of the decoded index chunks the buffer budget holds.
    ///
    /// These are `Arc<LoadedVectorIndex>` values - decoded graphs and IVF
    /// segments, not their mappings. `evict_table_caches` is the lever that
    /// drops them, so this is the figure that says whether that lever has
    /// anything to do.
    pub(crate) fn decoded_chunk_bytes(&self) -> u64 {
        let tables = self.tables.lock().unwrap();
        tables
            .values()
            .map(|entry| {
                entry
                    .vector
                    .values()
                    .flatten()
                    .map(|chunk| chunk.bytes as u64)
                    .sum::<u64>()
            })
            .sum()
    }

    /// Heap bytes of the decoded IVF segments a forced pass can drop.
    pub(crate) fn decoded_ivf_bytes(&self) -> u64 {
        let tables = self.tables.lock().unwrap();
        tables
            .values()
            .map(|entry| {
                entry
                    .ivf
                    .values()
                    .flatten()
                    .map(|segment| segment.heap_bytes() as u64)
                    .sum::<u64>()
            })
            .sum()
    }

    /// The engine-wide index-tail total: one atomic load. It is what the quota
    /// compares against, and it never takes the table lock or an index lock.
    pub(crate) fn memindex_bytes(&self) -> usize {
        self.context
            .memindex_total
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Cardinality of one index: BOOL/JSON are always low; other indexes use
    /// their own `CARDINALITY` option, never a sibling's.
    pub(crate) fn secondary_low_cardinality(
        &self,
        table: &str,
        index_id: u64,
        declared: &str,
    ) -> bool {
        let declared = declared.trim().to_ascii_uppercase();
        if declared.starts_with("BOOL") || declared.starts_with("JSON") {
            return true;
        }
        self.storage
            .catalog
            .indexes_of_table(table)
            .ok()
            .and_then(|list| list.into_iter().find(|im| im.id == index_id))
            .is_some_and(|im| {
                im.options.iter().any(|(key, value)| {
                    key.eq_ignore_ascii_case("CARDINALITY") && value.eq_ignore_ascii_case("low")
                })
            })
    }

    /// Writes one low-cardinality chunk per segment and returns the readers with
    /// their base row id (`segment << 32`).
    ///
    /// `grouped` maps a segment to its `raw key -> offsets`; a raw key is the
    /// column's ordered encoding — whose lexicographic order *is* the key order —
    /// or, for a JSON column, the term itself. `suffix` keeps a dump's chunks
    /// distinct from a rebuild's (`tail` versus empty).
    /// Returns the readers and the `(base row id, data row count)` of every chunk
    /// it wrote, the `ChunkIndexMetaInfo` the reference records per chunk.
    ///
    /// The third element says whether **every** segment produced a readable
    /// chunk. A caller that retires a frozen tail must check it: a segment that
    /// failed has no chunk to cover its rows, so dropping the tail would make
    /// them unreadable and unretryable.
    fn write_secondary_low_chunks(
        &self,
        table: &str,
        index_id: u64,
        kind: KeyKind,
        grouped: HashMap<u64, std::collections::BTreeMap<Vec<u8>, Vec<u32>>>,
        spans: &std::collections::BTreeMap<u64, (u32, u32)>,
    ) -> (SecondaryLowChunks, Vec<(u64, usize)>, bool) {
        use storage::secondary_lowcard::{write_lowcard_segment_typed, LowCardKey, LowCardReader};
        // A chunk goes straight into the segment's own directory under the id
        // the catalog hands out (`GetAndSetNextChunkID`), so no directory is
        // scanned and no id is guessed from a count of files.
        let set = self.index_segment_set(table);
        let mut readers: SecondaryLowChunks = Vec::new();
        let mut meta: Vec<(u64, usize)> = Vec::new();
        let mut all_written = !grouped.is_empty();
        for (segment, keys) in grouped.into_iter() {
            let entries: Vec<(LowCardKey, Vec<u32>)> = keys
                .into_iter()
                .filter_map(|(raw, mut offsets)| {
                    let key = if kind == KeyKind::Bytes {
                        LowCardKey::Bytes(raw)
                    } else {
                        LowCardKey::Fixed(Key::from_ordered_bytes(kind, &raw)?)
                    };
                    offsets.sort_unstable();
                    offsets.dedup();
                    Some((key, offsets))
                })
                .collect();
            if entries.is_empty() {
                // A grouped segment always has keys, so empty entries means
                // every key failed to decode for `kind`. No chunk covers these
                // rows: report failure so a frozen tail stays retryable and a
                // rebuild does not publish an empty segment.
                all_written = false;
                continue;
            }
            let Ok(next) = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id,
                segment as u32,
            ) else {
                all_written = false;
                continue;
            };
            let seg_dir = self.index_segment_dir(table, index_id, segment as u32);
            if storage::format::create_dir_all_synced(&seg_dir).is_err() {
                all_written = false;
                continue;
            }
            let path = seg_dir.join(format!("chunk_{next}.idx"));
            if write_lowcard_segment_typed(&path, &entries).is_err() {
                all_written = false;
                continue;
            }
            // `AddNewChunkIndex1`.
            // First row of this chunk (see `write_secondary_pgm_chunks`).
            let (first, last) = spans[&segment];
            let slot_count = u64::from(last) + 1 - u64::from(first);
            let key_rows = entries
                .iter()
                .flat_map(|(_, offsets)| offsets.iter().copied())
                .collect::<std::collections::BTreeSet<_>>()
                .len() as u64;
            let record = catalog::layout::IndexChunk {
                chunk_id: next,
                base_name: String::new(),
                base_row_id: (segment << 32) | u64::from(first),
                row_count: key_rows,
                term_count: catalog::layout::secondary_span_hint(key_rows, slot_count),
                index_size: 0,
                commit_ts: chunk_commit_ts(self),
            };
            let index = catalog::layout::IndexSegment {
                index_id,
                segment_id: segment as u32,
                chunks: vec![record.clone()],
            };
            let Ok(reader) = LowCardReader::open_with_kind(&path, kind) else {
                all_written = false;
                continue;
            };
            if let Err(error) = self
                .storage
                .catalog
                .append_index_chunk(&set, &index, &record)
            {
                common::log_error!(
                    "secondary dump: {table} index {index_id} segment {segment}: {error}"
                );
                all_written = false;
                continue;
            }
            meta.push((record.base_row_id, record.row_count as usize));
            readers.push((segment << 32, Arc::new(reader)));
        }
        (readers, meta, all_written)
    }

    /// The functional index an `IndexMeta` describes, from the parameters its
    /// record carries: `FUNC`, `FUNC_COLUMN` and `FUNC_RETURN`, falling back to
    /// parsing the expression for a record written by another engine.
    fn functional_from_meta(&self, im: &IndexMeta) -> Option<FunctionalIndex> {
        // Older catalog snapshots name an expression under the plain secondary
        // type. Prefer an actual column with that name when one exists.
        if !im.index_type.eq_ignore_ascii_case("SECONDARYFUNCTIONAL")
            && (functional_parts(&im.column).is_none()
                || self.table_schema(&im.table).ok()?.contains(&im.column))
        {
            return None;
        }
        let opt = |name: &str| {
            im.options
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (func, base) = match (opt("FUNC"), opt("FUNC_COLUMN")) {
            (Some(func), Some(base)) => (func.to_ascii_lowercase(), base.to_ascii_lowercase()),
            _ => functional_parts(&im.column)?,
        };
        let returns = opt("FUNC_RETURN").or_else(|| {
            let base_type = self
                .table_schema(&im.table)
                .ok()?
                .iter()
                .position(|c| c == &base)
                .and_then(|i| self.column_types(&im.table).ok()?.get(i).cloned())?;
            functional_return_type(&func, &base_type).map(str::to_string)
        })?;
        Some(FunctionalIndex {
            base,
            func,
            returns,
        })
    }

    /// Records how to evaluate a functional index: its base column, its scalar
    /// function and the function's return type (`func_return_type` in the
    /// reference's index record).
    pub(crate) fn register_functional_index(
        &self,
        table: &str,
        expression: &str,
        base: &str,
        func: &str,
        returns: &str,
    ) {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .secondary
            .functional
            .insert(
                expression.to_string(),
                FunctionalIndex {
                    base: base.to_string(),
                    func: func.to_string(),
                    returns: returns.to_string(),
                },
            );
    }

    /// The declared type of one indexed column or functional expression
    /// (`INT`, `VARCHAR(64)`, `JSON`, …).
    ///
    /// The registry's `declared_types` is the type the writer encoded the keys
    /// with, so it is consulted first, exactly as the seal path does: a
    /// functional index records its *return* type there while the schema only
    /// knows the base column's. The schema lookup is the fallback for an index
    /// whose chunks predate that map; with neither the empty string keeps
    /// `secondary_key_kind` on its hashed default.
    fn secondary_declared_type(&self, table: &str, index_id: u64, column: &str) -> String {
        let tkey = self.table_key(table);
        let registered = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .and_then(|entry| entry.secondary.declared_types.get(&index_id).cloned())
        };
        registered
            .or_else(|| {
                let schema = self.table_schema(table).ok()?;
                let ci = schema.iter().position(|c| c == column)?;
                self.column_types(table).ok()?.get(ci).cloned()
            })
            .unwrap_or_default()
    }

    /// The segment a spill file belongs to: `seg_{segment}_…idx`.
    /// `OptimizeIndexInner`'s secondary case for every secondary index
    /// (`new_txn_index_impl.cpp:336-340` -> `OptimizeSecondaryIndex`).
    pub(crate) async fn optimize_all_secondary_indexes(&self) -> Result<()> {
        // A merge rewrites the chunk files of the indexes it folds and then
        // reloads them, so it serialises with sealing and with the checkpoint on
        // `flush_lock` - **exclusively**: two merges of one index would pick the
        // same new chunk path for the same segment, and a merge overlapping a
        // seal could drop rows the seal had just written. The optimize pass
        // reaches here after its dump transaction released the lock, so it
        // takes it exactly once.
        let serial = Arc::new(Arc::clone(&self.storage.flush_lock).write_owned().await);
        for im in self.storage.catalog.list_indexes()? {
            if !is_secondary_kind(&im.index_type) {
                continue;
            }
            // COPY owns this gate through chunk publication and reader install.
            // Do not replace its reader list with an older catalog snapshot or
            // certify it while its restricted build is unfinished. Never wait
            // under flush_lock: a busy table is retried by the next optimize.
            let Ok(bottom) = self.bottom_gate(&im.table).try_lock_owned() else {
                continue;
            };
            let column = im.column.clone();
            let merging = Arc::clone(&serial);
            let result = self
                .flush_leaf(move |engine| {
                    // The blocking merge and reader reload survive a cancelled
                    // caller, so they own a share of the write exclusion.
                    let _merging = merging;
                    // Keep COPY exclusion even if the awaiting task is cancelled.
                    let _bottom = bottom;
                    engine.merge_secondary_chunks_of(&im.table, &im.column, im.id)
                })
                .await;
            if let Err(error) = result {
                common::log_error!(
                    "optimize: merging the secondary chunks of {} failed: {error}",
                    column
                );
            }
        }
        Ok(())
    }

    /// Folds one secondary column's chunks into one per segment.
    ///
    /// The reference merges a segment's chunks by feeding every old chunk's
    /// `(key, offset)` pairs to `InsertMergeData` and dumping the result as a
    /// single new chunk. The offsets are already segment-relative, so the merge
    /// is a sort over the concatenation and nothing is rebased. In this port a
    /// column's chunk set *is* its spill-file set (`publish_secondary_chunks`
    /// derives the chunk records from those files), so folding the files is the
    /// merge; a segment left with one file publishes one chunk, which is the
    /// layout the reference has after an optimize.
    /// Folds **one** secondary record's chunks, so two indexes on a column each
    /// merge their own set (`OptimizeIndexTxnStore` names one index).
    pub(crate) fn merge_secondary_chunks_of(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
    ) -> Result<bool> {
        let Some(index) = self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .find(|index| index.id == index_id)
        else {
            return Ok(false);
        };
        let Some(meta) = self.storage.catalog.get_table_by_name(table)? else {
            return Ok(false);
        };
        let spans = self.recovery_prefixes(&index, &meta, false)?;
        let declared = self.secondary_declared_type(table, index_id, column);
        if self.secondary_low_cardinality(table, index_id, &declared) {
            return self.merge_low_card_chunks(table, index_id, &declared, &spans);
        }
        use storage::secondary_segment::write_secondary_segment_typed;
        let kind = secondary_key_kind(&declared);
        // The chunks the catalog names, grouped by segment - `GetChunkIDs1`, not
        // a directory scan. Only a chunk the catalog lists belongs to the index,
        // so a superseded source that `Cleanup` has not reclaimed yet is not
        // folded back in.
        let files = self.catalog_index_files(table, index_id);
        let mut by_segment: std::collections::BTreeMap<u32, Vec<(u64, std::path::PathBuf)>> =
            Default::default();
        for (segment, chunk_id, path) in files {
            by_segment
                .entry(segment)
                .or_default()
                .push((chunk_id, path));
        }
        let mut merged = false;
        let mark_gap = || self.mark_secondary_coverage_incomplete(table, index_id);
        for (segment, chunks) in by_segment {
            if chunks.len() < 2 {
                continue;
            }
            // The merged chunk keeps the segment's first row as its base
            // (`AddNewChunkIndex1` names the range it covers).
            let mut pairs: Vec<(Key, u32)> = Vec::new();
            // Every source must be read: skipping an unreadable one and then
            // replacing the segment's whole chunk list would drop the rows it
            // held, and its file is deleted below with the others.
            let mut unreadable: Option<&std::path::PathBuf> = None;
            for (_, path) in &chunks {
                // Decode each source by the layout it actually has: an index
                // upgraded from the old column-level selector can list a bitmap
                // chunk beside its new PGM chunks.
                match open_secondary_chunk(path, kind, false) {
                    Some(SecondaryChunkReader::Disk(reader)) => pairs.extend(reader.pairs()),
                    Some(SecondaryChunkReader::Low(reader)) => match lowcard_pairs(&reader) {
                        Some(low_pairs) => pairs.extend(low_pairs),
                        None => {
                            common::log_error!(
                                "[idx] merge {table} idx {index_id} seg {segment}: bitmap chunk {} holds bytes keys a high-cardinality chunk cannot store; rebuilding the segment from rows",
                                path.display()
                            );
                            unreadable = Some(path);
                            break;
                        }
                    },
                    None => {
                        unreadable = Some(path);
                        break;
                    }
                }
            }
            if let Some(missing) = unreadable {
                // A record names a file that is gone (a chunk superseded by a
                // later one whose record was never retired, or a file reclaimed
                // out from under it). Skipping the segment leaves it stuck
                // **forever**: the optimize tick retries, cannot read the same
                // source again, and the segment is never folded - measured as
                // one line every 30 s for nine hours, on a segment that listed
                // two records (ids 0 and 1, same base row, same ts) with only
                // `chunk_1.idx` on disk.
                //
                // The rows are still in the blocks, so the segment is
                // rebuildable. `build_index_of_segment` writes a fresh chunk and
                // records it; re-deriving the list from the directory then
                // retires every name whose file no longer exists, which is what
                // leaves the segment consistent again.
                common::log_error!(
                    "[idx] merge {table} idx {index_id} seg {segment}: a source chunk could not \
                     be read ({}), retiring the record",
                    missing.display()
                );
                let seg_dir = self.index_segment_dir(table, index_id, segment);
                let stamp = chunk_commit_ts(self);
                // A record without a commit ts is not published at all
                // (`replace_segment_chunks` skips it), so the derived list has
                // to carry one.
                let derive = || -> Vec<catalog::layout::IndexChunk> {
                    crate::blocks::chunk::publish_secondary_chunks_from_dir(&seg_dir, kind, segment)
                        .into_iter()
                        .map(|chunk| catalog::layout::IndexChunk {
                            commit_ts: stamp,
                            ..chunk
                        })
                        .collect()
                };
                let mut derived = derive();
                let extent = self
                    .segment_row_counts(table)
                    .into_iter()
                    .find(|(id, _)| *id == segment)
                    .map(|(_, rows)| rows)
                    .unwrap_or(0);
                let covered_end = |chunks: &[catalog::layout::IndexChunk]| -> u64 {
                    chunks
                        .iter()
                        .map(|chunk| {
                            let span = if chunk.term_count == 0 {
                                chunk.row_count
                            } else {
                                chunk.term_count
                            };
                            u64::from(chunk.base_row_id as u32).saturating_add(span)
                        })
                        .max()
                        .unwrap_or(0)
                };
                if derived.is_empty() || !chunks_cover_prefix_from_zero(segment, &derived) {
                    // Every file of the segment is gone, or the survivors do not
                    // form a continuous prefix from the segment's start (a
                    // leading or interior source was the one that went missing):
                    // the keys past that point live only in the blocks and the
                    // segment has to be rebuilt from the rows. Keep the old
                    // files until the rebuild succeeds: deleting them first
                    // would leave the catalog naming missing records if the
                    // build fails. The rebuild allocates a fresh chunk id, so
                    // every pre-existing file is one to retire after success;
                    // the directory-derived list then names only the new chunk.
                    let old_ids: std::collections::HashSet<u32> = chunks
                        .iter()
                        .map(|(chunk_id, _)| *chunk_id as u32)
                        .chain(derived.iter().map(|chunk| chunk.chunk_id))
                        .collect();
                    let old_files: Vec<std::path::PathBuf> = chunks
                        .iter()
                        .map(|(_, path)| path.clone())
                        .chain(
                            derived
                                .iter()
                                .map(|chunk| seg_dir.join(format!("chunk_{}.idx", chunk.chunk_id))),
                        )
                        .collect();
                    if self
                        .build_index_of_segment(table, column, index_id, Some(segment))
                        .is_err()
                    {
                        if covered_end(&derived) < extent {
                            mark_gap();
                        }
                        continue;
                    }
                    #[cfg(test)]
                    if let Some(hook) =
                        SECONDARY_MERGE_REBUILD_HOOK.with(|slot| slot.borrow_mut().take())
                    {
                        hook(self);
                    }
                    // A rebuild that wrote no chunk (for example a segment whose
                    // rows are all gone) must leave the old files and records
                    // alone; only a real new chunk makes them safe to retire.
                    let rebuilt: Vec<catalog::layout::IndexChunk> = derive()
                        .into_iter()
                        .filter(|chunk| !old_ids.contains(&chunk.chunk_id))
                        .collect();
                    if rebuilt.is_empty() {
                        if covered_end(&derived) < extent {
                            mark_gap();
                        }
                        continue;
                    }
                    for path in &old_files {
                        let _ = storage::chunk_store::remove_file(path);
                    }
                    derived = rebuilt;
                }
                if covered_end(&derived) < extent {
                    // Publish the gap before this record is removed: a later
                    // segment in the same OPTIMIZE pass may rebuild and reload
                    // the readers, which must not clear `incomplete` for the
                    // rows still missing here.
                    mark_gap();
                }
                // Note: the rebuild is *not* run when the surviving chunk files
                // form a continuous prefix from 0. `build_index_of_segment`
                // re-emits every row it is given, and the segment's published
                // keys are already in the surviving chunks - running it doubled
                // the chunk (measured: 4,194,304 pairs for a 262,144-row
                // segment). Retiring the dangling names is enough; folding what
                // is left is the merge's own job, and a trailing hole is filled
                // from the rows by the next recovery's gap index.
                let set = self.index_segment_set(table);
                if self
                    .storage
                    .catalog
                    .replace_segment_chunks(&set, index_id, segment, &derived)
                    .is_err()
                {
                    continue;
                }
                merged = true;
                continue;
            }
            let Some(&Some(end)) = spans.get(&segment) else {
                continue;
            };
            if pairs.is_empty() {
                continue;
            }
            pairs.sort_by(|a, b| a.0.order(&b.0).then(a.1.cmp(&b.1)));
            // The merged chunk gets the id the **catalog** says comes next
            // (`GetAndSetNextChunkID`), so it never lands on a source's file.
            let set = self.index_segment_set(table);
            let Ok(next) = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id,
                segment,
            ) else {
                continue;
            };
            let seg_dir = self.index_segment_dir(table, index_id, segment);
            if storage::format::create_dir_all_synced(&seg_dir).is_err() {
                continue;
            }
            let path = seg_dir.join(format!("chunk_{next}.idx"));
            if write_secondary_segment_typed(&path, kind, &pairs).is_err() {
                continue;
            }
            // `RemoveChunkIDs` + `AddNewChunkIndex1`: the segment lists the
            // merged chunk and no longer its sources. **Before** the source
            // files are removed: if the catalog write failed, a reader would
            // keep following records that name deleted files and answer with
            // half the rows until the index was rebuilt.
            let set = self.index_segment_set(table);
            let record = catalog::layout::IndexChunk {
                chunk_id: next,
                base_name: String::new(),
                base_row_id: u64::from(segment) << 32,
                row_count: pairs.len() as u64,
                term_count: catalog::layout::secondary_span_hint(pairs.len() as u64, end),
                index_size: 0,
                commit_ts: chunk_commit_ts(self),
            };
            if self
                .storage
                .catalog
                .replace_segment_chunks(&set, index_id, segment, std::slice::from_ref(&record))
                .is_err()
            {
                common::log_error!(
                    "[idx] merge {table} idx {index_id} seg {segment}: catalog replace failed"
                );
                continue;
            }
            for (_, old) in &chunks {
                let _ = storage::chunk_store::remove_file(old);
            }
            merged = true;
        }
        if merged {
            self.reload_secondary_chunks(table, index_id, kind, false);
        }
        Ok(merged)
    }

    /// The `(db, table)` pair the catalog keys a table's records with.
    pub(crate) fn index_segment_set(&self, table: &str) -> catalog::layout::SegmentSet {
        let qualified = self.qualified_table(table);
        let table_id = self
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .ok()
            .flatten()
            .map(|m| m.id.to_string())
            .unwrap_or_default();
        catalog::layout::SegmentSet {
            db_id: self.database_id_of(&qualified).to_string(),
            table_id,
            segments: Vec::new(),
        }
    }

    /// Re-reads one secondary index's chunks into the registry from the
    /// catalog's chunk list (`GetChunkIDs1`), each with the reader for the
    /// layout it actually has. Both layout lists are replaced, so a chunk an
    /// optimize retired leaves the registry even when the index's own layout
    /// differs from the retired source's, and a legacy chunk the merge left
    /// unmerged stays visible.
    fn reload_secondary_chunks(
        &self,
        table: &str,
        index_id: u64,
        kind: KeyKind,
        prefer_low: bool,
    ) -> bool {
        let mut low: SecondaryLowChunks = Vec::new();
        let mut disk: SecondaryDiskChunks = Vec::new();
        let mut meta: std::collections::BTreeMap<u64, usize> = Default::default();
        let mut complete = true;
        let files = self.try_catalog_index_files(table, index_id);
        complete &= files.is_ok();
        for (segment, _, path) in files.unwrap_or_default() {
            match open_secondary_chunk(&path, kind, prefer_low) {
                Some(SecondaryChunkReader::Low(reader)) => {
                    *meta.entry(u64::from(segment)).or_default() += reader.len();
                    low.push((u64::from(segment) << 32, reader));
                }
                Some(SecondaryChunkReader::Disk(reader)) => {
                    *meta.entry(u64::from(segment)).or_default() += reader.row_count();
                    disk.push((u64::from(segment) << 32, reader));
                }
                None => {
                    complete = false;
                    common::log_error!(
                        "reload: {table} index {index_id} segment {segment} cannot read {}",
                        path.display()
                    );
                }
            }
        }
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey).or_default();
        entry.secondary.low.insert(index_id, low);
        entry.secondary.disk.insert(index_id, disk);
        entry.secondary.chunk_meta.insert(
            index_id,
            meta.into_iter()
                .map(|(segment, rows)| (segment << 32, rows))
                .collect(),
        );
        if complete && !entry.secondary.coverage_incomplete.contains(&index_id) {
            entry.secondary.incomplete.remove(&index_id);
        } else {
            entry.secondary.incomplete.insert(index_id);
        }
        complete
    }

    /// The low-cardinality half of [`Self::merge_secondary_chunks`]: the union of
    /// the chunks' offset bitmaps per key, written as one chunk.
    fn merge_low_card_chunks(
        &self,
        table: &str,
        index_id: u64,
        declared: &str,
        spans: &HashMap<u32, Option<u64>>,
    ) -> Result<bool> {
        use storage::secondary_lowcard::{write_lowcard_segment_typed, LowCardKey};
        let kind = secondary_key_kind(declared);
        // `GetChunkIDs1`, not a directory scan.
        let mut by_segment: std::collections::BTreeMap<u32, Vec<(u64, std::path::PathBuf)>> =
            Default::default();
        for (segment, chunk_id, path) in self.catalog_index_files(table, index_id) {
            by_segment
                .entry(segment)
                .or_default()
                .push((chunk_id, path));
        }
        let mut merged = false;
        'segments: for (segment, chunks) in by_segment {
            let Some(&Some(end)) = spans.get(&segment) else {
                continue;
            };
            if chunks.len() < 2 {
                continue;
            }
            let mut grouped: std::collections::BTreeMap<Vec<u8>, Vec<u32>> = Default::default();
            for (_, path) in &chunks {
                // A source written under the old column-level selector may be a
                // PGM chunk; decode it by its actual layout and fold its rows
                // into the bitmap chunk this index's own cardinality asks for.
                match open_secondary_chunk(path, kind, true) {
                    Some(SecondaryChunkReader::Low(reader)) => {
                        for i in 0..reader.len() {
                            let Some(key) = reader.key_at(i) else {
                                continue;
                            };
                            let raw = match &key {
                                LowCardKey::Fixed(key) => key.ordered_bytes(),
                                LowCardKey::Bytes(bytes) => bytes.clone(),
                            };
                            grouped.entry(raw).or_default().extend(reader.lookup(key));
                        }
                    }
                    Some(SecondaryChunkReader::Disk(reader)) => {
                        for (key, offset) in reader.pairs() {
                            grouped.entry(key.ordered_bytes()).or_default().push(offset);
                        }
                    }
                    None => continue 'segments,
                }
            }
            if grouped.is_empty() {
                continue;
            }
            let entries: Vec<(LowCardKey, Vec<u32>)> = grouped
                .into_iter()
                .filter_map(|(raw, mut offsets)| {
                    let key = if kind == KeyKind::Bytes {
                        LowCardKey::Bytes(raw)
                    } else {
                        LowCardKey::Fixed(Key::from_ordered_bytes(kind, &raw)?)
                    };
                    offsets.sort_unstable();
                    offsets.dedup();
                    Some((key, offsets))
                })
                .collect();
            // The merged chunk gets the id the **catalog** says comes next
            // (`GetAndSetNextChunkID`), so it never lands on a source's file.
            let set = self.index_segment_set(table);
            let Ok(next) = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id,
                segment,
            ) else {
                continue;
            };
            let seg_dir = self.index_segment_dir(table, index_id, segment);
            if storage::format::create_dir_all_synced(&seg_dir).is_err() {
                continue;
            }
            let path = seg_dir.join(format!("chunk_{next}.idx"));
            if write_lowcard_segment_typed(&path, &entries).is_err() {
                continue;
            }
            // `ChunkIndexMetaInfo::row_count_` counts **data rows**, not
            // distinct keys (`SecondaryIndexInMemT::GetRowCount`): two BOOL keys
            // cover every row of the segment, and a JSON document contributes
            // one key per flattened term. Counting `entries.len()` recorded the
            // key count instead.
            let row_count = {
                let mut rows: Vec<u32> = entries
                    .iter()
                    .flat_map(|(_, o)| o.iter().copied())
                    .collect();
                rows.sort_unstable();
                rows.dedup();
                rows.len() as u64
            };
            // `RemoveChunkIDs` + `AddNewChunkIndex1`.
            let set = self.index_segment_set(table);
            let record = catalog::layout::IndexChunk {
                chunk_id: next,
                base_name: String::new(),
                base_row_id: u64::from(segment) << 32,
                row_count,
                term_count: catalog::layout::secondary_span_hint(row_count, end),
                index_size: 0,
                commit_ts: chunk_commit_ts(self),
            };
            self.storage.catalog.replace_segment_chunks(
                &set,
                index_id,
                segment,
                std::slice::from_ref(&record),
            )?;
            for (_, old) in &chunks {
                if old != &path {
                    let _ = storage::chunk_store::remove_file(old);
                }
            }

            merged = true;
        }
        if merged {
            self.reload_secondary_chunks(table, index_id, kind, true);
        }
        Ok(merged)
    }

    /// Where a secondary index records that its published postings are no
    /// longer exact (an in-place update changed a low-cardinality column).
    pub(crate) fn stale_marker_path(
        &self,
        table: &str,
        index_id: u64,
    ) -> Result<Option<std::path::PathBuf>> {
        let qualified = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&qualified)? else {
            return Ok(None);
        };
        let db_id = self.database_id_of(&qualified);
        Ok(Some(self.blocks_root().join(format!(
            "db_{db_id}/tbl_{}/idx_{index_id}/stale_postings",
            meta.id
        ))))
    }

    /// Ensures one stale marker object exists. A marker is a tiny immutable
    /// non-empty sidecar; existence is checked through the chunk store so an
    /// object that is absent from a cold local cache is not rewritten.
    fn ensure_stale_marker(&self, path: &std::path::Path) -> Result<()> {
        if path.is_file() {
            return Ok(());
        }
        match storage::chunk_store::chunk_store().read(path) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::Storage(format!(
                    "stale marker {}: {e}",
                    path.display()
                )))
            }
        }
        if let Some(parent) = path.parent() {
            storage::format::create_dir_all_synced(parent)
                .map_err(|e| Error::Storage(format!("stale marker dir: {e}")))?;
        }
        // Non-empty content: a persistence-backed store drops empty files
        // (KeyEmpty), so an empty marker would vanish on a cold-cache restore.
        storage::definition::format::write_synced(path, b"1")
            .map_err(|e| Error::Storage(format!("stale marker {}: {e}", path.display())))?;
        Ok(())
    }

    /// Marks every secondary index reading one of `columns` stale, durably:
    /// a lookup on a marked index skips its chunks/tail and lets the caller
    /// decode rows instead. Called before an in-place update commits and again
    /// when its `WalCmd::Patch` frame is replayed.
    ///
    /// Marker I/O runs under the per-table patch I/O lock, outside the global
    /// table registry mutex; the stale flag/epoch publish afterwards under
    /// `tables` without nested I/O.
    pub(crate) fn mark_secondary_indexes_stale_for_columns(
        &self,
        table: &str,
        columns: &[String],
    ) -> Result<()> {
        if columns.is_empty() {
            return Ok(());
        }
        let qualified = self.qualified_table(table);
        let indexes = self.storage.catalog.indexes_of_table(&qualified)?;
        if indexes.is_empty() {
            return Ok(());
        }
        let tkey = self.table_key(&qualified);
        let targets: Vec<u64> = indexes
            .iter()
            .filter(|im| {
                is_secondary_kind(&im.index_type)
                    && columns.iter().any(|column| column == &im.column)
            })
            .map(|im| im.id)
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let marker_paths: Vec<(u64, Option<std::path::PathBuf>)> = targets
            .iter()
            .map(|id| Ok((*id, self.stale_marker_path(&qualified, *id)?)))
            .collect::<Result<Vec<_>>>()?;
        let io_lock = self.table_patch_io_lock(&qualified);
        let _io = io_lock.lock().unwrap();
        for (_, path) in &marker_paths {
            if let Some(path) = path {
                self.ensure_stale_marker(path)?;
            }
        }
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey).or_default();
        for (id, _) in marker_paths {
            entry.secondary.stale.insert(id);
        }
        entry.secondary.patch_mark_epoch = entry.secondary.patch_mark_epoch.wrapping_add(1);
        Ok(())
    }

    /// The table's stale-mark/commit epoch, captured by a rebuild before it
    /// starts reading rows.
    #[allow(dead_code)]
    pub(crate) fn patch_mark_epoch(&self, table: &str) -> u64 {
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        tables
            .get(&tkey)
            .map(|entry| entry.secondary.patch_mark_epoch)
            .unwrap_or(0)
    }

    /// Drops `index_id`'s stale mark after a full rebuild from the rows (and
    /// removes its persisted marker), only if no stale mark or patch commit
    /// changed the table's epoch since `expected_epoch` was sampled.
    #[allow(dead_code)]
    pub(crate) fn clear_secondary_index_stale_if_epoch(
        &self,
        table: &str,
        index_id: u64,
        expected_epoch: u64,
    ) {
        let build_read_ts = self.txn.current_ts().saturating_add(1);
        self.clear_secondary_index_stale_if_snapshot(
            table,
            index_id,
            expected_epoch,
            build_read_ts,
            0,
        );
    }

    /// Drops the stale mark after a full build only when the build started
    /// with no in-flight patch mark and no reader/transaction older than the
    /// build's snapshot is still live: otherwise that snapshot could keep
    /// reading rows the rebuilt postings no longer contain.
    fn clear_secondary_index_stale_if_snapshot(
        &self,
        table: &str,
        index_id: u64,
        expected_epoch: u64,
        build_read_ts: u64,
        pending_at_build: usize,
    ) {
        if pending_at_build != 0 {
            return;
        }
        if self
            .oldest_active_read_ts()
            .is_some_and(|ts| ts < build_read_ts)
        {
            return;
        }
        let alive = self.txn.oldest_alive_ts();
        if alive != 0 && alive < build_read_ts {
            return;
        }
        let qualified = self.qualified_table(table);
        let tkey = self.table_key(&qualified);
        let path = self.stale_marker_path(&qualified, index_id).ok().flatten();
        // Serialise marker removal with mark/marker writers for this table,
        // but perform the object-store delete outside the global tables lock.
        let io_lock = self.table_patch_io_lock(&qualified);
        let _io = io_lock.lock().unwrap();
        {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return;
            };
            if entry.secondary.pending_patch_marks != 0
                || entry.secondary.patch_mark_epoch != expected_epoch
            {
                return;
            }
        }
        if let Some(path) = &path {
            match storage::chunk_store::chunk_store().remove(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    common::log_warn!(
                        "stale marker {} could not be removed: {e}; keeping index stale",
                        path.display()
                    );
                    return;
                }
            }
        }
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&tkey) else {
            return;
        };
        if entry.secondary.pending_patch_marks != 0
            || entry.secondary.patch_mark_epoch != expected_epoch
        {
            return;
        }
        entry.secondary.stale.remove(&index_id);
    }

    /// Whether `column`'s secondary index may hold a stale/missing posting; a
    /// lookup on it returns `None` so the caller decodes rows with the patch
    /// overlay instead.
    pub(crate) fn secondary_column_stale(&self, table: &str, column: &str) -> bool {
        let tkey = self.table_key(table);
        // The hot path (a table that never patched an indexed column) answers
        // from the in-memory registry without reading the catalog.
        {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return false;
            };
            if entry.secondary.stale.is_empty() {
                return false;
            }
        }
        let ids = match self.secondary_index_ids_on_column_checked(table, column) {
            Ok(ids) => ids,
            // Metadata resolution failed: do not treat the index as fresh.
            Err(_) => return true,
        };
        if ids.is_empty() {
            return false;
        }
        let tables = self.tables.lock().unwrap();
        tables
            .get(&tkey)
            .is_some_and(|entry| ids.iter().any(|id| entry.secondary.stale.contains(id)))
    }

    pub(crate) fn index_lookup(
        &self,
        table: &str,
        column: &str,
        value: &Literal,
    ) -> Option<Vec<u64>> {
        // An equality on a base column is not an equality on a function of that
        // column (`c1 = 2` says nothing about `sqrt(c1)`), so only the index
        // named by `column` may answer. A functional index is registered under
        // its expression, which is exactly the name its predicate arrives with.
        self.index_lookup_one(table, column, value)
    }

    /// Secondary index ids on `column`, preserving catalog resolution errors so
    /// a query falls back to scanning instead of treating the index as fresh.
    fn secondary_index_ids_on_column_checked(&self, table: &str, column: &str) -> Result<Vec<u64>> {
        Ok(self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))?
            .into_iter()
            .filter(|im| is_secondary_kind(&im.index_type) && im.column == column)
            .map(|im| im.id)
            .filter(|id| *id > 0)
            .collect())
    }

    /// One secondary index column's readers, or `None` when the column carries
    /// no secondary index at all.
    fn secondary_snapshot(
        &self,
        table: &str,
        tkey: &str,
        column: &str,
    ) -> Option<SecondarySnapshot> {
        // The registries are keyed by index id, so a column resolves to the
        // **first** secondary record on it - what the reference's
        // `TableIndexMeta::GetIndexBase` hands a plain predicate. `None` when
        // the column carries no secondary index at all.
        let index_id = self
            .secondary_index_ids_on_column_checked(table, column)
            .ok()?
            .into_iter()
            .next()?;
        let tables = self.tables.lock().unwrap();
        let reg = tables.get(tkey).map(|e| &e.secondary)?;
        if reg.incomplete.contains(&index_id) || reg.stale.contains(&index_id) {
            return None;
        }
        let known = reg.indexes.contains_key(&index_id)
            || reg.disk.contains_key(&index_id)
            || reg.low.contains_key(&index_id)
            || reg.sealing.contains_key(&index_id);
        if !known {
            return None;
        }
        Some(SecondarySnapshot {
            index_id,
            generation: reg.build_generation,
            disk: reg.disk.get(&index_id).cloned(),
            low: reg.low.get(&index_id).cloned(),
            tail: reg.indexes.get(&index_id).cloned(),
            declared: reg.declared_types.get(&index_id).cloned(),
            sealing: reg
                .sealing
                .get(&index_id)
                .map(|tails| tails.iter().map(Arc::clone).collect())
                .unwrap_or_default(),
        })
    }

    // Checking only `incomplete` misses a build that both started and finished
    // while the probe retained old readers and a shared, mutable tail, and a
    // patch can mark the index stale after the probe took its snapshot.
    fn secondary_probe_is_current(&self, tkey: &str, index_id: u64, generation: u64) -> bool {
        let tables = self.tables.lock().unwrap();
        tables.get(tkey).is_some_and(|entry| {
            entry.secondary.build_generation == generation
                && !entry.secondary.incomplete.contains(&index_id)
                && !entry.secondary.stale.contains(&index_id)
        })
    }

    /// Whether `column`'s secondary index (the first one, as a lookup reads it)
    /// keys a `FLOAT`/`DOUBLE` value. Such an index is read through
    /// [`float_key_range`], which widens every lookup.
    pub(crate) fn float_secondary_index(&self, table: &str, column: &str) -> bool {
        self.secondary_index_ids_on_column(table, column)
            .first()
            .is_some_and(|&id| {
                key_domain(&self.secondary_declared_type(table, id, column)) == KeyDomain::Float
            })
    }

    /// One column's (or one functional expression's) rows whose key is `value`.
    fn index_lookup_one(&self, table: &str, column: &str, value: &Literal) -> Option<Vec<u64>> {
        if self.secondary_column_stale(table, column) {
            return None;
        }
        if self.float_secondary_index(table, column) {
            // A float equality is the interval `[v, v]`, which
            // `float_key_range` widens to the keys earlier builds rounded.
            let point = Value::from_literal(value);
            return self.index_range_lookup_one(table, column, &[(point.clone(), point)]);
        }
        let tkey = self.table_key(table);
        let want = value.to_slt_string();
        // Snapshot the readers (cheap `Arc` clones) and the memory tail so the
        // table lock is not held across the row lookup. The tail's declared
        // type comes from the registry rather than the catalog: it is the one
        // the writer encoded the keys with.
        let SecondarySnapshot {
            index_id,
            generation,
            disk,
            low,
            tail: tail_index,
            declared,
            sealing,
        } = self.secondary_snapshot(table, &tkey, column)?;
        #[cfg(test)]
        SECONDARY_PROBE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook(self);
            }
        });
        let schema = self.table_schema(table).unwrap_or_default();
        let col = schema.iter().position(|c| c == column);
        let column_type = declared.clone().unwrap_or_else(|| {
            col.and_then(|ci| {
                self.column_types(table)
                    .ok()
                    .and_then(|t| t.get(ci).cloned())
            })
            .unwrap_or_default()
        });
        // A lookup whose key comparison is not guaranteed to agree with the
        // predicate must fall back to predicate evaluation instead of reporting
        // a complete (often empty) index answer. The predicate compares numbers
        // as `f64` (so integers at/above 2^53 can round together, and a numeric
        // literal against a VARCHAR cell is parsed from text), while the index
        // probes the exact ordered/hashed key.
        let domain = key_domain(&column_type);
        if domain == KeyDomain::Integer {
            let Ok(integer) = want.trim().parse::<i64>() else {
                return None;
            };
            if !integer_key_matches_predicate(&column_type, integer) {
                return None;
            }
        } else if domain == KeyDomain::Hashed && !matches!(value, Literal::Str(_)) {
            return None;
        }
        // The tail holds the column's ordered key encoding, so the probe is the
        // same `text_to_key` the writer used, not the literal's text. A tail a
        // dump has just frozen is still authoritative for the rows its chunk
        // does not cover yet.
        let tail: Vec<u64> = {
            let mut out = Vec::new();
            if let Some(declared) = &declared {
                if let Some(key) = text_to_key(declared, &want) {
                    let bytes = key.ordered_bytes();
                    if let Some(index) = &tail_index {
                        out.extend(index.lookup(&bytes));
                    }
                    for frozen in &sealing {
                        out.extend(frozen.lookup(&bytes));
                    }
                }
            }
            out
        };
        // Candidate ids from the sealed chunks and the memory tail. The
        // liveness/`want` re-check runs afterwards, over one pass of row
        // texts: asking for a row inside these loops built a block cursor and
        // decoded its block per id, which made a lookup over half a table
        // quadratic.
        let mut candidates: Vec<u64> = Vec::new();
        let mut seen: std::collections::HashSet<u64> = Default::default();
        // Sealed chunks are authoritative for the rows they cover; the memory
        // map only holds the tail written since the last dump.
        //
        // A low-cardinality column - BOOL, JSON's term index, or any column
        // created `WITH (cardinality='low')` - lives in bitmap chunks keyed by
        // the column's own ordered encoding, so the probe is the same
        // `text_to_key` the writer used. (A JSON term is not a document value, so
        // only its ranges are meaningful and those go through
        // `low_card_term_range`.)
        if let Some(segments) = &low {
            // As below: the registry's declared type is authoritative.
            let column_type = declared.clone().unwrap_or_else(|| {
                col.and_then(|ci| {
                    self.column_types(table)
                        .ok()
                        .and_then(|t| t.get(ci).cloned())
                })
                .unwrap_or_default()
            });
            if !column_type.trim().to_ascii_uppercase().starts_with("JSON") {
                if let Some(probe) = text_to_key(&column_type, &want)
                    .map(storage::secondary_lowcard::LowCardKey::Fixed)
                {
                    for (base, reader) in segments {
                        for off in reader.lookup(&probe) {
                            let id = base | u64::from(off);
                            if seen.insert(id) {
                                candidates.push(id);
                            }
                        }
                    }
                }
            }
        }
        if let Literal::Int(v) = value {
            // The registry's declared type is authoritative: the catalog lookup
            // is keyed by a qualified table name, so an unqualified `table`
            // would classify the key as a `u64` and miss every `i32` chunk.
            let ty = declared.clone().unwrap_or_else(|| {
                self.column_types(table)
                    .ok()
                    .and_then(|types| col.and_then(|c| types.get(c).cloned()))
                    .unwrap_or_default()
            });
            let ordered = integer_secondary_key(&ty, *v);
            if let Some(segments) = &disk {
                for (base, reader) in segments {
                    for off in reader.lookup(ordered) {
                        let id = base | u64::from(off);
                        if seen.insert(id) {
                            candidates.push(id);
                        }
                    }
                }
            }
        } else if let Literal::Str(_) = value {
            {
                // VARCHAR/JSON chunks store the reference's u64 key hash; a
                // DATE/TIME chunk stores the ordered day/second count, so the
                // literal text is converted the same way the writer did.
                // The declared type the registry holds is the one the writer
                // encoded with; the catalog lookup is only a fallback (it is
                // keyed by a qualified table name, so it misses a bare one).
                let column_type = declared.clone().unwrap_or_else(|| {
                    col.and_then(|ci| {
                        self.column_types(table)
                            .ok()
                            .and_then(|t| t.get(ci).cloned())
                    })
                    .unwrap_or_default()
                });
                let hashed = Key::U64(storage::secondary_segment::hash_varchar(&want));
                let temporal = temporal_key(&column_type, &want);
                if let Some(segments) = &disk {
                    for (base, reader) in segments {
                        let key = match (reader.kind(), key_domain(&column_type)) {
                            (KeyKind::I32, KeyDomain::Temporal) => match temporal {
                                Some(v) => Key::I32(v as i32),
                                None => continue,
                            },
                            (KeyKind::I64, KeyDomain::Temporal) => match temporal {
                                Some(v) => Key::I64(v),
                                None => continue,
                            },
                            // An integer column stores the value itself.
                            (KeyKind::I32, KeyDomain::Integer) => {
                                match want.trim().parse::<i64>() {
                                    Ok(v) => Key::I32(v as i32),
                                    Err(_) => continue,
                                }
                            }
                            (KeyKind::I8 | KeyKind::I16, KeyDomain::Integer) => {
                                match want.trim().parse::<i64>() {
                                    Ok(v) => integer_secondary_key(&column_type, v),
                                    Err(_) => continue,
                                }
                            }
                            (KeyKind::I64, KeyDomain::Integer) => {
                                match want.trim().parse::<i64>() {
                                    Ok(v) => Key::I64(v),
                                    Err(_) => continue,
                                }
                            }
                            _ => hashed,
                        };
                        for off in reader.lookup(key) {
                            let id = base | u64::from(off);
                            if seen.insert(id) {
                                candidates.push(id);
                            }
                        }
                    }
                }
            }
        }
        // The tail: rows inserted after the last dump.
        for id in tail {
            if seen.insert(id) {
                candidates.push(id);
            }
        }
        // The candidates are not re-checked against the stored rows here: both
        // callers apply the predicate to the rows they fetch (the scan's
        // `IndexScan` evaluator and the columnar select's filter), and a stale
        // id - a delete the index has not seen - simply fetches no row. Doing
        // it here decoded one row per candidate only to throw it away, which
        // made an indexed lookup cost the same as scanning the rows it named.
        candidates.sort_unstable();
        self.secondary_probe_is_current(&tkey, index_id, generation)
            .then_some(candidates)
    }

    /// The row ids of a range predicate the planner already pushed down: the
    /// `Secondary` evaluator carries the merged intervals, so nothing is parsed
    /// here. `None` means "not answerable from the index", and the caller keeps
    /// the full scan.
    pub(crate) fn index_scan_range_rows(
        &self,
        table: &str,
        evaluator: &planner::index_scan::IndexFilterEvaluator,
        scan_columns: &[String],
    ) -> Option<Vec<u64>> {
        let planner::index_scan::IndexFilterEvaluator::Secondary(secondary) = evaluator else {
            return None;
        };
        if secondary.json || secondary.ranges.is_empty() {
            return None;
        }
        // A single-point range is `col = v`. Deliberately left to
        // `index_lookup` above: that path predates the range read and stays
        // authoritative for equality, so the two cannot diverge. Deleting this
        // branch makes `=` take the range path, which is a behaviour change to
        // make on purpose, not by accident.
        if secondary.ranges.len() == 1 {
            let (lo, hi) = &secondary.ranges[0];
            if lo == hi {
                return None;
            }
        }
        // A functional index is registered under its *expression*
        // (`sqrt(c1)`), not under the base column the planner's `column_id`
        // names, so the evaluator's own expression decides which index answers.
        // A plain column predicate keeps the column name.
        let column = match self.functional_expression_for(table, &secondary.src_expr, scan_columns)
        {
            Some(expression) => expression,
            None => scan_columns.get(secondary.column_id)?.clone(),
        };
        self.index_range_lookup_one(table, &column, &secondary.ranges)
    }

    /// Rows whose indexed key falls in one of `ranges` (inclusive bounds,
    /// already merged by `FilterExpressionPushDown`).
    ///
    /// `INT`/`UINT` keys are the value itself, `FLOAT`/`DOUBLE` the raw value
    /// and `DATE`/`TIME`/`DATETIME`/`TIMESTAMP` the reference's ordered day (or
    /// day+second) count (`KeyKind`, matching `ConvertToOrderedType`), so all of
    /// them can be range-scanned. A `VARCHAR` key is a hash, so only an
    /// equality range is answerable; a JSON key is a term, answered by
    /// [`Self::low_card_term_range`]. Anything else returns `None`, and the
    /// caller keeps the full scan.
    pub(crate) fn index_range_lookup(
        &self,
        table: &str,
        column: &str,
        ranges: &[(Value, Value)],
    ) -> Option<Vec<u64>> {
        // `column` already names the index to read: a plain column, or the
        // expression of the functional index the predicate was pushed down for
        // (see [`Self::functional_expression_for`]). Probing every function over
        // a base column with the predicate's *value* would look up a function's
        // key range in another function's key space.
        self.index_range_lookup_one(table, column, ranges)
    }

    /// The functional index the evaluator's expression names, if the registry
    /// carries one.
    ///
    /// The planner keys a functional index by `ExtractFunctionInfo`'s spelling
    /// (`sqrt(c0)`, the column by id) while the registry keeps the catalog's
    /// text (`sqrt(c1)`), so the two are matched on the function name and on the
    /// base column the expression reads.
    pub(crate) fn functional_expression_for(
        &self,
        table: &str,
        expr: &Expr,
        scan_columns: &[String],
    ) -> Option<String> {
        let Expr::Func { name, args } = expr else {
            return None;
        };
        let Some(Expr::Column(pos)) = args.first() else {
            return None;
        };
        let base = scan_columns.get(*pos)?;
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        tables
            .get(&tkey)?
            .secondary
            .functional
            .iter()
            .find(|(_, function)| {
                function.func.eq_ignore_ascii_case(name) && &function.base == base
            })
            .map(|(expression, _)| expression.clone())
    }

    /// One column's (or one functional expression's) rows in `ranges`.
    fn index_range_lookup_one(
        &self,
        table: &str,
        column: &str,
        ranges: &[(Value, Value)],
    ) -> Option<Vec<u64>> {
        if self.secondary_column_stale(table, column) {
            return None;
        }
        let tkey = self.table_key(table);
        let schema = self.table_schema(table).unwrap_or_default();
        let col = schema.iter().position(|c| c == column);
        // Same classification as the chunk writer. The registry's declared type
        // is authoritative — it is what the writer encoded the keys with — and
        // the catalog lookup is keyed by a qualified table name, so it can miss
        // an unqualified one.
        let declared = {
            let id = self
                .secondary_index_ids_on_column(table, column)
                .into_iter()
                .next();
            let tables = self.tables.lock().unwrap();
            id.and_then(|id| {
                tables
                    .get(&tkey)
                    .and_then(|e| e.secondary.declared_types.get(&id).cloned())
            })
        };
        let column_type = declared
            .or_else(|| {
                col.and_then(|ci| {
                    self.column_types(table)
                        .ok()
                        .and_then(|types| types.get(ci).cloned())
                })
            })
            .map(|ty| ty.trim().to_ascii_uppercase())
            .unwrap_or_default();
        if column_type.is_empty() {
            return None;
        }
        let kind = secondary_key_kind(&column_type);
        if kind == KeyKind::Bytes {
            // A JSON index is low-cardinality and keyed by term, so each bound is
            // the term text itself (the planner's `$.a:i:…` range).
            return self.low_card_term_range(table, &tkey, column, ranges);
        }
        // `ConvertToHashU64`: a hashed key has no order to scan, so only an
        // *equality* range has an exact key. The reference still resolves it
        // through the chunk's lower/upper_bound pair
        // (`index_filter_evaluators_impl.cpp:770-772`), and a `<>` range is left
        // to the residual filter.
        let hashed = kind == KeyKind::U64 && key_domain(&column_type) == KeyDomain::Hashed;
        if hashed
            && ranges.iter().any(|(lo, hi)| {
                !text_index_bound_matches_predicate(lo) || !text_index_bound_matches_predicate(hi)
            })
        {
            return None;
        }
        if !hashed && key_domain(&column_type) == KeyDomain::Integer {
            // `Value::Int(i64::MIN/MAX)` are the open ends of integer ranges;
            // every other bound must be exactly comparable under the
            // predicate's `f64` coercion (and fit the column's key width).
            let lower_open = Value::Int(i64::MIN);
            let upper_open = Value::Int(i64::MAX);
            let exact_integer_bound = |bound: &Value, open: &Value| match bound {
                _ if bound == open => true,
                Value::Int(v) => integer_key_matches_predicate(&column_type, *v),
                _ => false,
            };
            if ranges.iter().any(|(lo, hi)| {
                !exact_integer_bound(lo, &lower_open) || !exact_integer_bound(hi, &upper_open)
            }) {
                return None;
            }
        }
        // Bounds: `Value::Int(i64::MIN/MAX)` for an open end of an integer
        // range and `Value::Float(±inf)` for a float one, `Value::Float` for a
        // float column and the literal's text for a date/time one. `bound_key` puts each in the chunk's own domain, and
        // `float_key_range` both ends of a float interval.
        let float = key_domain(&column_type) == KeyDomain::Float;
        let keys: Vec<(Key, Key)> = if hashed {
            let mut out = Vec::new();
            for (lo, hi) in ranges {
                let (lo_text, hi_text) = (lo.to_slt_string(), hi.to_slt_string());
                if lo_text != hi_text {
                    return None;
                }
                let key = Key::U64(storage::secondary_segment::hash_varchar(&lo_text));
                out.push((key, key));
            }
            out
        } else {
            ranges
                .iter()
                .filter_map(|(lo, hi)| {
                    let (lo, hi) = if float {
                        float_key_range(&column_type, lo, hi)?
                    } else {
                        (
                            bound_key(kind, &column_type, lo)?,
                            bound_key(kind, &column_type, hi)?,
                        )
                    };
                    (lo.order(&hi) != std::cmp::Ordering::Greater).then_some((lo, hi))
                })
                .collect()
        };
        if keys.is_empty() {
            return None;
        }
        // Snapshot the sealed readers and the memory tail (cheap `Arc` clones),
        // so the key lookups run without the table lock.
        let SecondarySnapshot {
            index_id,
            generation,
            disk,
            low,
            tail,
            sealing,
            ..
        } = self.secondary_snapshot(table, &tkey, column)?;
        #[cfg(test)]
        SECONDARY_PROBE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook(self);
            }
        });
        let mut candidates: Vec<u64> = Vec::new();
        if let Some(segments) = &disk {
            for (base, reader) in segments {
                for (start, end) in &keys {
                    for off in reader.range(*start, *end) {
                        candidates.push(base | u64::from(off));
                    }
                }
            }
        }
        // A `cardinality='low'` column lives in bitmap chunks; its keys are the
        // same ordered encoding, so the same bounds apply.
        if let Some(segments) = &low {
            for (base, reader) in segments {
                for (start, end) in &keys {
                    for off in reader.range(
                        storage::secondary_lowcard::LowCardKey::Fixed(*start),
                        storage::secondary_lowcard::LowCardKey::Fixed(*end),
                    ) {
                        candidates.push(base | u64::from(off));
                    }
                }
            }
        }
        // The tail carries the same ordered encoding as the chunks, so a bound
        // applies to it directly: one ordered slice per range, with no key
        // decoded and compared.
        for (start, end) in &keys {
            let lo = start.ordered_bytes();
            let hi = end.ordered_bytes();
            if let Some(index) = &tail {
                for (_, ids) in index.range(Some(&lo), Some(&hi)) {
                    candidates.extend_from_slice(&ids);
                }
            }
            // A frozen tail is still authoritative until its chunk is
            // registered.
            for frozen in &sealing {
                for (_, ids) in frozen.range(Some(&lo), Some(&hi)) {
                    candidates.extend_from_slice(&ids);
                }
            }
        }
        // No per-candidate row decode here, for the same reason as
        // `index_lookup`: both callers re-apply the range to the rows they
        // fetch, and a stale id contributes no row. Dedupe by sorting instead
        // of hashing every id: a 1000-row range spent 11% of the query in
        // SipHash.
        candidates.sort_unstable();
        candidates.dedup();
        self.secondary_probe_is_current(&tkey, index_id, generation)
            .then_some(candidates)
    }

    /// Term ranges over a JSON column's low-cardinality chunks.
    ///
    /// `flatten_json_terms` keeps the reference's `path:type:value` shape
    /// (`json_flattener_impl.cpp`), so a term range is a byte range over the
    /// chunk's sorted keys and the same range applies to the memory tail.
    fn low_card_term_range(
        &self,
        table: &str,
        tkey: &str,
        column: &str,
        ranges: &[(Value, Value)],
    ) -> Option<Vec<u64>> {
        use storage::secondary_lowcard::LowCardKey;
        if self.secondary_column_stale(table, column) {
            return None;
        }
        let mut terms: Vec<(Vec<u8>, Vec<u8>)> = ranges
            .iter()
            .filter_map(|(lo, hi)| match (lo, hi) {
                (Value::Str(lo), Value::Str(hi)) if lo.as_bytes() <= hi.as_bytes() => {
                    Some((lo.clone().into_bytes(), hi.clone().into_bytes()))
                }
                _ => None,
            })
            .collect();
        if terms.is_empty() {
            // The predicate produced no usable term range: the row scan fallback
            // has to answer, and it reads the document itself, so a sentinel
            // key would add nothing.
            return None;
        }
        // A document nested past the flattener's depth bound is *valid* JSON
        // whose terms were never expanded, so this index cannot prove it misses
        // the predicate. Such a row carries `OVERFLOW_TERM` instead of no term,
        // and every candidate set for the column unions that key in, which is
        // what keeps the row alive to the residual filter above the index
        // scan - the only stage that can answer it exactly.
        //
        // Only the candidate path is widened this way. The sentinel is an
        // ordinary chunk key, so a rebuild and a cold restart both preserve it
        // with no side table to recover.
        let overflow = storage::json_index::OVERFLOW_TERM.as_bytes().to_vec();
        terms.push((overflow.clone(), overflow));
        let SecondarySnapshot {
            index_id,
            generation,
            low,
            tail,
            sealing,
            ..
        } = self.secondary_snapshot(table, tkey, column)?;
        #[cfg(test)]
        SECONDARY_PROBE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook(self);
            }
        });
        let mut candidates: Vec<u64> = Vec::new();
        if let Some(segments) = &low {
            for (base, reader) in segments {
                for (lo, hi) in &terms {
                    for off in
                        reader.range(LowCardKey::Bytes(lo.clone()), LowCardKey::Bytes(hi.clone()))
                    {
                        candidates.push(base | u64::from(off));
                    }
                }
            }
        }
        for (lo, hi) in &terms {
            if let Some(index) = &tail {
                for (_, ids) in index.range(Some(lo), Some(hi)) {
                    candidates.extend_from_slice(&ids);
                }
            }
            for frozen in &sealing {
                for (_, ids) in frozen.range(Some(lo), Some(hi)) {
                    candidates.extend_from_slice(&ids);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        self.secondary_probe_is_current(tkey, index_id, generation)
            .then_some(candidates)
    }

    /// The index catalog of one scan: the columns the pruned plan reads, their
    /// declared types, and which of them carry a secondary index (C++
    /// `IndexScanBuilder` reads `new_candidate_column_index_map_`).
    pub(crate) fn index_catalog(
        &self,
        table: &str,
        columns: &[String],
    ) -> planner::index_scan::IndexCatalog {
        use planner::index_scan::{
            ColumnKind, FunctionalIndexInfo, IndexCatalog, SecondaryIndexInfo,
        };
        let key = self.table_key(table);
        let meta = self.storage.catalog.get_table_by_name(&key).ok().flatten();
        let kinds: Vec<ColumnKind> = columns
            .iter()
            .map(|column| {
                let declared = meta.as_ref().and_then(|meta| {
                    meta.columns
                        .iter()
                        .position(|name| name == column)
                        .and_then(|i| meta.types.get(i))
                });
                column_kind_of(declared.map(String::as_str).unwrap_or(""))
            })
            .collect();
        let mut catalog = IndexCatalog {
            column_names: columns.to_vec(),
            column_kinds: kinds.clone(),
            ..Default::default()
        };
        // One catalog scan for the table instead of one per column:
        // `indexes_of_table` clones metadata and takes the cache lock.
        let mut secondary_ids: std::collections::HashMap<String, u64> = Default::default();
        if let Ok(indexes) = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
        {
            for im in indexes {
                if im.id == 0
                    || !(im.index_type.eq_ignore_ascii_case("SECONDARY")
                        || im.index_type.eq_ignore_ascii_case("SECONDARYFUNCTIONAL"))
                {
                    continue;
                }
                secondary_ids.entry(im.column).or_insert(im.id);
            }
        }
        let tables = self.tables.lock().unwrap();
        if let Some(entry) = tables.get(&key) {
            for (i, column) in columns.iter().enumerate() {
                // The planner asks "does this column have a secondary index";
                // the registry is keyed by index id, so resolve the column to
                // its first secondary record (`GetIndexBase`).
                let indexed = secondary_ids.get(column).is_some_and(|id| {
                    let id = *id;
                    if entry.secondary.incomplete.contains(&id)
                        || entry.secondary.stale.contains(&id)
                    {
                        return false;
                    }
                    entry.secondary.indexes.contains_key(&id)
                        || entry.secondary.disk.contains_key(&id)
                        || entry.secondary.low.contains_key(&id)
                });
                if indexed {
                    catalog.secondary.insert(
                        column.clone(),
                        SecondaryIndexInfo {
                            column_id: i,
                            // A JSON index only exists as a term chunk; the
                            // planner needs the flag to treat `json_*`
                            // functions as its predicates
                            // (`index_scan.rs:831`).
                            json: kinds[i] == ColumnKind::Json,
                            kind: kinds[i],
                        },
                    );
                }
            }
            // A functional index answers `func(col)` predicates only: the
            // planner keys it by `ExtractFunctionInfo`'s spelling,
            // `func(c<column id>)` (`index_scan.rs:157`), and reads the base
            // column from the record. Its base column is deliberately *not*
            // registered as a secondary index - `c1 = 2` says nothing about
            // `sqrt(c1)`, and registering it made such a predicate look
            // index-answerable.
            for function in entry.secondary.functional.values() {
                let Some(pos) = columns.iter().position(|c| c == &function.base) else {
                    continue;
                };
                catalog.functional.insert(
                    format!("{}(c{})", function.func, pos),
                    FunctionalIndexInfo {
                        column: function.base.clone(),
                        kind: column_kind_of(&function.returns),
                    },
                );
            }
        }
        drop(tables);
        catalog
    }

    /// The analyzed form of every `filter_fulltext` query in `predicate`.
    ///
    /// C++ hands the query text to a `SearchDriver` built from the column's
    /// analyzer (`filter_expression_push_down_indexscanfilter_impl.cpp:980`),
    /// so the index is asked for stems, not the words as written. The planner
    /// cannot analyze anything itself - the analyzers live here - so the terms
    /// are resolved once per statement and carried in the catalog.
    ///
    /// `columns` is the bound expression's own scope: `Expr::FullText`'s index
    /// is a position in **it**, not in the table's declared column order (the
    /// scan is pruned to the columns the statement reads).
    pub(crate) fn fulltext_query_terms(
        &self,
        table: &str,
        columns: &[String],
        predicate: &expression::Expr,
    ) -> Result<Vec<planner::index_scan::FulltextTerms>> {
        if crate::engine::state::fulltext_column(predicate).is_none() {
            return Ok(Vec::new());
        }
        // Fetch the table's index records once; a per-leaf catalog lookup made
        // planning a multi-field full-text mask cost milliseconds.
        let indexes = self.storage.catalog.indexes_of_table(table)?;
        let fulltext_columns: std::collections::HashSet<&str> = indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            .map(|im| im.column.as_str())
            .collect();
        let mut hydrated = false;
        // Cache analyzer/tokenizer per (column, index) and terms per
        // (tokenizer, text): duplicate fields of one `filter_fulltext` share both.
        let mut tokenizers: std::collections::HashMap<(String, Option<String>), TextTokenizer> =
            Default::default();
        // Keyed by tokenizer so fields sharing an analyzer analyze the text once.
        let mut analyzed: Vec<(TextTokenizer, String, Vec<String>)> = Vec::new();
        let mut out = Vec::new();
        let mut pending = vec![predicate];
        while let Some(expr) = pending.pop() {
            match expr {
                expression::Expr::FullText(column, text, options) => {
                    let Some(name) = columns.get(*column).cloned() else {
                        continue;
                    };
                    // A column with no full-text index is rejected by the
                    // executor before the evaluator runs; leaving it out keeps
                    // the words as written rather than inventing an analyzer.
                    // A failed read is an error: read as no index, an indexed
                    // column kept the words as written too.
                    if !fulltext_columns.contains(name.as_str()) {
                        continue;
                    }
                    let index_opt = planner::fulltext_index_option(options).map(str::to_owned);
                    let named_record = match index_opt.as_deref() {
                        Some(index_name) => {
                            let record = indexes
                                .iter()
                                .find(|im| {
                                    im.name == index_name
                                        && im.column == name
                                        && im.index_type.eq_ignore_ascii_case("FULLTEXT")
                                })
                                .ok_or_else(|| {
                                    Error::Invalid(format!(
                                        "FULLTEXT index '{index_name}' doesn't exist on column '{name}'"
                                    ))
                                })?;
                            let has_analyzer = record
                                .options
                                .iter()
                                .any(|(key, _)| key.eq_ignore_ascii_case("analyzer"));
                            let tokenizer = if has_analyzer {
                                TextTokenizer::of_record(record, TextTokenizer::default())
                            } else {
                                TextTokenizer::of_record(record, self.index_tokenizer(table, &name))
                            };
                            Some((record.id, tokenizer))
                        }
                        None => None,
                    };
                    if !hydrated {
                        // The analyzer maps, read fallibly: a failed read left
                        // them unfilled, and the text was analyzed with the
                        // default analyzer.
                        self.try_hydrate_analyzers(table)?;
                        hydrated = true;
                    }
                    let key = (name.clone(), index_opt.clone());
                    let tokenizer = match tokenizers.get(&key) {
                        Some(tokenizer) => tokenizer.clone(),
                        None => {
                            let tokenizer = match named_record {
                                Some((_, tokenizer)) => tokenizer,
                                None => self.index_tokenizer(table, &name),
                            };
                            tokenizers.insert(key.clone(), tokenizer.clone());
                            tokenizer
                        }
                    };
                    let terms = match analyzed
                        .iter()
                        .find(|(analyzer, analyzed_text, _)| {
                            analyzer == &tokenizer && analyzed_text == text
                        })
                        .map(|(_, _, terms)| terms.clone())
                    {
                        Some(terms) => terms,
                        None => {
                            let terms = tokenize_text(text, &tokenizer);
                            analyzed.push((tokenizer.clone(), text.clone(), terms.clone()));
                            terms
                        }
                    };
                    out.push(planner::index_scan::FulltextTerms {
                        column: name,
                        text: text.clone(),
                        terms,
                        index: index_opt,
                    });
                }
                expression::Expr::And(a, b) | expression::Expr::Or(a, b) => {
                    pending.push(a);
                    pending.push(b);
                }
                expression::Expr::Not(a) => pending.push(a),
                _ => {}
            }
        }
        Ok(out)
    }

    pub(crate) fn index_name_pairs(&self, table: &str) -> Result<Vec<(String, String)>> {
        Ok(self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .map(|i| (i.column, i.name))
            .collect())
    }

    /// Dumps the sparse memory tail of one column.
    pub(crate) async fn seal_sparse_index(&self, table: &str, index_id: u64) {
        let key = self.table_key(table);
        // A table opened from disk has no BMP index registered until a query or
        // an insert materialises it, and a seal with no index seals nothing -
        // the import's `PopulateIndex` then published the block-by-block
        // fallback instead of one chunk per segment. Materialise it first.
        let missing = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .is_none_or(|e| !e.sparse.contains_key(&index_id));
        if missing {
            if let Some((column, width)) = self
                .storage
                .catalog
                .indexes_of_table(&self.qualified_table(table))
                .ok()
                .and_then(|list| list.into_iter().find(|im| im.id == index_id))
                .and_then(|im| {
                    let width = self
                        .table_schema(table)
                        .ok()
                        .and_then(|s| s.iter().position(|c| c == &im.column))
                        .and_then(|i| self.column_types(table).ok()?.get(i).cloned())
                        .map(|ty| sparse_idx_width(&ty))?;
                    Some((im.column, width))
                })
            {
                let _ = self.sparse_index_by_id(table, &column, index_id, width);
            }
        }
        let shared = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.sparse.get(&index_id).cloned());
        if let Some(shared) = shared {
            if let Err(error) = shared.write().unwrap().seal() {
                common::log_warn!("could not seal BMP index {index_id} on {table}: {error}");
            }
        }
    }

    /// Dumps the multi-vector memory tail of one column.
    pub(crate) async fn seal_multivector_index(&self, table: &str, index_id: u64) {
        let key = self.table_key(table);
        let shared = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.mv.get(&index_id).cloned());
        if let Some(shared) = shared {
            let mut guard = shared.write().unwrap();
            // An SMVE column keeps its codes in memory only, so the tail is the
            // only place they can come from. Building them here - before `seal`
            // takes the tail - is also what keeps `wants_emvb_chunk`
            // (`plaid.is_none() && smve.is_none()`) false: without this, a
            // checkpoint paid a full EMVB prefilter build over every token of
            // the column (measured: >25 min of one core on 62 k units) for an
            // index the SMVE search never consults.
            guard.build_smve();
            guard.seal();
        }
    }

    /// The comment recorded for `index` on `table`, if any.
    pub fn index_comment(&self, table: &str, index: &str) -> Option<String> {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.comments.get(index).cloned())
    }

    /// Where a secondary index's rows currently live: the unsealed memory tail
    /// per segment, and the chunks sealed into files.
    ///
    /// C++ reads the same three things through `MemIndex::GetSecondaryIndex()`
    /// (`GetBeginRowID`/`GetRowCount`), `SegmentIndexMeta::GetMemIndex()`, and
    /// `ChunkIndexMeta::GetChunkInfo`. The port had them only as test helpers
    /// reaching into `tables`; a caller checking whether a dump happened had no
    /// product way to ask.
    ///
    /// `None` when `column` carries no secondary index. A column may carry
    /// several indexes of different kinds; this describes the **secondary** one,
    /// which is the only kind with a memory tail and chunk files in this form.
    pub fn secondary_index_state(&self, table: &str, column: &str) -> Option<SecondaryIndexState> {
        let key = self.table_key(table);
        let id = self
            .secondary_index_ids_on_column(table, column)
            .into_iter()
            .next()?;
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(&key)?;
        // `begin_row_id` is `None` for a tail that holds nothing, which is the
        // same answer as "no tail": the caller asks whether a dump left rows
        // behind, and an empty tail leaves none.
        let tail = entry.secondary.indexes.get(&id).and_then(|index| {
            index.begin_row_id().map(|begin_row_id| SecondaryTail {
                begin_row_id,
                row_count: index.row_count(),
            })
        });
        let chunks = entry
            .secondary
            .disk
            .get(&id)
            .map(|chunks| {
                chunks
                    .iter()
                    .map(|(base, reader)| (*base, reader.len()))
                    .collect()
            })
            .unwrap_or_default();
        Some(SecondaryIndexState {
            index_id: id,
            tail,
            chunks,
        })
    }

    /// Where an in-memory index's unsealed rows start and how many there are:
    /// `(first row id, row count)`.
    ///
    /// Each index family keeps its tail differently - a doc map for full text,
    /// a graph per (index, segment) for HNSW, a vector list for IVF, a term map
    /// for sparse, a document map for multi-vector - but every one of them
    /// answers the same question, which is what `MemIndex::GetRowCount` reports
    /// in the reference and what a dump test needs to see before and after a
    /// seal.
    ///
    /// `kind` selects among the indexes on `column` (a column may carry an IVF
    /// and an HNSW index at once). `Secondary` goes through
    /// [`Self::secondary_index_state`]'s tail; the other kinds report their
    /// memory tail directly. `None` when the index does not exist or holds no
    /// unsealed row.
    pub fn index_tail(
        &self,
        table: &str,
        column: &str,
        kind: storage::wal::index_def::IndexType,
    ) -> Option<(u64, usize)> {
        use storage::wal::index_def::IndexType;
        if matches!(kind, IndexType::Secondary) {
            return self
                .secondary_index_state(table, column)
                .and_then(|state| state.tail)
                .map(|tail| (tail.begin_row_id, tail.row_count));
        }
        let key = self.table_key(table);
        let id = self.index_id_on_column(table, column, kind)?;
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(&key)?;
        match kind {
            IndexType::FullText => {
                let index = entry.text.get(&id)?.try_read().ok()?;
                let docs = &index.mem.docs;
                Some((*docs.keys().min()?, docs.len()))
            }
            IndexType::Hnsw => {
                // A single-segment table has exactly one graph; a multi-segment
                // one reports the lowest segment's, which is the first the
                // dump seals.
                let graph = entry
                    .hnsw_mem
                    .iter()
                    .find(|((i, _), _)| *i == id)
                    .map(|(_, g)| g)?;
                let index = graph.try_lock().ok()?;
                let rows = index.rows();
                Some((*rows.first()?, rows.len()))
            }
            IndexType::Ivf => {
                let rows = entry.ivf_mem.get(&id)?;
                Some((rows.iter().map(|(seq, _)| *seq).min()?, rows.len()))
            }
            IndexType::Bmp => {
                let index = entry.sparse.get(&id)?.read().ok()?;
                Some((*index.tail.keys().min()?, index.tail.len()))
            }
            IndexType::Emvb => {
                let index = entry.mv.get(&id)?.read().ok()?;
                Some((*index.tail.keys().min()?, index.tail.len()))
            }
            _ => None,
        }
    }

    /// [`Self::index_tail`] for a caller that already knows the index id.
    ///
    /// A column may carry two indexes of the same kind (two HNSW graphs), and
    /// `index_tail` names only the first; this addresses each one.
    pub fn index_tail_of(&self, table: &str, id: u64) -> Option<(u64, usize)> {
        let key = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(&key)?;
        if let Some(index) = entry.secondary.indexes.get(&id) {
            return index.begin_row_id().map(|begin| (begin, index.row_count()));
        }
        if let Some(graph) = entry
            .hnsw_mem
            .iter()
            .find(|((i, _), _)| *i == id)
            .map(|(_, g)| g)
        {
            let index = graph.try_lock().ok()?;
            let rows = index.rows();
            return Some((*rows.first()?, rows.len()));
        }
        if let Some(index) = entry.text.get(&id).and_then(|t| t.try_read().ok()) {
            let docs = &index.mem.docs;
            return Some((*docs.keys().min()?, docs.len()));
        }
        if let Some(rows) = entry.ivf_mem.get(&id) {
            return Some((rows.iter().map(|(seq, _)| *seq).min()?, rows.len()));
        }
        if let Some(index) = entry.sparse.get(&id).and_then(|s| s.read().ok()) {
            return Some((*index.tail.keys().min()?, index.tail.len()));
        }
        if let Some(index) = entry.mv.get(&id).and_then(|m| m.read().ok()) {
            return Some((*index.tail.keys().min()?, index.tail.len()));
        }
        None
    }

    /// The id of the index on `column` whose type is `kind`, from the catalog.
    ///
    /// The registries are keyed by index id; a caller names the column, so this
    /// resolves the one index of that kind. `None` when there is none.
    pub fn index_id_on_column(
        &self,
        table: &str,
        column: &str,
        kind: storage::wal::index_def::IndexType,
    ) -> Option<u64> {
        let wanted = crate::wal_bridge::index_type_text(kind);
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case(wanted))
            .map(|im| im.id)
    }

    /// [`Self::secondary_index_state`]'s chunks in base-row-id order.
    ///
    /// The sealed list is built by iterating a map, so its order is not part of
    /// the reference's contract; a caller comparing chunk sets asks for this.
    pub fn sorted_secondary_chunks(&self, table: &str, column: &str) -> Vec<(u64, usize)> {
        let mut chunks = self
            .secondary_index_state(table, column)
            .map(|state| state.chunks)
            .unwrap_or_default();
        chunks.sort_unstable();
        chunks
    }

    /// One segment's share of a secondary index's memory tail:
    /// `(lowest row id, row count)`.
    ///
    /// `SegmentIndexMeta::GetMemIndex()` reads exactly this per segment, which
    /// is what tells an `IMPORT` writer where its own segment's tail starts.
    /// `None` when `column` has no secondary index or `segment` holds no
    /// unsealed row.
    pub fn secondary_tail_in_segment(
        &self,
        table: &str,
        column: &str,
        segment: u32,
    ) -> Option<(u64, usize)> {
        let key = self.table_key(table);
        let id = self
            .secondary_index_ids_on_column(table, column)
            .into_iter()
            .next()?;
        let tables = self.tables.lock().unwrap();
        tables
            .get(&key)?
            .secondary
            .indexes
            .get(&id)?
            .segment_begin_and_count(segment)
    }

    /// Everything `SHOW INDEX`/`ShowIndex` reports beyond the catalog record:
    /// the index's directory, how many segments carry it, and its
    /// `BuildOtherParamsString` text.
    ///
    /// C++ `TableIndexMeta::GetTableIndexInfo` fills the same three fields from
    /// the metastore; the port kept them empty strings, which made a created
    /// index's encoding, build type and LSG config impossible to verify through
    /// the SDK (and hid a parameter change across a restart).
    ///
    /// The directory is `db_{db_id}/tbl_{table_id}/idx_{index_id}`
    /// (`TableIndexMeta::GetTableIndexDir`) - the same relative path the mirror
    /// uses under the data root. The segment count is the number of segments
    /// the index has a record for (`segment_ids_.size()`), which is what the
    /// reference prints, not the table's segment count.
    pub fn show_index_info(&self, table: &str, index: &str) -> Option<ShowIndexInfo> {
        let table = self.table_key(table);
        let im = self
            .storage
            .catalog
            .index_by_name(&table, index)
            .ok()
            .flatten()?;
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)
            .ok()
            .flatten()?;
        let db_id = self.database_id_of(&table);
        let segments = self.catalog_index_files(&table, im.id);
        let mut seen: Vec<u32> = segments.iter().map(|(seg, _, _)| *seg).collect();
        seen.sort_unstable();
        seen.dedup();
        // `TableIndexMeta::GetTableIndexInfo` prints `column_def->id_`, the
        // column's stable id - not its ordinal. The catalog keeps them in
        // `TableMeta::ids`; an older record with no ids reports nothing rather
        // than a fabricated number.
        let column_id = meta
            .columns
            .iter()
            .position(|c| c == &im.column)
            .and_then(|at| meta.ids.get(at))
            .map(u64::to_string)
            .unwrap_or_default();
        Some(ShowIndexInfo {
            store_dir: format!("db_{db_id}/tbl_{}/idx_{}", meta.id, im.id),
            segment_index_count: seen.len(),
            // A BOOL or JSON column is always built low-cardinality
            // (`NewSecondaryIndexInMem`), whatever the statement asked for, so
            // the reported text has to say what was built - not merely what the
            // options list contains. The check is by **this** index's name: a
            // column may carry two secondary indexes with different
            // cardinalities, and `secondary_low_cardinality` resolves a column
            // to the first one, which is what the builder needs but not what
            // `SHOW INDEX` asks about.
            other_parameters: {
                let base = other_params_of(&im.index_type, &im.options, || {
                    let column_type = meta
                        .columns
                        .iter()
                        .position(|c| c == &im.column)
                        .and_then(|at| meta.types.get(at))
                        .map(|t| t.trim().to_ascii_uppercase())
                        .unwrap_or_default();
                    column_type.starts_with("BOOL")
                        || column_type.starts_with("JSON")
                        || im.options.iter().any(|(key, value)| {
                            key.eq_ignore_ascii_case("CARDINALITY")
                                && value.eq_ignore_ascii_case("low")
                        })
                });
                // A spann index has runtime state worth reporting - partitions,
                // mem rows, chunks, degradation, and the query counters - and
                // `other_parameters` is the only field the RPC carries it in.
                if im.index_type.eq_ignore_ascii_case("SPANN") {
                    self.spann_telemetry_text(&table, &im, base)
                } else {
                    base
                }
            },
            column_id,
        })
    }

    /// Every file under an index's C++ mirror directory
    /// (C++ `NewTxn::GetTableIndexFilePaths`).
    pub fn index_files(&self, table: &str, index: &str) -> Vec<PathBuf> {
        let table = self.table_key(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Vec::new();
        };
        let index_id = self
            .storage
            .catalog
            .indexes_of_table(&table)
            .unwrap_or_default()
            .into_iter()
            .find(|im| im.name == index)
            .map(|im| im.id);
        let Some(index_id) = index_id else {
            return Vec::new();
        };
        let dir = self.blocks_root().join(format!(
            "db_{}/tbl_{}/idx_{index_id}",
            self.database_id_of(&table),
            meta.id
        ));
        files_under(&dir)
    }

    /// The tokeniser delimiters implied by a column's full-text analyzer:
    /// `keyword`/`whitespace` split on whitespace (`Some([])`), their
    /// `-<chars>` form splits on the listed characters, and any other analyzer
    /// uses the standard tokeniser (`None`).
    pub(crate) fn index_delims(&self, table: &str, column: &str) -> Option<Vec<char>> {
        let name = self.column_analyzer_name(table, column)?;
        // C++ `WhitespaceAnalyzer`: the delimiter set is everything after the
        // first '-' of a `keyword`/`whitespace` name, verbatim (so `-A` is the
        // uppercase byte), and empty means "split on whitespace".
        match analyzer::parse_analyzer_name(&name) {
            Ok(analyzer::AnalyzerName::Whitespace { delimiters }) => {
                Some(delimiters.chars().collect())
            }
            _ => None,
        }
    }

    /// Fills a table's analyzer maps from the catalog's index records.
    ///
    /// A reopened process starts with `analyzers`, `analyzers_by_index` and
    /// `column_index_analyzers` empty: `index_tokenizer` then fell back to the
    /// default analyzer, and an index rebuilt from the persisted rows
    /// re-tokenised every row with it. That silently changed the answer of a
    /// `ngram`/`ik`/`rag-chinese` column and dropped the doc payload of a
    /// `rankfeatures` one. Each `FULLTEXT` record keeps its analyzer in its
    /// catalog `options`, so the maps are rebuilt from there.
    ///
    /// This is also how a running process sees its own `CREATE INDEX` and
    /// `DROP INDEX` ([`Self::reload_analyzers`]), so it holds what a restart
    /// would. Those statements used to patch the maps themselves, each with
    /// its own rule: an index declared without an analyzer was recorded
    /// nowhere, so it was built and queried with the column's other index's
    /// analyzer instead of the `standard` its record names, and a dropped
    /// index's analyzer stayed the column's, so `regex()` was rewritten
    /// against a sparse-gram index that was gone.
    ///
    /// A catalog read that fails leaves the maps as they were and not marked
    /// filled, so the next reader tries again; [`Self::try_hydrate_analyzers`]
    /// reports the failure to a caller that must not go on without them.
    pub(crate) fn hydrate_analyzers(&self, table: &str) {
        let _ = self.try_hydrate_analyzers(table);
    }

    /// [`Self::hydrate_analyzers`], reporting a failed catalog read.
    ///
    /// Reading it as no records cleared maps that were right and marked them
    /// filled, so every reader after it went on without the table's analyzers
    /// until the next DDL.
    pub(crate) fn try_hydrate_analyzers(&self, table: &str) -> Result<()> {
        let key = self.table_key(table);
        let epoch = {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key.clone()).or_default();
            if entry.analyzers_loaded {
                return Ok(());
            }
            entry.analyzers_epoch
        };
        #[cfg(test)]
        if ANALYZER_READ_FAILS.with(|fails| {
            let left = fails.get();
            fails.set(left.saturating_sub(1));
            left > 0
        }) {
            return Err(Error::Invalid("injected catalog read failure".to_string()));
        }
        let metas = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))?;
        #[cfg(test)]
        if let Some(hook) = ANALYZER_FILL_HOOK.with(|slot| slot.borrow_mut().take()) {
            hook(self);
        }
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        if entry.analyzers_loaded {
            return Ok(());
        }
        // Replaced, not merged: an index dropped since the last fill must not
        // stay in them.
        entry.analyzers_by_index.clear();
        entry.column_index_analyzers.clear();
        entry.analyzers.clear();
        for meta in metas {
            if !meta.index_type.eq_ignore_ascii_case("FULLTEXT") {
                continue;
            }
            let Some(analyzer_name) = meta
                .options
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("analyzer"))
                .map(|(_, value)| value.clone())
            else {
                continue;
            };
            entry
                .analyzers_by_index
                .entry(meta.name.clone())
                .or_insert_with(|| analyzer_name.clone());
            entry
                .column_index_analyzers
                .entry(meta.column.clone())
                .or_default()
                .entry(meta.name.clone())
                .or_insert_with(|| analyzer_name.clone());
            entry
                .analyzers
                .entry(meta.column.clone())
                .or_insert_with(|| analyzer_name);
        }
        // A DDL that committed after the catalog was read leaves the flag
        // clear, so the next reader fills the maps again with it.
        entry.analyzers_loaded = entry.analyzers_epoch == epoch;
        Ok(())
    }

    /// Makes the next reader rebuild the table's analyzer maps from the
    /// catalog ([`Self::hydrate_analyzers`]): called after a DDL that adds or
    /// removes a `FULLTEXT` record has committed.
    ///
    /// A table with no entry has no maps to rebuild, and any fill in flight
    /// created the entry before it read the catalog, so nothing is missed by
    /// not creating one here (a dropped table's entry stays gone).
    pub(crate) fn reload_analyzers(&self, table: &str) {
        let key = self.table_key(table);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
            entry.analyzers_loaded = false;
            entry.analyzers_epoch = entry.analyzers_epoch.wrapping_add(1);
        }
    }

    /// [`Self::reload_analyzers`] for every table the process has maps for.
    pub(crate) fn reload_all_analyzers(&self) {
        for entry in self.tables.lock().unwrap().values_mut() {
            entry.analyzers_loaded = false;
            entry.analyzers_epoch = entry.analyzers_epoch.wrapping_add(1);
        }
    }

    /// The analyzer a query written against `column` is tokenised with.
    ///
    /// C++ `SearchDriver::GetAnalyzerName`: a query that names no `@index`
    /// walks the column's indexes in name order and takes the first analyzer
    /// that is *not* a sparse-gram one, so a regular analyzer wins whenever the
    /// column has both; only a column whose indexes are all sparse-gram falls
    /// back to one of those.
    pub(crate) fn column_analyzer_name(&self, table: &str, column: &str) -> Option<String> {
        self.hydrate_analyzers(table);
        let key = self.table_key(table);
        let guard = self.tables.lock().unwrap();
        let entry = guard.get(&key)?;
        if let Some(by_index) = entry.column_index_analyzers.get(column) {
            let mut sparsegram: Option<String> = None;
            for analyzer_name in by_index.values() {
                let is_sparsegram = matches!(
                    analyzer::parse_analyzer_name(analyzer_name),
                    Ok(analyzer::AnalyzerName::SparseGram { .. })
                );
                if !is_sparsegram {
                    return Some(analyzer_name.clone());
                }
                sparsegram.get_or_insert_with(|| analyzer_name.clone());
            }
            if sparsegram.is_some() {
                return sparsegram;
            }
        }
        entry.analyzers.get(column).cloned()
    }

    /// The tokeniser a column's full-text index uses: the delimiters
    /// `index_delims` derives plus the analyzer the index was created with.
    /// C++: `AnalyzerPool::GetAnalyzer` handed to the column's inverter.
    pub(crate) fn index_tokenizer(&self, table: &str, column: &str) -> TextTokenizer {
        let mut tokenizer = TextTokenizer::new(
            self.index_delims(table, column),
            self.index_analyzer(table, column),
        );
        tokenizer.stemmer = self.index_stemmer(table, column);
        tokenizer
    }

    /// The stemmer of a `standard-<language>` column, when the suffix selects
    /// something other than the English default (which `standard` itself and
    /// every unknown suffix keep, like the reference's if-chain).
    pub(crate) fn index_stemmer(&self, table: &str, column: &str) -> Option<analyzer::Stemmer> {
        let name = self.column_analyzer_name(table, column)?;
        let analyzer::AnalyzerName::Standard { language } =
            analyzer::parse_analyzer_name(&name).ok()?
        else {
            return None;
        };
        match analyzer::standard_stemmer(language) {
            analyzer::Stemmer::Snowball(rust_stemmers::Algorithm::English) => None,
            stemmer => Some(stemmer),
        }
    }

    /// The analyzer name a column was indexed with, when it is a family the
    /// delimiter split does not reproduce (`ik`, `rag-chinese`, `ngram`,
    /// `japanese`, …). `standard` *is* the default path and `keyword` /
    /// `whitespace` are carried by the delimiters.
    pub(crate) fn index_analyzer(&self, table: &str, column: &str) -> Option<String> {
        let name = self.column_analyzer_name(table, column)?;
        analyzer_family(&name)
    }

    /// The `FULLTEXT` record of `column` that a `filter_fulltext` names with
    /// `index=<name>` in `options`: its catalog id and the tokenizer it was
    /// created with. `None` when the options name no index; an index named on
    /// the wrong column or missing entirely is an error rather than a silent
    /// fallback to the column's default record.
    ///
    /// The `regex()` rewrite names the sparse-gram index this way
    /// (`RegexIndexRewrite`). Resolving the column instead gave the record a
    /// plain `MATCH` reads, the regular one when the column has both, which
    /// holds no n-grams, so the filter admitted no row.
    pub(crate) fn fulltext_filter_record(
        &self,
        table: &str,
        column: &str,
        options: &str,
    ) -> Result<Option<(u64, TextTokenizer)>> {
        let Some(name) = planner::fulltext_index_option(options) else {
            return Ok(None);
        };
        let record = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))?
            .into_iter()
            .find(|im| {
                im.name == name
                    && im.column == column
                    && im.index_type.eq_ignore_ascii_case("FULLTEXT")
            })
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "FULLTEXT index '{name}' doesn't exist on column '{column}'"
                ))
            })?;
        let has_analyzer = record
            .options
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("analyzer"));
        let tokenizer = if has_analyzer {
            TextTokenizer::of_record(&record, TextTokenizer::default())
        } else {
            TextTokenizer::of_record(&record, self.index_tokenizer(table, column))
        };
        Ok(Some((record.id, tokenizer)))
    }

    /// Rejects a `filter_fulltext` naming a `FULLTEXT` index missing from its column.
    pub(crate) fn validate_fulltext_filter_indexes(
        &self,
        table: &str,
        filter: &Expr,
    ) -> Result<()> {
        let columns = self.table_schema(table)?;
        for (column, index) in crate::engine::state::fulltext_columns_with_index(filter) {
            let Some(index_name) = index else {
                continue;
            };
            let Some(name) = columns.get(column) else {
                return Err(Error::Invalid(
                    "filter_fulltext names no column of the table".into(),
                ));
            };
            self.fulltext_filter_record(table, name, &format!("index={index_name}"))?;
        }
        Ok(())
    }
}

impl TextTokenizer {
    /// The tokeniser **one catalog record** was created with, read from the
    /// record itself; `fallback` when the record names no analyzer.
    ///
    /// All three settings - analyzer family, delimiters, stemmer - come from
    /// the same record, so a column with two `FULLTEXT` indexes tokenises each
    /// one the way it was declared. Deriving the delimiters or the stemmer from
    /// the column instead (`index_delims` / `index_stemmer`) gave a second
    /// record with a different analyzer the *first* record's settings, so its
    /// postings did not follow its own declaration. Reading it through the
    /// table's analyzer maps instead tied an index build to a fill of those
    /// maps: a fill that failed left them empty, and the index was built with
    /// the default analyzer.
    pub(crate) fn of_record(record: &IndexMeta, fallback: TextTokenizer) -> Self {
        record
            .options
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("analyzer"))
            .map_or(fallback, |(_, name)| Self::from_analyzer_name(name))
    }

    pub(crate) fn from_analyzer_name(name: &str) -> Self {
        let mut tokenizer = Self::default();
        match analyzer::parse_analyzer_name(name) {
            Ok(analyzer::AnalyzerName::Whitespace { delimiters }) => {
                tokenizer.delims = Some(delimiters.chars().collect());
            }
            Ok(analyzer::AnalyzerName::Standard { language }) => {
                let stemmer = analyzer::standard_stemmer(language);
                if !matches!(
                    stemmer,
                    analyzer::Stemmer::Snowball(rust_stemmers::Algorithm::English)
                ) {
                    tokenizer.stemmer = Some(stemmer);
                }
            }
            Ok(_) => tokenizer.analyzer = Some(name.to_owned()),
            Err(_) => {}
        }
        tokenizer
    }
}

impl Engine {
    /// `WalCmdDumpIndexV2` per index over `segment`: the chunk the dump that
    /// runs inside the import/compaction transaction produced
    /// (`ImportTxnStore::ToWalEntry`, `base_txn_store_impl.cpp:387`).
    ///
    /// The reference fills the chunk info from `ChunkIndexMetaInfo`, which only
    /// a full-text dump populates (`base_name` = the chunk's `ft_<base>` and
    /// `term_count`); the other kinds leave it empty. `index_size` is 0 in both.
    /// `table_key` is the table's catalog key, and empty for a compaction
    /// (`CompactTxnStore` never sets it).
    pub(crate) async fn dump_index_commands(
        &self,
        table: &str,
        segment: u32,
        rows: usize,
        table_key: &str,
    ) -> Result<Vec<storage::WalCmd>> {
        let meta = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let mut indexes = self.storage.catalog.indexes_of_table(table)?;
        indexes.sort_by_key(|im| im.id);
        let (db_name, table_name) = split_table_name(table);
        let db_id = self.database_id_of(table).to_string();
        let table_id = meta.id.to_string();
        let base_row_id = ((segment as u64) << 32) as usize;
        let mut out = Vec::with_capacity(indexes.len());
        for im in indexes {
            let fulltext = im.index_type.eq_ignore_ascii_case("FULLTEXT");
            let (base_name, term_count) = if fulltext {
                (
                    format!("ft_{base_row_id:016x}"),
                    self.text_term_count(table, &im.column).await,
                )
            } else {
                (String::new(), 0)
            };
            out.push(storage::WalCmd::DumpIndex {
                db_name: db_name.clone(),
                db_id: db_id.clone(),
                table_name: table_name.clone(),
                table_id: table_id.clone(),
                index_name: im.name.clone(),
                index_id: im.id.to_string(),
                segment_id: segment,
                chunk_infos: vec![storage::wal_entry::WalChunkIndexInfo {
                    chunk_id: 0,
                    base_name,
                    base_row_id: storage::wal_entry::WalRowId::new(segment, 0),
                    row_count: rows as u32,
                    term_count,
                    index_size: 0,
                    deprecate_ts: u64::MAX,
                }],
                deprecate_ids: Vec::new(),
                table_key: table_key.to_string(),
            });
        }
        Ok(out)
    }

    /// Seals every tail of `only` (or of every table when `None`).
    ///
    /// Only reached under `hard` pressure: the normal path seals one index per
    /// breach because a table with several indexes would otherwise spend a
    /// transaction per index on every write. Under memory pressure that trade
    /// flips - one transaction per tail is cheaper than being over the hard line.
    pub(crate) async fn dump_every_table_index(&self, only: Option<&str>) {
        let indexes = match only {
            Some(table) => self
                .storage
                .catalog
                .indexes_of_table(table)
                .unwrap_or_default(),
            None => self.storage.catalog.list_indexes().unwrap_or_default(),
        };
        for im in indexes {
            if self.index_has_memory_tail(&im.table, &im) == TailState::Empty {
                continue;
            }
            if self.index_memory_bytes(&im.table, im.id, &im.index_type) == 0 {
                continue;
            }
            let _ = self.dump_index_transaction(&im.table, &im.name).await;
        }
    }

    /// The indexes whose recall stayed below target long enough to suggest a
    /// rebuild (`SPANN_DESIGN.md` §11.3 item 4, §9.4's rebuild is the fix).
    ///
    /// Returned rather than logged because there is no operator surface for it
    /// yet: the `SHOW` variable list and the index listing both mirror the
    /// reference's wire format, and this counter has no counterpart there.
    pub fn rebuild_suggested(&self) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = self
            .context
            .recall
            .lock()
            .map(|monitors| {
                monitors
                    .iter()
                    .filter(|(_, monitor)| monitor.rebuild_suggested())
                    // An index id is only unique within its table, so both halves
                    // are reported; the caller's list is a diagnostic.
                    .map(|((table, id), _)| (table.clone(), *id))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_unstable();
        out
    }

    /// One index's in-memory footprint, for picking the largest to dump.
    ///
    /// Narrower than [`Self::memindex_bytes_of`] on purpose: that one also
    /// counts the unsealed rows and the secondary/IVF tails, which this dump
    /// cannot release.
    pub(crate) fn index_memory_bytes(&self, table: &str, index_id: u64, index_type: &str) -> usize {
        let tkey = self.table_key(table);
        let kind = index_type.trim();
        if is_secondary_kind(kind) {
            // The secondary registry stays keyed by column: the reference keeps
            // one secondary index per (column, kind), and a column carries one.
            let tables = self.tables.lock().unwrap();
            return tables
                .get(&tkey)
                .and_then(|entry| entry.secondary.indexes.get(&index_id))
                .map(|index| index.approx_bytes())
                .unwrap_or(0);
        }
        if kind.eq_ignore_ascii_case("HNSW") {
            // Two figures, and the larger wins. `index_pending_bytes` is what
            // the **write** path charges (Q8-quantised vectors, the same number
            // `note_hnsw_insert` adds); the tail's own `mem_usage` is what a seal
            // would actually release. A graph built by `CREATE INDEX` over an
            // existing table charges nothing, so before `IndexMaintainer` it
            // looked empty here and no quota could ever release it.
            let (charged, tail) = {
                let tables = self.tables.lock().unwrap();
                match tables.get(&tkey) {
                    Some(entry) => (
                        entry
                            .index_pending_bytes
                            .get(&index_id)
                            .copied()
                            .unwrap_or(0),
                        entry
                            .hnsw_mem
                            .iter()
                            .find(|((id, _), _)| *id == index_id)
                            .map(|(_, m)| std::sync::Arc::clone(m)),
                    ),
                    None => (0, None),
                }
            };
            let held = tail
                .and_then(|m| {
                    m.try_lock()
                        .ok()
                        .map(|guard| guard.maintainer().pending_bytes())
                })
                .unwrap_or(0);
            return charged.max(held);
        }
        if kind.eq_ignore_ascii_case("IVF") {
            let tables = self.tables.lock().unwrap();
            return tables
                .get(&tkey)
                .and_then(|entry| entry.ivf_mem.get(&index_id))
                .map(|rows| {
                    rows.first()
                        .map(|(_, v)| rows.len() * v.len() * std::mem::size_of::<f32>())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
        }
        // The handles are cloned out before any index lock is taken: holding a
        // read guard while fetching would close the `tables` -> index cycle
        // `Engine::text_index_for` documents.
        if kind.eq_ignore_ascii_case("SPANN") {
            // Both forms the ledger already counts: the write-time tail
            // (`spann_mem`) and a published tree that is still `Memory`. A
            // `File` handle reports 0 (its slots are page cache). Without this
            // branch the figure fell through to the multi-vector reader and
            // returned 0, so `dump_every_table_index` skipped every SPANN index
            // (`== 0 -> continue`) and its tail could never be released by a
            // quota breach.
            let (tail, published) = {
                let tables = self.tables.lock().unwrap();
                let Some(entry) = tables.get(&tkey) else {
                    return 0;
                };
                (
                    entry.spann_mem.get(&index_id).cloned(),
                    entry.spann.get(&index_id).cloned(),
                )
            };
            return tail.map(|t| t.mem_usage()).unwrap_or(0)
                + published.map(|h| h.mem_usage()).unwrap_or(0);
        }
        let (text, sparse, mv) = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return 0;
            };
            (
                entry.text.get(&index_id).cloned(),
                entry.sparse.get(&index_id).cloned(),
                entry.mv.get(&index_id).cloned(),
            )
        };
        if kind.eq_ignore_ascii_case("fulltext") {
            return text
                .and_then(|index| index.try_read().ok().map(|guard| guard.mem.mem_used()))
                .unwrap_or(0);
        }
        if kind.eq_ignore_ascii_case("bmp") || kind.eq_ignore_ascii_case("sparse") {
            return sparse
                .and_then(|index| {
                    index
                        .read()
                        .ok()
                        .map(|guard| guard.memory_bytes_try().unwrap_or(guard.tail_bytes))
                })
                .unwrap_or(0);
        }
        mv.and_then(|index| index.read().ok().map(|guard| guard.tail_bytes))
            .unwrap_or(0)
    }

    /// Dumps every in-memory index (the body of the reference's dump task).
    ///
    /// The reference dumps each index inside a transaction of its own
    /// (`DumpIndexProcessor::DoDump` -> `kDumpMemIndex`), so the chunk it
    /// seals names that transaction's commit ts and rides in its WAL entry.
    /// Each dump seals its own tail ([`Self::seal_index_tail`]) under
    /// `flush_lock`, and an index with an empty tail is skipped without
    /// spending a timestamp.
    pub(crate) async fn dump_all_memory_indexes(&self) {
        // Serial on purpose. A caller may hold a table's bottom gate (a
        // test helper, `FLUSH` with dumps on), so handing each index to a pool
        // and waiting (`pool.install`) deadlocks: the worker needs the gate its
        // caller is holding. The sweep is per-index work on one table's
        // indexes, not the whole directory, so the serial form is what the call
        // sites can afford.
        let indexes = self.storage.catalog.list_indexes().unwrap_or_default();
        for im in indexes {
            let _ = self.dump_index_transaction(&im.table, &im.name).await;
        }
        // The dumps released tails: fold that into the engine-wide total so the
        // quota sees it without a second scan.
        self.recompute_memindex_total();
    }

    /// Dumps only the secondary indexes' tails, one `DumpMemIndex` transaction
    /// each.
    ///
    /// The trade is the opposite of a vector index's, which is why this is not
    /// [`Self::dump_all_memory_indexes`]. A secondary tail is a key-to-rows map
    /// (kilobytes for tens of thousands of keys, no row is read to seal it),
    /// and sealing it is what lets the next open skip
    /// [`Self::index_secondary_gap`]'s scan of the whole table. A multi-vector
    /// tail costs ~64 ms per unit to seal because the dump rebuilds that index
    /// from the rows, against ~1-2 ms per unit for
    /// [`Self::recover_mem_index`] to rebuild the same rows on the next open, so
    /// those tails stay in memory.
    ///
    /// A host that never dumps anything - an embedded engine whose lifetime is
    /// one command - therefore has one shutdown step that is cheap and one
    /// that is not, and only the cheap one belongs on the way out.
    pub async fn dump_secondary_indexes(&self) {
        let indexes = self.storage.catalog.list_indexes().unwrap_or_default();
        for im in indexes {
            if is_secondary_kind(&im.index_type) {
                let _ = self.dump_index_transaction(&im.table, &im.name).await;
            }
        }
        self.recompute_memindex_total();
    }

    pub(crate) fn memindex_capacity(&self) -> usize {
        self.context
            .memindex_capacity
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// C++ `AppendMemIndex`: after a write batch, dump every HNSW memory
    /// segment that has reached `mem_index_capacity` rows. This is the row
    /// bound the reference uses to keep an index's memory footprint constant
    /// on a long import, independently of the byte quota.
    pub(crate) async fn dump_hnsw_over_capacity(&self, table: &str) {
        let capacity = self.memindex_capacity();
        if capacity == 0 {
            return;
        }
        let tkey = self.table_key(table);
        // `(index id, segment)` of the graphs that are over the bound. The
        // segment is kept: what a dump may clear is decided per segment below.
        let full: Vec<(u64, u32)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .map(|e| {
                    e.hnsw_mem
                        .iter()
                        .filter(|(_, m)| m.try_lock().map(|g| g.len() >= capacity).unwrap_or(false))
                        .map(|((id, seg), _)| (*id, *seg))
                        .collect()
                })
                .unwrap_or_default()
        };
        if full.is_empty() {
            return;
        }
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return;
        };
        let mut dumped = false;
        for im in indexes {
            if !im.index_type.eq_ignore_ascii_case("HNSW")
                || !full.iter().any(|(id, _)| *id == im.id)
            {
                continue;
            }
            // `write_hnsw_chunk`, not `dump_hnsw_index`: the rewrites say which
            // segments actually reached a chunk file.
            let Ok((_, rewrites)) = self
                .write_hnsw_chunk(&im.table, &im.name, true, false)
                .await
            else {
                continue;
            };
            let done: std::collections::HashSet<u32> = rewrites.iter().map(|r| r.segment).collect();
            if done.is_empty() {
                continue;
            }
            dumped = true;
            // `index_pending_bytes` is the whole index's charge, so it may only
            // drop to zero when every over-capacity segment made it into a chunk.
            let all = full
                .iter()
                .filter(|(id, _)| *id == im.id)
                .all(|(_, seg)| done.contains(seg));
            // Only the segments the dump emptied into a chunk. Clearing the
            // whole index was wrong: a segment `write_hnsw_chunk` skipped - its
            // graph was locked by a reader (`try_lock`), or its recorded chunk
            // already looked like it covered the segment - kept its rows nowhere
            // else once this cleared it, and they stayed unanswerable
            // (`ix_31: HNSW self-query 1168` missing on every retry, with
            // `COUNT(*)` and `SUM(id)` exact).
            self.release_hnsw_memory(table, im.id, Some(&done));
            if all {
                let mut tables = self.tables.lock().unwrap();
                if let Some(e) = tables.get_mut(&tkey) {
                    e.index_pending_bytes.insert(im.id, 0);
                }
            }
        }
        // A dump builds the new chunk's graph and buffers while the old graph is
        // still mapped; on the insert path that transient is what made RSS jump
        // by ~1 GB on the batch that crossed `mem_index_capacity`, and it never
        // came back (mimalloc keeps freed pages, and its purge timer only runs
        // for segments). Purge it here, on the thread that allocated it.
        if dumped {
            storage::trim_allocator();
        }
    }

    /// The row bound for BMP and PLAID, the counterpart of
    /// [`Self::dump_hnsw_over_capacity`].
    ///
    /// Neither kind had one (`docs/checkpoint.md` §3.1): their tails grew until
    /// the byte quota or a watermark came due, and on a server the quota is the
    /// only trigger that ever fires. A PLAID tail is the worse case for the same
    /// row count - it holds one vector per token and a dump rebuilds the index -
    /// so the bound matters more here, not less.
    pub(crate) async fn dump_sparse_and_multivector_over_capacity(&self, table: &str) {
        let capacity = self.memindex_capacity();
        if capacity == 0 {
            return;
        }
        let tkey = self.table_key(table);
        let (sparse_full, mv_full) = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return;
            };
            // `try_read`, like the HNSW probe above: a write that holds the tail
            // is already doing what this function would ask for, and waiting
            // here would put a lock the write path owns in front of the commit.
            let sparse: Vec<u64> = entry
                .sparse
                .iter()
                .filter(|(_, index)| {
                    index
                        .try_read()
                        .map(|guard| guard.tail.len() >= capacity)
                        .unwrap_or(false)
                })
                .map(|(id, _)| *id)
                .collect();
            let mv: Vec<u64> = entry
                .mv
                .iter()
                .filter(|(_, index)| {
                    index
                        .try_read()
                        .map(|guard| guard.tail.len() >= capacity)
                        .unwrap_or(false)
                })
                .map(|(id, _)| *id)
                .collect();
            (sparse, mv)
        };
        if sparse_full.is_empty() && mv_full.is_empty() {
            return;
        }
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return;
        };
        for im in indexes {
            let bmp = im.index_type.eq_ignore_ascii_case("BMP")
                || im.index_type.eq_ignore_ascii_case("SPARSE");
            let mv_kind = im.index_type.eq_ignore_ascii_case("PLAID")
                || im.index_type.eq_ignore_ascii_case("SMVE");
            if !((bmp && sparse_full.contains(&im.id)) || (mv_kind && mv_full.contains(&im.id))) {
                continue;
            }
            // The **dump transaction**, not the chunk writer: it seals this
            // kind's tail (a BMP spill for one, a row list for the other) and
            // releases it. `write_plaid_index` alone leaves the tail in place,
            // so the next statement would dump the same rows again.
            let _ = self.dump_index_transaction(&im.table, &im.name).await;
        }
        self.recompute_memindex_total();
    }

    /// The declared dimension of `column`, or `0` when it is not a vector.
    pub(crate) fn spann_dims_of(&self, table: &str, column: &str) -> usize {
        self.table_schema(table)
            .ok()
            .and_then(|schema| schema.iter().position(|name| name.as_str() == column))
            .and_then(|at| {
                self.column_types(table)
                    .ok()
                    .and_then(|types| types.get(at).cloned())
            })
            .and_then(|type_text| crate::engine::types::type_dim(&type_text))
            .unwrap_or(0)
    }

    /// Builds one index's tree over the table's live rows and installs it.
    ///
    /// The single entry point used by `CREATE INDEX`, compaction and a restart
    /// that finds no chunk: all three want "the tree over the live rows". The
    /// build is the out-of-core one, so the peak is the tree (208 B/row), not
    /// the column. The tree is **in memory** - the next checkpoint publishes it
    /// as the segment's `chunk_{n}.idx` and swaps this handle for the file
    /// form, exactly like a HNSW memory segment.
    pub(crate) fn rebuild_one_spann(
        &self,
        table: &str,
        im: &catalog::IndexMeta,
        segments: Option<&std::collections::HashSet<u32>>,
    ) -> Option<std::sync::Arc<crate::spann_mem::SpannHandle>> {
        let table = self.qualified_table(table);
        if self.spann_dims_of(&table, &im.column) == 0 {
            return None;
        }
        let options = crate::spann_mem::options_from(&im.options).ok()?;
        let column = self.spann_column_of(&table, im.id).ok()?;
        // Live segments only. In compaction, the source segments are dropped
        // at `compact_ts`, but the compaction's own bottom half still reads
        // below it and would see their blocks.
        let built = self.spann_build_in(&table, column, options, segments)?;
        Some(std::sync::Arc::new(crate::spann_mem::SpannHandle::Memory(
            std::sync::Arc::new(built),
        )))
    }

    /// Rebuilds every SPANN index of `table` over the given segments (all live
    /// ones when `segments` is `None`).
    ///
    /// Compaction calls this after the merge renumbered every row, and passes
    /// the surviving segments: the sources are dropped at `compact_ts`, but the
    /// bottom half that calls this still reads below it and would otherwise fold
    /// their rows in again. The rebuilt tree stays in memory; the checkpoint
    /// that follows publishes each segment's chunk.
    pub(crate) fn rebuild_spann_in(
        &self,
        table: &str,
        segments: Option<&std::collections::HashSet<u32>>,
    ) -> common::Result<()> {
        let qualified = self.qualified_table(table);
        let tkey = self.table_key(table);
        let live: std::collections::HashSet<u32>;
        let segments = match segments {
            Some(segments) => segments,
            None => {
                live = self
                    .segment_row_counts(&qualified)
                    .into_iter()
                    .map(|(segment, _)| segment)
                    .collect();
                &live
            }
        };
        let indexes = self.storage.catalog.indexes_of_table(&qualified)?;
        for im in indexes
            .iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("SPANN"))
        {
            if let Some(handle) = self.rebuild_one_spann(&qualified, im, Some(segments)) {
                self.tables
                    .lock()
                    .unwrap()
                    .entry(tkey.clone())
                    .or_default()
                    .spann
                    .insert(im.id, handle);
            }
        }
        Ok(())
    }

    fn spann_column_of(&self, table: &str, index_id: u64) -> common::Result<usize> {
        let indexes = self.storage.catalog.indexes_of_table(table)?;
        let im = indexes
            .iter()
            .find(|im| im.id == index_id && im.index_type.eq_ignore_ascii_case("SPANN"))
            .ok_or_else(|| {
                common::Error::Invalid(format!("spann index {index_id} not found on '{table}'"))
            })?;
        let schema = self.table_schema(table)?;
        schema
            .iter()
            .position(|column| column == &im.column)
            .ok_or_else(|| common::Error::Invalid(format!("unknown column '{}'", im.column)))
    }

    pub(crate) async fn dump_spann_over_capacity(&self, table: &str) {
        let tkey = self.table_key(table);
        // Cheap gate first: a table with nothing queued pays one map lookup
        // instead of a catalog read.
        let pending: Vec<(u64, usize)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .map(|entry| {
                    entry
                        .spann_mem
                        .iter()
                        .filter(|(_, tail)| tail.len() > 0)
                        .map(|(id, tail)| (*id, tail.len()))
                        .collect()
                })
                .unwrap_or_default()
        };
        if pending.is_empty() {
            return;
        }
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return;
        };
        let mut victims: Vec<(String, String)> = Vec::new();
        for im in indexes {
            if !im.index_type.eq_ignore_ascii_case("SPANN") {
                continue;
            }
            let Some(rows) = pending.iter().find(|(id, _)| *id == im.id).map(|(_, n)| *n) else {
                continue;
            };
            let Ok(opts) = crate::spann_mem::options_from(&im.options) else {
                continue;
            };
            // One dump costs a whole segment's tree, so the tail waits for the
            // same `mem_index_capacity` bound the other indexes use.
            if rows >= crate::spann_mem::mem_dump_threshold(&opts) {
                victims.push((im.table.clone(), im.name.clone()));
            }
        }
        for (table, index) in victims {
            // A failed dump leaves the rows in the mem index: they are still
            // visible (the query merges the tail), so the statement that
            // triggered it has nothing to undo.
            if self.dump_index_transaction(&table, &index).await.is_ok() {
                storage::trim_allocator();
            }
        }
    }

    /// C++ `AppendMemIndex`: after a write batch, dump every secondary memory
    /// tail that reached `mem_index_capacity` rows. This is the row bound the
    /// reference applies at the end of the batch (the sibling of
    /// [`Self::dump_hnsw_over_capacity`]).
    pub(crate) async fn dump_secondary_over_capacity_after_commit(&self, table: &str) {
        let full = self.secondary_columns_over_capacity(table);
        if full.is_empty() {
            return;
        }
        // Non-blocking on purpose. This runs in a commit's **bottom half**, i.e.
        // while that commit owns the table's bottom gate, and a checkpoint takes
        // `flush_lock` for writing *before* it asks for the same gate. Waiting
        // for the read here therefore closes a cycle - commit -> flush_lock,
        // checkpoint -> bottom gate - and the two threads park forever with no
        // error: a 5000-row insert stalled on its third batch, right after a
        // background checkpoint started. A skipped seal is harmless: the tail
        // stays in memory (rows are in the blocks and the WAL), the next insert
        // after the checkpoint retries, and the sealed copy a later dump writes
        // covers the same rows.
        let Ok(_serial) = self.storage.flush_lock.try_read() else {
            return;
        };
        // Only this table's full columns: sealing every table's every index
        // made one insert's dump cost the whole catalog, and a suite with a
        // thousand tables spent the run inside `list_indexes`.
        let table = table.to_owned();
        let _ = self
            .flush_leaf(move |engine| {
                let indexes = engine
                    .storage
                    .catalog
                    .indexes_of_table(&table)
                    .unwrap_or_default();
                for id in full {
                    let Some(meta) = indexes.iter().find(|meta| meta.id == id) else {
                        continue;
                    };
                    let _ = engine.seal_secondary_tail_blocking(&table, meta.id);
                }
                storage::trim_allocator();
                Ok(())
            })
            .await;
    }

    /// The secondary-index columns of `table` whose memory tail reached the
    /// configured capacity, and therefore have to be sealed.
    fn secondary_columns_over_capacity(&self, table: &str) -> Vec<u64> {
        let capacity = self.memindex_capacity();
        if capacity == 0 {
            return Vec::new();
        }
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&tkey) else {
            return Vec::new();
        };
        entry
            .secondary
            .indexes
            .iter()
            .filter(|(_, index)| index.row_count() >= capacity)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Test-only: a secondary index's row-capacity dump.
    ///
    /// The production trigger for this bound no longer runs from the commit
    /// path's byte-quota hook, so a test that wants the capacity behaviour asks
    /// for it directly.
    #[cfg(test)]
    pub(crate) async fn dump_secondary_over_capacity(&self, table: &str) {
        let full = self.secondary_columns_over_capacity(table);
        if full.is_empty() {
            return;
        }
        for id in full {
            self.seal_secondary_index(table, id).await;
        }
    }

    /// Seals one secondary index's tail, taking `flush_lock` exclusively.
    /// Test-only: reached only through [`Self::dump_secondary_over_capacity`].
    #[cfg(test)]
    pub(crate) async fn seal_secondary_index(&self, table: &str, index_id: u64) {
        let _serial = self.storage.flush_lock.write().await;
        self.seal_secondary_indexes_of(table, index_id);
    }
}

/// The row ranges an index's sealed chunks cover, sorted and merged into
/// disjoint ascending intervals.
///
#[cfg(test)]
mod coverage_tests {
    use super::*;
    #[test]
    fn only_a_segment_local_prefix_can_be_recovered() {
        let base = 1u64 << 32;
        let prefix = |ranges: &[(u64, u64)]| {
            let mut entries: Vec<_> = ranges
                .iter()
                .enumerate()
                .map(|(id, &(base_row_id, row_count))| {
                    (
                        id as u64,
                        catalog::layout::ChunkInfo {
                            base_row_id,
                            row_count,
                            ..Default::default()
                        },
                    )
                })
                .collect();
            chunk_prefix(1, &mut entries, 8)
        };
        assert_eq!(prefix(&[]), Ok(0));
        assert_eq!(prefix(&[(base + 3, 2), (base, 3)]), Ok(5));
        for invalid in [
            vec![(base + 1, 2)],
            vec![(base, 2), (base + 3, 1)],
            vec![(base, 4), (base + 3, 1)],
            vec![(0, 3)],
            vec![(base, u64::MAX)],
            vec![(base, 9)],
            vec![(base, 0)],
        ] {
            assert!(prefix(&invalid).is_err(), "{invalid:?}");
        }
    }
}

/// Where a secondary index's rows live right now.
///
/// Returned by [`Engine::secondary_index_state`]; `SHOW INDEX` reports the
/// chunk list from the same records, and a dump test needs to see the memory
/// tail empty and the chunk appear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecondaryIndexState {
    /// The registry key the secondary index is filed under.
    pub index_id: u64,
    /// Rows written since the last chunk dump (`MemIndex`), or `None` when the
    /// index has no memory tail at all.
    pub tail: Option<SecondaryTail>,
    /// Chunks already sealed into files: `(base row id, row count)`, in the
    /// order the disk readers were built (not sorted).
    pub chunks: Vec<(u64, usize)>,
}

/// A secondary index's unsealed memory tail (`MemIndex::GetSecondaryIndex`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecondaryTail {
    /// `GetBeginRowID`: the first row id the tail holds.
    pub begin_row_id: u64,
    /// `GetRowCount`: how many rows the tail holds.
    pub row_count: usize,
}

/// The three `TableIndexInfo` fields `ShowIndex` reports but the catalog record
/// does not hold verbatim.
pub struct ShowIndexInfo {
    /// `TableIndexInfo::index_entry_dir_`.
    pub store_dir: String,
    /// `TableIndexInfo::segment_index_count_`.
    pub segment_index_count: usize,
    /// `TableIndexInfo::index_other_params_`, i.e. the reference's
    /// `IndexBase::BuildOtherParamsString`.
    pub other_parameters: String,
    /// `TableIndexInfo::index_column_ids_`: the indexed column's catalog id
    /// (`column_def->id_`), as text.
    pub column_id: String,
}

/// C++ `IndexBase::BuildOtherParamsString` for the index kinds this port
/// stores options for (`index_{hnsw,bmp,full_text,secondary}_impl.cpp`).
///
/// The text is user-facing: `ShowIndex` returns it unchanged and the manual
/// acceptance run uses it to confirm that both engines built with one
/// parameter set, so the spelling and spacing follow the reference exactly.
/// A kind with no `BuildOtherParamsString` override (secondary functional,
/// EMVB, PLAID, SMVE) reports the empty string, as the base class does.
///
/// `low_cardinality` answers the *effective* cardinality for a secondary
/// index, which is not always what the options said: the builder forces the
/// low-cardinality store for BOOL and JSON columns.
fn other_params_of(
    index_type: &str,
    options: &[(String, String)],
    low_cardinality: impl FnOnce() -> bool,
) -> String {
    let opt = |name: &str| -> Option<&str> {
        options
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().trim_matches(|c| c == '\'' || c == '"'))
    };
    match index_type.to_ascii_uppercase().as_str() {
        "HNSW" => {
            let metric = match opt("METRIC").unwrap_or("l2").to_ascii_lowercase().as_str() {
                "cosine" => "cosine",
                "ip" => "ip",
                _ => "l2",
            };
            let encode = match opt("ENCODE")
                .unwrap_or("plain")
                .to_ascii_lowercase()
                .as_str()
            {
                "lvq" => "lvq",
                "rabitq" => "rabitq",
                _ => "plain",
            };
            let m: u64 = opt("M").and_then(|v| v.parse().ok()).unwrap_or(16);
            let ef: u64 = opt("EF_CONSTRUCTION")
                .and_then(|v| v.parse().ok())
                .unwrap_or(200);
            let mut text = format!(
                "metric = {metric}, encode_type = {encode}, M = {m}, ef_construction = {ef}"
            );
            // `if (lsg_config_)`: present exactly when the statement set it.
            if let Some(config) = opt("LSG_CONFIG").and_then(index::lsg::LsgConfig::parse) {
                text.push_str(&format!(", lsg_config = {config}"));
            }
            text
        }
        "BMP" => {
            let block_size: u64 = opt("BLOCK_SIZE").and_then(|v| v.parse().ok()).unwrap_or(0);
            let compress = if opt("COMPRESS_TYPE")
                .map(|v| v.eq_ignore_ascii_case("raww") || v.eq_ignore_ascii_case("raw"))
                .unwrap_or(false)
            {
                "raw"
            } else {
                "compress"
            };
            format!("block_size = {block_size}, compress_type = {compress}")
        }
        "FULLTEXT" => format!("analyzer = {}", opt("ANALYZER").unwrap_or("")),
        "SECONDARY" | "" => {
            let low = low_cardinality();
            format!("cardinality = {}", if low { "low" } else { "high" })
        }
        _ => String::new(),
    }
}

/// The commit ts a chunk record written on the **current call** carries.
///
/// Normally `current_ts()`. An import records its chunks inside its own
/// transaction, before that transaction has been applied, so `current_ts()`
/// there is still the *previous* commit - the reference's `AddChunkIndexID1`
/// under `TxnState::kStarted` stores the value the transaction resolves at
/// commit instead. [`with_chunk_ts`] is how the import states its ts.
pub(crate) fn chunk_commit_ts(engine: &Engine) -> u64 {
    if let Ok(ts) = CHUNK_TS_ASYNC.try_with(|ts| *ts) {
        return ts.max(1);
    }
    engine.txn.current_ts().max(1)
}

tokio::task_local! {
    /// See [`chunk_commit_ts`].
    ///
    /// The **async** form: the span covers the index work of a transaction,
    /// which includes awaits (a compaction rebuilds its HNSW indexes over
    /// per-segment tasks, and an import publishes its chunks after them). A
    /// thread-local would be lost the moment a task resumed on another worker,
    /// and a chunk would then be recorded with the previous commit's ts.
    static CHUNK_TS_ASYNC: u64;
}

/// Carries the transaction's chunk timestamp into a blocking publication job.
pub(crate) fn carry_chunk_ts<F, T>(f: F) -> impl FnOnce() -> T
where
    F: FnOnce() -> T,
{
    let ts = CHUNK_TS_ASYNC.try_get().ok();
    move || match ts {
        Some(ts) => CHUNK_TS_ASYNC.sync_scope(ts, f),
        None => f(),
    }
}

/// Runs `future` with [`chunk_commit_ts`] pinned to `ts`.
///
/// Use this whenever the span contains an `.await`: everything inside -
/// including the per-segment tasks the build spawns - sees `ts`.
pub(crate) async fn with_chunk_ts<F: std::future::Future>(ts: u64, future: F) -> F::Output {
    CHUNK_TS_ASYNC.scope(ts, future).await
}

/// One chunk a driver wrote itself and now publishes (`AddNewChunkIndex1`):
/// what [`Engine::record_chunk`] needs, grouped because the fields are
/// positional numbers a call site could easily swap.
pub(crate) struct RecordedChunk {
    pub(crate) index_id: u64,
    pub(crate) chunk_id: u32,
    pub(crate) segment: u32,
    /// The chunk's **first row**, `segment << 32 | offset`.
    pub(crate) base_row_id: u64,
    pub(crate) row_count: u64,
    pub(crate) index_size: u64,
}

/// The analyzer **family** a name selects: `Some` only for a family the
/// delimiter split does not reproduce (`ik`, `rag-chinese`, `ngram`,
/// `japanese`, …).
///
/// `standard` is the default path and `keyword` / `whitespace` are carried by
/// the delimiters, so all three answer `None`.
fn analyzer_family(name: &str) -> Option<String> {
    match analyzer::parse_analyzer_name(name) {
        Ok(analyzer::AnalyzerName::Standard { .. })
        | Ok(analyzer::AnalyzerName::Whitespace { .. })
        | Err(_) => None,
        Ok(_) => Some(name.to_string()),
    }
}

/// Releases a `dumps_in_flight` claim when the dump ends, however it ends.
pub(crate) struct DumpSlotGuard<'a> {
    storage: &'a crate::engine::state::Storage,
    key: (String, u64),
}

impl Drop for DumpSlotGuard<'_> {
    fn drop(&mut self) {
        self.storage
            .dumps_in_flight
            .lock()
            .unwrap()
            .remove(&self.key);
    }
}

#[cfg(test)]
type SecondaryProbeHook = Box<dyn FnOnce(&Engine)>;

#[cfg(test)]
type SecondaryMergeRebuildHook = Box<dyn FnOnce(&Engine)>;

#[cfg(test)]
thread_local! {
    static FAIL_SECONDARY_BUILD_SEGMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SECONDARY_IDENTITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SECONDARY_ENUMERATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SECONDARY_PROBE_HOOK: std::cell::RefCell<Option<SecondaryProbeHook>> = const { std::cell::RefCell::new(None) };
    static SECONDARY_MERGE_REBUILD_HOOK: std::cell::RefCell<Option<SecondaryMergeRebuildHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_secondary_merge_rebuild_hook(hook: SecondaryMergeRebuildHook) {
    SECONDARY_MERGE_REBUILD_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

#[cfg(test)]
mod secondary_review_tests {
    use super::*;

    async fn engine(low: bool) -> (tempfile::TempDir, Engine, u64) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.scratch/secondary-review");
        std::fs::create_dir_all(&root).unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        let options = if low { " WITH (cardinality='low')" } else { "" };
        engine
            .execute(&format!(
                "CREATE INDEX ix ON t (id) USING SECONDARY{options};"
            ))
            .await
            .unwrap();
        engine
            .execute("INSERT INTO t VALUES (1), (2);")
            .await
            .unwrap();
        let id = engine.secondary_index_ids_on_column("t", "id")[0];
        (dir, engine, id)
    }

    #[tokio::test]
    async fn catalog_enumeration_failure_keeps_secondary_incomplete() {
        for low in [false, true] {
            let (_dir, engine, id) = engine(low).await;
            engine
                .build_index_of_segment("t", "id", id, Some(0))
                .unwrap();
            let key = engine.table_key("t");
            FAIL_SECONDARY_IDENTITY.with(|flag| flag.set(true));
            let identity_complete =
                engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
            assert!(!identity_complete);
            assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
            FAIL_SECONDARY_ENUMERATION.with(|flag| flag.set(true));
            let complete = engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
            assert!(!complete);
            assert!(engine.tables.lock().unwrap()[&key]
                .secondary
                .incomplete
                .contains(&id));
            assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
            // The next successful reload restores index use, including the
            // reload shared with the optimize merge path.
            let complete = engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
            assert!(complete);
            assert!(!engine.tables.lock().unwrap()[&key]
                .secondary
                .incomplete
                .contains(&id));
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(1))
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn secondary_probe_rejects_a_completed_overlapping_build() {
        overlapping_probe(false).await;
    }

    #[tokio::test]
    async fn secondary_probe_rejects_an_overlapping_ordinary_seal() {
        overlapping_probe(true).await;
    }

    async fn overlapping_probe(seal: bool) {
        for probe in 0..3 {
            let (_dir, engine, mut id) = engine(probe == 2).await;
            if probe == 2 {
                engine.execute("CREATE TABLE j (id JSON);").await.unwrap();
                engine
                    .execute("CREATE INDEX jx ON j (id) USING SECONDARY;")
                    .await
                    .unwrap();
                engine
                    .execute(r#"INSERT INTO j VALUES ('{"x":1}');"#)
                    .await
                    .unwrap();
                id = engine.secondary_index_ids_on_column("j", "id")[0];
            }
            let table = if probe == 2 { "j" } else { "t" };
            SECONDARY_PROBE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |engine| {
                    if seal {
                        engine.seal_secondary_indexes_of(table, id);
                        assert_eq!(
                            engine.tables.lock().unwrap()[&engine.table_key(table)]
                                .secondary
                                .indexes[&id]
                                .row_count(),
                            0
                        );
                    } else {
                        engine
                            .build_index_of_segment(table, "id", id, Some(0))
                            .unwrap();
                    }
                    let key = engine.table_key(table);
                    assert!(!engine.tables.lock().unwrap()[&key]
                        .secondary
                        .incomplete
                        .contains(&id));
                }));
            });
            let result = match probe {
                0 => engine.index_lookup_one("t", "id", &Literal::Int(1)),
                1 => engine.index_range_lookup_one("t", "id", &[(Value::Int(1), Value::Int(2))]),
                _ => engine.low_card_term_range(
                    table,
                    &engine.table_key(table),
                    "id",
                    &[(Value::Str("a".into()), Value::Str("z".into()))],
                ),
            };
            assert!(
                result.is_none(),
                "an old reader snapshot must fall back even after incomplete was cleared"
            );
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(1))
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn reader_reload_cannot_certify_a_failed_full_secondary_build() {
        for low in [false, true] {
            let (_dir, engine, id) = engine(low).await;
            // Two readable chunks exist, but a newer row lives only in the tail.
            engine.seal_secondary_indexes_of("t", id);
            engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
            engine.seal_secondary_indexes_of("t", id);
            engine.execute("INSERT INTO t VALUES (4);").await.unwrap();
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(4))
                    .unwrap()
                    .len(),
                1
            );
            FAIL_SECONDARY_BUILD_SEGMENT.with(|flag| flag.set(true));
            assert!(engine.build_index_of_segment("t", "id", id, None).is_err());
            let key = engine.table_key("t");
            assert!(engine.tables.lock().unwrap()[&key]
                .secondary
                .coverage_incomplete
                .contains(&id));
            assert_eq!(
                engine.tables.lock().unwrap()[&key].secondary.indexes[&id].row_count(),
                0
            );

            if low {
                // Exercise the real merge -> reader reload call chain.
                let files_before = engine.catalog_index_files("t", id);
                assert_eq!(files_before.len(), 2);
                assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
            } else {
                assert!(engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
            }
            assert!(engine.tables.lock().unwrap()[&key]
                .secondary
                .incomplete
                .contains(&id));
            assert!(engine.index_lookup("t", "id", &Literal::Int(4)).is_none());
            let rows = engine
                .execute("SELECT id FROM t WHERE id=4;")
                .await
                .unwrap();
            let [QueryResult::Rows { rows, .. }] = rows.as_slice() else {
                panic!("expected query rows");
            };
            assert_eq!(rows.len(), 1, "fallback must still find the uncovered row");

            // Rebuilding a subset cannot restore lost coverage of the whole index.
            engine
                .build_index_of_segment("t", "id", id, Some(0))
                .unwrap();
            assert!(engine.index_lookup("t", "id", &Literal::Int(4)).is_none());
            // Only a completed full build can certify the index again.
            engine.build_index_of_segment("t", "id", id, None).unwrap();
            assert!(!engine.tables.lock().unwrap()[&key]
                .secondary
                .coverage_incomplete
                .contains(&id));
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(4))
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn optimize_retiring_a_missing_tail_chunk_keeps_incomplete() {
        let (_dir, engine, id) = engine(false).await;
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);
        let files = engine.catalog_index_files("t", id);
        assert!(files.len() >= 2, "expected multiple chunks: {files:?}");
        let (_, _, missing) = files
            .iter()
            .max_by_key(|(_, chunk_id, _)| *chunk_id)
            .unwrap();
        std::fs::remove_file(missing).unwrap();
        assert!(!engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
        let key = engine.table_key("t");
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));

        assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
        assert!(engine.index_lookup("t", "id", &Literal::Int(3)).is_none());
        let result = engine
            .execute("SELECT id FROM t WHERE id=3;")
            .await
            .unwrap();
        let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
            panic!("expected query rows");
        };
        assert_eq!(rows.len(), 1, "scan fallback must still find the row");
    }

    #[tokio::test]
    async fn optimize_keeps_fallback_while_rebuilding_another_segment() {
        let (dir, engine, _) = engine(false).await;
        let id = engine.secondary_index_ids_on_column("t", "id")[0];
        // Segment 0: two chunks, the trailing one later removed -> gap suffix.
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);
        // Segment 1: one chunk from an import, then continue the segment after
        // a reopen and seal a second chunk -> leading chunk later removed.
        engine
            .import_literals("default_db.t", None, vec![vec![Literal::Int(4)]])
            .await
            .unwrap();
        engine.seal_secondary_indexes_of("t", id);
        drop(engine);
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let id = engine.secondary_index_ids_on_column("t", "id")[0];
        engine.execute("INSERT INTO t VALUES (5);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);

        let files = engine.catalog_index_files("t", id);
        let seg0: Vec<_> = files
            .iter()
            .filter(|(segment, _, _)| *segment == 0)
            .collect();
        let seg1: Vec<_> = files
            .iter()
            .filter(|(segment, _, _)| *segment == 1)
            .collect();
        assert_eq!(seg0.len(), 2, "segment 0 chunks: {files:?}");
        assert_eq!(seg1.len(), 2, "segment 1 chunks: {files:?}");
        let tail_missing = seg0
            .iter()
            .max_by_key(|(_, chunk_id, _)| *chunk_id)
            .unwrap()
            .2
            .clone();
        let leading_missing = seg1
            .iter()
            .min_by_key(|(_, chunk_id, _)| *chunk_id)
            .unwrap()
            .2
            .clone();
        std::fs::remove_file(&tail_missing).unwrap();
        std::fs::remove_file(&leading_missing).unwrap();
        assert!(!engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
        let key = engine.table_key("t");
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));

        let rebuilt = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = std::rc::Rc::clone(&rebuilt);
        let removed_tail = tail_missing.clone();
        set_secondary_merge_rebuild_hook(Box::new(move |engine| {
            observed.set(true);
            let key = engine.table_key("t");
            {
                let tables = engine.tables.lock().unwrap();
                let secondary = &tables[&key].secondary;
                assert!(
                    secondary.coverage_incomplete.contains(&id),
                    "segment 0's gap must be published before its record is removed"
                );
                assert!(
                    secondary.incomplete.contains(&id),
                    "rebuilding segment 1 must not certify segment 0's uncovered suffix"
                );
            }
            let files = engine.catalog_index_files("t", id);
            assert_eq!(
                files.iter().filter(|(segment, _, _)| *segment == 0).count(),
                1,
                "segment 0's missing record must already be retired: {files:?}"
            );
            assert!(
                files.iter().all(|(_, _, path)| path != &removed_tail),
                "segment 0's missing record must already be retired: {files:?}"
            );
            assert!(
                engine.index_lookup("t", "id", &Literal::Int(3)).is_none(),
                "queries must stay on scan fallback while segment 0 has a gap"
            );
        }));
        assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
        assert!(rebuilt.get(), "segment 1 rebuild hook did not run");
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
    }

    #[tokio::test]
    async fn copy_after_withheld_recovery_keeps_scan_fallback() {
        let (dir, engine, id) = engine(true).await;
        engine.seal_secondary_indexes_of("t", id);
        let qualified = engine.qualified_table("t");
        let db = engine.database_id_of(&qualified);
        let table_id = engine
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .unwrap()
            .unwrap()
            .id;
        let chunks = catalog::layout::read_index_chunks(
            engine.storage.catalog.store().as_ref(),
            &db.to_string(),
            &table_id.to_string(),
            &id.to_string(),
        )
        .unwrap();
        let (segment, entries) = chunks
            .into_iter()
            .find(|(segment, _)| *segment == 0)
            .unwrap();
        let (chunk_id, info) = entries.into_iter().next().unwrap();
        // Recovery refuses a chunk whose physical range lies outside the
        // segment, leaving the index unpublished.
        let bad = catalog::layout::IndexChunk {
            chunk_id: chunk_id as u32,
            base_name: info.base_name,
            base_row_id: 99,
            row_count: info.row_count,
            term_count: info.term_count,
            index_size: info.index_size,
            commit_ts: chunk_commit_ts(&engine),
        };
        let set = engine.index_segment_set("t");
        engine
            .storage
            .catalog
            .replace_segment_chunks(&set, id, segment, &[bad])
            .unwrap();
        drop(engine);

        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let id = engine.secondary_index_ids_on_column("t", "id")[0];
        let key = engine.table_key("t");
        {
            let tables = engine.tables.lock().unwrap();
            let secondary = &tables[&key].secondary;
            assert!(secondary.coverage_incomplete.contains(&id));
            assert!(secondary.incomplete.contains(&id));
            assert!(!secondary.low.contains_key(&id));
            assert!(!secondary.disk.contains_key(&id));
        }

        let csv = dir.path().join("after-withheld.csv");
        std::fs::write(&csv, "3\n4\n").unwrap();
        engine
            .execute(&format!(
                "COPY t FROM '{}' WITH (FORMAT CSV, DELIMITER ',');",
                csv.display()
            ))
            .await
            .unwrap();
        assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
        assert!(engine.index_lookup("t", "id", &Literal::Int(3)).is_none());
        let result = engine
            .execute("SELECT id FROM t WHERE id >= 1 ORDER BY id;")
            .await
            .unwrap();
        let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
            panic!("expected query rows");
        };
        assert_eq!(
            rows.len(),
            4,
            "old and copied rows must all be found by scan"
        );
    }

    #[tokio::test]
    async fn secondary_reload_uses_authoritative_nondefault_namespace() {
        let (_dir, engine, _) = engine(false).await;
        engine.execute("CREATE DATABASE discarded;").await.unwrap();
        engine.execute("DROP DATABASE discarded;").await.unwrap();
        engine.execute("CREATE DATABASE actual;").await.unwrap();
        engine
            .execute("CREATE TABLE actual.t (id INT);")
            .await
            .unwrap();
        engine
            .execute("CREATE INDEX ix ON actual.t (id) USING SECONDARY;")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO actual.t VALUES (7);")
            .await
            .unwrap();
        let id = engine.secondary_index_ids_on_column("actual.t", "id")[0];
        engine
            .build_index_of_segment("actual.t", "id", id, Some(0))
            .unwrap();
        let (db, _, _) = engine
            .storage
            .catalog
            .table_record_cached("actual.t")
            .unwrap()
            .unwrap();
        assert!(db > 2);
        let files = engine.try_catalog_index_files("actual.t", id).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].2.to_string_lossy().contains(&format!("/db_{db}/")));
        assert_eq!(
            engine
                .index_lookup("actual.t", "id", &Literal::Int(7))
                .unwrap()
                .len(),
            1
        );
        assert!(engine.try_catalog_index_files("absent.t", id).is_err());
    }

    #[tokio::test]
    async fn failed_copy_with_short_default_row_stays_incomplete_after_merge() {
        let (dir, engine, _) = engine(false).await;
        engine
            .execute("CREATE TABLE c (id INT, k BOOLEAN DEFAULT true);")
            .await
            .unwrap();
        engine
            .execute("CREATE INDEX ck ON c (k) USING SECONDARY;")
            .await
            .unwrap();
        let id = engine.secondary_index_ids_on_column("c", "k")[0];
        engine
            .execute("INSERT INTO c VALUES (1,true), (2,false);")
            .await
            .unwrap();
        engine.seal_secondary_indexes_of("c", id);
        engine
            .execute("INSERT INTO c VALUES (3,false);")
            .await
            .unwrap();
        engine.seal_secondary_indexes_of("c", id);
        assert_eq!(engine.catalog_index_files("c", id).len(), 2);

        // A directory at the final filename deterministically rejects chunk
        // publication without changing the import's raw Block persistence.
        let blocked = engine.index_segment_dir("c", id, 1).join("chunk_0.idx");
        std::fs::create_dir_all(&blocked).unwrap();
        let csv = dir.path().join("short.csv");
        std::fs::write(&csv, "4\n").unwrap();
        engine
            .execute(&format!(
                "COPY c FROM '{}' WITH (FORMAT CSV, DELIMITER ',');",
                csv.display()
            ))
            .await
            .unwrap();
        let key = engine.table_key("c");
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .coverage_incomplete
            .contains(&id));
        assert!(engine
            .index_lookup("c", "k", &Literal::Str("true".into()))
            .is_none());
        assert!(
            engine.tables.lock().unwrap()[&key].secondary.indexes[&id]
                .segment_begin_and_count(1)
                .is_none(),
            "the omitted default column was not staged in the tail"
        );
        std::fs::remove_dir(&blocked).unwrap();
        assert!(engine.merge_secondary_chunks_of("c", "k", id).unwrap());
        assert!(engine
            .index_lookup("c", "k", &Literal::Str("true".into()))
            .is_none());
        let results = engine
            .execute("SELECT id FROM c WHERE k=true ORDER BY id;")
            .await
            .unwrap();
        let [QueryResult::Rows { rows, .. }] = results.as_slice() else {
            panic!("expected rows");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.data[0].value_at(1), Value::Int(4));
        engine.build_index_of_segment("c", "k", id, None).unwrap();
        assert_eq!(
            engine
                .index_lookup("c", "k", &Literal::Str("true".into()))
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn optimize_cannot_replace_readers_or_certify_while_copy_owns_bottom() {
        for low in [false, true] {
            let (_dir, engine, id) = engine(low).await;
            engine.seal_secondary_indexes_of("t", id);
            engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
            engine.seal_secondary_indexes_of("t", id);
            let before = engine.catalog_index_files("t", id);
            assert_eq!(before.len(), 2, "there must be a real merge opportunity");
            let key = engine.table_key("t");
            let bottom = engine.bottom_gate("t").lock_owned().await;
            engine
                .tables
                .lock()
                .unwrap()
                .get_mut(&key)
                .unwrap()
                .secondary
                .incomplete
                .insert(id);
            // Represents COPY's unfinished publication: optimize must neither
            // merge/reload old readers nor clear the temporary fallback.
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                engine.optimize_all_secondary_indexes(),
            )
            .await
            .expect("optimize must skip, not wait under flush_lock")
            .unwrap();
            assert_eq!(engine.catalog_index_files("t", id), before);
            assert!(engine.tables.lock().unwrap()[&key]
                .secondary
                .incomplete
                .contains(&id));
            engine
                .tables
                .lock()
                .unwrap()
                .get_mut(&key)
                .unwrap()
                .secondary
                .incomplete
                .remove(&id);
            drop(bottom);
            engine.optimize_all_secondary_indexes().await.unwrap();
            assert_eq!(
                engine.catalog_index_files("t", id).len(),
                1,
                "idle tables must still merge"
            );
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(1))
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_and_optimize_keep_all_secondary_rows() {
        for low in [false, true] {
            let (dir, engine, id) = engine(low).await;
            let engine = Arc::new(engine);
            engine.seal_secondary_indexes_of("t", id);
            engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
            engine.seal_secondary_indexes_of("t", id);
            let mut files = Vec::new();
            for batch in 0..3 {
                let path = dir.path().join(format!("batch{batch}.csv"));
                let data: String = (4 + batch * 100..104 + batch * 100)
                    .map(|value| format!("{value}\n"))
                    .collect();
                std::fs::write(&path, data).unwrap();
                files.push(path);
            }
            let copy_engine = Arc::clone(&engine);
            let copy = async move {
                for path in files {
                    copy_engine
                        .execute(&format!(
                            "COPY t FROM '{}' WITH (FORMAT CSV);",
                            path.display()
                        ))
                        .await
                        .unwrap();
                }
            };
            let optimize = async {
                for _ in 0..10 {
                    engine.optimize_all_secondary_indexes().await.unwrap();
                    tokio::task::yield_now().await;
                }
            };
            tokio::join!(copy, optimize);
            let candidates = engine
                .index_range_lookup_one("t", "id", &[(Value::Int(1), Value::Int(303))])
                .expect("successful COPY and optimize must leave the index usable");
            assert_eq!(candidates.len(), 303);
            for value in [1, 3, 4, 103, 104, 203, 204, 303] {
                assert_eq!(
                    engine
                        .index_lookup("t", "id", &Literal::Int(value))
                        .unwrap()
                        .len(),
                    1
                );
            }
            assert!(!engine.tables.lock().unwrap()[&engine.table_key("t")]
                .secondary
                .incomplete
                .contains(&id));
        }
    }
}
