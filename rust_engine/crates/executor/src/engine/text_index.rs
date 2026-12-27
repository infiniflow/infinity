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
use storage::invertedindex::chunk_manifest::ChunkManifest;

fn emit_term_payload(
    term: &str,
    hits: &[storage::invertedindex::disk_segment_reader::PostingEntry],
    table: &std::collections::BTreeMap<u64, u16>,
    emit: &mut storage::invertedindex::disk_segment_reader::TermSink<'_>,
) {
    let payload = |row: u64| table.get(&row).copied().unwrap_or(0);
    emit(term, hits, &payload);
}

/// Sorts a posting list by row id and collapses repeated rows, keeping the
/// **first** entry of each row. An UPDATE appends the rewritten row's terms
/// without removing the old entry (the old one must keep counting toward `df`
/// until compaction), so the query path has to collapse the duplicate; the
/// inputs are ordered newest source first (memory tail, spilled runs, sealed
/// segments), so keeping the first entry keeps the current text.
pub(crate) fn dedupe_postings(list: &mut Vec<(u64, u32)>) {
    // A stable sort: within one row the incoming order (newest first) survives.
    list.sort_by_key(|(row, _)| *row);
    let mut write = 0usize;
    for read in 0..list.len() {
        let (row, tf) = list[read];
        if write == 0 || list[write - 1].0 != row {
            list[write] = (row, tf);
            write += 1;
        }
    }
    list.truncate(write);
}

/// Merges duplicate rows in a `(row, tf, positions)` posting list, keeping the
/// last frequency and the union of the positions (the seal path).
pub(crate) fn dedupe_posting_entries(list: &mut Vec<(u64, u32, Vec<u32>)>) {
    list.sort_unstable_by_key(|(row, _, _)| *row);
    let mut out: Vec<(u64, u32, Vec<u32>)> = Vec::with_capacity(list.len());
    for (row, tf, mut positions) in list.drain(..) {
        match out.last_mut() {
            Some((last, last_tf, last_positions)) if *last == row => {
                *last_tf = tf;
                last_positions.append(&mut positions);
                last_positions.sort_unstable();
                last_positions.dedup();
            }
            _ => out.push((row, tf, positions)),
        }
    }
    *list = out;
}

/// The one gate every file-level mutation of a full-text index directory takes.
///
/// One directory has more writers than one instance: the cached `TextIndex`
/// seals while it fills, a rebuild seals while it re-indexes, `optimize`
/// rewrites chunks and unlinks their sources, `dump` and the checkpoint publish
/// the same names, and a reopen's `load_sealed` removes the chunks it considers
/// superseded. Those paths took three different locks - `flush_lock` for
/// dump/checkpoint, the table's `batch_gate` for optimize, **nothing at all** for
/// a seal or a rebuild - so any two of them could write, rename or unlink one
/// file at the same time. A chunk is named after its first row id, so two
/// writers of one range choose the same name and the narrower write wins: the
/// rows it does not cover never reach the layout the next open reads
/// (`writers_readers_deletes_and_merges_stay_consistent`, one chunk's worth of
/// rows missing after a restart).
///
/// Per directory, process wide: two engines opened on one directory are one
/// directory on disk. One entry per directory is kept for the life of the
/// process - one per full-text index, so the map is the index count, not a
/// growing trace of every seal. It is only ever held around blocking file I/O
/// and never across an `await`, so it is a `std::sync::Mutex`. Taken **before**
/// any index
/// lock - `Engine::with_text_dir_gate` (used by every seal),
/// `optimize_text_index_unlocked` and the build all follow that order, and
/// nothing takes it while holding one - which is what keeps `gate -> index` the
/// only nesting this index has.
pub(crate) fn dir_gate(dir: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    // The gate itself is `tokio::sync::Mutex`: a build holds it across its
    // awaits (the whole rebuild runs under it), and a `std::sync` guard would
    // make that future non-`Send`. The registry that hands it out stays a
    // `std::sync::Mutex` - it is taken for one hash lookup and released.
    type Gate = std::sync::Arc<tokio::sync::Mutex<()>>;
    type Gates = std::sync::Mutex<std::collections::HashMap<String, Gate>>;
    static GATES: std::sync::OnceLock<Gates> = std::sync::OnceLock::new();
    let gates = GATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut gates = gates.lock().unwrap_or_else(|poison| poison.into_inner());
    gates
        .entry(dir.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Removes a spill run's transient segment files.
pub(crate) fn remove_run_files(dir: &str, base_name: &str) {
    // Through the store, so a persistence profile forgets the object parts as
    // well instead of leaving them reachable by key.
    let store = storage::chunk_store::chunk_store();
    for suffix in [
        storage::invertedindex::format::FULLTEXT_DICT_SUFFIX,
        storage::invertedindex::format::FULLTEXT_POSTING_SUFFIX,
        storage::invertedindex::format::FULLTEXT_LENGTH_SUFFIX,
    ] {
        // Best effort: a spill run nothing references any more, and the next
        // attempt removes whatever this one missed.
        let _ = store.remove(std::path::Path::new(
            &storage::invertedindex::format::fulltext_chunk_file(dir, base_name, suffix),
        ));
    }
    // The publish marker goes with them, or a later chunk that reuses this base
    // name would be validated against the lengths of the one just removed.
    let _ =
        store.remove(&storage::invertedindex::chunk_manifest::ChunkManifest::path(dir, base_name));
}

/// One spilled sorted run: the memory tail written as the regular segment file
/// family under a transient base name, then read back through a
/// [`storage::invertedindex::disk_segment_reader::SegmentIndexReader`].
///
/// C++: one run of the spill file `MemoryIndexer::CommitOffline` appends
/// (`ColumnInverter::SpillSortResults`, `memory_indexer_impl.cpp:406-412`).
/// The port writes a whole sorted run at a time through the sealed-segment
/// writer, so a run carries its position lists as well and `SortMerger` has
/// nothing to re-sort — only lists from different runs to merge.
pub(crate) struct SpilledRun {
    /// Monotonic run id: a later run holds the newer copy of a re-inserted row.
    pub(crate) id: u64,
    /// Directory holding the run's files, for cleanup.
    pub(crate) dir: String,
    /// Base name of the run's `.dic` / `.pos` / `.len` files.
    pub(crate) base_name: String,
    /// `(row id, length)` ascending, for document lengths and counts.
    pub(crate) docs: Vec<(u64, u32)>,
    /// Sum of the run's document lengths.
    pub(crate) total_len: u64,
    /// The run's postings, decoded per term on demand.
    pub(crate) reader: storage::invertedindex::disk_segment_reader::SegmentIndexReader,
}

impl SpilledRun {
    pub(crate) fn doc_len(&self, row: u64) -> Option<u32> {
        self.docs
            .binary_search_by_key(&row, |(r, _)| *r)
            .ok()
            .map(|i| self.docs[i].1)
    }

    pub(crate) fn remove(&self) {
        remove_run_files(&self.dir, &self.base_name);
    }
}

/// The reference's memory indexer: the **unsealed** segment of one text
/// column, holding `term -> [(doc, tf, positions)]`, each document's length
/// and the corpus statistics.
///
/// C++: `MemoryIndexer` (`src/storage/invertedindex/memory_indexer.cppm`).
///
/// Identity hashing for the document-length maps: their keys are row ids, and
/// the maps are probed once per posting on the query path - SipHash there cost
/// more than the lookup it protects.
#[derive(Default)]
pub(crate) struct IdHasher(pub(crate) u64);

/// `row id -> document length`, with [`IdHasher`].
pub(crate) type DocLenMap = HashMap<u64, u32, std::hash::BuildHasherDefault<IdHasher>>;

/// A set of row ids, hashed by identity for the same reason as [`DocLenMap`]:
/// these are probed once per document on the write path, and SipHash on a
/// 32-bit-key space cost more than the membership test it protects (it was
/// 3.6% of a 100k-row `ft3` ingest).
pub(crate) type IdSet = std::collections::HashSet<u64, std::hash::BuildHasherDefault<IdHasher>>;

/// rustc's FxHash: a rotate-xor-multiply hash that is much cheaper than SipHash
/// for the short string keys the inverted index is keyed by.
#[derive(Default)]
pub(crate) struct FxHasher {
    pub(crate) hash: u64,
}

impl FxHasher {
    pub(crate) const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

    #[inline]
    pub(crate) fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::SEED);
    }
}

/// A hash map for term-keyed state, with [FxHasher].
pub(crate) type FastMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// One term's postings in the unsealed segment: the (row, tf) pairs plus their
/// positions in an append-only arena.
///
/// A per-posting Vec of positions cost one allocation per posting - millions
/// per import - so the positions are appended to one buffer per term instead.
/// A re-indexed row appends its new positions rather than overwriting them,
/// which keeps every existing offset valid.
#[derive(Default)]
pub(crate) struct TermPostings {
    /// (row, tf, first position in the arena, position count)
    pub(crate) list: Vec<(u64, u32, u32, u32)>,
    pub(crate) pos: Vec<u32>,
}

impl TermPostings {
    pub(crate) fn positions(&self, at: usize) -> &[u32] {
        match self.list.get(at) {
            Some((_, _, start, count)) => self
                .pos
                .get(*start as usize..(*start + *count) as usize)
                .unwrap_or(&[]),
            None => &[],
        }
    }

    /// Appends a posting's positions and returns their (start, count).
    pub(crate) fn append_positions(&mut self, positions: &[u32]) -> (u32, u32) {
        let start = self.pos.len() as u32;
        self.pos.extend_from_slice(positions);
        (start, positions.len() as u32)
    }
}

#[derive(Default)]
pub(crate) struct MemoryIndexer {
    /// `doc -> length`, used for BM25's document length.
    pub(crate) docs: DocLenMap,
    /// One entry per interned term, indexed by its id: a document's tokens cost
    /// an integer lookup instead of hashing the term string per posting.
    pub(crate) postings: Vec<TermPostings>,
    /// `term id -> row -> doc payload`, parallel to `postings`. Only a
    /// `rankfeatures` index fills it: the analyzer's
    /// `SmallFloat::Float122ToUInt16` weight per `(term, document)`, which
    /// becomes the posting's doc-payload column
    /// (`write_segment_index_with_payloads`). Every other analyzer leaves the
    /// maps empty, so the cost is one empty `BTreeMap` per term.
    pub(crate) payloads: Vec<std::collections::BTreeMap<u64, u16>>,
    /// `term -> id` and `id -> term`. The dictionary outlives the tail's postings
    /// (a spill keeps using the same ids) and is rebuilt from the rows when a
    /// process opens a directory.
    pub(crate) term_ids: FastMap<String, u32>,
    pub(crate) term_names: Vec<String>,
    pub(crate) live: IdSet,
    /// Rows this tail is responsible for and that were deleted after their text
    /// reached it (the resident postings or a spilled run).
    ///
    /// [`Self::delete`] cannot drop a posting from the in-memory lists or from a
    /// run written to disk, and a run's rows are gone from [`Self::live`] once
    /// they spill, so the seal path needs its own record to leave them out of
    /// the chunk it writes. Inserting the row again clears its entry: the new
    /// text is what the tail holds.
    pub(crate) deleted: IdSet,
    pub(crate) n_docs: usize,
    pub(crate) total_len: u64,
    /// Approximate bytes held by this segment, for the memindex budget.
    pub(crate) bytes: usize,
    /// The row range the tail covers, for the query path's concat test: the
    /// tail appends after every sealed segment, so their ranges are disjoint
    /// unless a row was re-indexed (then the overridden set is non-empty).
    pub(crate) row_range: Option<(u64, u64)>,
    /// The sorted runs the tail was spilled into, oldest first. Their postings
    /// stay on disk and are read on demand, so a column that outgrows the
    /// budget keeps indexing instead of going dark.
    pub(crate) runs: Vec<SpilledRun>,
    /// Id of the next spill file; monotonic, so a later run sorts after an
    /// earlier one even when the tail holds fewer documents.
    pub(crate) next_run_id: u64,
    /// `row -> id of the newest run holding its current text`, only for rows
    /// that were re-inserted after they were spilled (an UPDATE rewrites the
    /// row id). [`IN_TAIL`] means the current copy sits in the memory tail.
    /// Entries from an older run are stale and are skipped, which is how an
    /// out-of-order re-insert (`InsertGap`) keeps the runs consistent.
    pub(crate) newest: HashMap<u64, u64>,
    /// A spilled segment loaded back from disk (`MemoryIndexer::Load`). Its
    /// postings are read on demand: the on-disk form stores frequencies but no
    /// position lists (see `fulltext_segment`'s module docs).
    pub(crate) spilled: Option<storage::invertedindex::disk_segment_reader::SegmentIndexReader>,
}

/// [`MemoryIndexer::newest`] marker: the row's current copy is in the memory
/// tail, so every spilled run holds a stale one.
pub(crate) const IN_TAIL: u64 = u64::MAX;

/// One document, tokenised but **not yet interned**: what [`prepare_doc`]
/// produces outside the column's write lock and [`MemoryIndexer::insert_prepared`]
/// consumes inside it.
///
/// The terms are owned `String`s (rather than the analyzer's borrowed views)
/// because they have to outlive the call that produced them; a batch therefore
/// holds one `String` per posting, which is why the caller prepares in bounded
/// batches instead of a whole import at once.
pub(crate) struct PreparedDoc {
    pub(crate) seq: u64,
    pub(crate) terms: Vec<(String, u32, u16)>,
    /// Bytes the document will add to the tail: `~64 B` per posting plus the
    /// term text, the same accounting [`MemoryIndexer::insert`] always used.
    pub(crate) cost: usize,
}

/// Tokenises one document for a [`TextIndex`]. Takes no index state, so it runs
/// without the write lock - the analyzer is the only input.
pub(crate) fn prepare_doc(seq: u64, text: &str, tokenizer: &TextTokenizer) -> PreparedDoc {
    let mut terms = Vec::new();
    if !text.is_empty()
        && !tokenizer.for_each_term(text, &mut |term| {
            terms.push((term.text.to_owned(), term.word_offset, term.payload));
        })
    {
        terms = tokenize_index_terms(text, tokenizer);
    }
    prepared_doc(seq, terms)
}

