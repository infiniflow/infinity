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

/// One document's tokenised terms and the byte cost of its postings, as produced
/// by [`prepare_doc`] before the table's write gate is taken.
pub(crate) type PreparedTerms = (Vec<(String, u32, u16)>, usize);

/// Full-text terms of one batch, tokenised before the table's gate is taken.
///
/// Keyed by column and by position in the batch (`base + position` is the row
/// id, which the commit only hands out later). The terms are **taken** when the
/// batch is inserted, so the type is built once and dropped.
pub(crate) struct PreparedText {
    /// The row id of each position in the batch, as the commit allocated them.
    ///
    /// A list, not `base + position`: an allocation that crossed a segment
    /// boundary has two ranges and the ids jump at the seam.
    seqs: Vec<usize>,
    columns: Vec<(String, Vec<Option<PreparedTerms>>)>,
}

impl PreparedText {
    /// Points the batch at the row ids the commit allocated.
    pub(crate) fn set_seqs(&mut self, seqs: Vec<usize>) {
        self.seqs = seqs;
    }

    /// The terms for `seq`, taken out of the batch. `None` when the position is
    /// outside the batch or another pass already took it.
    ///
    /// `index_id` disambiguates two indexes that read the same column: the
    /// entries are keyed `(index_id, column)` (see [`Self::column_key`]).
    fn take(&mut self, index_id: u64, column: &str, seq: usize) -> Option<PreparedTerms> {
        let position = self.seqs.binary_search(&seq).ok()?;
        let key = Self::column_key(index_id, column);
        let (_, rows) = self.columns.iter_mut().find(|(name, _)| name == &key)?;
        rows.get_mut(position)?.take()
    }

    /// Moves **one column's** terms into a `PreparedText` of its own.
    ///
    /// The batch fan-out hands each index a separate task, and a `&mut` cannot
    /// be shared between them; giving every task the one column it reads keeps
    /// the pre-computed terms without sharing anything. The row ids travel with
    /// the terms, so the task's `take` resolves exactly as the serial path did.
    pub(crate) fn take_column(&mut self, column: &str, index_id: u64) -> Option<PreparedText> {
        // Two full-text indexes on **one** column (RAGFlow's `content` carries
        // `rag-coarse` and `rag-fine`) have the **same** column name but
        // different analyzers whose terms differ. The map was keyed by column
        // alone, so whichever index took it first starved the other: `take`
        // returned `None` for the second and its documents fell back to being
        // tokenised inside the publish, on the critical path. Key the entry by
        // `(index_id, column)` so each index gets its own terms.
        let position = self
            .columns
            .iter()
            .position(|(key, _)| key == &Self::column_key(index_id, column))?;
        let (name, rows) = self.columns.swap_remove(position);
        // `name` stays the `(index_id, column)` key; `take` looks it up the same
        // way, so the task reads only its own column.
        Some(PreparedText {
            seqs: self.seqs.clone(),
            columns: vec![(name, rows)],
        })
    }

    /// The key `columns` is stored under: an index id plus the column it reads.
    fn column_key(index_id: u64, column: &str) -> String {
        format!("{index_id}\x00{column}")
    }
}

/// One run's claim on the text index: taken before its documents are published
/// into the tail, released once they are in it.
///
/// The seal picks the rows it writes from the tail, and a chunk's `.len` covers
/// every row of its span. Without this claim, a writer that publishes row 9000
/// and seals while row 8000 is still being tokenised would write 8000 with
/// length 0, and the chunk that later publishes 8000 would start before the end
/// of that one - two chunks over one row.
///
/// **The announce must land, and it used to be best effort.** It was taken with
/// `try_write`, on the reading that a seal missing the mark "still sees the
/// rows, just not the early warning" - but the rows are not there yet: the
/// writer has stamped them into the tail as zero-length documents
/// (`index_delete_row`) and their postings arrive a statement later. A seal
/// claimed in that window writes a chunk whose `.len` covers rows it holds no
/// postings for, and the coverage ledger then counts them as indexed, so the
/// replay after a restart skips them too. Measured by `index_combination_soak`
/// as `ix_23: SEARCH MATCH TEXT row150 answered []` with `seg1 span=150
/// live=100`: fifty committed rows, permanently unsearchable.
///
/// So the announce awaits the lock. Releasing stays in `Drop` (a panic in the
/// write path must not leave the barrier up forever), where a contended
/// `try_write` hands the ticket to a task instead of dropping it: an
/// unreleased ticket would keep every later seal of this index refused.
struct PublishTicket {
    index: SharedTextIndex,
    from_row: u64,
}

impl PublishTicket {
    async fn announce(index: &SharedTextIndex, from_row: u64) -> Self {
        index.write().await.announce_publish(from_row);
        Self {
            index: Arc::clone(index),
            from_row,
        }
    }
}

impl Drop for PublishTicket {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.index.try_write() {
            guard.finish_publish(self.from_row);
            return;
        }
        // The lock is held by a reader or another writer: release the ticket
        // from a task that can wait for it. Released work is a map entry, so
        // this is a bounded job with no I/O.
        let index = Arc::clone(&self.index);
        let from_row = self.from_row;
        crate::scheduler::scheduler().spawn_task(async move {
            index.write().await.finish_publish(from_row);
        });
    }
}

/// One index's share of a batch: everything the publish needs, so the
/// fan-out can hand each task an owned value instead of eight arguments.
struct TextIndexJob<'a> {
    table: &'a str,
    index_id: u64,
    column: &'a str,
    shared: SharedTextIndex,
    schema: &'a [String],
    rows: &'a [(usize, &'a [String])],
    prepared: Option<&'a PreparedText>,
}

/// Rows handed to the index pass: canonical values when the table is
/// canonicalized, or the original literals otherwise. Legacy rows stay
/// literals until an index actually reads the indexed column.
pub(crate) enum IndexRows {
    Values(Arc<Vec<Vec<Value>>>),
    Literals(Arc<Vec<Vec<Literal>>>),
}

impl IndexRows {
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn len(&self) -> usize {
        match self {
            Self::Values(rows) => rows.as_slice().len(),
            Self::Literals(rows) => rows.as_slice().len(),
        }
    }

    fn with_value<T>(&self, row: usize, pos: usize, f: impl FnOnce(&Value) -> T) -> Option<T> {
        match self {
            Self::Values(rows) => rows.get(row)?.get(pos).map(f),
            Self::Literals(rows) => {
                let lit = rows.get(row)?.get(pos)?;
                let value = Value::from_literal(lit);
                Some(f(&value))
            }
        }
    }

    /// One indexed embedding cell as `f32`s without rendering it to text:
    /// canonical rows carry `Value::Embedding` raw bytes; legacy literal rows
    /// keep `Literal::Vector` numbers directly.
    fn embedding_f32(&self, row: usize, pos: usize) -> Option<Vec<f32>> {
        match self {
            Self::Values(rows) => match rows.get(row)?.get(pos)? {
                Value::Null => None,
                Value::Embedding { .. } => {
                    crate::blocks::embedding_value_f32(rows.get(row)?.get(pos)?)
                }
                Value::Str(text) => {
                    Some(parse_vec_str(text).into_iter().map(|x| x as f32).collect())
                }
                other => Some(
                    parse_vec_str(&other.to_slt_string())
                        .into_iter()
                        .map(|x| x as f32)
                        .collect(),
                ),
            },
            Self::Literals(rows) => match rows.get(row)?.get(pos)? {
                Literal::Null => None,
                Literal::Vector(values) => Some(values.iter().map(|x| *x as f32).collect()),
                lit => Some(
                    parse_vec_str(&lit.to_slt_string())
                        .into_iter()
                        .map(|x| x as f32)
                        .collect(),
                ),
            },
        }
    }
}

struct PreparedInsert {
    row_count: usize,
    cells: Arc<Vec<Vec<String>>>,
    canonical_values: Option<Arc<Vec<Vec<Value>>>>,
    legacy_rows: Option<Arc<Vec<Vec<Literal>>>>,
    types: Vec<String>,
    uses_text_wal: bool,
}

fn insert_txn_op(table: &str, new_segment: bool) -> TxnOp {
    if new_segment {
        TxnOp::Import {
            table: table.to_string(),
        }
    } else {
        TxnOp::Append {
            table: table.to_string(),
        }
    }
}

fn has_functional_index(schema: &[String], indexes: &[catalog::IndexMeta]) -> bool {
    let column_names: std::collections::HashSet<&str> = schema.iter().map(String::as_str).collect();
    indexes
        .iter()
        .any(|im| !column_names.contains(im.column.as_str()))
}

fn is_unpatchable_column(declared: &str) -> bool {
    crate::blocks::embedding_shape(declared).is_some()
        || crate::blocks::outline_kind(declared) != crate::blocks::OutlineKind::None
}

fn column_indexes_are_low(column: &str, declared: &str, indexes: &[catalog::IndexMeta]) -> bool {
    let up = declared.trim().to_ascii_uppercase();
    let base_low = up.starts_with("BOOL") || up.starts_with("JSON");
    indexes.iter().filter(|im| im.column == column).all(|im| {
        is_secondary_kind(&im.index_type)
            && (base_low
                || im.options.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("cardinality") && v.eq_ignore_ascii_case("low")
                }))
    })
}

/// An explicit column list must name existing columns; the C++ engine reports
/// this as a syntax error.
fn validate_insert_columns(
    table: &str,
    columns: Option<&[String]>,
    schema: &[String],
) -> Result<()> {
    if let Some(cols) = columns {
        for c in cols {
            if !schema.iter().any(|s| s == c) {
                return Err(Error::Invalid(format!(
                    "syntax: column '{c}' does not exist in table '{table}'"
                )));
            }
        }
    }
    Ok(())
}

/// An integer column truncates a fractional value, as the reference's implicit
/// cast does (`-6.3` -> `-6`).
fn truncate_integer_literals(rows: &mut [Vec<Literal>], types: &[String]) {
    for row in rows.iter_mut() {
        for (i, cell) in row.iter_mut().enumerate() {
            let int_col = types
                .get(i)
                .map(|t| is_integer_type_text(t))
                .unwrap_or(false);
            if !int_col {
                continue;
            }
            if let Literal::Float(f) = cell {
                *cell = Literal::Int(*f as i64);
            }
        }
    }
}

pub(super) fn is_integer_type_text(declared: &str) -> bool {
    let t = declared.trim().to_ascii_uppercase();
    t.starts_with("INT")
        || t.starts_with("TINYINT")
        || t.starts_with("SMALLINT")
        || t.starts_with("BIGINT")
}

fn validate_insert_not_nulls(
    rows: &[Vec<Literal>],
    schema: &[String],
    not_nulls: &[bool],
) -> Result<()> {
    for row in rows {
        if let Some(i) = crate::engine::state::null_in_not_null(row, not_nulls) {
            return Err(Error::Invalid(format!(
                "null value in NOT NULL column '{}'",
                schema.get(i).cloned().unwrap_or_default()
            )));
        }
    }
    Ok(())
}

/// Render each cell's display text **once** for the whole batch. It used to be
/// rendered three times - for the check below, for the append/WAL text and
/// again for the index hooks - and on a table with a 2048-dim vector that is
/// three passes over 4096 floats per row (the profile put 40% of an insert in
/// the first of them alone). Embedding columns keep an empty placeholder:
/// their values are validated/encoded from the `Literal` bytes directly and
/// indexed from `IndexRows`.
fn render_insert_cells(rows: &[Vec<Literal>], embedding_columns: &[bool]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, cell)| {
                    if embedding_columns.get(i).copied().unwrap_or(false) {
                        String::new()
                    } else {
                        cell.to_slt_string()
                    }
                })
                .collect()
        })
        .collect()
}

fn remove_import_segments_cleanup(
    engine: &Engine,
    table: &str,
    segments: &[u32],
    frontier: Option<catalog::BatchItem>,
) -> Result<()> {
    let Some((db, id, _)) = engine.storage.catalog.table_record_cached(table)? else {
        return Ok(());
    };
    let dir = engine.blocks_root().join(format!("db_{db}/tbl_{id}"));
    let manifests = engine
        .dir
        .join(format!("fulltext/manifests/db_{db}/tbl_{id}"));
    let db = db.to_string();
    let table_id = id.to_string();
    let store = engine.storage.catalog.store();
    let indexes = engine.storage.catalog.indexes_of_table(table)?;
    let chunk_store = storage::chunk_store::chunk_store();
    let mut batch = Vec::from_iter(frontier);
    let mut failed = None;
    for segment in segments {
        let segment_dir = dir.join(format!("seg_{segment}"));
        let marker = catalog::layout::dropped_segment_key(&db, &table_id, *segment);
        if let Err(error) = chunk_store.remove_tree(&segment_dir) {
            // Keep any surviving version files out of reads and
            // recovery. Regular segment cleanup can retry the removal.
            batch.push((marker.into_bytes(), Some(b"0".to_vec())));
            failed.get_or_insert_with(|| Error::io(segment_dir, error));
        } else {
            batch.push((marker.into_bytes(), None));
            let key = storage::catalog_format::catalog_segment_key(&db, &table_id, *segment);
            batch.push((key.into_bytes(), None));
            for prefix in [
                storage::catalog_format::catalog_block_prefix(&db, &table_id, *segment),
                format!("seg|{db}|{table_id}|{segment}|"),
                format!("blk|{db}|{table_id}|{segment}|"),
            ] {
                batch.extend(
                    store
                        .scan_prefix(prefix.as_bytes())?
                        .into_iter()
                        .map(|(key, _)| (key, None)),
                );
            }
        }
        remove_import_index_segments(
            &mut batch,
            &mut failed,
            chunk_store.as_ref(),
            store.as_ref(),
            &dir,
            &manifests,
            &db,
            &table_id,
            *segment,
            &indexes,
        )?;
    }
    store.atomic_batch(&batch)?;
    store.flush()?;
    engine.drop_block_maps(id);
    failed.map_or(Ok(()), Err)
}

#[allow(clippy::too_many_arguments)]
fn remove_import_index_segments(
    batch: &mut Vec<catalog::BatchItem>,
    failed: &mut Option<Error>,
    chunk_store: &dyn storage::chunk_store::ChunkStore,
    store: &dyn storage::MetaStore,
    dir: &std::path::Path,
    manifests: &std::path::Path,
    db: &str,
    table_id: &str,
    segment: u32,
    indexes: &[catalog::IndexMeta],
) -> Result<()> {
    for index in indexes {
        let index_dir = format!("idx_{}/seg_{segment}", index.id);
        for path in [dir.join(&index_dir), manifests.join(&index_dir)] {
            if let Err(error) = chunk_store.remove_tree(&path) {
                failed.get_or_insert_with(|| Error::io(path, error));
            }
        }
        let index_id = index.id.to_string();
        let segment_key =
            storage::catalog_format::catalog_index_segment_key(db, table_id, &index_id, segment);
        let chunk_prefix =
            storage::catalog_format::catalog_index_chunk_prefix(db, table_id, &index_id, segment);
        batch.extend(
            store
                .scan_prefix(format!("{segment_key}|").as_bytes())?
                .into_iter()
                .map(|(key, _)| (key, None)),
        );
        batch.extend(
            store
                .scan_prefix(chunk_prefix.as_bytes())?
                .into_iter()
                .map(|(key, _)| (key, None)),
        );
        batch.push((segment_key.into_bytes(), None));
    }
    Ok(())
}

fn columns_decode_slots(types: &[String], shape: &crate::fast_rough_filter::Filters) -> bool {
    types.iter().enumerate().all(|(col, ty)| {
        !shape.tracks(col)
            || crate::blocks::column_type_of(ty).is_some_and(|t| (1..=8).contains(&t) || t == 0)
    })
}

#[allow(clippy::too_many_arguments)]
fn complete_block_rows(
    slots: &[Option<Vec<Option<Vec<u8>>>>],
    base: usize,
    done: usize,
    take: usize,
    capacity: usize,
    segment: u32,
    block: u16,
    count: usize,
) -> Option<(usize, Vec<(usize, crate::blocks::RowCells<'static>)>)> {
    let block_base = ((segment as usize) << 32) | (block as usize * capacity);
    // The block must be both complete and entirely inside this run.
    if count != capacity || block_base < base || block_base + capacity > base + take {
        return None;
    }
    let first = block_base - base + done;
    let rows: Vec<(usize, crate::blocks::RowCells<'static>)> = (0..capacity)
        .filter_map(|slot| {
            let seq = block_base + slot;
            let slot_bytes = slots.get(first + slot)?.clone()?;
            Some((seq, crate::blocks::RowCells::Slots(slot_bytes)))
        })
        .collect();
    if rows.len() != capacity {
        // A record the reader could not produce: leave the block to the
        // text path rather than write a hole.
        return None;
    }
    Some((block_base, rows))
}

fn staged_block_filter(
    types: &[String],
    rows: &[(usize, crate::blocks::RowCells<'static>)],
) -> crate::fast_rough_filter::Filters {
    let mut filter = crate::fast_rough_filter::Filters::new(types);
    if !filter.tracks_nothing() {
        for (_, cells) in rows {
            if let crate::blocks::RowCells::Slots(slot_bytes) = cells {
                filter.add_row(&decode_slot_values(types, slot_bytes));
            }
        }
    }
    filter
}

type PreparedTextSlots = (Vec<Option<PreparedDoc>>, Vec<(usize, u64, String)>);

fn prepare_text_slots(
    run: &[(usize, &[String])],
    ci: usize,
    index_id: u64,
    column: &str,
    prepared: &mut Option<PreparedText>,
) -> PreparedTextSlots {
    let mut slots: Vec<Option<PreparedDoc>> = Vec::with_capacity(run.len());
    let mut to_analyse: Vec<(usize, u64, String)> = Vec::new();
    for (seq, cells) in run {
        // Terms tokenised before the table's gate was taken.
        if let Some(pre) = prepared.as_mut() {
            if let Some((terms, cost)) = pre.take(index_id, column, *seq) {
                slots.push(Some(PreparedDoc {
                    seq: *seq as u64,
                    terms,
                    cost,
                }));
                continue;
            }
        }
        match cells.get(ci) {
            Some(text) => {
                to_analyse.push((slots.len(), *seq as u64, text.clone()));
                slots.push(None);
            }
            None => slots.push(None),
        }
    }
    (slots, to_analyse)
}

fn validate_insert_cells(
    rows: &[Vec<Literal>],
    cells: &[Vec<String>],
    types: &[String],
    embedding_columns: &[bool],
) -> Result<()> {
    // tensor-like values must match the declared dimension, and
    // sparse values must be in range
    for (r, row) in rows.iter().enumerate() {
        for (i, lit) in row.iter().enumerate() {
            if let Some(t) = types.get(i) {
                if embedding_columns.get(i).copied().unwrap_or(false) {
                    validate_insert_embedding_literal(t, lit)?;
                } else if let Some(cell) = cells.get(r).and_then(|row| row.get(i)) {
                    validate_insert_value(t, cell.trim())?;
                }
            }
        }
    }
    Ok(())
}

trait BatchIndexUpdate {
    fn remove_and_note(&mut self, seq: u64);
    fn insert_text(&mut self, seq: u64, text: &str, dims: usize);
}

impl BatchIndexUpdate for MultiVectorIndex {
    fn remove_and_note(&mut self, seq: u64) {
        self.remove(seq);
        self.note_row();
    }

    fn insert_text(&mut self, seq: u64, text: &str, dims: usize) {
        if let Some(doc) = parse_multivector_doc(text, dims) {
            self.insert(seq, doc);
        }
    }
}

impl BatchIndexUpdate for SparseIndex {
    fn remove_and_note(&mut self, seq: u64) {
        self.remove(seq);
        self.note_row();
    }

    fn insert_text(&mut self, seq: u64, text: &str, _dims: usize) {
        if text.trim().eq_ignore_ascii_case("null") {
            return;
        }
        let entries: Vec<(i32, f32)> = parse_sparse_str(text)
            .into_iter()
            .map(|(i, x)| (i as i32, x as f32))
            .collect();
        self.insert(seq, entries);
    }
}

/// The HNSW index records on a table paired with their column position and
/// decoded options: one entry per `(index, segment)` graph the write path needs.
pub(crate) fn hnsw_index_specs(
    schema: &[String],
    types: &[String],
    indexes: Vec<catalog::IndexMeta>,
) -> Vec<(u64, usize, crate::blocks::index_chunk::HnswOptions)> {
    let mut out = Vec::new();
    for im in indexes {
        if !im.index_type.eq_ignore_ascii_case("HNSW") {
            continue;
        }
        let Some(ci) = schema.iter().position(|c| c == &im.column) else {
            continue;
        };
        let Some(dims) = types.get(ci).and_then(|t| type_dim(t)) else {
            continue;
        };
        let options = crate::blocks::index_chunk::HnswOptions::from_options(&im.options);
        out.push((im.id, dims, options));
    }
    out
}

fn row_segments(rows: &[usize]) -> Vec<u32> {
    let mut segments: Vec<u32> = rows.iter().map(|seq| (*seq >> 32) as u32).collect();
    segments.sort_unstable();
    segments.dedup();
    segments
}

fn tokenize_text_column(
    cells: &[Vec<String>],
    ci: usize,
    tokenizer: &crate::TextTokenizer,
) -> Vec<Option<PreparedTerms>> {
    cells
        .iter()
        .map(|row| {
            let text = row.get(ci)?;
            let doc = prepare_doc(0, text, tokenizer);
            Some((doc.terms, doc.cost))
        })
        .collect()
}

pub(crate) trait CommitPrepare:
    for<'x> FnOnce(&'x Engine, &mut Txn, RowRange) -> Result<()> + Send + 'static
{
}
impl<F> CommitPrepare for F where
    F: for<'x> FnOnce(&'x Engine, &mut Txn, RowRange) -> Result<()> + Send + 'static
{
}

pub(crate) type BoxedCommitFuture<'x> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'x>>;
pub(crate) trait CommitAfter:
    for<'x> FnOnce(&'x Engine, RowRange) -> BoxedCommitFuture<'x> + Send + 'static
{
}
impl<G> CommitAfter for G where
    G: for<'x> FnOnce(&'x Engine, RowRange) -> BoxedCommitFuture<'x> + Send + 'static
{
}