/// Room for the token list and the entries a query-triggered rebuild adds to
/// its staging index. The index is published only after the build succeeds.
pub(crate) fn prepare_bounded_doc(
    seq: u64,
    text: &str,
    tokenizer: &TextTokenizer,
) -> Result<PreparedDoc> {
    if !materialization::active() {
        return Ok(prepare_doc(seq, text, tokenizer));
    }
    let doc = prepared_doc(seq, tokenize_bounded_index_terms(text, tokenizer)?);
    materialization::reserve_elements::<(
        String,
        TermPostings,
        std::collections::BTreeMap<u64, u16>,
    )>(doc.terms.len())?;
    materialization::reserve(doc.cost.saturating_mul(3))?;
    Ok(doc)
}

fn prepared_doc(seq: u64, terms: Vec<(String, u32, u16)>) -> PreparedDoc {
    let cost = 64
        + terms
            .iter()
            .map(|(term, _, _)| term.len() + 32)
            .sum::<usize>();
    PreparedDoc { seq, terms, cost }
}

impl MemoryIndexer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// C++: `MemoryIndexer::Insert` for one document. Returns `false` when the
    /// document would push the segment past `budget`, leaving it unchanged.
    ///
    /// The write path tokenises outside the lock and calls
    /// [`Self::insert_prepared`]; this is the one-document convenience the unit
    /// tests use.
    #[cfg(test)]
    pub(crate) fn insert(
        &mut self,
        seq: u64,
        text: &str,
        tokenizer: &TextTokenizer,
        budget: usize,
    ) -> bool {
        let doc = prepare_doc(seq, text, tokenizer);
        self.insert_prepared(&doc, budget)
    }

    /// [`Self::insert`] with the document already tokenised. The caller can run
    /// [`prepare_doc`] without holding the column's write lock, which is what
    /// turns a batch into "tokenise N documents, then take the lock once".
    ///
    /// Returns `false` when the document would push the segment past `budget`,
    /// leaving it unchanged (the caller spills and retries).
    pub(crate) fn insert_prepared(&mut self, doc: &PreparedDoc, budget: usize) -> bool {
        if self.bytes + doc.cost > budget {
            return false;
        }
        let seq = doc.seq;
        // The row is live again: whatever it held before the delete is stale.
        self.deleted.remove(&seq);
        let mut toks: Vec<(u32, u32, u16)> = Vec::with_capacity(doc.terms.len());
        for (term, pos, payload) in &doc.terms {
            let id = self.intern_term(term);
            toks.push((id, *pos, *payload));
        }
        self.bytes += doc.cost;
        // A re-indexed row (UPDATE rewrites in place) replaces its length
        // rather than adding a second document to the corpus statistics.
        match self.docs.insert(seq, toks.len() as u32) {
            Some(old) => self.total_len = self.total_len.saturating_sub(old as u64),
            None => self.n_docs += 1,
        }
        self.row_range = Some(match self.row_range {
            None => (seq, seq),
            Some((lo, hi)) => (lo.min(seq), hi.max(seq)),
        });
        self.total_len += toks.len() as u64;
        self.live.insert(seq);
        // A row that is rewritten after it was spilled leaves a stale copy in
        // an older run; mark the tail as its current source.
        if !self.runs.is_empty() && self.run_containing(seq).is_some() {
            self.newest.insert(seq, IN_TAIL);
        }
        // Group the document's tokens by term without a hash map: sorting once
        // and walking the runs costs no allocation, where the per-document map
        // and its per-term `Vec`s were ~10% of an import (measured, see
        // `docs/FULLTEXT_BENCH.md` §8.1). The compare includes the position so
        // equal terms come out ascending, which the position encoder relies on.
        toks.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut positions: Vec<u32> = Vec::new();
        let mut at = 0usize;
        while at < toks.len() {
            let first = at;
            while at < toks.len() && toks[at].0 == toks[first].0 {
                at += 1;
            }
            let id = toks[first].0 as usize;
            positions.clear();
            positions.extend(toks[first..at].iter().map(|entry| entry.1));
            // The `rankfeatures` weight of this `(term, document)`; a re-indexed
            // row replaces its old value (or clears it when the new text carries
            // no payload).
            self.insert_posting(id, seq, toks[first].2, &positions);
        }
        true
    }

    fn intern_term(&mut self, term: &str) -> u32 {
        if let Some(id) = self.term_ids.get(term) {
            return *id;
        }
        let id = self.term_names.len() as u32;
        self.term_names.push(term.to_string());
        self.term_ids.insert(term.to_string(), id);
        self.postings.push(TermPostings::default());
        self.payloads.push(std::collections::BTreeMap::new());
        id
    }

    fn insert_posting(&mut self, id: usize, seq: u64, payload: u16, positions: &[u32]) {
        if payload != 0 {
            self.payloads[id].insert(seq, payload);
        } else {
            self.payloads[id].remove(&seq);
        }
        let list = &mut self.postings[id];
        let (start, count) = list.append_positions(positions);
        let entry = (seq, positions.len() as u32, start, count);
        // Keep the list ascending and unique: the query path walks it as a
        // sorted posting source, and a re-indexed row replaces its copy
        // instead of showing up twice.
        match list.list.last().map(|p| p.0) {
            None => list.list.push(entry),
            Some(last) if last < seq => list.list.push(entry),
            Some(last) if last == seq => {
                *list.list.last_mut().expect("the list is not empty") = entry
            }
            _ => match list.list.binary_search_by_key(&seq, |p| p.0) {
                Ok(i) => list.list[i] = entry,
                Err(i) => list.list.insert(i, entry),
            },
        }
    }

    /// The tail's postings for a term, if the term was ever indexed here.
    pub(crate) fn postings_of(&self, term: &str) -> Option<&TermPostings> {
        self.term_ids
            .get(term)
            .map(|id| &self.postings[*id as usize])
    }

    /// C++: deleting a document only drops its live marker; the postings and
    /// length stay until the segment is compacted.
    ///
    /// The row is also recorded as deleted, so the seal that writes this tail
    /// leaves its postings out of the chunk instead of publishing a document no
    /// predicate can match.
    pub(crate) fn delete(&mut self, seq: u64) {
        self.live.remove(&seq);
        self.deleted.insert(seq);
    }

    /// C++: `GetDocCount` of the resident tail. The spilled runs are counted by
    /// [`Self::pending_docs`], because the segment they will be merged into has
    /// not been written yet.
    #[allow(dead_code)] // the unit tests read the tail's count
    pub(crate) fn doc_count(&self) -> usize {
        self.n_docs
    }

    /// Documents the next sealed segment will hold: the tail plus every run,
    /// minus the rows deleted since their text reached it.
    pub(crate) fn pending_docs(&self) -> usize {
        let mut docs = self.n_docs + self.runs.iter().map(|run| run.docs.len()).sum::<usize>();
        if !self.deleted.is_empty() {
            docs -= self
                .deleted
                .iter()
                .filter(|row| self.doc_len_of(**row).is_some())
                .count();
        }
        docs
    }

    /// Token count the next sealed segment will hold, over the live documents.
    pub(crate) fn pending_len(&self) -> u64 {
        let mut total = self.total_len + self.runs.iter().map(|run| run.total_len).sum::<u64>();
        if !self.deleted.is_empty() {
            for row in &self.deleted {
                if let Some(len) = self.doc_len_of(*row) {
                    total = total.saturating_sub(u64::from(len));
                }
            }
        }
        total
    }

    /// C++: `MemUsed` — the resident bytes, i.e. the tail's. The runs live on
    /// disk, so they do not count against the budget.
    pub(crate) fn mem_used(&self) -> usize {
        self.bytes
    }

    /// Drops the tail, keeping the spilled runs.
    pub(crate) fn clear_tail(&mut self) {
        self.postings.clear();
        self.postings.shrink_to_fit();
        self.payloads.clear();
        self.payloads.shrink_to_fit();
        self.term_ids.clear();
        self.term_names.clear();
        self.term_names.shrink_to_fit();
        self.docs.clear();
        self.live.clear();
        self.row_range = None;
        self.bytes = 0;
        self.n_docs = 0;
        self.total_len = 0;
    }

    /// C++: `MemoryIndexer::Reset` — drops the segment and its spill files.
    pub(crate) fn reset(&mut self) {
        self.clear_tail();
        self.spilled = None;
        self.newest.clear();
        // The runs go with it, so nothing is left for the record to describe.
        self.deleted.clear();
        for run in self.runs.drain(..) {
            run.remove();
        }
    }

    /// The newest run whose documents include `row`, if any. Runs only hold the
    /// rows written since the previous spill, so this is looked up only when the
    /// column has spilled at all (a handful of runs in practice).
    pub(crate) fn run_containing(&self, row: u64) -> Option<u64> {
        self.runs
            .iter()
            .rev()
            .find(|run| run.doc_len(row).is_some())
            .map(|run| run.id)
    }

    /// `false` when a newer source already holds `row`'s current text, i.e. the
    /// run's entry is a stale copy of a re-inserted document.
    pub(crate) fn run_entry_is_current(&self, run_id: u64, row: u64) -> bool {
        match self.newest.get(&row) {
            Some(newest) => *newest <= run_id && *newest != IN_TAIL,
            None => true,
        }
    }

    /// C++: the spill half of `MemoryIndexer::Dump` (`Dump(false, spill = true)`)
    /// and `CommitOffline` — writes the resident tail as one sorted run under a
    /// transient base name and resets the budget accounting, so indexing
    /// continues past the budget instead of stopping.
    ///
    /// Returns `false`, leaving the tail untouched, when the run cannot be
    /// written (no directory, disk error): the caller then keeps the documents
    /// in memory rather than lose them.
    pub(crate) async fn spill(&mut self, dir: &str) -> bool {
        let Some(docs) = self.tail_docs() else {
            return false;
        };
        let total_len: u64 = docs.iter().map(|(_, len)| u64::from(*len)).sum();
        let base_row_id = docs[0].0;
        let base_name = format!(
            "spill_{:08x}{}",
            self.next_run_id,
            storage::invertedindex::format::FULLTEXT_SPILL_SUFFIX
        );
        let flags = storage::invertedindex::format::OPTION_FLAG_ALL;
        // A spill run is the realtime dump written sideways: the tail's own
        // postings, streamed, with no merge involved.
        if storage::invertedindex::disk_segment_reader::write_segment_index_streaming(
            dir,
            &base_name,
            base_row_id,
            &docs,
            flags,
            None,
            &mut |emit| {
                self.for_each_tail_term(|term, hits, table| {
                    emit_term_payload(term, hits, table, emit);
                });
            },
        )
        .await
        .is_err()
        {
            return false;
        }
        let Ok(reader) = storage::invertedindex::disk_segment_reader::SegmentIndexReader::open(
            dir,
            &base_name,
            base_row_id,
            flags,
        ) else {
            remove_run_files(dir, &base_name);
            return false;
        };
        let run_id = self.next_run_id;
        self.runs.push(SpilledRun {
            id: run_id,
            dir: dir.to_string(),
            base_name,
            docs,
            total_len,
            reader,
        });
        self.next_run_id += 1;
        // The rows that were waiting for a newer copy have one now: this run.
        let spilled: Vec<u64> = self
            .runs
            .last()
            .map(|run| run.docs.iter().map(|(row, _)| *row).collect())
            .unwrap_or_default();
        for row in spilled {
            if self.newest.contains_key(&row) {
                self.newest.insert(row, run_id);
            }
        }
        self.clear_tail();
        true
    }

    /// One term's `(row, tf, positions)` list out of a sealed segment or a
    /// spill run, positions included (`Lookup(term, fetch_position = true)`).
    ///
    /// `positions` already decodes the document list to delimit each document's
    /// occurrences, so its length *is* the term frequency and the second lookup
    /// is only needed for a term written without a position list.
    pub(crate) fn reader_posting_entries(
        reader: &storage::invertedindex::disk_segment_reader::SegmentIndexReader,
        term: &str,
    ) -> Option<Vec<storage::invertedindex::disk_segment_reader::PostingEntry>> {
        if let Ok(Some(list)) = reader.positions(term) {
            if !list.is_empty() {
                return Some(
                    list.into_iter()
                        .map(|(row, positions)| (row, positions.len() as u32, positions))
                        .collect(),
                );
            }
        }
        let hits = reader.postings(term).ok()?;
        if hits.is_empty() {
            return None;
        }
        Some(
            hits.into_iter()
                .map(|(row, tf)| (row, tf, Vec::new()))
                .collect(),
        )
    }

    /// The `of_doc_payload` column of one term, keyed by row id and with the
    /// zero entries dropped (zero is "no payload"). Empty unless the index was
    /// built by the `rankfeatures` analyzer.
    fn reader_payload_map(
        reader: &storage::invertedindex::disk_segment_reader::SegmentIndexReader,
        term: &str,
    ) -> std::collections::BTreeMap<u64, u16> {
        reader
            .doc_payloads(term)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, payload)| *payload != 0)
            .collect()
    }

    /// The resident tail's document lengths, ascending by row: the input of a
    /// realtime dump and of a spill run (`Dump(offline = false, spill = true)`).
    pub(crate) fn tail_docs(&self) -> Option<Vec<(u64, u32)>> {
        if self.docs.is_empty() {
            return None;
        }
        let mut docs: Vec<(u64, u32)> = self.docs.iter().map(|(row, len)| (*row, *len)).collect();
        // A deleted row is not a document of the segment this tail is about to
        // become: keeping it would publish text no predicate can match and count
        // it in BM25's `N`.
        docs.retain(|(row, _)| !self.deleted.contains(row));
        if docs.is_empty() {
            return None;
        }
        docs.sort_unstable_by_key(|(row, _)| *row);
        Some(docs)
    }

    /// The first row id the unsealed segment holds - the tail, its spill runs or
    /// a spill loaded back from disk. `None` when it holds nothing.
    ///
    /// One chunk is written under a single `base_row_id` and its `.len` covers
    /// `base_row_id..=last_row`, so the unsealed segment must not mix rows of two
    /// `ROW_ID` segments (they are 2^32 apart); the caller compares
    /// [`Self::unsealed_first_row`]` >> 32` with the segment of the rows it is
    /// about to insert and seals the old tail first.
    pub(crate) fn unsealed_first_row(&self) -> Option<u64> {
        let from_runs = self
            .runs
            .iter()
            .filter_map(|run| run.docs.first().map(|(row, _)| *row))
            .min();
        let from_spill = self
            .spilled
            .as_ref()
            .and_then(|reader| reader.row_range().map(|(first, _)| first));
        let from_tail = self.row_range.map(|(first, _)| first);
        [from_tail, from_runs, from_spill]
            .into_iter()
            .flatten()
            .min()
    }

    /// The merged document lengths, oldest source first so the newest write wins.
    /// `None` when the unsealed segment holds nothing.
    pub(crate) fn merged_docs(&self) -> Option<Vec<(u64, u32)>> {
        if self.docs.is_empty() && self.runs.is_empty() && self.spilled.is_none() {
            return None;
        }
        let mut lengths: std::collections::BTreeMap<u64, u32> = std::collections::BTreeMap::new();
        if let Some(reader) = &self.spilled {
            for row in reader.rows() {
                if let Some(len) = reader.doc_len_of_row(row) {
                    lengths.insert(row, len);
                }
            }
        }
        for run in &self.runs {
            lengths.extend(run.docs.iter().copied());
        }
        lengths.extend(self.docs.iter().map(|(row, len)| (*row, *len)));
        // Deleted rows are left out of the chunk the seal is about to write, so
        // they must not decide its `base_row_id`/span either.
        if !self.deleted.is_empty() {
            lengths.retain(|row, _| !self.deleted.contains(row));
        }
        Some(lengths.into_iter().collect())
    }

    /// The **realtime** dump path (`MemoryIndexer::Dump(offline=false)`): the
    /// resident tail written straight out, terms in dictionary order.
    ///
    /// C++ keeps the online postings in a `std::map` (`GetOrAddPosting` is
    /// `postings_`), so they are already ordered when `Dump` walks them; the tail
    /// here is insertion ordered, so the indices are sorted instead (the names
    /// are compared in place, never copied). No spill file and no merge is
    /// involved — this is the path a table with no spill run seals through.
    pub(crate) fn for_each_tail_term(
        &self,
        mut f: impl FnMut(
            &str,
            &[storage::invertedindex::disk_segment_reader::PostingEntry],
            &std::collections::BTreeMap<u64, u16>,
        ),
    ) {
        let mut order: Vec<usize> = (0..self.term_names.len()).collect();
        order.sort_unstable_by(|a, b| self.term_names[*a].cmp(&self.term_names[*b]));
        for id in order {
            let list = &self.postings[id];
            if list.list.is_empty() {
                continue;
            }
            let mut hits: Vec<storage::invertedindex::disk_segment_reader::PostingEntry> = list
                .list
                .iter()
                .enumerate()
                .map(|(i, (row, tf, _, _))| (*row, *tf, list.positions(i).to_vec()))
                .collect();
            // A row re-indexed inside the tail appears twice; the segment holds
            // exactly one list per document.
            dedupe_posting_entries(&mut hits);
            if !self.deleted.is_empty() {
                hits.retain(|(row, _, _)| !self.deleted.contains(row));
            }
            if hits.is_empty() {
                continue;
            }
            let empty = std::collections::BTreeMap::new();
            let payloads = self.payloads.get(id).unwrap_or(&empty);
            f(&self.term_names[id], &hits, payloads);
        }
    }

    /// C++: `SortMerger` (`OfflineDump`, `memory_indexer_impl.cpp:792-812`) —
    /// merges the spilled runs and the resident tail (plus a `Load`ed spill
    /// segment) into one posting stream in ascending term order.
    ///
    /// The reference merges k sorted term tuples, so only one term's postings
    /// exist at a time. This walks the same order and holds only the term
    /// *names* for the whole merge, so sealing a large tail never materialises
    /// the segment's positions.
    ///
    /// Sources are ranked oldest to newest and a re-inserted row keeps only its
    /// newest entry, so a row that was spilled and then rewritten ends up with
    /// exactly one posting list (the `InsertGap` case: an out-of-order or
    /// re-inserted document must not leave a stale copy in a run).
    pub(crate) fn for_each_merged_term(
        &self,
        mut f: impl FnMut(
            &str,
            &[storage::invertedindex::disk_segment_reader::PostingEntry],
            &std::collections::BTreeMap<u64, u16>,
        ),
    ) {
        let tail_rank = self.runs.len() as u32 + 1;
        // The union of the sources' dictionaries, in ascending byte order -
        // the order the FST builder requires.
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Some(reader) = &self.spilled {
            names.extend(reader.terms().unwrap_or_default());
        }
        for run in &self.runs {
            names.extend(run.reader.terms().unwrap_or_default());
        }
        names.extend(self.term_names.iter().cloned());
        for term in names {
            // `spilled` (a `Load`ed dump) is the oldest source, then the runs in
            // creation order, then the tail.
            let mut entries: Vec<SourcedEntry> = Vec::new();
            if let Some(reader) = &self.spilled {
                if let Some(hits) = Self::reader_posting_entries(reader, &term) {
                    let payloads = Self::reader_payload_map(reader, &term);
                    entries.extend(hits.into_iter().map(|(row, tf, pos)| {
                        (0, row, tf, pos, *payloads.get(&row).unwrap_or(&0))
                    }));
                }
            }
            for (i, run) in self.runs.iter().enumerate() {
                let rank = i as u32 + 1;
                let Some(hits) = Self::reader_posting_entries(&run.reader, &term) else {
                    continue;
                };
                let payloads = Self::reader_payload_map(&run.reader, &term);
                entries.extend(
                    hits.into_iter()
                        // A re-inserted row's older copy is a stale posting: the
                        // segment must hold exactly one list per document.
                        .filter(|(row, _, _)| self.run_entry_is_current(run.id, *row))
                        .map(|(row, tf, pos)| {
                            (rank, row, tf, pos, *payloads.get(&row).unwrap_or(&0))
                        }),
                );
            }
            if let Some(id) = self.term_ids.get(&term) {
                let id = *id as usize;
                let list = &self.postings[id];
                let tail_payloads = self.payloads.get(id);
                let positions: Vec<(u64, u32, &[u32])> = list
                    .list
                    .iter()
                    .enumerate()
                    .map(|(i, (row, tf, _, _))| (*row, *tf, list.positions(i)))
                    .collect();
                entries.extend(positions.into_iter().map(|(row, tf, pos)| {
                    (
                        tail_rank,
                        row,
                        tf,
                        pos.to_vec(),
                        tail_payloads
                            .and_then(|map| map.get(&row).copied())
                            .unwrap_or(0),
                    )
                }));
            }
            if !entries.is_empty() {
                let (mut hits, table) = dedupe_sourced_entries(entries);
                // Rows deleted after their text reached this tail (or one of its
                // runs) are not documents of the chunk being written.
                if !self.deleted.is_empty() {
                    hits.retain(|(row, _, _)| !self.deleted.contains(row));
                }
                if !hits.is_empty() {
                    f(&term, &hits, &table);
                }
            }
        }
    }

    /// `row -> payload` for `term`, oldest source first so the newest write
    /// wins: a `Load`ed spill segment, then the spill runs, then the memory
    /// tail. Only a `rankfeatures` column has entries.
    pub(crate) fn doc_payloads(&self, term: &str) -> Result<std::collections::BTreeMap<u64, u16>> {
        let mut out = std::collections::BTreeMap::new();
        let mut absorb =
            |reader: &storage::invertedindex::disk_segment_reader::SegmentIndexReader| -> Result<()> {
                out.extend(
                    read_rank_payloads(reader, term)?
                        .into_iter()
                        .filter(|(_, payload)| *payload != 0),
                );
                Ok(())
            };
        if let Some(reader) = &self.spilled {
            absorb(reader)?;
        }
        for run in &self.runs {
            absorb(&run.reader)?;
        }
        if let Some(id) = self.term_ids.get(term) {
            if let Some(map) = self.payloads.get(*id as usize) {
                materialization::reserve_elements::<(u64, u16)>(map.len().saturating_mul(4))?;
                out.extend(map.iter().map(|(row, payload)| (*row, *payload)));
            }
        }
        Ok(out)
    }

    /// C++: `GetColumnLength` for the unsealed segment — the tail wins over the
    /// runs, the runs over each other newest first, and a stale copy of a
    /// re-inserted row is ignored.
    pub(crate) fn doc_len_of(&self, row: u64) -> Option<u32> {
        if let Some(len) = self.docs.get(&row) {
            return Some(*len);
        }
        self.runs
            .iter()
            .rev()
            .filter(|run| self.run_entry_is_current(run.id, row))
            .find_map(|run| run.doc_len(row))
    }

    /// The term's `(row, tf)` list from the unsealed segment, newest source
    /// first: the tail, then the runs from the newest to the oldest. A stale
    /// copy in an older run is dropped, so a term that only lived in the old
    /// text of a re-inserted row disappears.
    pub(crate) fn append_postings_newest_first(&self, term: &str, hits: &mut Vec<(u64, u32)>) {
        if let Some(list) = self.postings_of(term) {
            hits.extend(list.list.iter().map(|(row, tf, _, _)| (*row, *tf)));
        }
        for run in self.runs.iter().rev() {
            let Ok(list) = run.reader.postings(term) else {
                continue;
            };
            hits.extend(
                list.into_iter()
                    .filter(|(row, _)| self.run_entry_is_current(run.id, *row)),
            );
        }
    }

    pub(crate) fn postings_newest_first(&self, term: &str) -> Vec<(u64, u32)> {
        let mut hits = Vec::new();
        self.append_postings_newest_first(term, &mut hits);
        hits
    }

    /// C++: `MemoryIndexer::Dump(false, spill)` — writes the segment as the
    /// C++ file family ([`storage::invertedindex::disk_segment_reader::write_segment_index`]).
    /// Positions travel with each posting (`.pos`), so a sealed segment can
    /// answer phrase queries. The spilled runs are merged in first.
    #[allow(dead_code)] // the product spill path; exercised by `memory_indexer_ut`.
    pub(crate) async fn dump(&self, dir: &str, base_name: &str) -> bool {
        let Some(docs) = self.merged_docs() else {
            return false;
        };
        if docs.is_empty() {
            return false;
        }
        // Same fork as `seal`: `Dump(offline = false)` vs `OfflineDump()`.
        let realtime = self.runs.is_empty() && self.spilled.is_none();
        storage::invertedindex::disk_segment_reader::write_segment_index_streaming(
            dir,
            base_name,
            docs[0].0,
            &docs,
            storage::invertedindex::format::OPTION_FLAG_ALL,
            None,
            &mut |emit| {
                if realtime {
                    self.for_each_tail_term(|term, hits, table| {
                        emit_term_payload(term, hits, table, emit);
                    });
                } else {
                    self.for_each_merged_term(|term, hits, table| {
                        emit_term_payload(term, hits, table, emit);
                    });
                }
            },
        )
        .await
        .is_ok()
    }

    /// C++: `MemoryIndexer::Load` — reads a spilled segment back. Document
    /// lengths and live rows are restored eagerly; postings stay in the
    /// reader and are served by [`Self::segment_posting`].
    #[allow(dead_code)] // the product spill path; exercised by `memory_indexer_ut`.
    pub(crate) fn load(&mut self, dir: &str, base_name: &str) -> bool {
        let flags = storage::invertedindex::format::OPTION_FLAG_ALL;
        let Ok(reader) = storage::invertedindex::disk_segment_reader::SegmentIndexReader::open(
            dir, base_name, 0, flags,
        ) else {
            return false;
        };
        self.reset();
        let rows = reader.rows();
        for row in &rows {
            let len = reader.doc_len_of_row(*row).unwrap_or(0);
            self.docs.insert(*row, len);
            self.total_len += u64::from(len);
            self.live.insert(*row);
        }
        self.n_docs = rows.len();
        self.bytes = rows.len() * std::mem::size_of::<(u64, u32, Vec<u32>)>();
        self.spilled = Some(reader);
        true
    }

    /// C++: `InMemIndexSegmentReader::GetSegmentPosting` — the term's
    /// `(row id, term frequency)` list from the in-memory tail, the spill runs
    /// and/or the loaded reader (a re-inserted row wins over its older copies).
    #[allow(dead_code)] // `InMemIndexSegmentReader`; exercised by `memory_indexer_ut`.
    pub(crate) fn segment_posting(&self, term: &str) -> Option<Vec<(u64, u32)>> {
        let mut hits: Vec<(u64, u32)> = self.postings_newest_first(term);
        if let Some(reader) = &self.spilled {
            if let Ok(mut list) = reader.postings(term) {
                hits.append(&mut list);
            }
        }
        if hits.is_empty() {
            return None;
        }
        dedupe_postings(&mut hits);
        Some(hits)
    }
}

/// One posting entry tagged with the source that produced it: `(source rank,
/// row id, term frequency, positions)`. A higher rank is newer.
pub(crate) type SourcedEntry = (u32, u64, u32, Vec<u32>, u16);

/// Merges one term's entries from several sources: for a re-inserted row the
/// entry with the highest source rank wins (the newest spill run, or the
/// in-memory tail), so a stale copy in an older run is dropped. Entries from
/// the same source keep the [`dedupe_posting_entries`] rule (last frequency,
/// union of the positions), which is what a duplicate inside one tail means.
pub(crate) fn dedupe_sourced_entries(
    mut entries: Vec<SourcedEntry>,
) -> (
    Vec<storage::invertedindex::disk_segment_reader::PostingEntry>,
    std::collections::BTreeMap<u64, u16>,
) {
    entries.sort_by_key(|(rank, row, _, _, _)| (*row, *rank));
    let mut out: Vec<SourcedEntry> = Vec::with_capacity(entries.len());
    for (rank, row, tf, mut positions, payload) in entries {
        match out.last_mut() {
            Some((last_rank, last_row, last_tf, last_positions, last_payload))
                if *last_row == row =>
            {
                if rank > *last_rank {
                    *last_rank = rank;
                    *last_tf = tf;
                    *last_positions = positions;
                    *last_payload = payload;
                } else {
                    *last_tf = tf;
                    last_positions.append(&mut positions);
                    last_positions.sort_unstable();
                    last_positions.dedup();
                    if payload != 0 {
                        *last_payload = payload;
                    }
                }
            }
            _ => out.push((rank, row, tf, positions, payload)),
        }
    }
    let mut payloads = std::collections::BTreeMap::new();
    let hits = out
        .into_iter()
        .map(|(_, row, tf, positions, payload)| {
            if payload != 0 {
                payloads.insert(row, payload);
            }
            (row, tf, positions)
        })
        .collect();
    (hits, payloads)
}