macro_rules! literal_batch_entry {
    ($(#[$meta:meta])* $name:ident, $new_segment:expr) => {
        $(#[$meta])*
        pub async fn $name(
            &self,
            table: &str,
            columns: Option<&[String]>,
            rows: Vec<Vec<Literal>>,
        ) -> Result<QueryResult> {
            self.insert_in_batches(table, columns, rows, $new_segment).await
        }
    };
}

impl Engine {
    /// Writes one `keys + offsets + PGM` chunk per `ROW_ID` segment and returns
    /// the readers (the reference's high-cardinality `SaveIndexInner`).
    pub(crate) fn write_secondary_pgm_chunks(
        &self,
        table: &str,
        index_id: u64,
        kind: storage::secondary_segment::KeyKind,
        by_segment: HashMap<u64, Vec<(storage::secondary_segment::Key, u32)>>,
        spans: &std::collections::BTreeMap<u64, (u32, u32)>,
    ) -> SecondaryDiskChunks {
        use storage::secondary_segment::write_secondary_segment_typed;
        // A rebuild writes straight into the segment's own directory under the
        // id the catalog hands out, so the records can be read back from there
        // (`GetChunkIDs1`) instead of scanning a spill set. The id is the
        // caller's: it is the record being rebuilt, not "the column's index".
        let set = self.index_segment_set(table);
        // One chunk per **(index, segment)**, not per block: the reference's
        // `PopulateSecondaryIndexInner` feeds every block of the segment into
        // one `SecondaryIndexInMemT` (`InsertBlockData`) and then writes exactly
        // one chunk from it (`GetChunkIndexMetaInfo` + `AddNewChunkIndex1`;
        // `new_chunk_ids` receives a single id). Splitting by block multiplies
        // the chunk count by the block count and moves every `base_row_id`: a
        // reader still answers the same because the offsets are
        // segment-relative (`TrunkReaderT::OutPut`,
        // `index_filter_evaluators_impl.cpp:912`), but the persisted catalog no
        // longer matches the reference.
        let mut readers = Vec::new();
        for (segment, mut entries) in by_segment {
            // `Key::cmp` is the chunk's own order: u64 for integers and hashed
            // text, the float order for a FLOAT/DOUBLE column.
            entries.sort_by(|a, b| a.0.order(&b.0));
            // Atomic: a read-only derivation handed two writers one id, and the
            // second then overwrote the first's chunk file.
            let Ok(next) = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id,
                segment as u32,
            ) else {
                continue;
            };
            let seg_dir = self.index_segment_dir(table, index_id, segment as u32);
            if storage::format::create_dir_all_synced(&seg_dir).is_err() {
                continue;
            }
            let path = seg_dir.join(format!("chunk_{next}.idx"));
            if write_secondary_segment_typed(&path, kind, &entries).is_err() {
                continue;
            }
            // `ChunkIndexMetaInfo::row_count_` counts **data rows**, not
            // entries (`SecondaryIndexInMemT::GetRowCount`): a JSON row
            // contributes one entry per flattened term but one row.
            let row_count = {
                let mut offsets: Vec<u32> = entries.iter().map(|(_, offset)| *offset).collect();
                offsets.sort_unstable();
                offsets.dedup();
                offsets.len()
            };
            // `ChunkIndexMetaInfo::base_row_id_` names the chunk's **first
            // row**: a segment dumped twice has two chunks, and the second
            // starts where the first ended rather than at the segment's base.
            let (first, last) = spans[&segment];
            let record = catalog::layout::IndexChunk {
                chunk_id: next,
                base_name: String::new(),
                base_row_id: (segment << 32) | u64::from(first),
                row_count: row_count as u64,
                term_count: catalog::layout::secondary_span_hint(
                    row_count as u64,
                    u64::from(last) + 1 - u64::from(first),
                ),
                index_size: 0,
                commit_ts: chunk_commit_ts(self),
            };
            let index = catalog::layout::IndexSegment {
                index_id,
                segment_id: segment as u32,
                chunks: vec![record.clone()],
            };
            // Open the file **before** publishing the catalog record: the
            // catalog is the source of truth for readers (`catalog_index_files`),
            // so a record whose file cannot be opened would make a later reload
            // drop the segment's rows. A failed append after a successful open
            // leaves at most an orphan chunk file (the id is consumed and never
            // reused), which is inert.
            let Ok(reader) =
                storage::secondary_segment::SecondarySegmentReader::open_with_kind(&path, kind)
            else {
                continue;
            };
            if let Err(error) = self
                .storage
                .catalog
                .append_index_chunk(&set, &index, &record)
            {
                common::log_error!(
                    "secondary pgm dump: {table} index {index_id} segment {segment}: {error}"
                );
                continue;
            }
            // The chunk's offsets are already segment-relative, so the base
            // is the segment alone; its `ChunkIndexMetaInfo` covers every
            // row the segment holds.
            readers.push((segment << 32, Arc::new(reader)));
        }
        readers
    }

    /// Applies `delta` to the cached live-row count of `table`.
    pub(crate) fn note_live_rows(&self, table: &str, delta: isize) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        if let Some(live) = entry.live_rows {
            entry.live_rows = Some(if delta >= 0 {
                live.saturating_add(delta as usize)
            } else {
                live.saturating_sub(delta.unsigned_abs())
            });
        }
    }

    /// Rows now live in table-ID-scoped blocks. A recreated name receives a
    /// fresh ID, and cleanup owns the old table's directory.
    pub(crate) fn clear_orphan_rows(&self, name: &str) -> Result<()> {
        // Both spellings: `DROP TABLE t` and a qualified `db.t` write the same
        // rows under whichever name reached the executor, so a sweep keyed on
        // only one of them can miss half the prefixes.
        // Nothing to sweep: the rows and every journal live in the block
        // files, which the drop removes with the table's directory.
        let _ = name;
        Ok(())
    }

    pub(crate) fn write_id_log(&self, key: &[u8], ids: &[u64]) -> Result<()> {
        let mut bytes = Vec::with_capacity(ids.len() * 8);
        for id in ids {
            bytes.extend_from_slice(&id.to_le_bytes());
        }
        self.storage.catalog.store().put(key, &bytes)
    }

    /// The cumulative row count after every append transaction.
    ///
    /// The reference's block `version` records one `create` per append
    /// (`BlockVersion::Append`), so the mirror needs the same boundaries to
    /// write the same file. Only the boundaries are kept - the reference
    /// stamps each one with its commit ts and the port writes its mirror ts,
    /// which the format test takes out before comparing.
    pub(crate) fn append_totals(&self, table: &str) -> Vec<u64> {
        self.ensure_journals(table).appends
    }

    /// Records an append of `n` rows, so the next block mirror writes a
    /// `create` for it, and returns the record's index in the append log.
    ///
    /// `ts` is the transaction's commit timestamp when it is already known -
    /// which it is for every statement that allocates inside its commit. The
    /// record is then settled immediately and cannot be mistaken for an append
    /// that is still in flight: what a checkpoint writes is "the records
    /// stamped at or before its bound", and a record with no stamp yet belongs
    /// to a transaction that has not finished (`NewTxn::Checkpoint` writes the
    /// rows whose `commit_ts <= begin_ts`, `block_meta_impl.cpp:250-269`).
    pub(crate) fn note_append(&self, table: &str, n: usize, copy: bool, ts: Option<u64>) -> usize {
        if n == 0 {
            return usize::MAX;
        }
        let mut totals = self.append_totals(table);
        let next = totals.last().copied().unwrap_or(0) + n as u64;
        totals.push(next);
        let index = totals.len() - 1;
        let tkey = self.table_key(table);
        // Read before the entry is locked: the loader takes the same lock. The
        // timestamp log stays **aligned** with the totals: a record that has no
        // stamp yet keeps a zero, so a later settle writes its own slot instead
        // of padding the ones before it.
        let settled = {
            let mut log = self.append_ts(table);
            log.resize(index, 0);
            log.push(ts.unwrap_or(0));
            log
        };
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            entry.append_totals = Some(totals.clone());
            entry.append_ts = Some(settled.clone());
            entry.note_write();
        }
        // A hint for the mirror, not committed state: if the process dies
        // before the rows do, the mirror clips every total to the rows it
        // actually has and falls back to one create when they disagree.
        let mut kinds = self.append_copy(table);
        kinds.resize(totals.len(), 0);
        if let Some(last) = kinds.last_mut() {
            *last = u64::from(copy);
        }
        {
            let mut tables = self.tables.lock().unwrap();
            tables.entry(tkey.clone()).or_default().append_copy = Some(kinds.clone());
        }
        index
    }

    /// Per-append provenance, aligned with [`Self::append_totals`].
    pub(crate) fn append_copy(&self, table: &str) -> Vec<u64> {
        self.ensure_journals(table).append_copy
    }

    /// The commit timestamp of every append, aligned with [`Self::append_totals`].
    pub(crate) fn append_ts(&self, table: &str) -> Vec<u64> {
        self.ensure_journals(table).append_ts
    }

    /// Records that `segment` (and the batches after it) were written by an
    /// import whose transaction committed at `ts`.
    pub(crate) fn note_import_ts(&self, table: &str, segment: u32, ts: u64) {
        self.note_import(table, segment, None, Some(ts));
    }

    /// Records a segment's import extent in memory.
    ///
    /// The extents live in the block `version` records (a `COPY` seals the
    /// segment it wrote, and the segment's prefilter plus its row count is the
    /// extent), so a fresh process rebuilds them in `ensure_journals`; the
    /// statement that performs the `COPY` only has to update the same cache.
    pub(crate) fn note_import(
        &self,
        table: &str,
        segment: u32,
        rows: Option<u64>,
        ts: Option<u64>,
    ) {
        let _ = self.ensure_journals(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(self.table_key(table)).or_default();
        let list = entry.imports.get_or_insert_with(Vec::new);
        match list.iter_mut().find(|(id, _, _)| *id == segment) {
            Some(slot) => {
                if let Some(rows) = rows {
                    slot.1 = rows;
                }
                if let Some(ts) = ts {
                    slot.2 = ts;
                }
            }
            None => list.push((segment, rows.unwrap_or(0), ts.unwrap_or(0))),
        }
    }

    /// Records how many rows `segment` held when its `COPY` finished.
    pub(crate) fn note_import_rows(&self, table: &str, segment: u32, rows: u64) {
        self.note_import(table, segment, Some(rows), None);
    }

    /// Records deleted row ids **in memory** only.
    ///
    /// The block `version` is what makes a delete durable (`write_blocks`
    /// marks the slot at the next checkpoint), and `restore_blocks` rebuilds
    /// the log from those files, so the commit path only has to make the ids
    /// visible to the next mirror. Writing the log here would mean a KV write
    /// inside the commit's own bottom half.
    /// Returns the index of the first id it appended, so the caller can stamp
    /// exactly its own entries (`settle_delete_at`) even when another statement
    /// deleted rows in the meantime.
    pub(crate) fn note_deleted_ids(&self, table: &str, ids: &[usize]) -> usize {
        if ids.is_empty() {
            return usize::MAX;
        }
        let tkey = self.table_key(table);
        let mut log = self.deleted_ids(table);
        let first = log.len();
        log.extend(ids.iter().map(|s| *s as u64));
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey).or_default();
        entry.deleted_ids = Some(log);
        // Keep the lazily built bitmap in step with the journal it mirrors, or
        // the rows this commit just deleted would read as live until the next
        // journal rebuild.
        if let Some(set) = entry.deleted_set.as_mut() {
            Arc::make_mut(set).extend(ids.iter().map(|s| *s as u64));
        }
        // A deleted row leaves the spann mem index with it (`docs/SPANN_DESIGN.md`
        // §9.2). This is not only about the wasted decode: the mem list is half of
        // the coverage count (`index.len() + mem.len()`), so a tombstone left in it
        // makes the index look like it holds rows it does not, `all_covered` then
        // answers "incomplete", and every query pays the full row-set walk that the
        // count check exists to avoid. A rollback has nothing to undo here - the
        // rows it drops were never in the tree - and an `UPDATE` is a delete plus an
        // insert, so both halves go through this hook.
        if !entry.spann_mem.is_empty() {
            let gone: std::collections::HashSet<u64> = ids.iter().map(|s| *s as u64).collect();
            for tail in entry.spann_mem.values() {
                tail.forget(&gone);
            }
        }
        entry.note_write();
        drop(tables);
        first
    }

    /// The commit timestamp of every delete, aligned with [`Self::deleted_ids`].
    pub(crate) fn delete_ts(&self, table: &str) -> Vec<u64> {
        self.load_deletes(table).1
    }

    // The write gate of `table` (see [`Self::batch_locks`]).
    //
    // **Lock order.** A writer takes `batch_gate(table)` → `tables` → the
    // column's index lock. A query takes the index's *read* guard first and
    // then `tables` (it fetches its hit rows while that guard is alive, see
    // `text_index_for`), i.e. the opposite pair. The two cannot cycle because
    // **no site acquires an index lock while it holds `tables`**: every one
    // clones the `Arc` out of the map and drops the guard before locking the
    // index. Keep that invariant when touching any `tables.lock()` block;
    // `concurrent_insert_query_seal_and_optimize_do_not_deadlock` fails instead
    // of hanging when it is broken.
    table_gate_accessor!(batch_gate, batch_locks, tokio::sync::Mutex<()>);

    // A `DELETE` holds the read side and a compaction the write side. Both take
    // it before every other gate and before a commit timestamp.
    table_gate_accessor!(delete_gate, delete_gates, tokio::sync::RwLock<()>);

    /// `INSERT INTO t [(cols)] SELECT …`: evaluates the query through the
    /// normal SELECT path, maps its columns onto the target schema (by the
    /// explicit list when present, otherwise by position), casts each value to
    /// the target column's type, and appends the rows.
    pub(crate) async fn insert_from_select(
        &self,
        table: &str,
        columns: Option<&[String]>,
        query: &Statement,
    ) -> Result<QueryResult> {
        let meta = self.table_meta(table)?;
        let query = query.clone();
        // `INSERT … SELECT` is not a reported SELECT: its LIMIT is not the
        // statement's total-hits limit.
        let (source_columns, block, _total_hits_count) =
            crate::engine::state::with_total_hits(false, self.run_select(&query)).await?;
        let rows = block.rows();
        // The reference only ever got as far as constants: `PhysicalInsert`
        // sends each projected expression through
        // `ExpressionState::CreateState`, which has no case for a column
        // reference, so an `INSERT … SELECT` that reads one dies in
        // `UnrecoverableException` (`expression_state_impl.cpp:68`) — after
        // the binder, so a bad column name still reports its bind error.
        // The port refuses the same queries instead of answering them.
        if let Some(column) = insert_select_column(&query, &source_columns) {
            return Err(Error::Unrecoverable(format!(
                "Unknown expression type: Column. expression name: {column}"
            )));
        }
        let target_indices: Vec<usize> = match columns {
            Some(cols) => {
                let mut indices = Vec::with_capacity(cols.len());
                for c in cols {
                    let idx = meta.columns.iter().position(|s| s == c).ok_or_else(|| {
                        Error::Invalid(format!(
                            "syntax: column '{c}' does not exist in table '{table}'"
                        ))
                    })?;
                    indices.push(idx);
                }
                indices
            }
            None => (0..meta.columns.len()).collect(),
        };
        if source_columns.len() != target_indices.len() {
            return Err(Error::Invalid(format!(
                "INSERT has {} target column(s) but SELECT returns {} column(s)",
                target_indices.len(),
                source_columns.len()
            )));
        }
        let mut literals = Vec::with_capacity(rows.len());
        for row in rows {
            let mut out: Vec<Literal> = (0..meta.columns.len())
                .map(|i| {
                    meta.defaults
                        .get(i)
                        .and_then(|d| d.as_deref())
                        .map(default_literal)
                        .unwrap_or(Literal::Null)
                })
                .collect();
            for (src, value) in row.iter().enumerate() {
                let target = target_indices[src];
                let ty = meta.types.get(target).map(String::as_str).unwrap_or("");
                out[target] = literal_from_value(value, ty);
            }
            literals.push(out);
        }
        self.insert_literals_inner(table, None, literals, false)
            .await
    }

    /// [`Self::insert_literals`], retried the way `execute_stmt_retrying`
    /// retries a statement.
    ///
    /// An `Append` conflicts with a `CreateIndex`/`DropIndex` on the same table
    /// (`new_txn_impl.cpp:3347`), and that conflict is retryable. The commit
    /// checks it *before* it allocates the row range, so a conflicting attempt
    /// has written nothing and the whole batch can run again - which is what
    /// this loop does. The front ends that insert directly (the Thrift `Insert`
    /// RPC and the REST `POST .../docs` handler) call this so a transient
    /// schema change does not surface as a client-visible error.
    pub async fn insert_literals_retrying(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Literal>>,
    ) -> Result<QueryResult> {
        // The same split [`Self::insert_literals`] uses: one allocation is at
        // most `MAX_APPEND_ROWS` rows (`TableCache::PrepareAppendNolock`
        // refuses more), so a larger request is several commits. A retry stays
        // inside the batch it was made for: re-running a batch that already
        // committed would duplicate its rows.
        if rows.len() > Self::MAX_APPEND_ROWS {
            let total = rows.len();
            let mut inserted = 0usize;
            let mut left = rows.into_iter();
            loop {
                let batch: Vec<Vec<Literal>> = left.by_ref().take(Self::MAX_APPEND_ROWS).collect();
                if batch.is_empty() {
                    break;
                }
                // The recursive call is already within the limit, so it runs
                // one `insert_literals_inner` per attempt.
                let result =
                    match Box::pin(self.insert_literals_retrying(table, columns, batch)).await {
                        Ok(result) => result,
                        Err(error) => return Err(Self::batched_error(error, inserted, total)),
                    };
                match result {
                    QueryResult::Inserted { count } => inserted += count,
                    other => return Ok(other),
                }
            }
            return Ok(QueryResult::Inserted { count: inserted });
        }
        let mut last = String::new();
        for _ in 0..RETRY_LIMIT {
            let before = self.txn.current_ts();
            match self
                .insert_literals_inner(table, columns, rows.clone(), false)
                .await
            {
                Err(Error::TxnConflict(reason)) => {
                    last = reason;
                    // The retry spends another txn id, as
                    // `QueryStatementInternal` does for a re-run statement.
                    self.txn.end_statement();
                    self.txn.ensure_statement_id();
                    // Wait for the transaction this one lost to, instead of
                    // spinning: a retry needs a newer snapshot, which only
                    // exists after that commit publishes its bottom half.
                    self.txn.wait_bottom_progress(before).await;
                    continue;
                }
                Err(Error::TxnConflictNoRetry(reason)) => {
                    return Err(Error::TxnConflictNoRetry(reason))
                }
                other => return other,
            }
        }
        Err(Error::TxnConflict(format!(
            "the insert kept conflicting for {RETRY_LIMIT} attempts (last: {last}; {})",
            self.txn.conflict_give_up_context()
        )))
    }

    /// Report only the batches that returned success. A failing batch can
    /// already be visible when its durability error is returned.
    fn batched_error(error: Error, inserted: usize, total: usize) -> Error {
        error.with_write_progress(inserted, total)
    }

    literal_batch_entry!(
        /// Inserts literal rows into `table`. Every front end calls this directly -
        /// the Thrift `Insert` RPC and the HTTP `POST …/docs` handler included:
        /// rebuilding SQL text for a 1000-row batch and re-parsing it cost more
        /// than the insert itself, and the REST path paid it once per **row**.
        insert_literals,
        false
    );

    /// Commits `rows` in batches of at most [`Engine::MAX_APPEND_ROWS`], one
    /// transaction each.
    ///
    /// The reference gets this granularity for free: an `INSERT` carries a
    /// `DataBlock`, and `TableCache::PrepareAppendNolock` refuses more than
    /// `MAX_BLOCK_CAPACITY` rows. The port's primitive takes a `Vec`, and a
    /// caller (`insert_literals`, the binary import, `COPY`) can hand over far
    /// more - so the split is stated here rather than refusing the statement.
    async fn insert_in_batches(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Literal>>,
        new_segment: bool,
    ) -> Result<QueryResult> {
        if rows.len() <= Self::MAX_APPEND_ROWS {
            return self
                .insert_literals_inner(table, columns, rows, new_segment)
                .await;
        }
        // Validate the **whole** request before the first batch commits. The
        // batches below are separate transactions, so a row that is invalid
        // (a `NULL` in a NOT NULL column, a vector of the wrong dimension) in a
        // later batch would otherwise fail after the earlier ones were durable -
        // and a caller that retried the statement would duplicate them. The
        // reference has no such window: its whole `INSERT` is one DataBlock.
        self.validate_insert_rows(table, columns, &rows)?;
        let total = rows.len();
        let mut inserted = 0usize;
        let mut left = rows;
        while !left.is_empty() {
            let take = left.len().min(Self::MAX_APPEND_ROWS);
            let batch: Vec<Vec<Literal>> = left.drain(..take).collect();
            let result = self
                .insert_literals_inner(table, columns, batch, new_segment)
                .await;
            match result {
                Ok(QueryResult::Inserted { count }) => inserted += count,
                Ok(other) => return Ok(other),
                Err(error) => return Err(Self::batched_error(error, inserted, total)),
            }
        }
        Ok(QueryResult::Inserted { count: inserted })
    }

    /// The checks [`Self::insert_literals_inner`] performs before it commits,
    /// without committing anything.
    ///
    /// It exists for the batched entry points, which split one request into
    /// several transactions ([`Self::insert_in_batches`]): validating only as
    /// each batch runs lets a later batch fail after earlier ones committed. The
    /// rules are the reference's insert checks - a known column list, a value
    /// that fits its column, no `NULL` in a NOT NULL column - so running them
    /// twice costs a pass over the rows and changes no outcome.
    fn validate_insert_rows(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: &[Vec<Literal>],
    ) -> Result<()> {
        let meta = self.table_meta(table)?;
        if let Some(cols) = columns {
            for c in cols {
                if !meta.columns.iter().any(|s| s == c) {
                    return Err(Error::Invalid(format!(
                        "syntax: column '{c}' does not exist in table '{table}'"
                    )));
                }
            }
        }
        let aligned = align_insert_rows(&meta.columns, &meta.defaults, columns, rows);
        for (at, row) in aligned.iter().enumerate() {
            if let Some(i) = crate::engine::state::null_in_not_null(row, &meta.not_nulls) {
                return Err(Error::Invalid(format!(
                    "null value in NOT NULL column '{}'",
                    meta.columns.get(i).cloned().unwrap_or_default()
                )));
            }
            for (i, cell) in row.iter().enumerate() {
                if let Some(t) = meta.types.get(i) {
                    validate_insert_value(t, cell.to_slt_string().trim()).map_err(|e| match e {
                        Error::Invalid(m) => Error::Invalid(format!("row {}: {m}", at + 1)),
                        other => other,
                    })?;
                }
            }
        }
        Ok(())
    }

    literal_batch_entry!(
        /// `NewTxn::Import`: like [`Self::insert_literals`], but the batch always
        /// opens a fresh segment (`TableMeta::GetSegmentIDs1` gains a new id).
        import_literals,
        true
    );

    pub async fn insert_literals_inner(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Literal>>,
        new_segment: bool,
    ) -> Result<QueryResult> {
        let table = table.to_string();
        let columns = columns.map(|cols| cols.to_vec());
        self.run_admitted(move |engine| {
            Box::pin(engine.insert_literals_inner_owned(table, columns, rows, new_segment))
        })
        .await
    }

    async fn insert_literals_inner_owned(
        &self,
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Literal>>,
        new_segment: bool,
    ) -> Result<QueryResult> {
        // `PhysicalInsert::Execute` gates the storage mode inside the operator,
        // not in the SQL layer, so every caller of this primitive - the SQL
        // `INSERT`, the Thrift RPC, the REST handler, `COPY` - gets the gate.
        self.ensure_writable()?;
        // And the memory governor's admission. The SQL path already applied it
        // at `execute_stmt`, so this is the second check for a statement - but
        // it is the *first and only* one for the direct callers: the Thrift
        // `Insert` RPC and the REST handler reach this primitive without going
        // through a statement at all. Re-checking costs a cached reading
        // (`CHECK_INTERVAL_MS`), while omitting it would leave the two busiest
        // write entry points ungoverned.
        self.admit_statement().await?;
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let prepared = self.prepare_insert_payload(&table, columns.as_deref(), rows, &meta)?;
        self.insert_prepared_rows(table, meta.id.to_string(), prepared, new_segment)
            .await
    }

    async fn insert_prepared_rows(
        &self,
        table: String,
        table_id: String,
        prepared: PreparedInsert,
        new_segment: bool,
    ) -> Result<QueryResult> {
        let row_count = prepared.row_count;
        if row_count == 0 {
            return Ok(QueryResult::Inserted { count: 0 });
        }
        let PreparedInsert {
            cells,
            canonical_values,
            legacy_rows,
            types,
            uses_text_wal,
            ..
        } = prepared;
        // A commit changes visible rows, so cached `SELECT` results and
        // timestamp-keyed `plan_cache` entries must not accumulate stale rows.
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        // The analyzer is the most expensive CPU step of a write and takes no
        // shared state, so it runs **before** the table's write gate: a second
        // writer to the same table then tokenises while the gate's holder is
        // committing and appending its block, instead of queueing behind the
        // whole statement. The batch is capped at `TEXT_BATCH_ROWS` so a big
        // `COPY` keeps the bounded shape (it tokenises a chunk at a time inside
        // the gate).
        let mut prepared_text = self
            .maybe_prepare_text_terms(&table, &cells, row_count)
            .await;
        // A memory index that already exceeds its quota is dumped
        // before these rows join it.
        let gate = self.batch_gate(&table);
        let phase = std::time::Instant::now();
        // one transaction -> one WAL record + one KV batch (batched durability)
        let mut t = self.txn.begin();
        // `NewTxn::Append` / `NewTxn::Import`: the conflict matrix compares the
        // store types, so an append meets a schema or index change on the table.
        t.set_op(insert_txn_op(&table, new_segment));
        // Emit the reference `WalCmdAppendV2` (real typed columns) when the
        // table's types are covered; otherwise the transaction writes the
        // text-column block through `build_commands`. A block that does not
        // carry one row per row range makes an `Append` command replay cannot
        // decode (`append_rows` needs row *n*); fall back to the text record in
        // that case rather than write such a frame.
        let typed = self
            .encode_insert_block(
                &table,
                canonical_values.as_ref(),
                legacy_rows.as_ref(),
                &types,
                uses_text_wal,
            )
            .await?;
        // `GetWriteCommitTS` -> `SubmitForAllocation`: the range is allocated
        // inside the commit, after the conflict check, so the ids follow
        // commit-ts order and a transaction that loses the conflict never
        // spends one.
        let import = self.import_gate(&table);
        let _append = import.read().await;
        let turn = self.txn.begin_write();
        let ts = turn.ts();
        // A `std::sync::Mutex` shared with the `before_wal` callback: it only
        // holds a `RowRange` (two integers) and is locked twice, for one
        // assignment and one read, never across an `.await`.
        let allocated = std::sync::Mutex::new(RowRange::single(0));
        let alloc_table = table.to_string();
        let alloc_rows = row_count;
        // Even an exhausted cooperative budget must let the first poll reach
        // the mutex. This future only acquires one lock.
        let mut batch_turn = std::pin::pin!(tokio::task::unconstrained(gate.lock()));
        let mut acquired = None;
        let (ts, durability) = self
            .txn
            .commit_at_deferred_with(t, ts, async |txn| {
                // Allocated **inline**: this callback runs on a runtime worker
                // that already holds the commit turn and `commit_lock`, so it
                // must not park (see `reserve_rows_at`).
                let range = self.reserve_rows_at(&alloc_table, alloc_rows, new_segment, ts)?;
                *allocated.lock().unwrap() = range;
                // Join the table mutex's FIFO in row-allocation order. A later
                // WAL sync can finish first; letting that writer seal a text
                // chunk across these rows leaves a hole after restart. Poll
                // once to acquire or enqueue, retaining the same pinned waiter.
                // Waiting here would hold up the global WAL commit turn.
                acquired = tokio::select! {
                    biased;
                    guard = &mut batch_turn => Some(guard),
                    () = std::future::ready(()) => None,
                };
                if let Some(block) = typed {
                    txn.set_typed_commands(vec![self.append_command(
                        &alloc_table,
                        &table_id,
                        range.ranges(),
                        block,
                    )]);
                }
                Ok(())
            })
            .await?;
        self.note_index_insert(&table, row_count);
        let committed = phase.elapsed();
        let bottom_started = std::time::Instant::now();
        let range = *allocated.lock().unwrap();
        let base = range.base;
        // Deferred publish: the commit becomes visible when the bottom half
        // below is done (the guard publishes, on the error path too).
        let visible = BottomGuard::new(&self.txn, ts);
        // The bottom half: the block's `version` ts, the import extent, the
        // index entries and the block mirror. On a pooled engine this runs on
        // the table's `BottomExecutor` worker and the statement waits, as
        // `CommitBottomAppend` does.
        let bottom_table = table.clone();
        let shard_key = bottom_table.clone();
        // The append record was created while the row ids were allocated, but
        // it carries no ts yet: stamping it there would make `committed_rows`
        // count rows that are still in flight, and a checkpoint in that window
        // sizes a block from ids that hold nothing. The reference keeps a
        // block's `created_` fields and its rows in one object; here the ts is
        // written below, right after the rows reach the buffer.
        let append_record = range.append;
        // The id of the k-th row, which is **not** `base + k` when the
        // allocation crossed a segment boundary: it has two ranges and the ids
        // jump at the seam. Everything below states a row by its position in
        // this batch, so this is the one place the seam is handled.
        let bottom_row_count = row_count;
        // The index pass runs **after** the bottom half, with no gate held, so
        // it needs its own copy of what the hooks read: canonical values for
        // the secondary/vector hooks (or legacy Value::from_literal rows for
        // schemas outside the canonical set) and the rendered cells (full text).
        let index_cells = cells.clone();
        let index_rows = match canonical_values.as_ref() {
            Some(values) => IndexRows::Values(Arc::clone(values)),
            None => IndexRows::Literals(Arc::clone(legacy_rows.as_ref().expect("legacy rows"))),
        };
        // The row ids as the index hooks number them; `range` itself moves into
        // the closure below, so the mapping is copied out first.
        let allocated_seq = {
            let range = *allocated.lock().unwrap();
            move |k: usize| range.seq_at(k)
        };
        // `prepared` belongs to the index pass now (it is only read there), so
        // the closure no longer captures it.
        let mut index_prepared = prepared_text.take();
        let bottom_rows = legacy_rows;
        let bottom_cells = cells;
        let bottom_values = canonical_values;
        let gate_wait = std::time::Instant::now();
        let batch = match acquired {
            Some(guard) => guard,
            None => batch_turn.await,
        };
        let gate_waited = gate_wait.elapsed();
        self.run_commit_bottom(&shard_key, move |engine: &Engine| {
            Box::pin(async move {
                // `AppendInBlock`: the rows land in the block before the index
                // entries and the commit publishes after all of it. The block
                // written at the end of this closure is the rows' only home - the
                // engine keeps no `row:` keys. The append record already carries
                // this transaction's ts (`reserve_rows_at`), so the block's
                // `version` needs nothing more here.
                engine
                    .apply_insert_bottom(
                        &bottom_table,
                        new_segment,
                        base,
                        bottom_row_count,
                        ts,
                        bottom_values,
                        bottom_rows,
                        bottom_cells,
                        range,
                        append_record,
                    )
                    .await
            })
        })
        .await?;
        // The bottom half released the table's gate with that call. The index
        // work runs here, under the table's **builder gate**, so exactly one
        // append per table is inside the index code at a time and the batches
        // apply in commit order; still inside the statement, so this insert's
        // rows are in the indexes before the client sees the result.
        {
            let gate = {
                let mut gates = self.context.index_builder_gates.lock().unwrap();
                std::sync::Arc::clone(gates.entry(self.table_key(&table)).or_default())
            };
            let _turn = gate.lock().await;
            self.apply_index_batch(
                &table,
                &index_rows,
                &index_cells,
                row_count,
                &|k: usize| allocated_seq(k),
                &mut index_prepared,
            )
            .await;
        }
        // Give the allocator's per-batch scratch back to the OS. Trimming on
        // every batch walks the whole heap; once every few batches is enough
        // to keep RSS flat and avoids adding milliseconds to each commit.
        self.finish_insert_bookkeeping(
            &table,
            row_count,
            gate_waited,
            committed,
            bottom_started.elapsed(),
        );
        self.finish_insert_statement(&table, ts, batch, visible, durability)
            .await?;
        Ok(QueryResult::Inserted { count: row_count })
    }

    async fn finish_insert_statement(
        &self,
        table: &str,
        ts: u64,
        batch: tokio::sync::MutexGuard<'_, ()>,
        visible: BottomGuard<'_>,
        durability: Result<()>,
    ) -> Result<()> {
        // §9.2's row bound, not §9.5's byte watermarks: a spann mem index is the
        // query's candidate list, so one import can put a million rows into
        // every KNN query's rerank pool. This dump is a transaction of its own,
        // which is why it runs here - after the commit, with no bottom gate held
        // - and not inside the bottom half where the other index hooks fire.
        self.dump_spann_over_capacity(table).await;
        // The append buffer is the writer's only copy of the rows since the last
        // checkpoint, and the reference bounds it with a timer - which a bulk
        // import outruns. Seal it here when it passes its budget.
        self.seal_pending_over_budget(table).await;
        // A following point delete must be able to read this insert. Let
        // earlier commits finish without holding the table's publication gate.
        drop(batch);
        drop(visible);
        self.txn.wait_visible(ts).await;
        #[cfg(test)]
        if self.fail_insert_after_publish.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |n| n.checked_sub(1),
        ) == Ok(1)
        {
            return Err(Error::Txn("injected post-publication failure".into()));
        }
        durability?;
        Ok(())
    }

    async fn maybe_prepare_text_terms(
        &self,
        table: &str,
        cells: &Arc<Vec<Vec<String>>>,
        row_count: usize,
    ) -> Option<PreparedText> {
        if row_count <= Self::TEXT_BATCH_ROWS {
            self.prepare_text_terms(table, cells).await
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_insert_bottom(
        &self,
        table: &str,
        new_segment: bool,
        base: usize,
        row_count: usize,
        ts: u64,
        values: Option<Arc<Vec<Vec<Value>>>>,
        rows: Option<Arc<Vec<Vec<Literal>>>>,
        cells: Arc<Vec<Vec<String>>>,
        range: RowRange,
        append_record: usize,
    ) -> Result<()> {
        let range_seq = |k: usize| range.seq_at(k);
        if new_segment {
            // An import seals the segment it writes, so it also has an
            // extent (and, with it, the sealed-segment prefilter).
            let segment = (base >> 32) as u32;
            self.note_import_ts(table, segment, ts);
            self.note_import_rows(
                table,
                segment,
                (base as u64 & 0xffff_ffff) + row_count as u64,
            );
        }
        self.bump_writes(table);
        self.note_live_rows(table, row_count as isize);
        // No row key for the multi-value/tensor tables either: their WAL
        // frame is decoded back into row text by `block::to_data_block`
        // (tensor and sparse columns render their text form), so the block
        // is the only copy, as in the reference.
        // `AppendInBlock`: this batch's rows go into the block's buffer -
        // they are the batch's only copy, there is no `row:` key to read
        // them back from.
        // The decoded-row cache rides on this publish: convert directly
        // from `Literal` + rendered cells without encoding/re-parsing.
        if let Some(values) = values {
            self.publish_values_with(
                table,
                &values,
                // Nothing to keep in step: rows are read back from the
                // block mirror (`docs/MAP_MANAGER_PLAN.md` §13).
                |_, _| Ok(()),
                range_seq,
            )?;
        } else {
            self.publish_literal_rows_with(
                table,
                rows.as_ref().expect("legacy rows"),
                &cells,
                range_seq,
                // Nothing to keep in step: rows are read back from the
                // block mirror (`docs/MAP_MANAGER_PLAN.md` §13).
                |_, _| Ok(()),
            )?;
        }
        // The rows are readable now (`AppendInBlock`), so the record may
        // carry this transaction's ts (`BlockVersion::Append(commit_ts, …)`).
        self.settle_append_at(table, append_record, ts);
        Ok(())
    }

    fn finish_insert_bookkeeping(
        &self,
        table: &str,
        row_count: usize,
        gate_waited: std::time::Duration,
        committed: std::time::Duration,
        bottom_elapsed: std::time::Duration,
    ) {
        // Give the allocator's per-batch scratch back to the OS. Trimming on
        // every batch walks the whole heap; once every few batches is enough
        // to keep RSS flat and avoids adding milliseconds to each commit.
        self.batches_since_trim
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self
            .batches_since_trim
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 8
        {
            self.batches_since_trim
                .store(0, std::sync::atomic::Ordering::Relaxed);
            storage::trim_allocator();
        }
        if std::env::var_os("INFINITY_PROFILE_INSERT").is_some() {
            eprintln!(
                "[INS] rows={row_count} gate={:?} commit={:?} bottom={:?}",
                gate_waited, committed, bottom_elapsed
            );
        }
        // Only a table with no index declaration checks the quota here.
        // An indexed table already checks inside `update_text_indexes_batch`;
        // checking again after every insert would fire a second dump per batch,
        // which changes the number of chunks a mem-index dump produces - the
        // restart suite pins that count. The one-batch overshoot this leaves in
        // the append buffer is bounded, and the next write to the table closes
        // it.
        if !self.has_index_declaration(table) {
            self.enforce_quota_after_append(table);
        }
    }

    /// Validates a delete set against the transaction's begin timestamp, then
    /// commits and records the tombstones' commit ts. Mirrors the reference's
    /// `ConflictCheckTest.conflict_check_delete`: the first committer wins and
    /// concurrent deleters get `kTxnConflict`.
    /// The reference `WalCmdAppendV2` for one contiguous run of rows.
    ///
    /// `block` must be a typed block (`typed_append_block`); the WAL encoder
    /// then writes it in the reference's `DataBlock` layout.
    pub(crate) fn append_command(
        &self,
        table: &str,
        table_id: &str,
        ranges: &[(usize, usize)],
        block: Vec<storage::wal::block::BlockColumn>,
    ) -> storage::WalCmd {
        let (db_name, table_name) = split_table_name(table);
        // One `row_ranges` entry per contiguous run: an append that crossed a
        // segment boundary is two runs, and the reference's frame carries both
        // (`WalCmdAppendV2::row_ranges_`).
        storage::WalCmd::Append {
            db_id: self.database_id(&db_name).to_string(),
            db_name,
            table_name,
            table_id: table_id.to_string(),
            row_ranges: ranges
                .iter()
                .map(|(base, count)| {
                    (
                        storage::wal_entry::WalRowId::from_u64(*base as u64),
                        *count as u64,
                    )
                })
                .collect(),
            block,
        }
    }

    /// The reference `WalCmdDeleteV2` for a set of row sequences.
    pub(crate) fn delete_command(
        &self,
        table: &str,
        table_id: &str,
        seqs: &[usize],
    ) -> storage::WalCmd {
        let (db_name, table_name) = split_table_name(table);
        storage::WalCmd::Delete {
            db_id: self.database_id(&db_name).to_string(),
            db_name,
            table_name,
            table_id: table_id.to_string(),
            row_ids: seqs
                .iter()
                .map(|s| storage::wal_entry::WalRowId::from_u64(*s as u64))
                .collect(),
        }
    }

    /// A pure `DELETE`: it appends nothing, so the block's `version` gets the
    /// delete timestamps and no `create` of its own.
    pub(crate) async fn commit_with_deletes(
        &self,
        table: &str,
        deletes: &[usize],
        extra: &[(usize, Vec<Value>)],
        txn: Txn,
    ) -> Result<u64> {
        let table = table.to_string();
        let deletes = deletes.to_vec();
        let extra = extra.to_vec();
        self.run_admitted(move |engine| {
            Box::pin(engine.commit_with_deletes_owned(table, deletes, extra, txn))
        })
        .await
    }

    fn prepare_insert_payload(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Literal>>,
        meta: &catalog::TableMeta,
    ) -> Result<PreparedInsert> {
        let schema = meta.columns.clone();
        validate_insert_columns(table, columns, &schema)?;
        let mut rows = align_insert_rows(&schema, &meta.defaults, columns, &rows);
        truncate_integer_literals(&mut rows, &meta.types);
        validate_insert_not_nulls(&rows, &schema, &meta.not_nulls)?;
        if rows.is_empty() {
            return Ok(PreparedInsert {
                row_count: 0,
                cells: Arc::new(Vec::new()),
                canonical_values: None,
                legacy_rows: None,
                types: Vec::new(),
                uses_text_wal: false,
            });
        }
        // The row ids are taken inside the commit below, not here: the range has
        // to be handed out in commit-ts order (`TxnAllocator::Process` ->
        // `PrepareAppend` only ever runs after `GetWriteCommitTS`).
        let types = self.column_types(table)?;
        let embedding_columns: Vec<bool> = types
            .iter()
            .map(|t| crate::blocks::embedding_shape(t).is_some())
            .collect();
        let cells = render_insert_cells(&rows, &embedding_columns);
        validate_insert_cells(&rows, &cells, &types, &embedding_columns)?;
        // Canonicalize rows once for the declaration-covered column set, before
        // the commit: the typed WAL and the append buffer must see the same
        // values (including VARCHAR 'null' vs SQL NULL). Other schemas keep the
        // legacy literal path unchanged.
        let uses_text_wal = types
            .iter()
            .any(|ty| crate::blocks::embedding_shape(ty).is_some_and(|(_, elem)| elem != 6));
        let canonical_values: Option<Arc<Vec<Vec<Value>>>> =
            if crate::engine::state::typed_wal_canonical_types(&types) || uses_text_wal {
                Some(Arc::new(crate::engine::state::literal_rows_to_values(
                    &rows,
                    &cells,
                    &types,
                    &meta.defaults,
                )?))
            } else {
                None
            };
        let legacy_rows: Option<Arc<Vec<Vec<Literal>>>> = if canonical_values.is_none() {
            Some(Arc::new(rows))
        } else {
            None
        };
        Ok(PreparedInsert {
            row_count: cells.len(),
            cells: Arc::new(cells),
            canonical_values,
            legacy_rows,
            types,
            uses_text_wal,
        })
    }

    async fn encode_insert_block(
        &self,
        table: &str,
        canonical_values: Option<&Arc<Vec<Vec<Value>>>>,
        legacy_rows: Option<&Arc<Vec<Vec<Literal>>>>,
        types: &[String],
        uses_text_wal: bool,
    ) -> Result<Option<Vec<storage::wal::block::BlockColumn>>> {
        let block = if let Some(values) = canonical_values {
            let rows_len = values.len();
            let block = if rows_len >= 16 {
                let values_bg = Arc::clone(values);
                let values_b = Arc::clone(&values_bg);
                let types_bg = types.to_vec();
                // `typed_append_block_values` is a pure-CPU leaf: it reads only
                // the rows and declared types, so it needs no session or read_ts.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "pure-CPU leaf: reads only `rows` and `types`, so it needs no session or read_ts"
                )]
                let handle = tokio::task::spawn_blocking(move || {
                    if uses_text_wal {
                        crate::engine::state::text_columns_wal_block(&values_b, &types_bg)
                    } else {
                        typed_append_block_values(&values_b, &types_bg)
                    }
                });
                handle.await.unwrap_or_else(|_| {
                    if uses_text_wal {
                        crate::engine::state::text_columns_wal_block(&values_bg, types)
                    } else {
                        typed_append_block_values(&values_bg, types)
                    }
                })
            } else if uses_text_wal {
                crate::engine::state::text_columns_wal_block(values, types)
            } else {
                typed_append_block_values(values, types)
            };
            #[cfg(test)]
            let block = if self
                .force_typed_wal_failure
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                None
            } else {
                block
            };
            if block.is_none() {
                return Err(Error::Invalid(format!(
                    "typed WAL encoder cannot encode row(s) for table '{table}'"
                )));
            }
            block
        } else {
            let rows = legacy_rows.expect("legacy rows");
            let row_count = rows.len();
            if row_count >= 16 {
                let rows_bg = Arc::clone(rows);
                let types_bg = types.to_vec();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "pure-CPU leaf: reads only `rows` and `types`, so it needs no session or read_ts"
                )]
                let handle =
                    tokio::task::spawn_blocking(move || typed_append_block(&rows_bg, &types_bg));
                handle
                    .await
                    .unwrap_or_else(|_| typed_append_block(rows, types))
            } else {
                typed_append_block(rows, types)
            }
        };
        Ok(block)
    }

    async fn commit_with_deletes_owned(
        &self,
        table: String,
        deletes: Vec<usize>,
        extra: Vec<(usize, Vec<Value>)>,
        mut txn: Txn,
    ) -> Result<u64> {
        // See `insert_literals_inner`: a direct delete must invalidate the
        // cached `SELECT` results too.
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        for seq in &deletes {
            txn.delete_deferred(wal_delete_key(&table, *seq));
        }
        // `NewTxn::Delete`: row level against other deletes and updates, table
        // level against a compaction.
        txn.set_op(TxnOp::Delete {
            table: table.clone(),
            rows: deletes.iter().map(|seq| *seq as u64).collect(),
        });
        let (ts, durability) = self.txn.commit_deferred(txn).await?;
        #[cfg(test)]
        crate::engine::statements::run_delete_hook(&table, "logged");
        self.note_live_rows(&table, -(deletes.len() as isize));
        let _visible = BottomGuard::new(&self.txn, ts);
        // `CommitBottomDelete` on the table's worker: the block's `version`
        // records the delete ts. A `DELETE` stages no append - passing a count
        // here settled record 0 (`Some(0)` means "the last zero records", i.e.
        // "keep the log"), and `settle_append_at(0, …)` overwrote the first
        // `create` a previous process had written with this delete's ts.
        self.delete_bottom(&table, &deletes, None, extra, ts)
            .await?;
        durability?;
        Ok(ts)
    }

    /// `CommitBottomDelete`: the delete joins the table's log, the block's
    /// `version` carries both timestamps, and the rows the statement appended
    /// go into the block (`AppendInBlock`).
    pub(crate) async fn delete_bottom(
        &self,
        table: &str,
        deletes: &[usize],
        appended: AppendRecords,
        extra: Vec<(usize, Vec<Value>)>,
        ts: u64,
    ) -> Result<()> {
        let bottom_table = table.to_string();
        let shard_key = bottom_table.clone();
        let delete_count = deletes.len();
        let bottom_deletes = deletes.to_vec();
        let bottom_rows = extra;
        self.run_commit_bottom(&shard_key, move |engine: &Engine| {
            Box::pin(async move {
                // The delete joins the table's log only now: a conflicting
                // transaction must leave no trace, and this closure runs after the
                // commit was accepted.
                let first_delete = engine.note_deleted_ids(&bottom_table, &bottom_deletes);
                // The slot is hidden by the block's `version` (`BlockVersion::
                // Delete`), which is what the reference has: no tombstone key is
                // written. `column_type_of` covers every type the DDL accepts, so
                // `has_block_layout` is true for every table that exists.
                // An UPDATE stages its rewritten rows as an append in the same
                // transaction (`reserve_rows_at` logged the create), so the block's
                // `version` has to record this ts for it as well
                // (`BlockVersion::Append`). The record is named, not counted: an
                // `UPDATE` of n rows is **one** record, and settling "the last n"
                // re-sized the log from n - zeroing the creates a previous process
                // had written (`[(30,100),(30,200),(30,210)]` instead of the
                // reference's `[(14,100),(26,200),(30,210)]`).
                if let Some(record) = appended {
                    engine.settle_append_at(&bottom_table, record, ts);
                }
                // `BlockVersion::Delete(row_id, commit_ts)`: the slot carries the
                // deleting transaction's commit timestamp, and the block rewrite
                // marks it - there is no tombstone key to write.
                engine.settle_delete_at(&bottom_table, first_delete, delete_count, ts);
                engine.refresh_block_mirror_extra(&bottom_table, &bottom_rows)
            })
        })
        .await
    }

    /// Commits an `UPDATE`: the reference's `DeleteV2` and `AppendV2` in one
    /// entry, with the rewritten rows' ids allocated **inside** the commit.
    ///
    /// `prepare` runs between the conflict check and the WAL entry, gets the
    /// base id and fills in the entry's commands; the rows themselves reach the
    /// block in the bottom half.
    pub(crate) async fn commit_rewritten_rows<F, G>(
        &self,
        table: &str,
        deletes: &[usize],
        rows: &[Vec<Value>],
        txn: Txn,
        prepare: F,
        after_commit: G,
    ) -> Result<RowRange>
    where
        F: CommitPrepare,
        G: CommitAfter,
    {
        let table = table.to_string();
        let deletes = deletes.to_vec();
        let rows = rows.to_vec();
        self.run_admitted(move |engine| {
            Box::pin(engine.commit_rewritten_rows_owned(
                table,
                deletes,
                rows,
                txn,
                prepare,
                after_commit,
            ))
        })
        .await
    }

    async fn commit_rewritten_rows_owned<F, G>(
        &self,
        table: String,
        deletes: Vec<usize>,
        rows: Vec<Vec<Value>>,
        mut txn: Txn,
        prepare: F,
        after_commit: G,
    ) -> Result<RowRange>
    where
        F: CommitPrepare,
        G: CommitAfter,
    {
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        for seq in &deletes {
            txn.delete_deferred(wal_delete_key(&table, *seq));
        }
        // `NewTxn::Update`: table level against another update, row level
        // against a delete, segment level against a memory-index dump.
        let segments = row_segments(&deletes);
        txn.set_op(TxnOp::Update {
            table: table.clone(),
            rows: deletes.iter().map(|seq| *seq as u64).collect(),
            segments,
        });
        // `GetWriteCommitTS` -> `SubmitForAllocation`: the ids are taken in
        // commit-ts order, so a checkpoint always sees a dense prefix.
        let import = self.import_gate(&table);
        let _append = import.read().await;
        let turn = self.txn.begin_write();
        let ts = turn.ts();
        let count = rows.len();
        let allocated = std::sync::Mutex::new(RowRange::single(0));
        // The append record `reserve_rows_at` created, so the bottom half
        // stamps **that** one; `None` when the statement rewrote no rows.
        let record = std::sync::Mutex::new(None);
        let table_for_wal = table.clone();
        let (ts, durability) = self
            .txn
            .commit_at_deferred_with(txn, ts, async |txn| {
                let range = self.reserve_rows_at(&table_for_wal, count, false, ts)?;
                *allocated.lock().unwrap() = range;
                *record.lock().unwrap() = (count > 0).then_some(range.append);
                prepare(self, txn, range)
            })
            .await?;
        self.note_live_rows(&table, -(deletes.len() as isize));
        let range = *allocated.lock().unwrap();
        let visible = BottomGuard::new(&self.txn, ts);
        // One copy of the rewritten rows: the block buffer takes them as
        // `Value`s, and the caller keeps its slice for the index hooks.
        let extra: Vec<(usize, Vec<Value>)> = rows
            .iter()
            .enumerate()
            .map(|(k, row)| (range.seq_at(k), row.clone()))
            .collect();
        let record = *record.lock().unwrap();
        self.delete_bottom(&table, &deletes, record, extra, ts)
            .await?;
        // Caller-owned index updates run inside the owned task, before the
        // bottom guard publishes: cancelling the statement cannot leave
        // committed rewritten rows out of every index.
        after_commit(self, range).await?;
        // The same acknowledgement `append_in_block` gives an insert and
        // `DeleteInBlock` gives a delete: an earlier bottom half may still hold
        // the visibility clock below this commit, and the caller is about to
        // report success. Without this wait the reply could reach the client
        // before a reader can see the rewritten rows.
        drop(visible);
        self.txn.wait_visible(ts).await;
        durability?;
        Ok(range)
    }

    /// Whether committing `batch` would leave the catalog exactly as it is.
    ///
    /// The C++-layout rewrite is a full rewrite: every DDL re-emits every
    /// record, so a statement that changed nothing still produces a batch.
    /// Comparing each item with what the store already holds is what tells the
    /// two apart.
    pub(crate) fn batch_is_noop(&self, batch: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<bool> {
        let store = self.storage.catalog.store().as_ref();
        for (key, value) in batch {
            let current = store.get(key)?;
            let unchanged = match value {
                Some(value) => current.as_deref() == Some(value.as_slice()),
                None => current.is_none(),
            };
            if !unchanged {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `HIGHLIGHT col, …`: replaces each named output column with its text
    /// annotated by `<em>…</em>` around the query term occurrences, keeping only
    /// the sentences that contain a hit (`highlighter_impl.cpp`).
    pub(crate) fn apply_highlights(
        &self,
        res: &mut QueryResult,
        columns: &[String],
        search: Option<&SearchClause>,
        table: Option<&str>,
    ) -> Result<()> {
        let QueryResult::Rows {
            columns: names,
            rows,
            ..
        } = res
        else {
            return Ok(());
        };
        let Some(query) = search.and_then(|s| {
            s.matches
                .iter()
                .find(|m| m.kind.eq_ignore_ascii_case("TEXT"))
                .and_then(|m| arg_str(m.args.first()))
        }) else {
            return Ok(());
        };
        let Some(table) = table else { return Ok(()) };
        for (i, name) in names.iter().enumerate() {
            if !columns.iter().any(|c| c == name) {
                continue;
            }
            let tokenizer = self.index_tokenizer(table, name);
            // The reference highlights every analyzed field with `rag-coarse`,
            // positions on, whatever analyzer its index uses: see
            // [`highlight_analyzer`]. An `ik` or a `rag-fine` field is marked
            // at the coarse RAG tokens, not at the terms of its postings.
            //
            // `index_tokenizer` has no analyzer for the `standard` family and
            // the delimiter families (`keyword`, `whitespace[-chars]`), so they
            // keep the byte scanner: it is the measured form of the
            // reference's output (its highlighter splits `com/anarchism` where
            // the index side unites `/`) and it is what a column without an
            // explicit analyzer already uses, so the default and
            // `analyzer='standard'` stay identical.
            let analyzer = match tokenizer.analyzer() {
                Some(_) => Some(highlight_analyzer()?),
                None => None,
            };
            // `highlight_with_analyzer` analyses the query itself; only the
            // byte scanner reads these terms.
            let qterms = match analyzer {
                Some(_) => Vec::new(),
                None => tokenize_index_text(&query, &tokenizer),
            };
            // The column is rebuilt once rather than patched cell by cell: a
            // text column is one buffer plus offsets, so writing a cell in
            // place would shift every later offset.
            let cells: Vec<Option<String>> = (0..rows.row_count)
                .map(|r| match rows.data.get(i).map(|c| c.value_at(r)) {
                    Some(Value::Null) | None => None,
                    Some(value) => {
                        let text = value.to_slt_string();
                        Some(match &analyzer {
                            Some(analyzer) => highlight_with_analyzer(&query, &text, analyzer),
                            None => highlight_text(&text, &qterms, tokenizer.delims()),
                        })
                    }
                })
                .collect();
            if let Some(column) = rows.data.get_mut(i) {
                *column = ColumnData::text_from_cells(&cells);
            }
        }
        Ok(())
    }

    /// Feeds one row into every secondary index of `table`, resolving the
    /// targets first.
    ///
    /// Kept for the statement paths that insert one row at a time; a bulk load
    /// resolves the targets once and calls [`Self::insert_secondary_keys`].
    pub(crate) fn insert_secondary_keys(
        &self,
        targets: &[SecondaryTarget],
        seq: usize,
        values: &[Literal],
    ) -> Result<()> {
        // The evaluated row is only built when a functional index needs it: a
        // plain index reads its cell's text and pays nothing.
        let mut row_values: Option<Vec<Value>> = None;
        for target in targets {
            let Some(value) = values.get(target.pos) else {
                continue;
            };
            // `SecondaryIndexInMemT::InsertInner` skips a row whose null bit is
            // set: a NULL is not a key.
            let keys = match &target.func {
                _ if matches!(value, Literal::Null) => Vec::new(),
                // A float literal's text has six decimals (`to_slt_string`), so
                // a float column keys the value itself.
                None if key_domain(&target.declared) == KeyDomain::Float => {
                    value_to_tail_keys(&target.declared, &Value::from_literal(value))
                }
                None => text_to_tail_keys(&target.declared, &value.to_slt_string()),
                Some(func) => {
                    let row = row_values
                        .get_or_insert_with(|| values.iter().map(Value::from_literal).collect());
                    match functional_value(func, target.pos, row) {
                        Some(value) => value_to_key(&target.declared, &value),
                        None => Vec::new(),
                    }
                }
            };
            if keys.is_empty() {
                target.index.note_unindexed(seq as u64);
            }
            for key in keys {
                target.index.insert(&key, seq as u64);
            }
        }
        Ok(())
    }

    // `[storage] flush_dumps_mem_index`: whether `FLUSH DATA` also dumps every
    // memory index (see `Engine::flush_storage`). Off by default, like the
    // reference.
    context_store_scalar!(set_flush_dumps_mem_index, flush_dumps_mem_index, bool);

    /// Whether in-place `UPDATE` of columns no index reads is enabled
    /// (`SET CONFIG patch_update on`). Off by default: the existing delete +
    /// append semantics (the rewritten row moves to the segment tail under a
    /// fresh row id) stay the default until the patch path is validated.
    pub(crate) fn patch_update_enabled(&self) -> bool {
        self.context
            .config
            .lock()
            .unwrap()
            .get("patch_update")
            .is_some_and(|value| {
                value.eq_ignore_ascii_case("on")
                    || value.eq_ignore_ascii_case("true")
                    || value == "1"
            })
    }

    /// Per-table patch-journal memory budget in bytes (`SET CONFIG
    /// patch_memory_budget <bytes>`). Crossing it asks the memory governor to
    /// run a reclaim pass, whose block dump folds the journal's foldable cells.
    /// Defaults to 64 MiB; a malformed value keeps the default.
    pub(crate) fn patch_memory_budget(&self) -> usize {
        const DEFAULT: usize = 64 * 1024 * 1024;
        self.context
            .config
            .lock()
            .unwrap()
            .get("patch_memory_budget")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT)
    }

    /// Hard per-table journal cap (`SET CONFIG patch_memory_limit <bytes>`).
    /// Unlike the soft budget, crossing this cap makes new UPDATEs fall back
    /// to `delete + append` until checkpoints reclaim journal memory, so a
    /// pinned reader can never grow the journal without bound. Defaults to
    /// 256 MiB; a malformed/non-positive value keeps the default.
    pub(crate) fn patch_memory_limit(&self) -> usize {
        const DEFAULT: usize = 256 * 1024 * 1024;
        self.context
            .config
            .lock()
            .unwrap()
            .get("patch_memory_limit")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT)
    }

    /// The changed columns an `UPDATE` may apply in place, as
    /// `(schema position, column id)`, or `None` to take the delete + append
    /// path.
    ///
    /// Every changed column must be a column-level patchable type (a fixed
    /// scalar, varchar, json; not an embedding/tensor/sparse/array/multivector
    /// cell that lives in the outline) and:
    ///
    /// * read by no index -> patchable; or
    /// * read only by low-cardinality secondary indexes -> patchable; those
    ///   indexes are marked stale (durably, per index) before the commit, so
    ///   every lookup on that column skips its chunks/tail and decodes the
    ///   row instead. A full rebuild (compaction, CREATE INDEX) clears the
    ///   mark once its postings are exact again.
    ///
    /// Every other index kind (fulltext, HNSW, IVF, BMP/sparse, multi-vector)
    /// and any functional / name-only index opts the whole table out, and every
    /// target row must already be mirrored in a block (a row in the append
    /// buffer is read from the buffer, which the patch overlay never touches).
    pub(crate) fn patch_update_columns(
        &self,
        table: &str,
        schema: &[String],
        types: &[String],
        changed: &[usize],
        rows: &[usize],
    ) -> Option<Vec<(usize, u64)>> {
        if !self.patch_update_enabled() || rows.is_empty() {
            return None;
        }
        // A row still in the append buffer is read from the buffer, which the
        // patch overlay never touches: it must take the delete+append path.
        let patch_handle = {
            let tkey = self.table_key(table);
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&tkey)?;
            if !entry.pending_rows.is_empty() {
                let pending: std::collections::HashSet<usize> = (0..entry.pending_rows.len())
                    .map(|k| entry.pending_rows.row_id(k))
                    .collect();
                if rows.iter().any(|seq| pending.contains(seq)) {
                    return None;
                }
            }
            std::sync::Arc::clone(&entry.patches)
        };
        // Hard memory backpressure: after the journal reaches its limit, new
        // updates fall back to delete+append until a checkpoint folds cells.
        // Read the journal bytes after releasing the table registry lock.
        let journal_bytes = patch_handle
            .read()
            .map(|journal| journal.bytes())
            .unwrap_or(0);
        if journal_bytes >= self.patch_memory_limit() {
            return None;
        }
        self.patchable_columns_static(table, schema, types, changed)
    }

    /// The static part of the patch decision (no target-row check): every
    /// changed column's type is patchable and every index on it is a
    /// low-cardinality secondary index, and the table has no functional /
    /// name-only index. Shared by the UPDATE path and `EXPLAIN UPDATE`.
    pub(crate) fn patchable_columns_static(
        &self,
        table: &str,
        schema: &[String],
        types: &[String],
        changed: &[usize],
    ) -> Option<Vec<(usize, u64)>> {
        if changed.is_empty() {
            return None;
        }
        let meta = self.table_meta_lookup(table).ok()??;
        // A functional / expression index names no real column and can read
        // any column, so the table opts out.
        let indexes = self.storage.catalog.indexes_of_table(table).ok()?;
        if has_functional_index(schema, &indexes) {
            return None;
        }
        let mut plan = Vec::with_capacity(changed.len());
        for &pos in changed {
            let column = schema.get(pos)?;
            let declared = types.get(pos)?;
            let column_type = crate::blocks::column_type_of(declared)?;
            crate::blocks::layout_of(declared, column_type)?;
            if is_unpatchable_column(declared) {
                return None;
            }
            if !column_indexes_are_low(column, declared, &indexes) {
                return None;
            }
            let column_id = meta.ids.get(pos).copied().unwrap_or(pos as u64);
            plan.push((pos, column_id));
        }
        Some(plan)
    }

    /// The Rust-extension `WalCmdPatchV2` for an in-place update: the rewritten
    /// rows' ids, the changed column ids (in `block`'s column order) and the
    /// typed block of only those changed columns.
    pub(crate) fn patch_command(
        &self,
        table: &str,
        table_id: &str,
        rows: &[usize],
        columns: &[u64],
        block: Vec<storage::wal::block::BlockColumn>,
    ) -> storage::WalCmd {
        let (db_name, table_name) = split_table_name(table);
        storage::WalCmd::Patch {
            db_id: self.database_id(&db_name).to_string(),
            db_name,
            table_name,
            table_id: table_id.to_string(),
            row_ids: rows
                .iter()
                .map(|seq| storage::wal_entry::WalRowId::from_u64(*seq as u64))
                .collect(),
            columns: columns.to_vec(),
            block,
        }
    }

    /// Commits an in-place update: `cells` (row id, column id, new value;
    /// changed columns only) go into the patch journal and the block carries
    /// only those changed columns. `changed_names` marks any secondary index
    /// reading them stale. No row is appended or deleted and no row id
    /// changes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_patched_rows(
        &self,
        table: &str,
        rows: &[usize],
        cells: Vec<(u64, u64, Value)>,
        column_ids: &[u64],
        changed_names: &[String],
        block: Vec<storage::wal::block::BlockColumn>,
        txn: Txn,
    ) -> Result<TxnTimeStamp> {
        let table = table.to_string();
        let rows = rows.to_vec();
        let column_ids = column_ids.to_vec();
        let changed_names = changed_names.to_vec();
        self.run_admitted(move |engine| {
            Box::pin(engine.commit_patched_rows_owned(
                table,
                rows,
                cells,
                column_ids,
                changed_names,
                block,
                txn,
            ))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_patched_rows_owned(
        &self,
        table: String,
        rows: Vec<usize>,
        cells: Vec<(u64, u64, Value)>,
        column_ids: Vec<u64>,
        changed_names: Vec<String>,
        block: Vec<storage::wal::block::BlockColumn>,
        mut txn: Txn,
    ) -> Result<TxnTimeStamp> {
        self.result_cache.lock().unwrap().clear();
        self.plan_cache.clear();
        // `NewTxn::Update`: table level against another update, row level
        // against a delete, segment level against a memory-index dump.
        let segments = row_segments(&rows);
        txn.set_op(TxnOp::Update {
            table: table.clone(),
            rows: rows.iter().map(|seq| *seq as u64).collect(),
            segments,
        });
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let table_id = meta.id.to_string();
        // A secondary index on a changed column cannot see a key removal in
        // place: keep its published postings out of lookups until a full
        // rebuild replaces it, both now and across a restart (the mark is
        // written next to the index's chunks before the WAL frame). Hold the
        // pending token until the commit publishes, so a rebuild racing this
        // update cannot clear the mark before our rows are visible.
        let _pending_stale = self.begin_pending_stale_mark(&table);
        self.mark_secondary_indexes_stale_for_columns(&table, &changed_names)?;
        let import = self.import_gate(&table);
        let _append = import.read().await;
        let turn = self.txn.begin_write();
        let commit_ts = turn.ts();
        let wal_table = table.clone();
        let wal_rows = rows.clone();
        let wal_block = block;
        let (ts, durability) = self
            .txn
            .commit_at_deferred_with(txn, commit_ts, async |txn| {
                let cmd =
                    self.patch_command(&wal_table, &table_id, &wal_rows, &column_ids, wal_block);
                txn.set_typed_commands(vec![cmd]);
                Ok(())
            })
            .await?;
        let visible = BottomGuard::new(&self.txn, ts);
        let bottom_table = table.clone();
        self.run_commit_bottom(&table, move |engine| {
            let bottom_table = bottom_table.clone();
            let cells = cells.clone();
            Box::pin(async move {
                engine.note_patched_cells(&bottom_table, &cells, ts)?;
                Ok(())
            })
        })
        .await?;
        drop(visible);
        self.txn.wait_visible(ts).await;
        durability?;
        Ok(ts)
    }

    /// Feeds a whole batch of rows into every secondary index of `table`.
    ///
    /// The per-row form resolved the table key (a formatted, lowercased
    /// string) and took the registry lock for every row, and looked the indexed
    /// column up in the schema once per index per row. A bulk statement paid
    /// that per row; this pays it once for the batch.
    ///
    /// Each key is the column's **order-preserving encoding**
    /// (`Key::ordered_bytes`) - the same domain a sealed chunk uses - so the
    /// memory tail is ordered like the column (a range scan slices it instead
    /// of decoding every key) and a dump can write its keys out directly.
    ///
    /// The input is the batch's **literals**, converted one row at a time but
    /// only at the indexed positions: the value form converted every column of
    /// every row (`Value::from_literal` renders a vector as text), which was 23%
    /// of an insert even when the only index was on `num`.
    pub(crate) fn update_secondary_indexes_batch_rows(
        &self,
        table: &str,
        rows: &IndexRows,
        schema: &[String],
        seq_of: impl Fn(usize) -> usize,
    ) {
        if rows.is_empty() {
            return;
        }
        let targets = self.secondary_targets(table, schema);
        if targets.is_empty() {
            return;
        }
        for k in 0..rows.len() {
            // The id of the k-th row: `base + k` only while the allocation is
            // one contiguous range (a segment boundary splits it).
            let seq = seq_of(k) as u64;
            for target in &targets {
                // `NULL` stays `Value::Null` (`value_to_tail_keys` skips it)
                // and a float keeps its exact digits; the row already carries
                // the declaration-converted value shared with the block/WAL.
                // Legacy literal rows convert only this indexed column, not the
                // whole row (a vector column would otherwise be rendered as
                // text for every row even when unindexed).
                let keys = rows.with_value(k, target.pos, |value| match &target.func {
                    None => value_to_tail_keys(&target.declared, value),
                    Some(func) => {
                        // A functional index reads one column
                        // (`functional_parts` rejects anything else), so only
                        // that position needs a value.
                        let mut row = vec![Value::Null; target.pos + 1];
                        row[target.pos] = value.clone();
                        match functional_value(func, target.pos, &row) {
                            Some(value) => value_to_key(&target.declared, &value),
                            None => Vec::new(),
                        }
                    }
                });
                let Some(keys) = keys else {
                    continue;
                };
                if keys.is_empty() {
                    target.index.note_unindexed(seq);
                }
                for key in keys {
                    target.index.insert(&key, seq);
                }
            }
        }
    }

    /// `(position in the row, declared type, memory tail)` of each indexed
    /// column, resolved once per statement and held outside the table lock.
    ///
    /// The tail is an `Arc` (the registry only borrows it while building this
    /// list), so the rows go into it without excluding any other table - the
    /// reference writes into each `SecondaryIndexInMemT` the same way.
    /// Whether `table` has any secondary index at all.
    ///
    /// A per-row `secondary_targets` takes the table lock, walks the index map
    /// and allocates a `Vec` - for eight million rows on a table with no
    /// secondary index that is eight million locks spent to find nothing.
    pub(crate) fn has_secondary_indexes(&self, table: &str) -> bool {
        let tkey = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&tkey)
            .is_some_and(|entry| !entry.secondary.indexes.is_empty())
    }

    /// Whether `table` has any index the per-row write hook maintains.
    ///
    /// The hook (`update_text_indexes_batch_async`) also carries the sparse and
    /// multi-vector indexes - it is the one place every write path (SQL
    /// INSERT/UPDATE, `COPY`, the thrift insert) goes through - so a table with
    /// only a sparse (BMP) index needs it as much as one with a full-text
    /// index. Gating on full-text and vector alone dropped every row of a
    /// sparse column, which `SEARCH MATCH SPARSE` then could not see.
    ///
    /// On a table with none of them the hook is a lock plus an allocation that
    /// finds nothing, eight million times over a bulk `COPY`.
    ///
    /// Read-only: the `hnsw_probed` short-circuit belongs to
    /// `hnsw_mem_segments`, and setting it here would make that skip its probe.
    pub(crate) fn has_text_or_vector_indexes(&self, table: &str) -> bool {
        let key = self.table_key(table);
        let has_mem = {
            let tables = self.tables.lock().unwrap();
            tables.get(&key).is_some_and(|entry| {
                !entry.hnsw_mem.is_empty()
                    || !entry.ivf_mem.is_empty()
                    || !entry.sparse.is_empty()
                    || !entry.mv.is_empty()
                    || !entry.text.is_empty()
            })
        };
        if has_mem {
            return true;
        }
        // An index the registries have not opened yet (a fresh directory, or a
        // column this table entry has not seen): the catalog record decides.
        self.storage
            .catalog
            .indexes_of_table(table)
            .unwrap_or_default()
            .iter()
            .any(|im| {
                im.index_type.eq_ignore_ascii_case("FULLTEXT")
                    || im.index_type.eq_ignore_ascii_case("HNSW")
                    || im.index_type.eq_ignore_ascii_case("IVF")
                    || im.index_type.eq_ignore_ascii_case("BMP")
                    || im.index_type.eq_ignore_ascii_case("SPARSE")
                    || im.index_type.eq_ignore_ascii_case("EMVB")
            })
    }

    pub(crate) fn secondary_targets(&self, table: &str, schema: &[String]) -> Vec<SecondaryTarget> {
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&tkey) else {
            return Vec::new();
        };
        // The registries are keyed by index id; the column each one indexes
        // comes from the catalog record (`IndexMeta::column`), which for a
        // functional index is the expression it was declared with.
        let Ok(catalog) = self.storage.catalog.indexes_of_table(table) else {
            return Vec::new();
        };
        let columns: std::collections::HashMap<u64, String> =
            catalog.into_iter().map(|im| (im.id, im.column)).collect();
        entry
            .secondary
            .indexes
            .iter()
            .filter_map(|(id, index)| {
                let col = columns.get(id)?;
                let declared = entry.secondary.declared_types.get(id)?;
                // A functional index reads `base` and applies `func`; its
                // declared type is the function's return type
                // (`IndexSecondaryFunctional::func_return_type_`).
                let (pos, func) = match entry.secondary.functional.get(col) {
                    Some(functional) => (
                        schema.iter().position(|c| c == &functional.base)?,
                        Some(functional.func.clone()),
                    ),
                    None => (schema.iter().position(|c| c == col)?, None),
                };
                Some(SecondaryTarget {
                    pos,
                    declared: declared.clone(),
                    index: Arc::clone(index),
                    func,
                })
            })
            .collect()
    }

    /// The `Value` form of [`Self::update_indexes_on_insert`]: a callback path
    /// that only has the rendered cells cannot tell a NULL from an empty string,
    /// so every caller hands the row over as values.
    pub(crate) fn update_indexes_on_insert_text(
        &self,
        table: &str,
        seq: usize,
        values: &[Value],
        schema: &[String],
    ) -> Result<()> {
        for target in self.secondary_targets(table, schema) {
            let Some(value) = values.get(target.pos) else {
                continue;
            };
            let keys = match &target.func {
                None => value_to_tail_keys(&target.declared, value),
                Some(func) => match functional_value(func, target.pos, values) {
                    Some(value) => value_to_key(&target.declared, &value),
                    None => Vec::new(),
                },
            };
            if keys.is_empty() {
                target.index.note_unindexed(seq as u64);
            }
            for key in keys {
                target.index.insert(&key, seq as u64);
            }
        }
        Ok(())
    }

    /// Feeds an inserted/rewritten row into the in-memory HNSW segment of every
    /// vector index on `table` — the reference's `HnswIndexInMem`, which holds
    /// the rows written since the last dump. The sealed (on-disk) graph lives in
    /// `vector_indexes`.
    /// The per-segment HNSW graphs one row belongs to.
    ///
    /// The reference keys `MemIndex` by `(index_id, segment)`, so a row only
    /// ever enters its own segment's graph, and two HNSW indexes on one column
    /// own two graphs. Returns `(column, graph)` for each such index.
    ///
    /// Split out of [`Self::note_hnsw_insert`] so a **batch** can resolve the
    /// graphs once and then hand the whole run to `insert_batch`, which is what
    /// lets a `COPY` use the bucket fan-out instead of one graph insertion per
    /// row.
    async fn hnsw_graphs_for(
        &self,
        table: &str,
        seq: u64,
        schema: &[String],
    ) -> Vec<(
        u64,
        String,
        Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>,
    )> {
        let key = self.table_key(table);
        // `table_schema` is a full catalog read, so it must not be paid per
        // row: probe the index set once per table, and once there is nothing
        // in `hnsw_mem` the hook has nothing to do.
        // Two questions, one pass, and this is the per-row path:
        // * `topup` - must the catalog be read to materialise a graph this
        //   registry does not hold yet? Exactly when a probe was asked for and
        //   has not run (`CREATE INDEX` sets `hnsw_topup`, the probe clears it).
        // * `probing` - is there any graph to feed? A table with none returns
        //   here without touching the catalog again.
        let (topup, probing) = {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key.clone()).or_default();
            // The first insert on a table has to find out whether it has an
            // HNSW index at all.
            let first = entry.hnsw_mem.is_empty() && !entry.hnsw_probed;
            entry.hnsw_probed |= first;
            let topup = std::mem::take(&mut entry.hnsw_topup) || first;
            (topup, topup || !entry.hnsw_mem.is_empty())
        };
        if !probing {
            return Vec::new();
        }
        // The table lock is only held to reach the per-segment mutexes; the
        // graph updates run under each segment's own lock.
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        // Materialise the graphs the catalog lists, once per table: this
        // runs on **every inserted row**, so re-reading the catalog here
        // would make a warm insert cost "rows x every index in the engine".
        //
        // A later `CREATE INDEX … USING HNSW` clears `hnsw_probed` (see the
        // `CREATE INDEX` path) and registers its own id, so the next row
        // re-probes and the new index gets a graph of its own - the
        // reference's `MemIndex` map is keyed by index id, so two indexes on
        // one column never share one.
        if topup {
            let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
                return Vec::new();
            };
            let Ok(types) = self.column_types(table) else {
                return Vec::new();
            };
            for (id, dims, options) in hnsw_index_specs(schema, &types, indexes) {
                // One graph per `(index, segment)`: remember the options so
                // the graph for a segment this table has not written yet
                // can be created when a row of it arrives.
                entry.hnsw_options.insert(id, (dims, options));
            }
        }
        // The row goes to its own segment's graph, for every HNSW index on
        // the table: the reference keys `MemIndex` by `(index_id, segment)`,
        // so a segment's rows never enter another segment's graph.
        let segment = (seq >> 32) as u32;
        let by_id = self.index_column_map(table);
        let mut out: Vec<(
            u64,
            String,
            Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>,
        )> = Vec::new();
        for (id, column) in &by_id {
            let Some((dims, options)) = entry.hnsw_options.get(id).copied() else {
                continue;
            };
            let mem = entry.hnsw_mem.entry((*id, segment)).or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(
                    crate::hnsw_mem::HnswIndexInMem::new_with(dims, &options, segment),
                ))
            });
            out.push((*id, column.clone(), std::sync::Arc::clone(&*mem)));
        }
        out
    }

    pub(crate) async fn note_hnsw_insert(&self, table: &str, seq: u64, cells: &[String]) {
        let Ok(schema) = self.table_schema(table) else {
            return;
        };
        for (index_id, column, mem) in self.hnsw_graphs_for(table, seq, &schema).await {
            let Some(ci) = schema.iter().position(|c| c == &column) else {
                continue;
            };
            let Some(text) = cells.get(ci) else { continue };
            let v: Vec<f32> = parse_vec_str(text).iter().map(|x| *x as f32).collect();
            let mut mem = mem.lock().await;
            if v.len() == mem.dims {
                mem.insert(seq, &v).await;
                self.note_unsealed(table, index_id, 1);
            }
        }
    }

    /// [`Self::note_hnsw_insert`] for a whole run of rows.
    ///
    /// The reference inserts a `COPY`'s vectors through
    /// `HnswHandler::InsertVecs(block_offset, col, offset, row_count, …)`,
    /// which splits the rows into `kBuildBucketSize` buckets and builds them in
    /// parallel. Feeding one row at a time instead made a 1M-row import a
    /// serial graph build on a single core - the shape issue #3573 reports as
    /// "Rust HNSW build is 6x slower".
    ///
    /// Rows are grouped by segment (a graph is per `(index, segment)`) and each
    /// group is one `insert_batch`, which is what carries the bucket fan-out.
    pub(crate) async fn note_hnsw_insert_batch(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        values: Option<&IndexRows>,
    ) {
        if rows.is_empty() {
            return;
        }
        let Ok(schema) = self.table_schema(table) else {
            return;
        };
        // A run of rows normally shares one segment; group anyway, because a
        // `COPY` can straddle a segment boundary.
        let mut by_segment: std::collections::BTreeMap<u32, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (at, (seq, _)) in rows.iter().enumerate() {
            by_segment.entry((*seq >> 32) as u32).or_default().push(at);
        }
        for (_, group) in by_segment {
            let first_seq = rows[group[0]].0 as u64;
            let graphs = self.hnsw_graphs_for(table, first_seq, &schema).await;
            if graphs.is_empty() {
                return;
            }
            for (index_id, column, mem) in graphs {
                let Some(ci) = schema.iter().position(|c| c == &column) else {
                    continue;
                };
                let dims = { mem.lock().await.dims };
                let batch: Vec<(u64, Vec<f32>)> = group
                    .iter()
                    .filter_map(|at| {
                        let (seq, cells) = rows[*at];
                        let v = match values {
                            Some(values) => values.embedding_f32(*at, ci)?,
                            None => {
                                let text = cells.get(ci)?;
                                parse_vec_str(text).into_iter().map(|x| x as f32).collect()
                            }
                        };
                        (v.len() == dims).then_some((seq as u64, v))
                    })
                    .collect();
                if batch.is_empty() {
                    continue;
                }
                crate::hnsw_mem::HnswIndexInMem::insert_batch(
                    &mem,
                    &batch,
                    self.hnsw_build_workers(),
                )
                .await;
                self.note_unsealed(table, index_id, batch.len() as u64);
            }
        }
    }

    pub(crate) async fn update_vector_caches(&self, table: &str, seq: usize, cells: &[String]) {
        // Only the HNSW/IVF memory indexes remain to maintain here: the vector
        // query cache was deleted, the mapped blocks being what a scan reads.
        self.note_hnsw_insert(table, seq as u64, cells).await;
        self.note_ivf_insert(table, seq as u64, cells);
    }

    /// Feeds a row into the IVF memory segment (rows written since the last
    /// mirror dump), the reference's in-memory IVF form.
    pub(crate) fn note_ivf_insert(&self, table: &str, seq: u64, cells: &[String]) {
        self.note_ivf_insert_row(table, seq, cells, None, 0);
    }

    fn note_ivf_insert_row(
        &self,
        table: &str,
        seq: u64,
        cells: &[String],
        values: Option<&IndexRows>,
        row: usize,
    ) {
        let tkey = self.table_key(table);
        if self
            .tables
            .lock()
            .unwrap()
            .get(&tkey)
            .is_none_or(|e| e.ivf_mem.is_empty())
        {
            return;
        }
        let Ok(schema) = self.table_schema(table) else {
            return;
        };
        let Ok(types) = self.column_types(table) else {
            return;
        };
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&tkey) else {
            return;
        };
        let by_id = self.index_column_map(table);
        let mut grew: Vec<u64> = Vec::new();
        for (index_id, rows) in entry.ivf_mem.iter_mut() {
            let Some(column) = by_id.get(index_id) else {
                continue;
            };
            let Some(ci) = schema.iter().position(|c| c == column) else {
                continue;
            };
            let v: Vec<f32> = if let Some(values) = values {
                match values.embedding_f32(row, ci) {
                    Some(v) => v,
                    None => continue,
                }
            } else {
                let Some(text) = cells.get(ci) else { continue };
                parse_vec_str(text).iter().map(|x| *x as f32).collect()
            };
            let dims = types.get(ci).and_then(|t| type_dim(t)).unwrap_or(0);
            if !v.is_empty() && (dims == 0 || v.len() == dims) {
                rows.push((seq, v));
                grew.push(*index_id);
            }
        }
        // Outside the `ivf_mem` borrow: the same entry owns the marks map.
        for index_id in grew {
            entry.bump_unsealed(index_id, 1);
        }
    }

    /// Records that an index's in-memory tail grew, for the periodic reclaim
    /// loop's candidate test (`TableEntry::unsealed_marks`).
    ///
    /// A separate call rather than an inline `entry.bump_unsealed` because most
    /// hooks take their `tables` guard in a different scope than the check
    /// "did this row reach the tail". Over-reporting is safe (one wasted
    /// attempt, absorbed by the failure backoff); under-reporting would keep a
    /// table in memory forever, so a hook errs toward recording.
    pub(crate) fn note_unsealed(&self, table: &str, index_id: u64, rows: u64) {
        if rows == 0 {
            return;
        }
        let key = self.table_key(table);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
            entry.bump_unsealed(index_id, rows);
        }
    }

    /// Makes sure every multi-vector and sparse index of `table` has a memory
    /// entry, loading the one that is missing from its chunks and the blocks.
    ///
    /// The write hooks only feed indexes they find registered; an absent one is
    /// skipped in silence, because "no index" and "not loaded yet" look the
    /// same to them. That silence is correct for a column with no index and
    /// wrong for one whose cache went away: a compaction clears both registries
    /// (`admin.rs`, before it renumbers), and a load that could not decode a
    /// column leaves none to begin with.
    ///
    /// Both loaders are the same `blocks - chunks` walk the open path uses, so
    /// calling one here costs the gap and not the table, and an index already
    /// registered is returned as it stands.
    fn indexes_and_schema(&self, table: &str) -> Option<(Vec<catalog::IndexMeta>, Vec<String>)> {
        let indexes = self.table_indexes(table).ok()?;
        let schema = self.table_schema(table).ok()?;
        Some((indexes, schema))
    }

    async fn ensure_multivector_and_sparse_caches(&self, table: &str) {
        let tkey = self.table_key(table);
        let (mv_missing, sparse_missing) = {
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&tkey);
            let mv = entry.is_none_or(|e| e.mv.is_empty());
            let sparse = entry.is_none_or(|e| e.sparse.is_empty());
            (mv, sparse)
        };
        if mv_missing {
            let Some((indexes, schema)) = self.indexes_and_schema(table) else {
                return;
            };
            for im in indexes
                .iter()
                .filter(|im| is_multivector_kind(&im.index_type))
            {
                let Some(ci) = schema.iter().position(|c| c == &im.column) else {
                    continue;
                };
                let Some(dims) = self
                    .column_types(table)
                    .ok()
                    .and_then(|types| types.get(ci).and_then(|t| crate::type_dim(t)))
                else {
                    continue;
                };
                if dims == 0 {
                    continue;
                }
                let _ = self
                    .multivector_index_by_id(table, &im.column, im.id, dims)
                    .await;
            }
        }
        if sparse_missing {
            let Some((indexes, schema)) = self.indexes_and_schema(table) else {
                return;
            };
            for im in indexes.iter().filter(|im| {
                im.index_type.eq_ignore_ascii_case("BMP")
                    || im.index_type.eq_ignore_ascii_case("SPARSE")
            }) {
                let Some(ci) = schema.iter().position(|c| c == &im.column) else {
                    continue;
                };
                let Some(width) = self
                    .column_types(table)
                    .ok()
                    .and_then(|types| types.get(ci).cloned())
                    .map(|ty| sparse_idx_width(&ty))
                else {
                    continue;
                };
                let _ = self.sparse_index_by_id(table, &im.column, im.id, width);
            }
        }
    }

    /// `index id -> column` for the table's indexes, resolved from the catalog.
    ///
    /// The in-memory registries are keyed by index id, so a hook that walks one
    /// needs the column each id was built on to find its cell.
    pub(crate) fn index_column_map(&self, table: &str) -> std::collections::HashMap<u64, String> {
        self.table_indexes(table)
            .unwrap_or_default()
            .into_iter()
            .map(|im| (im.id, im.column))
            .collect()
    }

    /// The table's full-text columns, from the catalog.
    ///
    /// [`Self::index_column_map`] carries every index kind, so it cannot say
    /// which columns a *text* index belongs to - a column with only a secondary
    /// index has no text postings to write. A column that carries two full-text
    /// indexes (a sparse-gram one and a regular one) is listed once.
    fn fulltext_columns(&self, table: &str) -> Vec<String> {
        let mut columns: Vec<String> = Vec::new();
        for meta in self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
        {
            if meta.id > 0
                && meta.index_type.eq_ignore_ascii_case("FULLTEXT")
                && !columns.contains(&meta.column)
            {
                columns.push(meta.column);
            }
        }
        columns
    }

    /// Undoes the index hooks for rows a write staged but never committed.
    ///
    /// An `IMPORT` feeds every hook batch by batch (`insert_secondary_keys`,
    /// `update_text_indexes_batch`, the sparse/multi-vector hooks, the vector
    /// caches) while it reads its file, and only commits at the end. A file
    /// that turns invalid past its first batch therefore leaves entries for rows
    /// no block will ever hold - and the chunk a later dump writes would make
    /// them durable. This removes them again.
    ///
    /// A secondary tail is the one structure that needs a real removal
    /// (`SecondaryIndex::remove_row`): the other kinds' tails are keyed by row
    /// id, and the text index drops a document by its row id too.
    pub(crate) fn rollback_index_rows(&self, table: &str, seqs: &[usize]) {
        if seqs.is_empty() {
            return;
        }
        let tkey = self.table_key(table);
        let dead: std::collections::HashSet<u64> = seqs.iter().map(|s| *s as u64).collect();
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&tkey) else {
            return;
        };
        for index in entry.secondary.indexes.values() {
            for seq in seqs {
                index.remove_row(*seq as u64);
            }
        }
        for sparse in entry.sparse.values_mut() {
            let mut guard = sparse.write().unwrap_or_else(|p| p.into_inner());
            for seq in seqs {
                guard.remove(*seq as u64);
            }
        }
        for mv in entry.mv.values_mut() {
            let mut guard = mv.write().unwrap_or_else(|p| p.into_inner());
            for seq in seqs {
                guard.remove(*seq as u64);
            }
        }
        for text in entry.text.values() {
            // `try_write`: one caller is `ImportStaging::drop`, which cannot
            // await. An index a writer holds right now keeps the row until its
            // own rollback path runs; the import's rows are never published in
            // that case.
            let Ok(mut guard) = text.try_write() else {
                continue;
            };
            for seq in seqs {
                guard.mem.delete(*seq as u64);
            }
        }
        // HNSW and IVF have no per-row removal (a graph and a clamped set), so
        // their tails are **dropped** instead: the next dump rebuilds them from
        // the blocks, which hold only committed rows. Dropping is cheap - the
        // handle is rebuilt on the next write - and it is the only answer that
        // cannot leave an uncommitted row in the graph.
        if !entry.hnsw_mem.is_empty() {
            entry.hnsw_mem.clear();
            entry.hnsw_topup = true;
        }
        for rows in entry.ivf_mem.values_mut() {
            rows.retain(|(seq, _)| !dead.contains(seq));
        }
    }

    fn cached_indexes<I: Send + Sync>(
        &self,
        table: &str,
        pick: impl FnOnce(&crate::engine::state::TableEntry) -> Vec<(u64, Arc<std::sync::RwLock<I>>)>,
    ) -> Vec<(u64, String, Arc<std::sync::RwLock<I>>)> {
        let tkey = self.table_key(table);
        let chosen = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return Vec::new();
            };
            pick(entry)
        };
        if chosen.is_empty() {
            return Vec::new();
        }
        let by_id = self.index_column_map(table);
        chosen
            .into_iter()
            .filter_map(|(id, shared)| Some((id, by_id.get(&id)?.clone(), shared)))
            .collect()
    }

    fn update_cached_rows<I: BatchIndexUpdate>(
        &self,
        table: &str,
        indexes: Vec<(u64, String, Arc<std::sync::RwLock<I>>)>,
        rows: &[(usize, &[String])],
        schema: &[String],
        types: Option<&[String]>,
    ) {
        for (index_id, column, shared) in indexes {
            let Some(ci) = schema.iter().position(|c| c == &column) else {
                continue;
            };
            let dims = match types {
                Some(types) => {
                    let Some(dims) = types.get(ci).and_then(|t| type_dim(t)) else {
                        continue;
                    };
                    if dims == 0 {
                        continue;
                    }
                    dims
                }
                None => 0,
            };
            let mut index = shared.write().unwrap();
            for (seq, cells) in rows {
                index.remove_and_note(*seq as u64);
                let Some(text) = cells.get(ci) else { continue };
                index.insert_text(*seq as u64, text, dims);
            }
            drop(index);
            self.note_unsealed(table, index_id, rows.len() as u64);
        }
    }

    fn cached_text_indexes(&self, table: &str) -> Vec<(u64, String, SharedTextIndex)> {
        let tkey = self.table_key(table);
        let by_id = self.index_column_map(table);
        self.tables
            .lock()
            .unwrap()
            .get(&tkey)
            .map(|e| {
                e.text
                    .iter()
                    .filter_map(|(id, v)| Some((*id, by_id.get(id)?.clone(), v.clone())))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn update_multivector_indexes_batch(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        schema: &[String],
    ) {
        let types = self.column_types(table).ok();
        let select = |e: &crate::engine::state::TableEntry| {
            e.mv.iter().map(|(id, v)| (*id, Arc::clone(v))).collect()
        };
        self.update_indexes_batch(table, rows, schema, select, types.as_deref());
    }

    pub(crate) fn update_sparse_indexes_batch(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        schema: &[String],
    ) {
        let select = |e: &crate::engine::state::TableEntry| {
            e.sparse
                .iter()
                .map(|(id, v)| (*id, Arc::clone(v)))
                .collect()
        };
        self.update_indexes_batch(table, rows, schema, select, None);
    }

    fn update_indexes_batch<I: BatchIndexUpdate + Send + Sync>(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        schema: &[String],
        select: impl FnOnce(&crate::engine::state::TableEntry) -> Vec<(u64, Arc<std::sync::RwLock<I>>)>,
        types: Option<&[String]>,
    ) {
        if rows.is_empty() {
            return;
        }
        let indexes = self.cached_indexes(table, select);
        if indexes.is_empty() {
            return;
        }
        self.update_cached_rows(table, indexes, rows, schema, types);
    }

    /// Documents tokenised per chunk while a batch is indexed. Bounded so a
    /// `COPY` of a million rows never holds every row's terms in the heap, and
    /// so one lock acquisition only covers a chunk's worth of work.
    const TEXT_BATCH_ROWS: usize = 4096;

    /// Tokenises a batch for every full-text column **before** the table's write
    /// gate is taken. The analyzer needs no shared state (only a snapshot of the
    /// column's tokenizer), so two writers to one table can overlap it while the
    /// gate's holder commits and appends its block; without this they queue for
    /// the whole statement and the analysis runs serialised.
    ///
    /// `None` when no column has a full-text index. The caller passes the batch
    /// back to [`Self::update_text_indexes_batch`], which uses it while every
    /// row id still matches (`base + position`) and falls back to tokenising for
    /// a column that gained an index in between (the set is re-read under the
    /// gate).
    pub(crate) async fn prepare_text_terms(
        &self,
        table: &str,
        cells: &Arc<Vec<Vec<String>>>,
    ) -> Option<PreparedText> {
        if cells.is_empty() {
            return None;
        }
        // Clone the handles, then drop `tables`: an index lock is only ever taken
        // after it (see `batch_gate`'s lock-order note).
        let indexes = self.cached_text_indexes(table);
        if indexes.is_empty() {
            return None;
        }
        let schema = self.table_schema(table).unwrap_or_default();
        let mut jobs = Vec::new();
        for (index_id, column, shared) in indexes {
            let Some(ci) = schema.iter().position(|c| c == &column) else {
                continue;
            };
            let tokenizer = {
                let index = shared.read().await;
                index.tokenizer.clone()
            };
            // Keyed by index id: two indexes may share a column (`rag-coarse`
            // and `rag-fine` on RAGFlow's `content`) and their terms differ.
            jobs.push((PreparedText::column_key(index_id, &column), ci, tokenizer));
        }
        if jobs.is_empty() {
            return None;
        }
        // One blocking job **per column**, not one for all of them. The columns
        // are independent (each has its own tokenizer and reads a different
        // cell), and the analyzer is the most expensive step of a write: a table
        // carrying eight `rag-*` columns used to run eight analyses back to back
        // on one pool thread. `spawn_blocking` is the right pool for this - the
        // body is pure CPU (`AGENTS.md` §7.10) and holds no lock across a wait.
        let columns = if cells.len() >= 16 {
            let mut handles = Vec::with_capacity(jobs.len());
            for (key, ci, tokenizer) in jobs {
                let cells = Arc::clone(cells);
                // One job per column, all awaited together: a fan-out, so it
                // cannot go through `scheduler().spawn_blocking` (which is
                // awaited one job at a time and would serialise it). The body
                // is `cells` + `prepare_doc`, neither of which reads the
                // session or `read_ts`.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "fan-out of pure-CPU tokeniser bodies: no session or read_ts, and the helper would serialise them"
                )]
                let handle = tokio::task::spawn_blocking(move || {
                    let rows = tokenize_text_column(&cells[..], ci, &tokenizer);
                    (key, rows)
                });
                handles.push(handle);
            }
            let mut out = Vec::with_capacity(handles.len());
            for handle in handles {
                if let Ok(prepared) = handle.await {
                    out.push(prepared);
                }
            }
            out
        } else {
            jobs.into_iter()
                .map(|(key, ci, tokenizer)| {
                    let rows = tokenize_text_column(&cells[..], ci, &tokenizer);
                    (key, rows)
                })
                .collect::<Vec<_>>()
        };
        if columns.is_empty() {
            return None;
        }
        Some(PreparedText {
            seqs: Vec::new(),
            columns,
        })
    }

    /// Maintains every index of `table` for one appended batch, with **no bottom
    /// gate held**.
    ///
    /// A commit's bottom half only publishes the rows; this pass keeps the
    /// indexes. It has to run outside the bottom: several of its steps reach for
    /// `flush_lock` or a checkpoint's seal, and a checkpoint holds those while
    /// it waits for a table's bottom gate - running them inside the bottom is
    /// the cycle that left every writer of one table idle for a whole stall
    /// budget (`holder=commit bottom`, `waiter=checkpoint`).
    ///
    /// **One builder per table.** Callers go through `schedule_index_batch`,
    /// which gives each table its own queue and a single drainer: two appends of
    /// one table apply in commit order, and a batch whose rows an overtaking
    /// build already covers is skipped rather than written twice.
    async fn apply_index_batch(
        &self,
        table: &str,
        rows: &IndexRows,
        cells: &[Vec<String>],
        batch_len: usize,
        range_seq: &impl Fn(usize) -> usize,
        prepared: &mut Option<PreparedText>,
    ) {
        // With no index of any kind in memory there is nothing to maintain;
        // skipping the per-row hook avoids a catalog lookup + string render
        // for every inserted row (the reference's insert path has the same
        // guard).
        if self.table_has_memory_index(table) || self.has_index_declaration(table) {
            let index_table = table;
            // **Already in the memory indexes.** A build fills the delta between
            // what the blocks hold and what the chunks cover, then records the
            // table's **unsealed segment** end (`TableEntry::built_up_to`) - the
            // one segment an `APPEND`/`UPDATE` is filling, which is not
            // necessarily the table's highest-numbered one. So this batch needs
            // its own index entries only when its last row is **above** that
            // watermark; at or below it every index already holds the row, and
            // feeding it again would double the postings, the coverage count and
            // the ranking.
            //
            // Index-kind neutral: both sides are facts about row ids, not about
            // an index's own state. One comparison, no index lock, so a writer
            // never queues behind a build or a query.
            if batch_len > 0 {
                let last = range_seq(batch_len - 1) as u64;
                let built_up_to = self
                    .tables
                    .lock()
                    .unwrap()
                    .get(&self.table_key(index_table))
                    .map_or(0, |entry| entry.built_up_to);
                if built_up_to != 0 && last <= built_up_to {
                    self.refresh_memindex_charge(table);
                    return;
                }
            }
            // The cells rendered once above are the index's input too: the
            // full-text hook tokenises them, the multi-value/sparse/vector
            // hooks parse their own column and the secondary hook decodes
            // only the columns it indexes.
            // The index work runs on **this table's** bottom worker: every
            // index has its own lock and two tables share none, so a
            // directory with a hundred thousand tables keeps its index
            // updates in parallel instead of queueing behind one appender
            // thread (the reference's `MemIndexAppender` is a single
            // thread, which is the one structural deviation here).
            let schema = self.table_schema(index_table).unwrap_or_default();
            // One batch: the full-text terms of the whole append are
            // tokenised without the column lock and inserted under it once.
            let batch: Vec<(usize, &[String])> = (0..batch_len)
                .map(|k| (range_seq(k), cells[k].as_slice()))
                .collect();
            // A `NULL` must reach a secondary index as `Value::Null`
            // (`value_to_tail_keys` skips it). The batch form converts the
            // indexed column of each row only: converting the whole row
            // copied every vector as text (23% of an insert for an index on
            // `num`).
            self.update_secondary_indexes_batch_rows(index_table, rows, &schema, range_seq);
            // The row ids are known now: point the pre-tokenised batch at
            // the allocated range. A column that gained an index after the
            // batch was tokenised is not covered and is tokenised here.
            if let Some(prepared) = prepared.as_mut() {
                prepared.set_seqs((0..batch_len).map(range_seq).collect());
            }
            self.update_text_indexes_batch_async(index_table, &batch, &schema, prepared.as_mut())
                .await;
            self.note_hnsw_insert_batch(index_table, &batch, Some(rows))
                .await;
            let has_ivf = {
                let tkey = self.table_key(index_table);
                self.tables
                    .lock()
                    .unwrap()
                    .get(&tkey)
                    .is_some_and(|e| !e.ivf_mem.is_empty())
            };
            if has_ivf {
                for (k, (seq, texts)) in batch.iter().enumerate() {
                    self.note_ivf_insert_row(index_table, *seq as u64, texts, Some(rows), k);
                }
            }
            // C++ `AppendMemIndex`: a segment that reached
            // `mem_index_capacity` rows is dumped right after the batch.
            self.dump_hnsw_over_capacity(index_table).await;
            self.dump_sparse_and_multivector_over_capacity(index_table)
                .await;
            self.dump_secondary_over_capacity_after_commit(index_table)
                .await;
        }
        // This batch's index growth, folded into the engine-wide total (plan
        // 4.2): one table's delta, not a scan of every table. It belongs here,
        // after the hooks above, because those are what change the tails it
        // sums.
        self.refresh_memindex_charge(table);
        self.maybe_dump_over_memindex_quota().await;
    }

    /// Dumps the in-memory index tails when they exceed
    /// `[buffer] memindex_memory_quota`, matching the reference's
    /// `MemIndexTracer` trigger.
    async fn maybe_dump_over_memindex_quota(&self) {
        let quota = self.memindex_memory_quota();
        if quota == 0 || self.memindex_bytes() <= quota {
            return;
        }
        if self
            .context
            .memindex_quota_dump_inflight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        let indexes = self.storage.catalog.list_indexes().unwrap_or_default();
        for im in indexes {
            let _ = self.dump_index_transaction(&im.table, &im.name).await;
        }
        self.recompute_memindex_total();
        self.context
            .memindex_quota_dump_inflight
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Builds the full-text indexes a write found uncached, now that its bottom
    /// half has released the table's gate.
    ///
    /// Called by the write statement itself, before it returns, so a client
    /// never sees a committed row that its index does not hold. Idempotent: a
    /// concurrent statement that queued the same index waits on the same build
    /// lock and takes the cached result.
    /// Keeps existing inverted indexes in step with a batch of inserted or
    /// rewritten rows.
    ///
    /// Two phases per column: the documents are **tokenised without the write
    /// lock** (with a snapshot of the tokenizer), then the chunk is inserted
    /// under **one** lock acquisition. Before this, a multi-row INSERT or COPY
    /// took the column's write lock once per row and ran the analyzer inside it,
    /// which serialised the most expensive part of the write path against every
    /// reader of that column.
    /// The one form: the commit's bottom half is a **task** now, so the
    /// memindex quota's fallback dump is an `.await` like everything else on the
    /// chain. There used to be a synchronous twin that bridged it with
    /// `block_on`; that bridge would have parked the very worker the dump needs,
    /// which is the deadlock this port is removing.
    pub(crate) async fn update_text_indexes_batch_async(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        schema: &[String],
        prepared: Option<&mut PreparedText>,
    ) {
        self.update_text_indexes_batch_inner(table, rows, schema, prepared)
            .await;
        self.enforce_unsealed_memory_quota(Some(table));
    }

    /// The batch's work, without the quota check.
    async fn update_text_indexes_batch_inner(
        &self,
        table: &str,
        rows: &[(usize, &[String])],
        schema: &[String],
        mut prepared: Option<&mut PreparedText>,
    ) {
        if rows.is_empty() {
            return;
        }
        // The multi-vector and sparse indexes share this DML hook: it is the one
        // place every write path (SQL INSERT/UPDATE, COPY, Thrift insert) goes
        // through.
        //
        // The hooks feed **cached** indexes only: one that is not registered is
        // skipped in silence. A cache goes away for reasons that say nothing
        // about the rows - a compaction renumbers and clears it, a load that
        // could not decode a column leaves none - so the builder fills it from
        // the blocks first (the same `blocks - chunks` gap the open walk fills)
        // and the batch then lands on top. Without this a write after a
        // compaction left those rows in neither the tail nor a chunk, and only a
        // later rebuild from the blocks could find them.
        self.ensure_multivector_and_sparse_caches(table).await;
        self.update_multivector_indexes_batch(table, rows, schema);
        self.update_sparse_indexes_batch(table, rows, schema);
        let by_id = self.index_column_map(table);
        let mut indexes = self.cached_text_indexes(table);
        self.ensure_text_indexes_for_batch(table, schema, &mut indexes, by_id.len())
            .await;
        // A build that went first (the table's builder gate serialises them)
        // already read every committed row, so an index that now holds this
        // batch's **last** row must not take the batch again - every posting
        // would count twice. The last row decides it: ids are never reused and
        // a build reads in id order, so covering it covers the whole batch.
        if let Some(last) = rows.last().map(|(seq, _)| *seq as u64) {
            indexes.retain(|(_, _, shared)| match shared.try_read() {
                Ok(index) => !index.covers_rows(&[last]),
                // Locked by a seal or a query: keep it, the write is cheap and
                // skipping a real batch would lose its postings.
                Err(_) => true,
            });
            if indexes.is_empty() {
                return;
            }
        }
        // One task per index, joined here. The indices touch disjoint state -
        // each owns its `TextIndex` lock, its `dir_gate` (keyed `idx_{id}`) and
        // its own chunk files - so running them one after another only wasted
        // cores: a column set carrying eight `rag-*` indexes serialised eight
        // analyses per batch.
        //
        // This is the path **every** write takes. `prepared` only exists when
        // the caller tokenised ahead of the table's write gate
        // (`prepare_text_terms` for a batch of at most `TEXT_BATCH_ROWS`), and
        // an earlier version of this fan-out skipped exactly those batches -
        // which is the steady state, so it never ran. The prepared terms are
        // handed out per column instead: each index takes its own column's
        // `Vec`, so nothing is tokenised twice and no `&mut` is shared.
        let parallel = indexes.len() > 1 && self.engine_handle().is_some();
        if parallel {
            self.update_text_indexes_parallel(
                table,
                schema,
                rows,
                indexes,
                prepared.as_deref_mut(),
            )
            .await;
            return;
        }
        for (index_id, column, shared) in indexes {
            let owned_prepared = prepared
                .as_deref_mut()
                .and_then(|p| p.take_column(&column, index_id));
            self.update_one_text_index(TextIndexJob {
                table,
                index_id,
                column: &column,
                shared,
                schema,
                rows,
                prepared: owned_prepared.as_ref(),
            })
            .await;
        }
    }

    async fn ensure_text_indexes_for_batch(
        &self,
        table: &str,
        schema: &[String],
        indexes: &mut Vec<(u64, String, SharedTextIndex)>,
        expected_indexes: usize,
    ) {
        // A writer must not depend on a reader having built the index. The
        // reference's write path only needs the column's mem indexer, which it
        // creates itself; here the documents go into the **cached** index, so a
        // column whose index is not cached yet - a build still in flight, a cache
        // a compaction dropped, a table entry that has not loaded it - was
        // skipped in silence and its postings existed nowhere. A rebuild recovers
        // them only from the blocks, and a `COPY` writes those when its statement
        // commits, so the rows of the import that hit the window are exactly the
        // ones a following build cannot see. Build the index here instead: the
        // read is the one the first query would have done, at most once per
        // column, and only while the cache has no entry for it.
        if indexes.len() >= expected_indexes {
            return;
        }
        for column in self.fulltext_columns(table) {
            if schema.iter().all(|c| c != &column) {
                continue;
            }
            let tokenizer = self.index_tokenizer(table, &column);
            // One handle **per index id**, not one shared by every id on
            // the column: each record owns its own `SharedTextIndex`
            // (`text_index_build` keys the cache by id), so pairing one
            // handle with two ids made the publish loop run the same
            // documents into the same index twice - and the second pass
            // deleted rows the first had just written.
            let pending: Vec<u64> = self
                .index_ids_on_column_of_kind(table, &column, &["FULLTEXT"])
                .into_iter()
                .filter(|id| !indexes.iter().any(|(has, _, _)| has == id))
                .collect();
            for id in pending {
                // The build runs here, with **no bottom gate held**: the
                // caller is `apply_index_batch`, which a write runs after its
                // bottom half released the gate. That is what keeps this from
                // waiting on a checkpoint's seal while the checkpoint waits
                // for that gate.
                let Ok((shared, _)) = self
                    .text_index_with_tokenizer_of_id(table, id, &column, tokenizer.clone())
                    .await
                else {
                    continue;
                };
                indexes.push((id, column.clone(), shared));
            }
        }
    }

    async fn update_text_indexes_parallel(
        &self,
        table: &str,
        schema: &[String],
        rows: &[(usize, &[String])],
        indexes: Vec<(u64, String, SharedTextIndex)>,
        prepared: Option<&mut PreparedText>,
    ) {
        let owned: std::sync::Arc<Vec<(usize, Vec<String>)>> = std::sync::Arc::new(
            rows.iter()
                .map(|(seq, cells)| (*seq, cells.to_vec()))
                .collect(),
        );
        // Split the pre-computed columns into one owned map per index.
        let mut prepared_by_index: std::collections::HashMap<u64, PreparedText> =
            std::collections::HashMap::new();
        if let Some(prepared) = prepared {
            for (index_id, column, _) in &indexes {
                if let Some(terms) = prepared.take_column(column, *index_id) {
                    prepared_by_index.insert(*index_id, terms);
                }
            }
        }
        let mut tasks = Vec::with_capacity(indexes.len());
        // `spawn_task` runs on the runtime and does **not** inherit the
        // task-local session, and `active_session()` treats "inside a task
        // with no binding" as "belongs to no session" rather than falling
        // back to the pool thread's. A bare name would then resolve against
        // `current_db` instead of the writer's own database, so qualify it
        // here, where the session is still visible.
        let qualified = self.table_key(table);
        for (index_id, column, shared) in indexes {
            let owned = std::sync::Arc::clone(&owned);
            let column = column.clone();
            let schema = schema.to_vec();
            let table = qualified.clone();
            let engine = self.engine_handle().expect("checked above");
            let prepared = prepared_by_index.remove(&index_id);
            tasks.push(crate::scheduler::scheduler().spawn_task(async move {
                let rows: Vec<(usize, &[String])> = owned
                    .iter()
                    .map(|(seq, cells)| (*seq, cells.as_slice()))
                    .collect();
                engine
                    .update_one_text_index(TextIndexJob {
                        table: &table,
                        index_id,
                        column: &column,
                        shared,
                        schema: &schema,
                        rows: &rows,
                        prepared: prepared.as_ref(),
                    })
                    .await;
            }));
        }
        // Every task is awaited before a panic leaves this function: the
        // caller's unwind (`ImportStaging::drop` during an import) runs
        // rollback, which does not wait for a detached publish. Resuming as
        // soon as one task fails would let the rest keep writing postings
        // for rows the statement never committed.
        let mut panic: Option<Box<dyn std::any::Any + Send>> = None;
        for task in tasks {
            // A panicking publish must not be swallowed: the serial path
            // unwinds into the insert, so the parallel one has to as well,
            // or the insert reports success with an index missing part of
            // the batch. Only the first panic is kept - the others come from
            // the same failure. A cancelled task means the scheduler is
            // shutting this work down and is not a failure of the insert.
            if let Err(err) = task.await {
                if err.is_panic() && panic.is_none() {
                    panic = Some(err.into_panic());
                }
            }
        }
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
    }

    /// Publishes one batch's documents into **one** text index.
    ///
    /// Split out of the batch loop so the columns can run concurrently: a table
    /// with eight `rag-*` columns tokenised them one after another, and the
    /// analyzer is the most expensive step of a write. Every call owns one
    /// index's lock and one `dir_gate` (keyed `idx_{id}`), so two indices share
    /// nothing and their order relative to each other carries no meaning; the
    /// order **within** one index is preserved because each call still walks its
    /// batches and segments in row order.
    async fn update_one_text_index(&self, job: TextIndexJob<'_>) {
        let TextIndexJob {
            table,
            index_id,
            column,
            shared,
            schema,
            rows,
            prepared,
        } = job;
        let Some(ci) = schema.iter().position(|c| c == column) else {
            return;
        };
        let column = column.to_string();
        let mut prepared = prepared.map(|p| PreparedText {
            seqs: p.seqs.clone(),
            columns: p.columns.clone(),
        });
        // Phase 1, no lock held: snapshot the tokenizer, then tokenise.
        let tokenizer = {
            let index = shared.read().await;
            index.tokenizer.clone()
        };
        // The batch is bounded: a COPY of a million rows tokenises
        // `TEXT_BATCH_ROWS` documents at a time instead of holding every
        // document's terms in the heap, and the column lock is released
        // between chunks. This is the same bounded shape the reference's
        // inverter ring gives (a full ring is its backpressure), without the
        // ring's handshake.
        for chunk in rows.chunks(Self::TEXT_BATCH_ROWS) {
            // A chunk is written under one `base_row_id` and its `.len` spans
            // `base_row_id..=last_row`, so an unsealed segment may only hold
            // rows of a single `ROW_ID` segment (`row >> 32`). A `COPY` that
            // rolled over into a new segment hands this loop rows of the next
            // one: the previous tail is sealed before they are inserted, and
            // each segment run is handled on its own.
            let segment_of = |seq: usize| (seq as u64) >> 32;
            let mut at = 0usize;
            while at < chunk.len() {
                let segment = segment_of(chunk[at].0);
                let mut end = at + 1;
                while end < chunk.len() && segment_of(chunk[end].0) == segment {
                    end += 1;
                }
                let run = &chunk[at..end];
                at = end;
                // Publication barrier: from here until the seal below, this
                // run's rows are "text pending". A seal that ran meanwhile
                // must not span them - it would write length 0 for a row
                // whose text arrives a moment later, and the chunk that
                // publishes it would then overlap this one.
                let first_row = run[0].0 as u64;
                // The announce awaits the index lock: a `try_write` here would
                // silently skip the barrier, and the seal this run's rows must
                // not straddle would then be claimed without it (see
                // `PublishTicket`).
                let ticket = PublishTicket::announce(&shared, first_row).await;
                // Split the run into rows whose terms were tokenised before the
                // gate was taken and rows whose text still has to be analysed.
                // The leftover analysis is pure CPU over up to `TEXT_BATCH_ROWS`
                // documents, so it runs as one blocking job instead of holding
                // an async worker (`AGENTS.md` §7.10).
                let (mut slots, to_analyse) =
                    prepare_text_slots(run, ci, index_id, &column, &mut prepared);
                self.analyze_text_slots(&tokenizer, to_analyse, &mut slots)
                    .await;
                let prepared: Vec<PreparedDoc> = slots.into_iter().flatten().collect();
                if prepared.is_empty() {
                    // No text in this segment run: skip **this** run, not the
                    // rest of the batch. Returning here dropped every later
                    // chunk and skipped its `note_unsealed`, so a `COPY` whose
                    // first run held no text published nothing for the rest of
                    // its rows.
                    continue;
                }
                self.publish_text_run(
                    table, index_id, &shared, ticket, first_row, segment, &prepared,
                )
                .await;
            }
        }
    }

    async fn analyze_text_slots(
        &self,
        tokenizer: &TextTokenizer,
        to_analyse: Vec<(usize, u64, String)>,
        slots: &mut [Option<PreparedDoc>],
    ) {
        if to_analyse.is_empty() {
            return;
        }
        let tokenizer = tokenizer.clone();
        // `prepare_doc` is a pure-CPU leaf over the collected (slot, seq, text)
        // triples; no session or `read_ts`.
        #[expect(
            clippy::disallowed_methods,
            reason = "pure-CPU tokeniser batch: reads only the collected texts, so it needs no session or read_ts"
        )]
        let handle = tokio::task::spawn_blocking(move || {
            to_analyse
                .into_iter()
                .map(|(slot, seq, text)| (slot, prepare_doc(seq, &text, &tokenizer)))
                .collect::<Vec<_>>()
        });
        let analyzed = handle
            .await
            .expect("text analysis must not fail the publish");
        for (slot, doc) in analyzed {
            if let Some(cell) = slots.get_mut(slot) {
                *cell = Some(doc);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_text_run(
        &self,
        table: &str,
        index_id: u64,
        shared: &SharedTextIndex,
        ticket: PublishTicket,
        first_row: u64,
        segment: u64,
        prepared: &[PreparedDoc],
    ) {
        // Phase 2, one lock acquisition for the run.
        let capacity = self.memindex_capacity();
        let mut index = shared.write().await;
        if index.unsealed_segment().is_some_and(|held| held != segment) {
            // Crossed into the next `ROW_ID` segment: seal the old
            // rows in place. This happens once per 2^32 rows, so the
            // lock-held write costs nothing measurable.
            //
            // This is the one seal that writes with the index lock
            // held, so it must not take the directory's write gate -
            // that would invert the `gate -> index` order every other
            // writer uses (`crate::engine::text_index::dir_gate`). The
            // chunk it writes is named after its own tail's first row
            // id, and no concurrent merge or rebuild reaches that tail
            // before this seal: both hold the gate and only see the
            // tail once it is sealed.
            index.seal().await;
        }
        for doc in prepared {
            index_delete_row(&mut index, doc.seq);
        }
        // `index_rows_prepared` takes the shared handle and locks
        // per document: the spill it may run awaits its encode
        // fan-out, so no guard of ours may be held across it.
        drop(index);
        index_rows_prepared(shared, prepared).await;
        let mut index = shared.write().await;
        // The rows are in the tail: the barrier can lift before the
        // seal below, which is this writer's own and covers exactly
        // the rows it just published. (Through the same guard - the
        // ticket's `Drop` would re-enter the lock.)
        index.finish_publish(first_row);
        let seal = index.should_seal(capacity);
        if crate::engine::ft_trace_enabled("FT seal-check") {
            common::log_info!(
                "[FT] seal-check source=insert_capacity table={table} idx={index_id} prepared={} total_docs={} capacity={capacity} seal={seal}",
                prepared.len(),
                index.total_docs()
            );
        }
        drop(index);
        // The chunk above may already have been sealed inside the
        // index, but the rows are unsealed from this loop's point of
        // view until a dump publishes their chunk; recording them
        // here is what lets the periodic loop find the table. A seal
        // that just happened only makes the mark conservative.
        self.note_unsealed(table, index_id, prepared.len() as u64);
        if seal {
            // The segment is written with the lock released: the
            // tail moves to `TextIndex::inflight`, where queries keep
            // reading it, so nobody waits for the fsync.
            //
            // The chunk is only reachable through its catalog record,
            // so the file and the record are published together under
            // the directory's write gate: a build that loaded the
            // chunk list between the two would not see the chunk,
            // re-index its rows and write the same
            // `ft_{base_row_id}` name (`Engine::with_text_dir_gate`).
            //
            // **Non-blocking.** The gate is also held by a full-column
            // rebuild (a `MATCH` on an uncached index holds it for the
            // whole re-index) and by an optimize merge, which is O(the
            // chunk set). Waiting here put an ordinary INSERT behind
            // one of those for a whole statement - measured: three
            // writers idle 466 s while the readers and the checkpoint
            // kept working, every thread computing, so it looked like a
            // deadlock and was not. A skipped seal is harmless: the
            // tail stays in memory, readers merge it, and the next
            // write or checkpoint seals the same rows.
            if let Some(serial) = Self::try_text_dir_gate(shared).await {
                let _ = crate::engine::state::seal_text_index_gated(shared).await;
                // Only this index's own chunks. The recorder is reached
                // under this index's gate, but a column-wide record
                // would drain a sibling index's `unrecorded` queue too:
                // that catalog write would then run under the wrong
                // gate, and the sibling could release its gate and be
                // rebuilt from a catalog missing a finished chunk.
                self.record_sealed_text_chunks_of_at(table, index_id, None)
                    .await;
                drop(serial);
            }
        }
        drop(ticket);
    }

    /// Records the comment given to `CREATE INDEX` (the SDK reads it back from
    /// `SHOW INDEX`).
    pub fn set_index_comment(&self, table: &str, index: &str, comment: &str) {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .comments
            .insert(index.to_string(), comment.to_string());
    }

    /// Resizes that budget.
    pub fn set_buffer_memory_limit(&self, bytes: usize) {
        // `BufferManager::SetMemoryLimit` in the reference; one implementation
        // with `set_buffer_budget` so the two entry points cannot drift.
        self.set_buffer_budget(bytes);
    }

    /// `WalCmdImportV2` for the segment a `COPY` is writing
    /// (`ImportTxnStore::ToWalEntry`, `base_txn_store_impl.cpp:378`): the
    /// segment's info, never the rows.
    /// Where an import stages the blocks it completes before its commit.
    ///
    /// The reference writes each full `DataBlock` into
    /// `TempDir/import<txn>/db_/tbl_/seg_/blk_/` and moves the directories into
    /// the data dir when the transaction commits (`NewTxn::Import`), which is
    /// what keeps an import's memory at one block. A block written straight
    /// into `data/` would be visible to every reader as soon as its files
    /// existed: `slot_visible` keys off the block's `created` prefix, not the
    /// ts.
    pub(crate) fn import_staging_root(&self, txn_id: u64) -> std::path::PathBuf {
        self.dir.join("import").join(format!("import{txn_id}"))
    }

    /// Stages the blocks a batch of this import just completed.
    ///
    /// This is the memory bound of an import. `NewTxn::Import` writes each
    /// `DataBlock` to `<temp>/import<txn>/db_/tbl_/seg_/blk_/` as soon as it is
    /// full, releases its buffer, and moves the directories into the data dir
    /// when the transaction commits. Without it the whole file stays resident
    /// as parsed values: GIST 1M is 960 dimensions per row, so that is ~6.6 GB
    /// of text and the values built from it, and the import peaked at 14.5 GiB.
    ///
    /// `rows` is the batch the caller has just parsed, **already in the append
    /// buffer**. Reading the block back out of the buffer copied the same 8192
    /// rows a second time, which on a 960-dim column is another 30 MB of text
    /// on top of the batch's own - so the rows are taken from `rows` instead
    /// and only what crosses a block boundary stays buffered.
    ///
    /// Only a block whose 8192 slots are **all** present is written. A partial
    /// block must stay buffered: the commit writes it together with the record
    /// that makes it visible, and a half block staged here would be re-read as
    /// if it were the whole window.
    ///
    /// The staged files are not published anywhere: no catalog record, no fast
    /// rough filter. The commit adopts the directories and then writes the
    /// table's blocks, which is what gives them both.
    /// Stages the blocks this run of rows holds **complete**, from the bytes
    /// the reader already produced.
    ///
    /// The rows it stages never become `Value`s at all: on a 960-dimension
    /// column that is the difference between a 19 KB `String` and a 3.8 KB slot
    /// per row, and the import's peak is dominated by it. A row outside a
    /// complete block (a block still filling, the statement's tail) is left to
    /// the caller, which stages it through text.
    ///
    /// `done` is the batch position `slots` starts at, `take` how many rows of
    /// that batch this run covers, and `base` the row id of `slots[done]`.
    pub(crate) async fn stage_complete_slot_blocks(
        &self,
        table: &str,
        done: usize,
        take: usize,
        base: usize,
        slots: &[Option<Vec<Option<Vec<u8>>>>],
        root: &std::path::Path,
    ) -> Result<Vec<usize>> {
        if slots.is_empty() || take == 0 {
            return Ok(Vec::new());
        }
        let capacity = storage::definition::format::DEFAULT_BLOCK_CAPACITY;
        // Which blocks this run fills completely: every slot present, starting
        // at the block's first slot.
        let mut blocks: std::collections::BTreeMap<(u32, u16), usize> = Default::default();
        for k in 0..take {
            let (segment, block) = crate::blocks::block_of(base + k);
            *blocks.entry((segment, block)).or_default() += 1;
        }
        let types = self.column_types(table)?;
        let shape = crate::fast_rough_filter::Filters::new(&types);
        // The block's fast rough filter needs a `Value` per tracked cell. Fixed
        // width columns can give one from their slot (`decode_scalar_value`), so
        // a table of `INT`/`FLOAT`/`BIGINT` takes this path too; a column the
        // filter tracks but whose slot is not a scalar (`VARCHAR`, a date) would
        // have to go back through text, so the caller keeps the text path there.
        if !columns_decode_slots(&types, &shape) {
            return Ok(Vec::new());
        }
        let mut written: Vec<usize> = Vec::new();
        for ((segment, block), count) in blocks {
            let Some((block_base, rows)) =
                complete_block_rows(slots, base, done, take, capacity, segment, block, count)
            else {
                continue;
            };
            // The filter's bounds, from the slots: a fixed-width column's slot
            // decodes straight to the `Value` the filter compares, so nothing
            // goes back through text. Columns the filter ignores contribute
            // nothing, which is every column of a pure vector table.
            let filter = staged_block_filter(&types, &rows);
            self.write_import_block(table, root, segment, block, rows)
                .await?;
            self.record_staged_import_block(table, segment, block, capacity, filter);
            written.extend(
                (block_base..block_base + capacity).filter(|seq| (base..base + take).contains(seq)),
            );
        }
        if !written.is_empty() {
            self.discard_buffered_rows(table, &written);
        }
        Ok(written)
    }

    fn record_staged_import_block(
        &self,
        table: &str,
        segment: u32,
        block: u16,
        rows: usize,
        filter: crate::fast_rough_filter::Filters,
    ) {
        let mut tables = self.tables.lock().unwrap();
        tables
            .entry(self.table_key(table))
            .or_default()
            .staged_import_blocks
            .insert(
                (segment, block),
                crate::blocks::StagedImportBlock { rows, filter },
            );
    }

    pub(crate) async fn stage_import_blocks(
        &self,
        table: &str,
        rows: Vec<(usize, Vec<Value>)>,
        root: &std::path::Path,
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        // The COPY reader hands us block-aligned batches. The statement's
        // final batch can fill a prefix of its last block.
        type BlockKey = (u32, u16);
        let mut by_block: std::collections::BTreeMap<BlockKey, Vec<(usize, Vec<Value>)>> =
            Default::default();
        for (seq, values) in rows {
            by_block
                .entry(crate::blocks::block_of(seq))
                .or_default()
                .push((seq, values));
        }
        let capacity = storage::definition::format::DEFAULT_BLOCK_CAPACITY;
        let types = self.column_types(table)?;
        let mut written: Vec<usize> = Vec::new();
        for ((segment, block), chunk) in by_block {
            let base = ((segment as usize) << 32) | (block as usize * capacity);
            if chunk
                .iter()
                .enumerate()
                .any(|(slot, (seq, _))| *seq != base + slot)
            {
                return Err(Error::Storage(format!(
                    "COPY staged a noncontiguous block {segment}/{block}"
                )));
            }
            // The fast rough filter is built from the rows, which are about to
            // leave the buffer: build it now and hand it to the commit, or the
            // commit would have to decode the block it just wrote.
            let mut filter = crate::fast_rough_filter::Filters::new(&types);
            for (_, values) in &chunk {
                filter.add_row(values);
            }
            let row_ids: Vec<usize> = chunk.iter().map(|(seq, _)| *seq).collect();
            let row_count = chunk.len();
            let staged_rows: Vec<(usize, crate::blocks::RowCells<'static>)> = chunk
                .into_iter()
                .map(|(seq, values)| (seq, crate::blocks::RowCells::Owned(values)))
                .collect();
            self.write_import_block(table, root, segment, block, staged_rows)
                .await?;
            self.record_staged_import_block(table, segment, block, row_count, filter);
            written.extend(row_ids);
        }
        if !written.is_empty() {
            self.discard_buffered_rows(table, &written);
        }
        Ok(())
    }

    /// Removes rows from the append buffer.
    ///
    /// Used by the import path twice: after a full block is staged (its values
    /// are in the file now) and after a commit that failed (its rows must not
    /// become visible in a later block write).
    pub(crate) fn discard_buffered_rows(&self, table: &str, ids: &[usize]) {
        let key = self.table_key(table);
        let drop: std::collections::HashSet<usize> = ids.iter().copied().collect();
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&key) else {
            return;
        };
        entry.retain_buffered(|seq| !drop.contains(&seq));
        entry.pending_bytes = entry.pending_rows.bytes();
    }

    /// Forgets the blocks an import staged, after the commit published them.
    pub(crate) fn forget_staged_import_blocks(&self, table: &str) {
        let key = self.table_key(table);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
            entry.staged_import_blocks.clear();
        }
    }

    pub(crate) fn import_command(&self, table: &str, segment: u32) -> Result<storage::WalCmd> {
        let meta = self.table_meta(table)?;
        let (db_name, table_name) = split_table_name(table);
        let rows = self.segment_rows(table, segment as usize);
        Ok(storage::WalCmd::Import {
            db_name,
            db_id: self.database_id_of(table).to_string(),
            table_name,
            table_id: meta.id.to_string(),
            segment_info: self.wal_segment_info(segment, rows, meta.columns.len(), true),
        })
    }

    fn discard_import_rows(&self, table: &str, segments: &[u32], journal_len: Option<usize>) {
        {
            let key = self.table_key(table);
            let mut tables = self.tables.lock().unwrap();
            if let Some(entry) = tables.get_mut(&key) {
                if let Some(journal_len) = journal_len {
                    for log in [
                        &mut entry.append_totals,
                        &mut entry.append_ts,
                        &mut entry.append_copy,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        log.truncate(journal_len);
                    }
                }
                entry
                    .segments
                    .retain(|segment, _| !segments.contains(segment));
                if let Some(imports) = &mut entry.imports {
                    imports.retain(|(segment, _, _)| !segments.contains(segment));
                }
                entry.retain_buffered(|seq| !segments.contains(&((seq >> 32) as u32)));
                entry.pending_bytes = entry.pending_rows.bytes();
                entry
                    .staged_import_blocks
                    .retain(|(segment, _), _| !segments.contains(segment));
                let mut empty = Vec::new();
                entry.spann_mem.retain(|&index_id, tail| {
                    for &segment in segments {
                        let base = u64::from(segment) << 32;
                        tail.retire_range(base..base + Self::SEGMENT_CAPACITY as u64);
                    }
                    if tail.len() == 0 {
                        empty.push(index_id);
                        return false;
                    }
                    true
                });
                for index_id in empty {
                    entry.clear_unsealed(index_id);
                }
                entry.block_rows = None;
                entry.block_index = None;
                entry.note_write();
            }
        }
        self.refresh_memindex_charge(table);
    }

    pub(crate) async fn rollback_staged_import(
        &self,
        table: &str,
        segments: &[u32],
        staging_root: &std::path::Path,
    ) -> Result<()> {
        let _bottom = self.bottom_gate(table).lock_owned().await;
        self.discard_import_rows(table, segments, None);
        let key = self.table_key(table);
        let indexes: Vec<_> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| entry.text.values().cloned().collect())
            .unwrap_or_default();
        for shared in indexes {
            Self::with_text_dir_gate(&shared, async {
                let mut index = shared.write().await;
                index.discard_import_segments(segments);
            })
            .await;
        }
        self.remove_import_segments(table, segments, None).await?;
        let root = staging_root.to_owned();
        self.flush_leaf(move |_| {
            storage::chunk_store::chunk_store()
                .remove_tree(&root)
                .map_err(|error| Error::io(&root, error))
        })
        .await
    }

    /// Removes the rows, files and segment catalog layer of a definitely
    /// rejected import while the table's bottom gate is still held.
    async fn rollback_import_prepare(
        &self,
        table: &str,
        segments: &[u32],
        journal_len: usize,
        frontier: catalog::BatchItem,
    ) -> Result<()> {
        self.discard_import_rows(table, segments, Some(journal_len));
        self.remove_import_segments(table, segments, Some(frontier))
            .await
    }

    pub(super) async fn remove_import_segments(
        &self,
        table: &str,
        segments: &[u32],
        frontier: Option<catalog::BatchItem>,
    ) -> Result<()> {
        if segments.is_empty() {
            return Ok(());
        }
        let table = table.to_owned();
        let segments = segments.to_vec();
        let engine = self.clone_owned();
        // Startup has no installed engine handle. The chunk store can also own
        // persistent mappings. Keep its directory sync and the synchronous
        // catalog batch off the runtime worker.
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                remove_import_segments_cleanup(&engine, &table, &segments, frontier)
            })
            .await
    }

    /// Commits the extents named by COPY. Its columns are already staged, so
    /// the commit turn only stamps versions and publishes the staged blocks.
    pub(crate) async fn commit_import_chunk(
        &self,
        table: &str,
        txn: Txn,
        segments: &[u32],
        batches: &[usize],
    ) -> Result<(u64, Result<()>)> {
        let table = table.to_string();
        let segments = segments.to_vec();
        let batches = batches.to_vec();
        self.run_admitted(move |engine| {
            Box::pin(engine.commit_import_chunk_owned(table, txn, segments, batches))
        })
        .await
    }

    async fn commit_import_chunk_owned(
        &self,
        table: String,
        mut txn: Txn,
        segments: Vec<u32>,
        batches: Vec<usize>,
    ) -> Result<(u64, Result<()>)> {
        let cmds = segments
            .iter()
            .map(|&segment| self.import_command(&table, segment))
            .collect::<Result<Vec<_>>>()?;
        txn.set_typed_commands(cmds);
        txn.set_op(TxnOp::Import {
            table: table.to_owned(),
        });
        let staging = self.import_staging_root(txn.id);
        let bottom = Arc::new(self.bottom_gate(&table).lock_owned().await);
        let adopting = Arc::clone(&bottom);
        self.flush_leaf(move |engine| {
            let _adopting = adopting;
            // No block has a version yet, so adoption does not publish rows.
            engine
                .adopt_import_staging(&staging)
                .map_err(|error| Error::io(&staging, error))
        })
        .await?;
        let journal_len = self.append_totals(&table).len();
        let (db, id, _) = self
            .storage
            .catalog
            .table_record_cached(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let key = storage::catalog_format::catalog_table_tag_key(
            &db.to_string(),
            &id.to_string(),
            "unsealed_segment_id",
        )
        .into_bytes();
        let value = self.storage.catalog.store().get(&key)?;
        let turn = self.txn.reserve_commit_ts();
        let ts = turn.ts();
        let (ts, durability) = self
            .txn
            .commit_prepared(
                txn,
                ts,
                async |wtxn| {
                    for &rows in &batches {
                        self.note_append(&table, rows, true, Some(ts));
                    }
                    let mut extents = Vec::with_capacity(segments.len());
                    for &segment in &segments {
                        let rows = self.segment_rows(&table, segment as usize);
                        self.note_import_rows(&table, segment, rows as u64);
                        self.note_import_ts(&table, segment, ts);
                        extents.push((segment, rows));
                    }
                    let flush_table = table.clone();
                    let writing = Arc::clone(&bottom);
                    self.flush_leaf(move |engine| {
                        let _writing = writing;
                        engine.publish_import_blocks(&flush_table, &extents, ts)
                    })
                    .await?;
                    // `NewTxn::Import` runs `PopulateIndex` inside the importing
                    // transaction: the chunk files are sealed and their catalog
                    // records staged here, and the `DumpIndexV2` commands ride in
                    // the same WAL frame after the `ImportV2` ones. A separate
                    // commit spent an extra commit ts and shifted every later
                    // segment's `build_time` and chunk timestamps.
                    let shard_key = self.table_key(&table);
                    let table_for_keys = table.clone();
                    crate::engine::statements::HeldBottom::scope(&shard_key, async {
                        crate::engine::state::with_read_ts_override_async(u64::MAX, async {
                            let populate: std::pin::Pin<
                                Box<dyn std::future::Future<Output = ()> + Send + '_>,
                            > = Box::pin(self.populate_import_indexes(
                                &table_for_keys,
                                &segments,
                                ts,
                            ));
                            populate.await;
                        })
                        .await;
                    })
                    .await;
                    let dump_commands = self.import_dump_commands(&table, &segments)?;
                    wtxn.append_typed_commands(dump_commands);
                    Ok(())
                },
                async || {
                    self.rollback_import_prepare(&table, &segments, journal_len, (key, value))
                        .await
                },
            )
            .await?;
        drop(turn);
        let visible = BottomGuard::new(&self.txn, ts);
        self.forget_staged_import_blocks(&table);
        self.note_live_rows(&table, batches.iter().sum::<usize>() as isize);
        drop(bottom);
        drop(visible);
        self.txn.wait_visible(ts).await;
        Ok((ts, durability))
    }

    /// Moves the storage between modes (C++ `Storage::SetStorageMode`).
    ///
    /// Only the mode and its legality are modelled: the reference rebuilds the
    /// WAL/catalog/processors on each transition, while this port built them
    /// once in [`Self::open_with_options`] (see [`StorageMode`]).
    pub fn set_storage_mode(&self, mode: StorageMode) -> Result<()> {
        self.storage.set_storage_mode(mode)
    }

    /// Binds an object store for the C++-format data files.
    pub fn set_object_store(&self, client: Arc<storage::s3::S3Client>) {
        *self.context.object_store.lock().unwrap() = Some(client);
    }

    /// Sets the buffer budget (the reference's `[buffer] buffer_manager_size`).
    ///
    /// The reference spends it on every `BufferObject`, data blocks included.
    /// Sealed blocks are mapped here, so the whole budget belongs to the
    /// in-memory index buffers, as the reference spends it on the index side.
    pub fn set_buffer_manager_size(&self, bytes: usize) {
        self.set_buffer_budget(bytes);
    }

    /// Sets `[wal] wal_flush`: when a commit's WAL entry reaches the disk
    /// (`flush_at_once` / `only_write` / `flush_per_second`).
    pub fn set_wal_flush(&self, mode: txn::WalFlush) {
        self.txn.set_wal_flush(mode);
    }

    /// `[wal] wal_flush` as it is in effect, for `SHOW CONFIGS`.
    pub fn wal_flush(&self) -> txn::WalFlush {
        self.txn.wal_flush()
    }

    /// Seeds the queryable config map from the resolved config file.
    ///
    /// `SHOW CONFIGS` used to report hardcoded literals for every key except the
    /// two it could read live, so `log_level = "debug"` in a config file came
    /// back as `"info"`. The values here are the ones the file produced (or the
    /// defaults when it named nothing), so a getter reads the same map
    /// `SET CONFIG` writes to and the two cannot disagree.
    ///
    /// Call once after `Engine::open_async`, before the front ends serve.
    pub fn seed_config(&self, values: impl IntoIterator<Item = (&'static str, String)>) {
        let mut config = self.context.config.lock().unwrap();
        for (key, value) in values {
            config.insert(key.to_string(), value);
        }
    }

    /// Sets the decoded-block budget (C++ `BufferManager`'s
    /// `buffer_manager_size`), which is also the HNSW chunk budget.
    ///
    /// The port has no BufferManager - sealed blocks are mapped and evicted by
    /// the kernel - but the same number is the ceiling on decoded HNSW chunks
    /// and on the block map, so a deployment that sets a small value still gets
    /// a small footprint instead of the built-in 8 GiB.
    pub fn set_buffer_budget(&self, bytes: usize) {
        self.context
            .buffer_budget
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
        self.context
            .hnsw_budget
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
        // No trim of `block_maps` here: it holds symbols, not mappings, and the
        // mappings it used to bound are reclaimed per table
        // (`docs/MAP_MANAGER_PLAN.md` §3.0). `buffer_budget` is still the
        // ceiling on decoded index chunks, applied through `hnsw_budget` above.
    }

    /// Sets the process RSS ceiling (`0` = unset).
    ///
    /// The port has no BufferManager, so sealed blocks are page cache the kernel
    /// evicts under pressure - but a container's `memory_limit` kills before the
    /// kernel gets the chance. When the cleanup pass sees the process above this,
    /// it hands mapped pages back (`madvise`/`fadvise`) whether or not the index
    /// that owns them went idle.
    pub fn set_memory_limit(&self, bytes: u64) {
        self.context
            .memory_limit
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
        // The measured pressure is reused for half a second, so a ceiling that
        // just changed has to invalidate it - otherwise lowering the limit leaves
        // the old verdict in place while writes keep landing.
        self.context
            .memory_checked_at
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    // Builds the **first** chunk of a spann segment on the background task
    // instead of the checkpoint.
    //
    // Off by default: a synchronous build makes the index readable as soon as
    // the statement returns. An asynchronous one returns immediately, keeps
    // answering from the memory tree (or the exact scan), and publishes the
    // chain when `SpannRebuildTask` finishes (its progress is
    // `spann_build_progress` in `SHOW INDEX`). A checkpoint's delta stays
    // inline either way - it is the new rows, not a rebuild.
    context_store_scalar!(set_spann_async_build, spann_async_build, bool);

    /// Sets the two byte budgets a delta checkpoint's `PageTree` runs under:
    /// cached clean pages, and the dirty pages that are the delta itself.
    ///
    /// The dirty budget is the one with a visible consequence: an insert that
    /// would spend past it is refused (`PageTreeError::Full`), the rows go back
    /// to the tail, and the **next** checkpoint publishes them. The defaults
    /// (64 MiB / 512 MiB) are sized for a real segment; a test that wants the
    /// refusal picks a few kilobytes.
    pub fn set_spann_page_budgets(&self, page_bytes: usize, dirty_bytes: usize) {
        self.context
            .spann_page_budget
            .store(page_bytes.max(1), std::sync::atomic::Ordering::Relaxed);
        self.context
            .spann_dirty_budget
            .store(dirty_bytes.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    // Sets `[storage] mem_index_capacity` (rows). The reference dumps an
    // in-memory index as soon as it holds this many rows; `0` disables the
    // row trigger.
    context_store_scalar!(set_memindex_capacity, memindex_capacity, usize);
    context_store_scalar!(set_memindex_memory_quota, memindex_memory_quota, usize);

    /// `SET VARIABLE <name> <value>` at `scope`.
    ///
    /// C++: `PhysicalCommand::ExecuteSet` (`physical_command_impl.cpp:68-150`).
    /// Every session variable is read-only; of the global variables only
    /// `profile` (bool) and `profile_record_capacity` (non-negative int) are
    /// settable, and an unknown name is `kInvalidCommand` (3076). Setting
    /// `result_cache`/the other knobs is `SET CONFIG`, which this engine
    /// already serves.
    pub fn set_variables(&self, scope: Scope, values: &[(String, String)]) -> Result<()> {
        for (name, value) in values {
            let name = name.to_ascii_lowercase();
            match scope {
                Scope::Session => {
                    if variables::SessionVariable::from_name(&name).is_none() {
                        return Err(Error::Invalid(format!("Unknown session variable: {name}")));
                    }
                    return Err(Error::Invalid(format!(
                        "Session variable: {name} is read-only"
                    )));
                }
                Scope::Global => {
                    let Some(var) = variables::GlobalVariable::from_name(&name) else {
                        return Err(Error::Invalid(format!("unknown global variable {name}")));
                    };
                    match var {
                        variables::GlobalVariable::EnableProfile => {
                            let enabled = match value.to_ascii_lowercase().as_str() {
                                "true" | "on" | "1" => true,
                                "false" | "off" | "0" => false,
                                other => {
                                    return Err(Error::Invalid(format!(
                                        "Global variable: {name} expects a boolean, got '{other}'"
                                    )))
                                }
                            };
                            self.profile_enabled
                                .store(enabled, std::sync::atomic::Ordering::Relaxed);
                        }
                        variables::GlobalVariable::ProfileRecordCapacity => {
                            let capacity: i64 = value.parse().map_err(|_| {
                                Error::Invalid(format!(
                                    "Global variable: {name} expects an integer, got '{value}'"
                                ))
                            })?;
                            if capacity < 0 {
                                return Err(Error::Invalid(format!(
                                    "Try to set profile record capacity with invalid value {capacity}"
                                )));
                            }
                            self.queries.lock().unwrap().resize(capacity as usize);
                        }
                        _ => {
                            return Err(Error::Invalid(format!(
                                "Global variable: {name} is read-only"
                            )))
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Accounts `count` rows about to be inserted into `table` against each
    /// HNSW memory index.
    ///
    /// The reference dumps an index when its tracer reports the memory limit
    /// (`MemIndexTracer::IncreaseMemoryUsage`), and this port used to do the
    /// same inline. It no longer does: a dump here is a chunk write plus an
    /// index catalog scan **on the statement's latency**, and it can take
    /// another table's bottom gate while this one holds its own. Whether to
    /// reclaim is `reclaim_memory`'s decision, taken from the process's
    /// watermarks on the tick; the write path only keeps the charge current.
    ///
    /// The separate **row-capacity** bound (`dump_hnsw_over_capacity`) is
    /// untouched: it is a different question - how many rows one in-memory
    /// graph may hold - and it is what keeps a long import's footprint flat.
    pub(crate) fn note_index_insert(&self, table: &str, count: usize) {
        if count == 0 {
            return;
        }
        let Ok(schema) = self.table_schema(table) else {
            return;
        };
        let Ok(types) = self.column_types(table) else {
            return;
        };
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return;
        };
        for im in indexes {
            if !im.index_type.eq_ignore_ascii_case("HNSW") {
                continue;
            }
            let Some(col) = schema.iter().position(|c| c == &im.column) else {
                continue;
            };
            let dim = types.get(col).and_then(|t| type_dim(t)).unwrap_or(0);
            // One node costs its vector plus the level-0 neighbour list
            // (`Mmax0 = 2M`, four bytes per id) and a little bookkeeping:
            // the reference charges 168 bytes per row for `dim = 4, M = 16`
            // (`IncreaseMemoryUsage mem_inc 1008` for six rows).
            let bytes = (dim * 4 + 152) * count;
            let tkey = self.table_key(&im.table);
            // Only the charge moves. The reference subtracts what a dump
            // released and leaves the rest accounted, so the counter is a
            // running total; the scan recomputes it when it drains.
            if let Some(entry) = self.tables.lock().unwrap().get_mut(&tkey) {
                *entry.index_pending_bytes.entry(im.id).or_insert(0) += bytes;
            }
        }
        // The charge is all this records. Whether it warrants a reclaim pass is
        // `admit_statement`'s and `reclaim_memory`'s decision, taken from the
        // process's watermarks (`admit` on the cached verdict, the tick on a
        // live one) - this hook does not request a drain.
    }
}

/// The values of one row whose cells are already its block-file bytes.
///
/// Only the columns a [`crate::fast_rough_filter::Filters`] tracks matter; a
/// column it ignores (an `EMBEDDING`, a `TENSOR`) becomes `Value::Null`, which
/// `add_row` skips. Every scalar fixed-width type decodes through the same
/// `decode_scalar_value` the block reader uses, so the bounds match the ones
/// the text path would have derived.
fn decode_slot_values(types: &[String], slots: &[Option<Vec<u8>>]) -> Vec<Value> {
    slots
        .iter()
        .enumerate()
        .map(|(col, slot)| {
            let (Some(slot), Some(ty)) = (slot.as_deref(), types.get(col)) else {
                return Value::Null;
            };
            let Some(column_type) = crate::blocks::column_type_of(ty) else {
                return Value::Null;
            };
            if column_type == 0 {
                return Value::Bool(slot.first().copied().unwrap_or(0) != 0);
            }
            crate::blocks::decode_scalar_value(column_type, slot.len(), slot, 0)
                .unwrap_or(Value::Null)
        })
        .collect()
}

#[cfg(test)]
#[path = "dml_prepared_text_tests_ut.rs"]
mod prepared_text_tests;