/// How a full-text column's documents and queries are tokenised: the legacy
/// delimiter split (`keyword` / `whitespace`, including `whitespace-<chars>`)
/// plus, when the index was created with a real analyzer family, that analyzer.
///
/// C++: the analyzer `AnalyzerPool::GetAnalyzer` returns for the index's
/// `ANALYZER` option (`column_inverter_impl.cpp` builds the inverter with it).
/// `delims` alone could not express it: `None` doubles for both "standard" and
/// every CJK/n-gram family, which tokenised an `ik` index with the standard
/// analyzer on both the write and the query side.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextTokenizer {
    /// `Some([])` splits on whitespace, `Some(chars)` only on `chars`,
    /// `None` uses the standard tokenizer.
    delims: Option<Vec<char>>,
    /// The analyzer the index was created with, when it is not one of the
    /// families `delims` already reproduces.
    analyzer: Option<String>,
    /// `standard-<language>`: the stemmer that replaces the English default.
    /// `None` for plain `standard` and for a suffix the reference does not
    /// know, both of which keep `STEM_LANG_ENGLISH`.
    stemmer: Option<analyzer::Stemmer>,
    /// Precomputed rendering of the three settings, used as the statement
    /// cache key so a lookup never formats the tokenizer again. Private
    /// fields + setters keep it in step with the settings.
    cache_key: String,
}

impl Default for TextTokenizer {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl TextTokenizer {
    pub(crate) fn new(delims: Option<Vec<char>>, analyzer: Option<String>) -> Self {
        let mut tokenizer = Self {
            delims,
            analyzer,
            stemmer: None,
            cache_key: String::new(),
        };
        tokenizer.refresh_cache_key();
        tokenizer
    }

    /// The precomputed cache key of this tokenizer's settings.
    pub(crate) fn cache_key(&self) -> &str {
        &self.cache_key
    }

    pub(crate) fn delims(&self) -> &Option<Vec<char>> {
        &self.delims
    }

    pub(crate) fn analyzer(&self) -> Option<&str> {
        self.analyzer.as_deref()
    }

    pub(crate) fn has_settings(&self) -> bool {
        self.delims.is_some() || self.analyzer.is_some() || self.stemmer.is_some()
    }

    pub(crate) fn set_delims(&mut self, delims: Option<Vec<char>>) {
        self.delims = delims;
        self.refresh_cache_key();
    }

    /// Replace the stemmer and keep the cache key in step with the settings.
    pub(crate) fn set_stemmer(&mut self, stemmer: Option<analyzer::Stemmer>) {
        self.stemmer = stemmer;
        self.refresh_cache_key();
    }

    fn refresh_cache_key(&mut self) {
        self.cache_key = format!("{:?}|{:?}|{:?}", self.delims, self.analyzer, self.stemmer);
    }

    /// The `standard` analyzer this column tokenises with: the English default,
    /// or - for `standard-<language>` - that language's stemmer with
    /// `AnalyzerPool::GetAnalyzer`'s `standard` tokenizer config (divides
    /// `@#$`, unites `/`).
    pub(crate) fn standard(&self, stem_only: bool) -> analyzer::StandardAnalyzer {
        let mut analyzer = analyzer::StandardAnalyzer::new();
        match self.stemmer {
            Some(stemmer) => {
                let mut config = analyzer::TokenizeConfig::default();
                config.add_divides("@#$");
                config.add_unites("/");
                analyzer.set_tokenizer_config(config);
                analyzer.init_stemmer(stemmer);
            }
            None => analyzer.init_stemmer_english(),
        }
        analyzer.set_stem_only(stem_only);
        analyzer
    }

    /// A `keyword` / `whitespace` field splits only on its delimiters and
    /// scores a constant boost per matching document.
    pub(crate) fn keyword(&self) -> bool {
        matches!(self.delims, Some(ref delims) if delims.is_empty())
    }

    /// C++ `Analyzer::Analyze`: the real analyzer's terms, when one is
    /// configured **and** can be constructed (the dictionary-driven families
    /// need their resource files).
    /// Streams this column's terms when the analyzer can produce them by
    /// reference. `false` means nothing was emitted and the caller has to use
    /// [`tokenize_index_positions`].
    pub(crate) fn for_each_term(
        &self,
        text: &str,
        f: &mut dyn FnMut(analyzer::TermView<'_>),
    ) -> bool {
        if let Some(name) = self.analyzer.as_deref() {
            let Ok(analyzer) = analyzer::AnalyzerPool::instance().get_analyzer(name) else {
                return false;
            };
            return analyzer.for_each_term(text, f);
        }
        if self.delims.is_some() {
            return false;
        }
        self.standard(false).for_each_term(text, f);
        true
    }

    pub(crate) fn analyze(&self, text: &str) -> Option<Vec<analyzer::Term>> {
        let name = self.analyzer.as_deref()?;
        analyzer::AnalyzerPool::instance()
            .get_analyzer(name)
            .ok()
            .map(|analyzer| analyzer.analyze(text))
    }
}

/// `INF_FT_TRACE=1` turns on the full-text diagnostics, `INF_FT_TRACE=<substr>`
/// narrows them to columns whose `table.column` contains the substring.
///
/// The point of these lines is a CI-only failure: a query that answers with no
/// rows on a table full of matches leaves nothing behind but the assertion, so
/// every decision that can make an index empty prints the numbers it decided
/// on. They are silent unless the variable is set - the write path runs them
/// for every seal.
///
/// The records are written at `Info`, not `Debug`: this switch is the thing the
/// operator asked for, so it must work at the default level. A `Debug` record
/// under the guard would make `INF_FT_TRACE=1` print nothing unless
/// `log_level = "debug"` was also set, which is not what the variable means.
pub(crate) fn ft_trace_enabled(what: &str) -> bool {
    match std::env::var("INF_FT_TRACE") {
        Ok(v) if v.is_empty() || v == "0" => false,
        Ok(v) if v == "1" || v == "true" => true,
        Ok(v) => what.contains(v.as_str()),
        Err(_) => false,
    }
}

/// In-memory inverted index for one text column: a [`MemoryIndexer`] for the
/// unsealed segment plus the sealed on-disk segments.
/// C++: the `MemoryIndexer` + `IndexSegmentReader` pair held by a column.
pub(crate) struct TextIndex {
    pub(crate) tokenizer: TextTokenizer,
    /// The unsealed segment: the memory tail plus the spill runs it was
    /// written to when the budget was reached.
    pub(crate) mem: MemoryIndexer,
    /// Bytes the memory tail may hold before it is spilled to a sorted run.
    /// `TEXT_INDEX_BUDGET_BYTES` in production; the tests lower it so a handful
    /// of documents crosses it.
    pub(crate) budget: usize,
    /// The sealed segments, oldest first: each owns one on-disk index
    /// (`.dic`, `.pos`, `.len`) exactly like the reference's per-segment
    /// indexes.
    pub(crate) reader: ColumnIndexReader,
    /// This index's chunk root, `idx_{index_id}`.
    ///
    /// Every chunk lives one level down, in `dir/seg_{segment}` - the
    /// reference's `SegmentIndexMeta::GetSegmentIndexDir`
    /// (`src/storage/catalog/meta/segment_index_meta_impl.cpp:288`), which is
    /// also the directory the catalog's `idx_chunk` records point at. Keeping
    /// the two in one place is what lets a reader be built from the catalog
    /// alone, the way `ColumnIndexReader::Open` is.
    pub(crate) dir: String,
    /// Rows re-indexed after their segment was sealed; the sealed copy is stale
    /// and must not be scored (the memory index holds the new text).
    pub(crate) overridden: IdSet,
    /// The `ROW_ID` segments the catalog listed the last time this index was
    /// told (a compaction's `drop_segments_not_in`, or the build's
    /// `load_sealed_scoped`); `None` means "not told yet".
    ///
    /// A seal that was already writing when a merge reindexed the column
    /// publishes a chunk of a segment the merge retired: its postings name rows
    /// that now live under new ids. `complete_seal` must not clear their
    /// overridden marks - that would put the retired ids back in the postings
    /// after the merge published, and a `topn=3` `MATCH` on a table full of
    /// matches would answer nothing.
    pub(crate) live_segments: Option<std::collections::HashSet<u32>>,
    /// Publication barrier: the first row id of every run a writer announced
    /// (`announce_publish`) but has not published yet, with the number of
    /// writers holding it.
    ///
    /// A chunk's `.len` covers **every** row of `base_row_id..=last_row`, so a
    /// seal must never span a row that is still being tokenised somewhere else:
    /// that row would get length 0 now, and the chunk that publishes it later
    /// would start before the end of this one - two chunks over one row, which
    /// [`Self::optimize_chunks`] then reports as an overlap for good.
    pub(crate) pending_publish: std::collections::BTreeMap<u64, u32>,
    /// The tail taken out for a seal that is being written **without the write
    /// lock**, kept readable in the meantime.
    ///
    /// Sealing is the one operation that does real time inside the column's
    /// lock - FST construction, posting encoding and `fsync` of three or four
    /// files, measured at ~0.9 s for a 20k-row tail - and a query holds the read
    /// guard for its whole run. Taking the tail out of [`Self::mem`] and
    /// publishing it as an extra read source lets the write happen with no lock
    /// held while the rows stay searchable; [`Self::complete_seal`] turns it
    /// into a sealed segment.
    ///
    /// At most one tail is in flight: a seal that failed leaves it here to be
    /// retried instead of merging it back into a tail that other writers may
    /// have appended to in the meantime.
    pub(crate) inflight: Option<InflightTail>,
    /// Duration of the last seal's file write, in microseconds
    /// ([`crate::diagnostics::FulltextStats`]).
    pub(crate) last_seal_us: u64,
    /// Chunks this index sealed and has not recorded in the catalog yet.
    ///
    /// A seal runs on every write path (the capacity trigger, the dump
    /// transaction, `FLUSH DATA`) and none of them holds the catalog handle, so
    /// the seal queues the chunk and whoever owns the engine drains it
    /// (`Engine::record_sealed_text_chunks`). The record is what a reader has
    /// to go by: `load_sealed_scoped` reads the catalog and nothing else.
    pub(crate) unrecorded: Vec<SealedChunk>,
    /// The write gate this index's **directory** shares with every other
    /// instance opened on it ([`dir_gate`]). Held around the file-level work of
    /// a seal, a merge and a build, never across an index lock.
    pub(crate) gate: std::sync::Arc<tokio::sync::Mutex<()>>,
}

/// One chunk a seal wrote: what its catalog record needs.
#[derive(Clone, Debug)]
pub(crate) struct SealedChunk {
    /// `ROW_ID` segment the chunk belongs to.
    pub(crate) segment: u32,
    /// `ft_{base_row_id:016x}`, the chunk's file base name.
    pub(crate) base_name: String,
    pub(crate) base_row_id: u64,
    /// Rows the chunk's `.len` covers.
    pub(crate) row_count: u64,
}

/// A detached tail being written out (see [`TextIndex::inflight`]).
pub(crate) struct InflightTail {
    pub(crate) mem: std::sync::Arc<MemoryIndexer>,
    /// `true` while a thread owns the write, so a second sealer leaves it alone
    /// instead of writing the same files twice.
    pub(crate) writing: bool,
}

impl TextIndex {
    /// The tails, newest first: the resident one, then the tail a seal is
    /// currently writing. Every read path merges them in this order.
    pub(crate) fn tails(&self) -> impl Iterator<Item = &MemoryIndexer> {
        std::iter::once(&self.mem).chain(self.inflight.iter().map(|inflight| &*inflight.mem))
    }

    /// `row -> feature weight` for `term`: the `of_doc_payload` column across
    /// every source, newest write winning. A row re-indexed after its segment
    /// was sealed keeps the memory payload and must not fall back to the
    /// segment's stale one.
    pub(crate) fn doc_payloads(&self, term: &str) -> Result<std::collections::BTreeMap<u64, u16>> {
        let mut out = std::collections::BTreeMap::new();
        for segment in &self.reader.segments {
            out.extend(
                read_rank_payloads(&segment.reader, term)?
                    .into_iter()
                    .filter(|(_, payload)| *payload != 0),
            );
        }
        // Newest tail last, so it overwrites the older copies.
        let mut tail = std::collections::BTreeMap::new();
        for mem in self.tails().collect::<Vec<_>>().into_iter().rev() {
            tail.extend(mem.doc_payloads(term)?);
        }
        // An overridden id is retired: the id itself never resolves again (a
        // re-indexed row gets a new one), so its payload must not answer for the
        // sealed copy either.
        for row in &self.overridden {
            out.remove(row);
        }
        out.extend(tail);
        Ok(out)
    }
}

fn read_rank_payloads(
    reader: &storage::invertedindex::disk_segment_reader::SegmentIndexReader,
    term: &str,
) -> Result<Vec<(u64, u16)>> {
    if materialization::active() {
        if let Ok(Some(meta)) = reader.lookup(term) {
            // Include the decoded vector and the nodes of the maps that merge
            // sealed, spilled and memory postings.
            materialization::reserve_elements::<(u64, u16)>(
                (meta.doc_freq as usize).saturating_mul(4),
            )?;
            // The payload decoder copies the framed document and position
            // streams even when only one document contributes a payload.
            materialization::reserve(
                (meta.pos_end as usize).saturating_sub(meta.doc_start as usize),
            )?;
        }
    }
    Ok(reader.doc_payloads(term).unwrap_or_default())
}

/// One sealed segment's index: the mmap'd reader plus the corpus counts.
///
/// `docs` is the row **span** the chunk covers (its `.len` slots, which a
/// posting's `docid_t` is an offset into) while `live_docs` is what a predicate
/// still sees. They differ once a merge has dropped the rows deleted before it:
/// the slots cannot move, so the span stays and only the statistics shrink.
/// BM25's `N` is the live count - scoring a chunk by its span would divide by
/// documents no query can return.
pub(crate) struct SealedSegment {
    pub(crate) docs: u32,
    /// Documents a predicate still sees (BM25 `N`).
    pub(crate) live_docs: u32,
    /// `sum(dl)` over the live documents (BM25's corpus length).
    pub(crate) total_len: u64,
    pub(crate) reader: storage::invertedindex::disk_segment_reader::SegmentIndexReader,
}

impl SealedSegment {
    pub(crate) fn contains(&self, row: u64) -> bool {
        self.reader.ordinal(row).is_some()
    }
}

/// The unsealed segment, claimed out of its [`TextIndex`] so the files can be
/// written with no lock held ([`TextIndex::claim_seal`] /
/// [`TextIndex::complete_seal`]).
///
/// `Dump(offline = false)` vs `Dump(offline = true)` → `OfflineDump()`
/// (`memory_indexer_impl.cpp:592-601`): a table with no spill run writes the
/// resident tail straight out, one with runs merges them. Both paths exist - the
/// merge does not replace the realtime dump.
///
/// The job only **borrows** the tail through an [`std::sync::Arc`]: the index
/// keeps serving the same postings while the write runs, and the tail's memory
/// (and its run files) are released in [`TextIndex::complete_seal`].
pub(crate) struct SealPlan {
    pub(crate) docs: Vec<(u64, u32)>,
    pub(crate) base_row_id: u64,
    pub(crate) docs_span: u32,
    pub(crate) total_len: u64,
    /// Rows the segment will hold, so the index can clear its override marks.
    pub(crate) overridden_rows: Vec<u64>,
}

/// One group of chunks that `optimize` concatenates into a single chunk.
#[derive(Clone)]
pub(crate) struct MergeRun {
    /// `(base_name, base_row_id)` of every chunk in the run, in row order.
    sources: Vec<(String, u64)>,
    dst: String,
}

/// The chunk merges `optimize` would perform, computed from the segment headers
/// alone so the file work can run **without the column's lock**.
#[derive(Clone)]
pub(crate) struct MergePlan {
    /// The chunk list the plan was made from, re-checked before it is applied.
    signature: Vec<(String, u64)>,
    runs: Vec<MergeRun>,
    /// Rows that were deleted: the merge drops their postings, which is the only
    /// point in a chunk's life where they can be reclaimed.
    deleted: common::RowBitmap,
}

pub(crate) struct SealJob {
    pub(crate) tail: std::sync::Arc<MemoryIndexer>,
    pub(crate) docs: Vec<(u64, u32)>,
    pub(crate) base_row_id: u64,
    pub(crate) docs_span: u32,
    pub(crate) total_len: u64,
    pub(crate) dir: String,
    pub(crate) flags: storage::invertedindex::format::TermMetaFlags,
    /// Rows the segment will hold, so the index can clear its override marks.
    pub(crate) overridden_rows: Vec<u64>,
}

impl SealJob {
    /// Writes the segment's `.dic` / `.pos` / `.len` and opens it. On an
    /// I/O error the caller leaves the tail in flight for a retry rather
    /// than merging it back into a tail other writers may have appended to.
    pub(crate) async fn write(
        &self,
        encode_workers: Option<usize>,
    ) -> std::result::Result<SealedSegment, storage::format::FormatError> {
        let base_name = format!("ft_{:016x}", self.base_row_id);
        // The chunk belongs to the `ROW_ID` segment its rows come from, and the
        // chunk goes into that segment's directory - the place the catalog's
        // `idx_chunk` record names, so a reader can be built from the catalog.
        let dir =
            storage::invertedindex::format::segment_chunk_dir(&self.dir, self.base_row_id >> 32);
        let mem = &*self.tail;
        let realtime = mem.runs.is_empty() && mem.spilled.is_none();
        let docs = &self.docs;
        storage::invertedindex::disk_segment_reader::write_segment_index_streaming(
            &dir,
            &base_name,
            self.base_row_id,
            docs,
            self.flags,
            encode_workers,
            &mut |emit| {
                if realtime {
                    mem.for_each_tail_term(|term, hits, table| {
                        emit_term_payload(term, hits, table, emit);
                    });
                } else {
                    mem.for_each_merged_term(|term, hits, table| {
                        emit_term_payload(term, hits, table, emit);
                    });
                }
            },
        )
        .await?;
        let reader = storage::invertedindex::disk_segment_reader::SegmentIndexReader::open(
            &dir,
            &base_name,
            self.base_row_id,
            self.flags,
        )?;
        Ok(SealedSegment {
            docs: self.docs_span,
            // `docs` was filtered of the rows deleted before the seal, so the
            // chunk it describes holds exactly these documents.
            live_docs: self.docs.len() as u32,
            total_len: self.total_len,
            reader,
        })
    }
}

/// One sealed chunk the catalog lists, where the reference wrote it.
///
/// `dir` is the segment's index directory
/// (`db_{db}/tbl_{tbl}/idx_{idx}/seg_{seg}`) and `base_name` the chunk's
/// `ft_{base_row_id:016x}`; together they name the three files
/// (`ChunkIndexMetaInfo::full_text_files`). The port's runtime index keeps its
/// chunks in one directory per column, so this is only used to adopt them.
#[derive(Debug, Clone)]
pub(crate) struct CatalogChunk {
    pub(crate) dir: String,
    pub(crate) base_name: String,
    pub(crate) base_row_id: u64,
    /// The span the record covers (`ChunkIndexMetaInfo::row_cnt_`): a merged
    /// chunk's name repeats it, and it is what tells a reader which plain chunks
    /// a merged one has replaced.
    pub(crate) row_count: u64,
}

/// One chunk a merge left behind, in the shape the catalog records it:
/// `(segment, base_name, base_row_id, row_count, term_count)`.
///
/// A merge of an index that is not in the cache happens on a detached
/// [`TextIndex`], so what survives has to be described well enough to republish
/// without it - the pairs `ChunkIndexMetaInfo` carries.
pub(crate) type HeldTextChunk = (u32, String, u64, u64, u64);

/// The per-column reader over the sealed segments.
///
/// C++: `ColumnIndexReader` (`src/storage/invertedindex/column_index_reader.cppm`).
/// It owns one `IndexSegmentReader` per sealed segment and answers term
/// postings and document lengths across all of them.
#[derive(Default)]
pub(crate) struct ColumnIndexReader {
    pub(crate) segments: Vec<SealedSegment>,
}

impl ColumnIndexReader {
    /// C++: `GetDocCount` over the segment readers — over the documents a
    /// predicate still sees, which is what BM25's `N` means.
    pub(crate) fn doc_count(&self) -> usize {
        self.segments.iter().map(|s| s.live_docs as usize).sum()
    }

    /// Rows the sealed chunks **cover**, which is not the same figure.
    ///
    /// `doc_count` answers BM25's "how many documents can a predicate return",
    /// so a slot with `len == 0` (a row without text - an `InsertGap`, or a
    /// document whose text produced no term) is not counted there. Coverage asks
    /// the other question: does the index hold this row at all? A row with no
    /// text is still a row the index must account for, or the caller concludes
    /// the column is short and rebuilds for ever.
    ///
    /// This split is what a `total_docs`-based completeness check needed: with
    /// `doc_count` doing both jobs, an index holding 900 rows of which 50 had no
    /// text reported 850 and every later statement rebuilt it - and answered
    /// nothing for the rows past the point where its rebuild stopped.
    pub(crate) fn covered_rows(&self) -> usize {
        self.segments.iter().map(|s| s.reader.doc_count()).sum()
    }

    /// Total token count across the segment readers.
    pub(crate) fn total_len(&self) -> u64 {
        self.segments.iter().map(|s| s.total_len).sum()
    }

    /// C++: `GetIndexReader(term)` — postings from every sealed segment.
    pub(crate) fn postings(&self, term: &str) -> Vec<(u64, u32)> {
        let mut list = Vec::new();
        for seg in &self.segments {
            if let Ok(mut hits) = seg.reader.postings(term) {
                list.append(&mut hits);
            }
        }
        list
    }

    /// C++: `GetColumnLength` — the length recorded by the newest segment
    /// that contains `row`.
    pub(crate) fn doc_len(&self, row: u64) -> Option<u32> {
        self.segments
            .iter()
            .rev()
            .find(|s| s.contains(row))
            .and_then(|s| s.reader.doc_len_of_row(row))
    }

    pub(crate) fn contains(&self, row: u64) -> bool {
        self.segments.iter().any(|s| s.contains(row))
    }
}

/// A block's token offsets, one run after another: a per-block arena costs one
/// allocation instead of one per posting.
#[derive(Default)]
pub(crate) struct PosArena {
    pub(crate) starts: Vec<u32>,
    pub(crate) lens: Vec<u32>,
    pub(crate) buf: Vec<u32>,
}

impl PosArena {
    pub(crate) fn push(&mut self, positions: &[u32]) {
        self.starts.push(self.buf.len() as u32);
        self.lens.push(positions.len() as u32);
        self.buf.extend_from_slice(positions);
    }

    pub(crate) fn get(&self, at: usize) -> &[u32] {
        match (self.starts.get(at), self.lens.get(at)) {
            (Some(start), Some(len)) => self
                .buf
                .get(*start as usize..(*start + *len) as usize)
                .unwrap_or(&[]),
            _ => &[],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.starts.clear();
        self.lens.clear();
        self.buf.clear();
    }
}

enum CatalogChunkLoad {
    Loaded {
        segment: Box<SealedSegment>,
        end: Option<u64>,
    },
    Skipped,
    Broken,
}

fn chunk_covered_by_merged(chunk: &CatalogChunk, merged_spans: &[(u64, u64)]) -> bool {
    merged_spans.iter().any(|(start, end)| {
        chunk.base_row_id >= *start
            && chunk.base_row_id < *end
            && !storage::definition::format::is_merged_fulltext_base_name(&chunk.base_name)
    })
}

fn log_merged_chunk_drop(dir: &str, chunk: &CatalogChunk) {
    if ft_trace_enabled(dir) {
        common::log_info!(
            "[FT] {} drops chunk {} (rows {}..{}): a merged chunk covers it",
            dir,
            chunk.base_name,
            chunk.base_row_id,
            chunk.row_count
        );
    }
}

fn log_chunk_open_failure(dir: &str, chunk: &CatalogChunk) {
    if ft_trace_enabled(dir) {
        common::log_warn!(
            "[FT] {} catalog chunk {} in {} could not be opened",
            dir,
            chunk.base_name,
            chunk.dir
        );
    }
}

fn log_mounted_chunk(dir: &str, chunk: &CatalogChunk, base_row_id: u64, docs: usize) {
    if ft_trace_enabled("FT mount") {
        common::log_info!(
            "[FT] mount dir={} base={} rows={}..{} docs={}",
            dir,
            chunk.base_name,
            base_row_id,
            base_row_id + docs as u64,
            docs
        );
    }
}

fn log_broken_catalog_chunks(dir: &str) {
    if ft_trace_enabled(dir) {
        common::log_warn!("[FT] {} rebuild: a catalog chunk could not be read", dir);
    }
}

async fn catalog_chunk_doc_stats(
    mut reader: storage::invertedindex::disk_segment_reader::SegmentIndexReader,
    manifest: Option<ChunkManifest>,
    docs: usize,
) -> Result<(
    u32,
    u64,
    storage::invertedindex::disk_segment_reader::SegmentIndexReader,
)> {
    let (live_docs, total_len) = match manifest {
        Some(manifest) => (manifest.live_docs, manifest.total_len),
        None => {
            let mut total_len = 0u64;
            let batch = crate::chunk::DEFAULT_VECTOR_SIZE;
            for first in (0..docs).step_by(batch) {
                materialization::check_active()?;
                let end = first.saturating_add(batch).min(docs);
                let (returned, partial) = crate::scheduler()
                    .spawn_blocking(move || {
                        let partial = (first as u32..end as u32)
                            .filter_map(|doc| reader.doc_len(doc))
                            .map(u64::from)
                            .sum::<u64>();
                        (reader, partial)
                    })
                    .await;
                reader = returned;
                total_len += partial;
            }
            (docs as u32, total_len)
        }
    };
    Ok((live_docs, total_len, reader))
}

impl TextIndex {
    pub(crate) fn new(dir: String, tokenizer: TextTokenizer) -> Self {
        // Looked up before `dir` is moved: every instance on one directory has to
        // share the gate, which is what makes a seal and a rebuild exclude each
        // other (`dir_gate`).
        let gate = dir_gate(&dir);
        Self {
            tokenizer,
            mem: MemoryIndexer::new(),
            budget: text_index_budget_bytes(),
            reader: ColumnIndexReader::default(),
            dir,
            overridden: Default::default(),
            live_segments: None,
            pending_publish: Default::default(),
            inflight: None,
            last_seal_us: 0,
            unrecorded: Vec::new(),
            gate,
        }
    }

    /// Announces that rows starting at `from_row` are being tokenised and will
    /// be published into the tail with [`Self::finish_publish`].
    ///
    /// Taken **before** tokenising and released **after** the insert: the window
    /// between the two is exactly the one in which the tail may hold a higher
    /// row id whose text is published while these rows are not, which is what
    /// [`Self::claim_seal`] must not seal across.
    pub(crate) fn announce_publish(&mut self, from_row: u64) {
        *self.pending_publish.entry(from_row).or_insert(0) += 1;
    }

    /// Releases an [`Self::announce_publish`] ticket.
    pub(crate) fn finish_publish(&mut self, from_row: u64) {
        if let Some(writers) = self.pending_publish.get_mut(&from_row) {
            *writers -= 1;
            if *writers == 0 {
                self.pending_publish.remove(&from_row);
            }
        }
    }

    /// The lowest row id some writer has announced but not published yet.
    ///
    /// `None` when every announced row is in the tail. Everything at or above
    /// the barrier is "text still pending", everything below it is settled.
    pub(crate) fn publish_barrier(&self) -> Option<u64> {
        self.pending_publish.keys().next().copied()
    }

    /// Maps the chunks a previous process sealed under `dir`
    /// (`ft_{first_row:016x}.{dic,pos,len,row}`) instead of re-indexing the rows
    /// they cover, and returns the first row id they do **not** cover — 0 when
    /// nothing could be loaded, so the caller rebuilds from the rows.
    ///
    /// A merged chunk (`ft_{first_row:016x}_{rows:x}`, written by
    /// [`Self::optimize_chunks`]) covers a range: plain chunks starting inside it
    /// are leftovers of a merge that crashed before deleting its sources, and are
    /// dropped rather than loaded twice.
    ///
    /// A chunk that cannot be mapped (a torn write at a crash) discards the
    /// whole set: indexing half the table from disk and rebuilding the other
    /// half would count the same documents twice.
    /// [`Self::load_sealed_scoped`] over whatever this index's own directory
    /// holds.
    ///
    /// **Test-only.** Production asks the catalog (see
    /// [`Self::load_sealed_scoped`]); a unit test builds a directory and has no
    /// catalog to name, so this names the chunks it finds and hands them to the
    /// same loader.
    #[cfg(test)]
    pub(crate) async fn load_sealed(&mut self) -> u64 {
        let store = storage::chunk_store::chunk_store();
        let mut bases: Vec<String> = Vec::new();
        for segment in store.list(std::path::Path::new(&self.dir), "seg_") {
            let dir = format!("{}/{}", self.dir, segment);
            for name in store.list(std::path::Path::new(&dir), "ft_") {
                if let Some(base) = name.strip_suffix(".dic") {
                    bases.push(format!("{dir}\t{base}"));
                }
            }
        }
        bases.sort_unstable();
        let chunks: Vec<CatalogChunk> = bases
            .into_iter()
            .filter_map(|entry| {
                let (dir, base) = entry.split_once('\t')?;
                let base_row_id = base
                    .strip_prefix("ft_")
                    .and_then(|hex| hex.split('_').next())
                    .and_then(|hex| u64::from_str_radix(hex, 16).ok())?;
                // A merged chunk (`ft_{base:016x}_{rows:x}`) repeats its span in
                // the name; a plain one does not carry a count at all, and only
                // the merged form's is read (the loader uses it to retire the
                // plain chunks a merge replaced).
                let row_count = base
                    .strip_prefix("ft_")
                    .and_then(|rest| rest.split_once('_'))
                    .and_then(|(_, rows)| u64::from_str_radix(rows, 16).ok())
                    .unwrap_or(0);
                Some(CatalogChunk {
                    dir: dir.to_string(),
                    base_name: base.to_string(),
                    base_row_id,
                    row_count,
                })
            })
            .collect();
        self.load_sealed_scoped(&chunks).await.unwrap()
    }

    /// Copies chunks the **reference** wrote into this index's own directory.
    ///
    /// The reference stores a chunk in the segment's directory
    /// (`db_{db}/tbl_{tbl}/idx_{idx}/seg_{seg}/ft_{base}.{dic,pos,len}`) and
    /// keeps the list in the catalog (`ChunkIndexMetaInfo`); it never scans a
    /// directory for them. The port's runtime index lives in one directory per
    /// column, so a directory the reference produced has no chunk the loader
    /// would find — this copies them over, through the chunk store, and the
    /// normal load path then maps them.
    ///
    /// Copying rather than reading in place keeps a single directory per index
    /// (which is what the merge and the run-file cleanup assume) at the cost of
    /// one copy when a reference directory is opened by the port for the first
    /// time. A chunk already present under this directory is left alone.
    /// [`Self::load_sealed`] with the `ROW_ID` segments the catalog still
    /// lists. A chunk of any other segment belongs to rows a compaction moved,
    /// so it is removed instead of loaded: its row ids name no live row.
    ///
    /// `catalog` is the chunk list the catalog holds for this index, in the
    /// reference's layout. It is the fallback when this index's own directory
    /// has nothing: that is the shape of a directory the reference wrote, and
    /// adopting those chunks beats re-indexing the whole column.
    pub(crate) async fn load_sealed_scoped(&mut self, catalog: &[CatalogChunk]) -> Result<u64> {
        if catalog.is_empty() {
            return Ok(0);
        }
        // **The catalog is the whole input.** `ColumnIndexReader::Open` walks
        // `SegmentIndexIDs -> ChunkIDs` and reads each chunk's `chunk_info`; it
        // never lists a directory, which is what makes a compaction safe -
        // dropping the segment's id makes its chunks unreachable at once, and
        // what `Cleanup` removes afterwards can no longer be read. A chunk that
        // is on disk but not in the catalog (a merge's superseded source, a
        // directory another engine wrote) is therefore **not** loaded.
        materialization::reserve_elements::<(SealedSegment, (u64, u64), usize)>(catalog.len())?;
        let mut segments = Vec::with_capacity(catalog.len());
        let mut next = 0u64;
        // A chunk whose files do not validate is the remains of a publish that
        // never finished (or of two generations mixed by a retried seal). Its
        // rows are committed rows whose postings are gone, so the only correct
        // answer is to re-index the column from the blocks - and that rebuild
        // starts at row 0, which would overlap every chunk already loaded. So
        // one broken chunk retires the whole set: the caller rebuilds from
        // scratch, and `Cleanup` removes what is on disk.
        // A merge publishes the merged chunk and unlinks its sources in two
        // steps, so a crash in between leaves `ft_{base:016x}_{rows:x}` recorded
        // next to the plain chunks it replaced (`apply_merge`). Mapping both
        // copies puts every row of the range in the index twice, and
        // `total_docs` stops being the number of rows the index can answer for.
        // The merged chunk is the newer one, so a plain chunk whose base falls
        // inside a merged chunk's span is dropped - the resolution `apply_merge`
        // notes here (the reference never meets the state: its merge rewrites
        // chunk *ids* rather than files).
        let merged_spans: Vec<(u64, u64)> = catalog
            .iter()
            .filter(|chunk| {
                storage::definition::format::is_merged_fulltext_base_name(&chunk.base_name)
            })
            .map(|chunk| (chunk.base_row_id, chunk.base_row_id + chunk.row_count))
            .collect();
        let mut broken = false;
        for chunk in catalog {
            if chunk_covered_by_merged(chunk, &merged_spans) {
                log_merged_chunk_drop(&self.dir, chunk);
                continue;
            }
            match self.load_catalog_chunk(chunk).await? {
                CatalogChunkLoad::Broken => {
                    broken = true;
                    break;
                }
                CatalogChunkLoad::Skipped => continue,
                CatalogChunkLoad::Loaded { segment, end } => {
                    if let Some(end) = end {
                        next = next.max(end);
                    }
                    segments.push(*segment);
                }
            }
        }
        if broken {
            log_broken_catalog_chunks(&self.dir);
            return Ok(0);
        }
        if segments.is_empty() {
            return Ok(0);
        }
        self.reader.segments = segments;
        Ok(next)
    }

    async fn load_catalog_chunk(&self, chunk: &CatalogChunk) -> Result<CatalogChunkLoad> {
        // A chunk's `chunk_info` names its first row id, and that is what
        // turns a posting's dense ordinal back into a row id.
        let base_row_id = chunk.base_row_id;
        materialization::reserve_elements::<u8>(
            chunk.dir.len().saturating_add(chunk.base_name.len()),
        )?;
        let dir = chunk.dir.clone();
        let base_name = chunk.base_name.clone();
        let opened = crate::scheduler()
            .spawn_blocking(move || {
                let reader = storage::invertedindex::disk_segment_reader::SegmentIndexReader::open(
                    &dir,
                    &base_name,
                    base_row_id,
                    storage::invertedindex::format::OPTION_FLAG_ALL,
                )?;
                let manifest = ChunkManifest::read(&dir, &base_name)?;
                Ok::<_, storage::definition::format::FormatError>((reader, manifest))
            })
            .await;
        let Ok((reader, manifest)) = opened else {
            log_chunk_open_failure(&self.dir, chunk);
            return Ok(CatalogChunkLoad::Broken);
        };
        let docs = reader.doc_count();
        if docs == 0 {
            return Ok(CatalogChunkLoad::Skipped);
        }
        // The marker carries what the files cannot: after a merge drops the
        // rows deleted before it, the span (and therefore `docs`) still
        // covers them while BM25's `N` and `sum(dl)` do not.
        let (live_docs, total_len, reader) =
            catalog_chunk_doc_stats(reader, manifest, docs).await?;
        let end = reader.row_range().map(|(_, last)| last + 1);
        log_mounted_chunk(&self.dir, chunk, base_row_id, docs);
        Ok(CatalogChunkLoad::Loaded {
            segment: Box::new(SealedSegment {
                docs: docs as u32,
                live_docs,
                total_len,
                reader,
            }),
            end,
        })
    }

    /// Where the loaded chunk list stops being contiguous inside one `ROW_ID`
    /// segment, if it does.
    ///
    /// A hole is legitimate on its own: rows between two seals may have no
    /// postings at all (`InsertGap`), or the rows in between may not exist, and
    /// `load_sealed` must keep the chunks on both sides of it
    /// (`optimize_merges_every_contiguous_run`). It is only *evidence of a lost
    /// chunk* when the caller also finds the index short of the table's rows:
    /// chunks are published under a name derived from their first row id, so a
    /// chunk that a second writer overwrote with a narrower one leaves exactly
    /// this shape - and `next` cannot repair it, because it resumes at the
    /// largest end and the rows inside the hole are then indexed never again.
    pub(crate) fn first_coverage_hole(&self) -> Option<u64> {
        let mut order: Vec<usize> = (0..self.reader.segments.len()).collect();
        order.sort_by_key(|at| self.reader.segments[*at].reader.base_row_id());
        for pair in order.windows(2) {
            let previous = &self.reader.segments[pair[0]];
            let following = &self.reader.segments[pair[1]];
            let (previous_base, following_base) = (
                previous.reader.base_row_id(),
                following.reader.base_row_id(),
            );
            // Two `ROW_ID` segments are 2^32 apart, and a segment's chunk list
            // starts where its own rows start: only a gap *inside* one segment
            // can be a lost chunk.
            if (previous_base >> 32) != (following_base >> 32) {
                continue;
            }
            let Some((_, previous_last)) = previous.reader.row_range() else {
                continue;
            };
            if following_base > previous_last + 1 {
                return Some(previous_last + 1);
            }
        }
        None
    }

    /// Drops every sealed chunk at or after `hole`, files included, so a caller
    /// can re-index those rows from the blocks without counting them twice.
    /// Returns how many chunks were dropped. The chunks below `hole` stay: they
    /// are still the truth for the rows they cover.
    pub(crate) fn drop_chunks_from(&mut self, hole: u64) -> usize {
        let mut kept = Vec::with_capacity(self.reader.segments.len());
        let mut dropped = 0usize;
        for segment in std::mem::take(&mut self.reader.segments) {
            if segment.reader.base_row_id() >= hole {
                storage::invertedindex::chunk_manifest::remove_chunk(
                    &self.dir,
                    segment.reader.base_name(),
                );
                dropped += 1;
            } else {
                kept.push(segment);
            }
        }
        self.reader.segments = kept;
        dropped
    }

    /// Documents in the column across the sealed segments and the unsealed
    /// segment (the memory tail, a tail in flight and their spill runs).
    ///
    /// **BM25's `N`**, not a coverage figure: see [`Self::covered_rows`] for the
    /// one completeness checks have to use.
    pub(crate) fn total_docs(&self) -> usize {
        self.tails().map(|mem| mem.pending_docs()).sum::<usize>() + self.reader.doc_count()
    }

    /// Rows this index **accounts for**, whether or not they carry text.
    ///
    /// The counterpart of [`Self::total_docs`] for every check that compares the
    /// index against the table's row count: a row with no text is a row the
    /// index must still cover, so counting it as missing makes the index look
    /// short for ever and rebuild on every statement.
    ///
    /// The unsealed side counts every row the tail holds a document slot for -
    /// `pending_docs` drops the rows deleted before the seal, and those are rows
    /// no reader should see either.
    pub(crate) fn covered_rows(&self) -> usize {
        self.tails().map(|mem| mem.pending_docs()).sum::<usize>() + self.reader.covered_rows()
    }

    /// The `ROW_ID` segments (`row >> 32`) this index holds documents for.
    ///
    /// A freshly built index may only be cached while every segment it covers is
    /// still listed by the catalog: a compaction renumbers the rows of the
    /// segments it takes, so a posting that names a retired segment resolves to
    /// nothing (or to another row). The set of covered segments decides that
    /// exactly; a timestamp comparison cannot, because a statement reads at
    /// `current_ts() + 1` and other transactions keep committing past a running
    /// merge's ts while its drops are still invisible (see
    /// `Engine::publish_text_index`).
    pub(crate) fn covered_row_segments(&self) -> std::collections::BTreeSet<u32> {
        let mut segments = std::collections::BTreeSet::new();
        let mut add = |first: u64, last: u64| {
            for id in (first >> 32)..=(last >> 32) {
                segments.insert(id as u32);
            }
        };
        for segment in &self.reader.segments {
            if let Some((first, last)) = segment.reader.row_range() {
                add(first, last);
            }
        }
        for tail in self.tails() {
            if let Some((first, last)) = tail.row_range {
                add(first, last);
            }
        }
        segments
    }

    /// Whether this index already holds **the last** of `rows`.
    ///
    /// A write applies its index work under the table's builder gate, so by the
    /// time it runs, the build that went first may already have read these rows
    /// from the block mirror - it reads every committed row, not a window - and
    /// writing them again would double every posting (`covered_rows` would count
    /// a row twice, and a search would rank it twice). So the write asks whether
    /// the build got this batch, and one row settles it:
    ///
    /// **The last row is enough.** `rows` is ascending, so the last id is the
    /// highest the batch owns; a build reads rows in id order and stops at the
    /// table's last row, so an index that holds the last row also holds every
    /// smaller id - the batch's included. Row ids are never reused, so "holds
    /// the id" cannot mean a previous, deleted occupant of it.
    ///
    /// A span is how a chunk states that: its `.len` covers
    /// `base_row_id..=base_row_id + row_cnt - 1`, and a row with no text is
    /// still a document of the chunk (length 0, `InsertGap`). The reference's
    /// `MemIndexer::GetRowCount()`-vs-`begin_row_id_` window is the same test.
    pub(crate) fn covers_rows(&self, rows: &[u64]) -> bool {
        let Some(&last) = rows.last() else {
            return true;
        };
        // `row_range` is inclusive on both ends: the chunk's `.len` addresses
        // `base_row_id..=base_row_id + row_cnt - 1`.
        self.reader
            .segments
            .iter()
            .filter_map(|segment| segment.reader.row_range())
            .chain(self.tails().filter_map(|tail| tail.row_range))
            .any(|(first, last_row)| first <= last && last <= last_row)
    }

    /// Writes the current (unsealed) segment's index to disk and clears the
    /// in-memory postings. The spill runs are merged into the segment first.
    /// Returns `false` (leaving the tail readable) if the files cannot be
    /// written, so a failure never loses results.
    ///
    /// This variant writes **while the caller holds the write lock**; the insert
    /// and checkpoint paths use [`Self::claim_seal`] + [`Self::complete_seal`]
    /// instead so the I/O runs with no lock held.
    pub(crate) async fn seal(&mut self) -> bool {
        self.seal_with(None).await
    }

    /// [`Self::seal`] with the encode-worker budget of the caller. The startup
    /// recovery passes its budget; online callers pass `None` and keep the
    /// original `available_parallelism()` strategy.
    pub(crate) async fn seal_with(&mut self, encode_workers: Option<usize>) -> bool {
        let Some(job) = self.claim_seal() else {
            return false;
        };
        let started = std::time::Instant::now();
        let written = job.write(encode_workers).await;
        self.last_seal_us = started.elapsed().as_micros() as u64;

        match written {
            Ok(segment) => {
                self.complete_seal(job, segment);
                true
            }
            Err(error) => {
                common::log_warn!("full-text seal: {error}");
                self.abort_seal(job);
                false
            }
        }
    }

    /// The `ROW_ID` segment (`row >> 32`) the unsealed chunk belongs to, if it
    /// holds any row. The writer puts one `base_row_id` and one contiguous `.len`
    /// per chunk, so an unsealed chunk may only carry rows of one segment.
    pub(crate) fn unsealed_segment(&self) -> Option<u64> {
        // The oldest unsealed row decides: a tail in flight is written first,
        // and the resident tail may only cross into another `ROW_ID` segment
        // after it is gone.
        self.tails()
            .filter_map(|mem| mem.unsealed_first_row())
            .min()
            .map(|row| row >> 32)
    }

    /// True when the unsealed segment has reached `mem_index_capacity` rows and
    /// should be sealed, when a previous seal failed and its tail is still
    /// waiting to be written, or when the resident tail exceeds the safety byte
    /// ceiling (1 GiB).
    ///
    /// The primary bound is the reference's row count
    /// (`new_txn_index_impl.cpp:1381`, `memory_indexer->GetRowCount() >=
    /// mem_index_capacity`), with a 1 GiB safety byte ceiling so huge documents
    /// cannot grow unboundedly when `unsealed_memory_quota` is 0 (disabled).
    pub(crate) fn should_seal(&self, capacity: usize) -> bool {
        const TEXT_SEGMENT_SAFETY_BYTES: usize = 1024 * 1024 * 1024;
        if self.inflight.is_some() {
            return true;
        }
        (capacity > 0 && self.mem.pending_docs() >= capacity)
            || self.mem.mem_used() >= TEXT_SEGMENT_SAFETY_BYTES
    }

    /// Takes the work of one seal, so the caller can [`SealJob::write`] it with
    /// **no lock held** and then [`Self::complete_seal`] it.
    ///
    /// The tail moves into [`Self::inflight`], where the read paths still see
    /// it: the rows stay searchable while their segment is written, which is
    /// what makes the unlocked write safe. A tail left in flight by a failed
    /// write is claimed again here (retry) before a new one is detached.
    ///
    /// `None` when there is nothing to seal, another thread is already writing
    /// the in-flight tail, **or when a row of the span is still being indexed by
    /// another writer** ([`Self::publish_barrier`]): the tail then keeps growing
    /// and the next attempt seals the rows in row-id order instead of writing a
    /// chunk that the delayed publication would overlap.
    pub(crate) fn claim_seal(&mut self) -> Option<SealJob> {
        let dir = self.dir.clone();
        if let Some(inflight) = &mut self.inflight {
            if inflight.writing {
                return None;
            }
            let plan = Self::seal_plan(&inflight.mem)?;
            inflight.writing = true;
            return Some(Self::seal_job(plan, inflight.mem.clone(), dir));
        }
        // Validate *before* taking the tail out, so a refusal leaves it where it
        // is: an empty tail, or rows of two `ROW_ID` segments.
        let plan = Self::seal_plan(&self.mem)?;
        // Rows below the barrier are settled; a row at or above it has its text
        // in another writer's hands. Sealing across it would write length 0 for
        // that row and then overlap the chunk that publishes it.
        let last_row = plan.base_row_id + u64::from(plan.docs_span) - 1;
        if self
            .publish_barrier()
            .is_some_and(|pending| last_row >= pending)
        {
            return None;
        }
        let tail = std::sync::Arc::new(std::mem::take(&mut self.mem));
        self.inflight = Some(InflightTail {
            mem: tail.clone(),
            writing: true,
        });
        Some(Self::seal_job(plan, tail, dir))
    }

    /// What a chunk would contain, computed without moving the tail: `None` when
    /// there is nothing expressible.
    fn seal_plan(tail: &MemoryIndexer) -> Option<SealPlan> {
        let docs = tail.merged_docs()?;
        if docs.is_empty() {
            return None;
        }
        let base_row_id = docs[0].0;
        let last_row = docs[docs.len() - 1].0;
        // The segment covers `base_row_id..base_row_id + docs_span`: the
        // reference's `ChunkIndexMetaInfo::row_cnt`. A row with no text (the
        // reference's `InsertGap`) is a zero-length document inside that range,
        // which is why the span, not the document count, is what the chunk
        // records.
        //
        // The span is only expressible when every row belongs to the same
        // `ROW_ID` segment: two segments are 2^32 apart, so their span neither
        // fits `u32` nor is meant to be allocated. The insert path seals a tail
        // before a row of the next segment arrives, so this is a guard against
        // writing (and allocating) across a segment gap rather than a case to
        // handle - refuse instead of truncating the span.
        let span = last_row - base_row_id + 1;
        if (last_row >> 32) != (base_row_id >> 32) || span > u64::from(u32::MAX) {
            return None;
        }
        Some(SealPlan {
            total_len: tail.pending_len(),
            overridden_rows: docs.iter().map(|(row, _)| *row).collect(),
            docs,
            base_row_id,
            docs_span: span as u32,
        })
    }

    fn seal_job(plan: SealPlan, tail: std::sync::Arc<MemoryIndexer>, dir: String) -> SealJob {
        SealJob {
            tail,
            docs: plan.docs,
            base_row_id: plan.base_row_id,
            docs_span: plan.docs_span,
            total_len: plan.total_len,
            dir,
            flags: storage::invertedindex::format::OPTION_FLAG_ALL,
            overridden_rows: plan.overridden_rows,
        }
    }

    /// Publishes a segment written by [`SealJob::write`]. The new segment now
    /// carries the current text of every row it holds, so those rows are no
    /// longer shadowed by an older sealed copy; the tail's memory and its
    /// transient spill files are released.
    ///
    /// The exception is a chunk of a `ROW_ID` segment a merge retired: the seal
    /// was already writing when the merge reindexed the column, so the rows it
    /// holds are the ids the merge moved, not the new ones. Their marks stay -
    /// see the note below.
    pub(crate) fn complete_seal(&mut self, job: SealJob, reader: SealedSegment) {
        for row in &job.overridden_rows {
            self.overridden.remove(row);
        }
        // Clearing the marks of a chunk the merge retired would put the retired
        // ids back in the postings *after* the merge published: `drop_segments_not_in`
        // ran before this chunk existed, so nothing else drops them, and `MATCH`
        // then fills its top-n with rows no fetch can resolve (0 rows on a table
        // full of matches).
        //
        // A segment the snapshot does not list is only retired when a *newer*
        // one is live: row-id segments are allocated in ascending order, and an
        // append opens the next id without telling this index, so its chunk is
        // newer than every id recorded here and must keep its rows visible.
        let segment = (reader.reader.base_row_id() >> 32) as u32;
        let retired = self
            .live_segments
            .as_ref()
            .is_some_and(|live| !live.contains(&segment) && live.iter().any(|id| *id > segment));
        if retired {
            self.overridden.extend(job.overridden_rows.iter().copied());
        }
        // The runs were merged into the segment (`MemoryIndexer::Reset`).
        for run in &job.tail.runs {
            run.remove();
        }
        if self
            .inflight
            .as_ref()
            .is_some_and(|inflight| std::sync::Arc::ptr_eq(&inflight.mem, &job.tail))
        {
            self.inflight = None;
        }
        self.reader.segments.push(reader);
        self.unrecorded.push(SealedChunk {
            segment: (job.base_row_id >> 32) as u32,
            base_name: format!("ft_{:016x}", job.base_row_id),
            base_row_id: job.base_row_id,
            row_count: u64::from(job.docs_span),
        });
    }

    /// Releases the claim after a failed write. The tail **stays in flight**, so
    /// its rows remain searchable and the next seal retries it; merging it back
    /// into `self.mem` would race with writers that appended to the fresh tail.
    pub(crate) fn abort_seal(&mut self, job: SealJob) {
        if let Some(inflight) = &mut self.inflight {
            if std::sync::Arc::ptr_eq(&inflight.mem, &job.tail) {
                inflight.writing = false;
            }
        }
    }

    /// `NewTxn::OptimizeFtIndex` (`new_txn_index_impl.cpp:2179-2270`): merges
    /// the sealed chunks of one segment into
    /// `ft_{base:016x}_{rows:x}` chunks and drops the sources.
    ///
    /// **Deviation from the reference, on purpose.** The reference walks the
    /// chunk list against the running offset and **stops at the first gap**
    /// (`:2219-2227`), so after one hole the rest of the list is never merged
    /// again and the segment count only grows. Rows are append-only here, so a
    /// gap is rare - but one is enough to freeze the chunk list forever, and a
    /// frozen list is paid for by every query. This merges **every** run of
    /// contiguous dense chunks instead, which produces chunks the reference
    /// would also accept (same naming, same `.len` shape) and leaves the
    /// chunk list bounded.
    ///
    /// A run of one chunk is skipped (the reference's
    /// `if chunk_ids.size() <= 1 { return }`). A chunk that starts *before* the
    /// run being built is an overlap, which is unrecoverable (`:2228-2233`) and
    /// still refused. Returns the number of merges.
    ///
    /// The three phases are split so the I/O can run with no lock held
    /// ([`Self::plan_merge`] / [`Self::merge_runs`] / [`Self::apply_merge`]);
    /// this wrapper is the lock-held form the unit tests and any caller that
    /// already owns the write guard use.
    ///
    /// Production goes through [`crate::engine::state::optimize_text_index_unlocked`],
    /// which runs the I/O outside the lock.
    #[cfg(test)]
    pub(crate) fn optimize_chunks(&mut self) -> crate::Result<usize> {
        self.optimize_chunks_with(&common::RowBitmap::new())
    }

    /// [`Self::optimize_chunks`] with the table's deleted rows, which is what
    /// production passes: the merge is where their postings are reclaimed.
    #[cfg(test)]
    pub(crate) fn optimize_chunks_with(
        &mut self,
        deleted: &common::RowBitmap,
    ) -> crate::Result<usize> {
        let Some(plan) = self.plan_merge(deleted)? else {
            return Ok(0);
        };
        let merged = Self::merge_runs(&self.dir, &plan);
        Ok(self.apply_merge(&plan, merged))
    }

    /// The chunk list's identity: re-checked under the lock before a merge that
    /// ran without it is applied.
    pub(crate) fn segment_signature(&self) -> Vec<(String, u64)> {
        self.reader
            .segments
            .iter()
            .map(|segment| {
                (
                    segment.reader.base_name().to_string(),
                    segment.reader.base_row_id(),
                )
            })
            .collect()
    }

    /// Groups the sealed chunks into the runs `optimize` would concatenate, in
    /// the order it merges them. `None` when no run holds two chunks (nothing to
    /// do); `Err` on an overlap that cannot be merged.
    ///
    /// Pure: it reads the segment headers and touches no files, so the plan can
    /// be made under the lock and executed outside it.
    pub(crate) fn plan_merge(
        &self,
        deleted: &common::RowBitmap,
    ) -> crate::Result<Option<MergePlan>> {
        let segments = &self.reader.segments;
        if segments.len() < 2 {
            return Ok(None);
        }
        let mut order: Vec<usize> = (0..segments.len()).collect();
        order.sort_by_key(|index| segments[*index].reader.base_row_id());

        let mut runs: Vec<MergeRun> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        let mut current_end = 0u64;
        for index in order {
            let segment = &segments[index];
            let base = segment.reader.base_row_id();
            // A run is a set of chunks of **one** `ROW_ID` segment that start
            // exactly where the previous one ended. A chunk may itself hold rows
            // without text (an `InsertGap`): its `.len` covers the whole span and
            // the merger re-pads those slots, so density inside a chunk is not a
            // requirement.
            let Some((_, last)) = segment.reader.row_range() else {
                // A chunk that spans no row has nothing to merge.
                Self::flush_run(&mut runs, &mut current, segments);
                continue;
            };
            if !current.is_empty()
                && (base >> 32) != (segments[current[0]].reader.base_row_id() >> 32)
            {
                // Two `ROW_ID` segments are 2^32 apart: a merged `docid_t` is a
                // `u32`, so they cannot share one chunk.
                Self::flush_run(&mut runs, &mut current, segments);
            }
            if !current.is_empty() && base < current_end {
                return Err(crate::Error::Invalid(format!(
                    "full-text chunks overlap: chunk '{}' starts at row {base}, but the run \
                     already covers up to row {}",
                    segment.reader.base_name(),
                    current_end - 1
                )));
            }
            if !current.is_empty() && base > current_end {
                // A hole between two chunks closes the run: the merged `.len`
                // would have to span the rows in between, and a hole of many
                // rows inflates it (4 bytes per row) for nothing.
                Self::flush_run(&mut runs, &mut current, segments);
            }
            current.push(index);
            current_end = last + 1;
        }
        Self::flush_run(&mut runs, &mut current, segments);
        if runs.is_empty() {
            return Ok(None);
        }
        Ok(Some(MergePlan {
            signature: self.segment_signature(),
            runs,
            deleted: deleted.clone(),
        }))
    }

    /// Turns the gathered chunk indices into a [`MergeRun`] when the run holds
    /// two or more chunks; a single chunk is left alone.
    fn flush_run(runs: &mut Vec<MergeRun>, current: &mut Vec<usize>, segments: &[SealedSegment]) {
        let members = std::mem::take(current);
        if members.len() < 2 {
            return;
        }
        let base_row_id = segments[members[0]].reader.base_row_id();
        // The merged chunk spans from the first member's base to the last
        // member's last row - `segments.docs` sums the members' spans, which
        // under-counts once a hole between them is padded, and the `.len` array
        // the merger writes is the whole span.
        let last_row = members
            .last()
            .and_then(|index| segments[*index].reader.row_range().map(|(_, last)| last))
            .unwrap_or(base_row_id);
        let rows = last_row + 1 - base_row_id;
        runs.push(MergeRun {
            sources: members
                .iter()
                .map(|i| {
                    (
                        segments[*i].reader.base_name().to_string(),
                        segments[*i].reader.base_row_id(),
                    )
                })
                .collect(),
            dst: storage::fulltext_base_name(base_row_id, Some(rows)),
        });
    }

    /// Writes every run's merged chunk and opens it. **Touches no in-memory
    /// state**, so it runs with the lock released; a run that fails maps to
    /// `None` and keeps its sources.
    pub(crate) fn merge_runs(dir: &str, plan: &MergePlan) -> Vec<Option<SealedSegment>> {
        let flags = storage::invertedindex::format::OPTION_FLAG_ALL;
        plan.runs
            .iter()
            .map(|run| {
                let sources: Vec<storage::invertedindex::index_merger::ColumnSource> = run
                    .sources
                    .iter()
                    .map(|(base_name, base_row_id)| {
                        storage::invertedindex::index_merger::ColumnSource {
                            base_name: base_name.clone(),
                            base_row_id: *base_row_id,
                        }
                    })
                    .collect();
                let base_row_id = run.sources[0].1;
                // A run only merges chunks of one `ROW_ID` segment (its members
                // are contiguous), so they all live in that segment's directory.
                let run_dir =
                    storage::invertedindex::format::segment_chunk_dir(dir, base_row_id >> 32);
                // The deleted rows are dropped here, which is the only point
                // where their postings can be reclaimed: a chunk is immutable
                // once published, and the `.len` slot of a row cannot move
                // because a posting's id is `row - base_row_id`.
                let merged =
                    storage::invertedindex::index_merger::ColumnIndexMerger::new(&run_dir, flags)
                        .merge_with(&sources, &run.dst, Some(&plan.deleted))
                        .and_then(|stats| {
                            storage::invertedindex::disk_segment_reader::SegmentIndexReader::open(
                                &run_dir,
                                &run.dst,
                                base_row_id,
                                flags,
                            )
                            .map(|reader| (stats, reader))
                        });
                match merged {
                    Ok((stats, reader)) => Some(SealedSegment {
                        // The merger reports what it actually wrote, not the
                        // plan's estimate: a hole between two sources widens the
                        // span the `.len` array covers.
                        docs: stats.span_docs,
                        live_docs: stats.live.docs,
                        total_len: stats.live.total_len,
                        reader,
                    }),
                    Err(_) => {
                        // The merger has already renamed its output into place,
                        // so a failure in the *last* step must remove those
                        // files: leaving them beside the intact sources would
                        // make the next `load_sealed` count every row in the
                        // range twice.
                        //
                        // The output lives in the **segment's** directory
                        // (`segment_chunk_dir`), not in the column's root: the
                        // cleanup has to name the same directory the merge wrote to.
                        remove_run_files(&run_dir, &run.dst);
                        None
                    }
                }
            })
            .collect()
    }

    /// Swaps the merged chunks in, if the chunk list is still the one the plan
    /// was made from. Returns how many merges were applied.
    ///
    /// A list that moved (a concurrent seal appended a chunk, an earlier optimize
    /// replaced one) is left untouched and the outputs are removed: the next tick
    /// plans again from the current list.
    pub(crate) fn apply_merge(
        &mut self,
        plan: &MergePlan,
        mut merged: Vec<Option<SealedSegment>>,
    ) -> usize {
        if self.segment_signature() != plan.signature {
            for (run, result) in plan.runs.iter().zip(merged.iter_mut()) {
                if result.take().is_some() {
                    let run_dir = storage::invertedindex::format::segment_chunk_dir(
                        &self.dir,
                        run.sources[0].1 >> 32,
                    );
                    remove_run_files(&run_dir, &run.dst);
                }
            }
            return 0;
        }
        let mut applied = 0usize;
        let mut done = vec![false; plan.runs.len()];
        // Which run a chunk belongs to, by base name.
        let owner: std::collections::HashMap<&str, usize> = plan
            .runs
            .iter()
            .enumerate()
            .flat_map(|(index, run)| {
                run.sources
                    .iter()
                    .map(move |(name, _)| (name.as_str(), index))
            })
            .collect();
        // A run whose merge failed keeps **every** source: the files are still on
        // disk and they are the only copy of those rows' postings. Dropping the
        // members behind the first one (the shape this loop used to have) made
        // the index answer without those rows until the next reopen, while the
        // files looked healthy the whole time.
        let failed: Vec<bool> = merged.iter().map(Option::is_none).collect();
        let segments = std::mem::take(&mut self.reader.segments);
        let mut out: Vec<SealedSegment> = Vec::with_capacity(segments.len());
        for segment in segments {
            let base_name = segment.reader.base_name().to_string();
            let Some(&run_index) = owner.get(base_name.as_str()) else {
                out.push(segment);
                continue;
            };
            if failed[run_index] {
                out.push(segment);
                continue;
            }
            // The merged chunk takes the place of the run's first member; the
            // rest of the run's chunks disappear into it.
            if plan.runs[run_index].sources[0].0 != base_name {
                continue;
            }
            match merged[run_index].take() {
                Some(reader) => {
                    out.push(reader);
                    done[run_index] = true;
                    applied += 1;
                }
                // Unreachable while `failed` above is exact; keeping the sources
                // is the only safe answer if it ever is not.
                None => out.push(segment),
            }
        }
        // Rename-then-unlink, not one atomic step: a crash between the two leaves
        // a complete merged chunk next to some of its sources. That is exactly the
        // state `load_sealed` resolves - it drops plain chunks whose base row id
        // falls inside a merged chunk's range - so the window costs one cleanup on
        // the next open instead of a double count.
        for (run_index, run) in plan.runs.iter().enumerate() {
            if !done[run_index] {
                continue;
            }
            let run_dir = storage::invertedindex::format::segment_chunk_dir(
                &self.dir,
                run.sources[0].1 >> 32,
            );
            for (base_name, _) in &run.sources {
                remove_run_files(&run_dir, base_name);
            }
        }
        self.reader.segments = out;
        // A source the merge retired leaves the publish queue too. Its files are
        // gone, and `record_sealed_text_chunks` turns a queued name into a
        // catalog record without looking at the disk: the record would name a
        // chunk `load_sealed_scoped` cannot open, which retires the **whole**
        // set and rebuilds the column from the blocks. The merged chunk is
        // published by `republish_text_chunks`, not through this queue.
        let live: std::collections::HashSet<&str> = self
            .reader
            .segments
            .iter()
            .map(|segment| segment.reader.base_name())
            .collect();
        self.unrecorded
            .retain(|chunk| live.contains(chunk.base_name.as_str()));
        applied
    }

    /// Total token count of the column across the sealed segments and the
    /// unsealed segment (BM25's `avgdl`).
    pub(crate) fn corpus_len(&self) -> u64 {
        self.tails().map(|mem| mem.pending_len()).sum::<u64>() + self.reader.total_len()
    }

    /// BM25's document length for `row`, or `None` when no segment of this
    /// column holds it (the scan path scores such a row with length 0).
    pub(crate) fn doc_len_opt(&self, row: u64) -> Option<u32> {
        self.tails()
            .find_map(|mem| mem.doc_len_of(row))
            .or_else(|| self.reader.doc_len(row))
    }

    /// BM25's document length for `row`: the unsealed segment's map first
    /// (it holds the current text), then the sealed segments.
    /// One term's postings as a lazy stream: the unsealed tail, the spilled
    /// runs (newest first) and the sealed segments (newest first).
    ///
    /// Nothing is materialised: each source is a cursor the WAND iterator seeks
    /// in place, so an unread part of a posting list costs nothing.
    pub(crate) fn term_stream(&self, term: &str) -> TermStream<'_> {
        let (sources, segment_from) = self.term_sources(term);
        TermStream::new(MergeCursor::new(
            sources,
            segment_from,
            Some(&self.overridden),
        ))
    }

    /// [`Self::term_stream`] with the postings' token offsets captured.
    pub(crate) fn term_stream_capture(&self, term: &str, capture: bool) -> TermStream<'_> {
        let (sources, segment_from) = self.term_sources(term);
        TermStream::with_positions(
            MergeCursor::new(sources, segment_from, Some(&self.overridden)),
            capture,
        )
    }

    /// Documents containing `term` (the reference's `doc_freq`).
    pub(crate) fn term_df(&self, term: &str) -> usize {
        self.term_stream(term).df()
    }

    /// One term's postings as a plain cursor: the phrase path walks documents
    /// one at a time and reads their positions, so it needs no block cache.
    pub(crate) fn term_cursor(&self, term: &str) -> MergeCursor<'_> {
        let (sources, segment_from) = self.term_sources(term);
        MergeCursor::new(sources, segment_from, Some(&self.overridden))
    }

    /// The sources of one term, newest first: the resident tail and its spilled
    /// runs, the tail a seal is writing and its runs, then the sealed segments.
    pub(crate) fn term_sources(&self, term: &str) -> (Vec<Source<'_>>, usize) {
        let mut sources: Vec<Source<'_>> = Vec::new();
        let reserve_source = |bytes| {
            materialization::reserve_elements::<(Source<'_>, usize)>(1)
                .and_then(|()| materialization::reserve(bytes))
                .is_ok()
        };
        for mem in self.tails() {
            if let Some(list) = mem.postings_of(term) {
                if !list.list.is_empty() {
                    if !reserve_source(0) {
                        return (Vec::new(), 0);
                    }
                    sources.push(Source::Mem {
                        list: &list.list,
                        pos: &list.pos,
                        lens: &mem.docs,
                        at: 0,
                        range: mem.row_range.unwrap_or((0, 0)),
                    });
                }
            }
            for run in mem.runs.iter().rev() {
                if let Ok(Some(cur)) = run.reader.term_doc_cursor_with_budget(term, reserve_source)
                {
                    sources.push(Source::Segment(cur));
                }
            }
        }
        let segment_from = sources.len();
        for seg in self.reader.segments.iter().rev() {
            if let Ok(Some(cur)) = seg.reader.term_doc_cursor_with_budget(term, reserve_source) {
                sources.push(Source::Segment(cur));
            }
        }
        if materialization::check_active().is_err() {
            return (Vec::new(), 0);
        }
        (sources, segment_from)
    }

    /// Drops the sealed segments every slot of which is an overridden row.
    ///
    /// A compaction renumbers the rows it merges: their new text lands in the
    /// tail and their old sealed copies are overridden, so a segment that a
    /// merge took whole can never answer again. Keeping it would still count its
    /// documents in BM25's `N` and its tokens in the corpus length (no query can
    /// return them), so `N` would grow with every compaction the table takes.
    /// Only a segment whose rows are **all** retired goes: a partial merge
    /// leaves the live rows of a mixed segment in place.
    ///
    /// The overrides stay recorded after the segment is gone: the same id also
    /// appears in the unsealed segment's postings (the merge replaced a posting
    /// that was already spilled or still resident), and only `overridden`
    /// filters those out.
    /// Drops the sealed segments whose `ROW_ID` segment is no longer live.
    ///
    /// This is the reference's behaviour seen from the reader: its
    /// `ColumnIndexReader` is built from the catalog's `SegmentIndexIDs`, so a
    /// segment a compaction deprecated simply never appears. The port keeps
    /// every reader in memory and cannot re-walk the catalog on each merge, so
    /// the segments are dropped here instead - **whole segments**, not rows.
    /// That is what makes an `overridden` entry safe to keep: it only ever names
    /// a row whose segment may still be in `reader.segments`.
    pub(crate) fn drop_segments_not_in(&mut self, live: &std::collections::HashSet<u32>) {
        // Remembered for `complete_seal`: a seal that is still writing holds the
        // ids this merge retired.
        self.live_segments = Some(live.clone());
        self.reader
            .segments
            .retain(|segment| live.contains(&((segment.reader.base_row_id() >> 32) as u32)));
        // A retired id only needs its mark while some source can still produce
        // it. Everything of a dropped segment went with it, and the rows that
        // moved are in a tail (or, once sealed, in a live segment), so a mark
        // whose id no range covers is dead weight - and a non-empty set is what
        // turns off the readers' single-source/concat fast paths, so the set has
        // to shrink back once the stale copies are gone.
        let mut ranges: Vec<(u64, u64)> = self
            .reader
            .segments
            .iter()
            .filter_map(|segment| segment.reader.row_range())
            .collect();
        ranges.extend(self.tails().filter_map(|tail| tail.row_range));
        self.overridden.retain(|row| {
            ranges
                .iter()
                .any(|(first, last)| row >= first && row <= last)
        });
    }

    /// Drops sealed and frozen state for the fresh segments of a failed COPY.
    pub(crate) fn discard_import_segments(&mut self, segments: &[u32]) {
        let failed = |row: u64| segments.contains(&((row >> 32) as u32));
        self.reader
            .segments
            .retain(|segment| !failed(segment.reader.base_row_id()));
        self.unrecorded
            .retain(|chunk| !segments.contains(&chunk.segment));
        if self
            .inflight
            .as_ref()
            .and_then(|tail| tail.mem.row_range)
            .is_some_and(|(first, _)| failed(first))
        {
            self.inflight = None;
        }
        self.overridden.retain(|row| !failed(*row));
    }

    /// One term's merged postings, without the `merge` HashMap/key clone.
    /// Same source order and dedupe rule as [`Self::merge`].
    pub(crate) fn merged_postings(&self, term: &str) -> Vec<(u64, u32)> {
        let mut list: Vec<(u64, u32)> = Vec::new();
        for mem in self.tails() {
            mem.append_postings_newest_first(term, &mut list);
        }
        list.extend(self.reader.postings(term));
        if !self.overridden.is_empty() {
            list.retain(|(row, _)| !self.overridden.contains(row));
        }
        dedupe_postings(&mut list);
        list
    }

    /// Postings for `terms`, merging every sealed segment
    /// with the unsealed one. Stale copies of re-indexed rows are dropped.
    pub(crate) fn merge(&self, terms: &[String]) -> MergedIndex {
        let mut postings: HashMap<String, Vec<(u64, u32)>> = HashMap::new();
        for term in terms {
            let mut list: Vec<(u64, u32)> = Vec::new();
            // A re-indexed row's copy in the unsealed segment is its current
            // text, but an id a compaction renumbered is
            // retired everywhere: its posting can still be in the tail or in a
            // spilled run, and nothing else filters it out (the id is not a
            // `DELETE`, so `tombstone_set` does not know it).
            for mem in self.tails() {
                list.extend(
                    mem.postings_newest_first(term)
                        .into_iter()
                        .filter(|(d, _)| !self.overridden.contains(d)),
                );
            }
            list.extend(
                self.reader
                    .postings(term)
                    .into_iter()
                    .filter(|(d, _)| !self.overridden.contains(d)),
            );
            dedupe_postings(&mut list);
            postings.insert(term.clone(), list);
        }
        MergedIndex { postings }
    }
}
