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

const SMVE_MAX_DELTA_CHUNKS: usize = 16;

use super::*;
use crate::engine::pg_compat::materialization::{self, Materialization};

/// Bounded projections own their budget. Fusion children share the PG request
/// budget and must lock it only for a charge, never across a block read.
enum ColumnBudget<'a> {
    Explicit(&'a mut Materialization),
    Request(materialization::RequestMemory),
}

impl ColumnBudget<'_> {
    fn charge(&mut self, bytes: usize) -> Option<()> {
        match self {
            Self::Explicit(limit) => limit.charge(bytes),
            Self::Request(memory) => memory.lock().unwrap().charge(bytes),
        }
    }
}

/// A block's rows as the mirror stores them: the column texts, then
/// `(row id, cells)` per row.
pub(crate) type BlockRows = (Vec<String>, Vec<(usize, Vec<String>)>);

/// A block's visible rows with the cells already decoded: `(row id, cells)`.
pub(crate) type DecodedRows = Vec<(usize, Vec<Value>)>;

/// Same as [`BlockRows`], with the cells already decoded to `Value`.
pub(crate) type BlockValueRows = (Vec<String>, DecodedRows);

/// A row predicate: `true` keeps the row.
///
/// `Sync` because the read that takes it is an `async fn`: when its future has
/// to cross a thread boundary (the scan runs on the blocking pool), every
/// reference it holds has to be `Sync`, and a predicate is read from several
/// tasks when the block decode fans out.
pub(crate) type RowFilter<'a> = Option<&'a (dyn Fn(&[Value]) -> bool + Sync)>;

/// A block an import wrote into its staging directory before committing.
///
/// The column files are already encoded, so the commit must not decode the
/// block again - the rows have left the append buffer, and re-encoding would
/// put back the whole-file resident set the staging exists to avoid. What the
/// commit still owes the block is its `version` file (whose `create` needs the
/// commit's ts) and its fast rough filter, which is built from the rows and is
/// therefore kept here while they are still in hand.
pub(crate) struct StagedImportBlock {
    pub(crate) rows: usize,
    pub(crate) filter: crate::fast_rough_filter::Filters,
}

/// Why a block's cells could not be decoded.
///
/// `Undecodable` is the existing "the bytes do not match the declared layout"
/// answer that a scan ends the walk on. `Codebook` is a fatal error - a
/// non-empty `PQ`/`IVFPQ` row whose column codebook is missing or unreadable -
/// that callers must propagate rather than render as NULL.
pub(crate) enum DecodeFailure {
    Undecodable,
    Codebook(Error),
}

/// One block's share of a scan, after the version filter.
///
/// The failures are kept apart because the scan distinguishes them: a block
/// that will not *open* at the head of the table means the table has no blocks
/// at all, while a block that opened but would not *decode* only ends the walk.
/// A `Failed` carries an error (a missing/corrupt tensor codebook) that must
/// not be swallowed as an empty block.
pub(crate) enum BlockDecode {
    Rows(DecodedRows),
    OpenFailed,
    DecodeFailed,
    Failed(Error),
}

/// The column ids a row with `ts` was written with, in schema order.
///
/// `timeline` is the table's schema history (`Catalog::column_timeline`),
/// ascending; `current` is what a row newer than every recorded change was
/// written with, and the fallback when the history does not reach back far
/// enough.
fn ids_at(timeline: &[(u64, Vec<u64>)], ts: u64, current: &[u64]) -> Vec<u64> {
    match timeline
        .iter()
        .rev()
        .find(|(change_ts, _)| *change_ts <= ts)
    {
        Some((_, ids)) => ids.clone(),
        None => current.to_vec(),
    }
}

/// One row's cells, either owned or borrowed from the write's row set.
///
/// The mirror copies nothing it does not have to: a bulk `COPY` publishes its
/// rows and mirrors them straight after, so every cell is already in `extra`
/// and borrowing is the whole win (18% of the profile was `Vec<Value>::clone`).
///
/// A block this write re-mirrors already holds its cells **as the text the file
/// stores**, so they stay text ([`RowCells::Stored`]). Parsing them back into
/// `Value`s only for the writer to render them again doubled a block's footprint
/// at exactly the moment the rewrite had the block decoded anyway: on a table
/// with a 2048-dim vector that was 130 MB of `String` and 130 MB of `Value` for
/// one 8192-row block, twice per checkpoint, and the pages counted against the
/// peak.
pub(crate) enum RowCells<'a> {
    Borrowed(&'a Vec<Value>),
    /// Cells a block file already stores, owned by this write.
    Owned(Vec<Value>),
    /// Cells already encoded as the bytes the block file keeps, one
    /// `Option<Vec<u8>>` per column.
    ///
    /// A fixed-width column's slot **is** its stored form, so a writer that
    /// already holds the values - an `fvecs` import, whose records are `f32`s
    /// off the wire - has no reason to render them to text and parse them
    /// back. On a 960-dimension column that round trip is 19 KB of text per
    /// row, twice (the render and the parse), for a 3.8 KB slot.
    Slots(Vec<Option<Vec<u8>>>),
    /// A buffered row whose embedding columns are still **typed**: the
    /// `Value`s plus `(column position, f32s)` for the cells the append
    /// buffer's side map holds.
    ///
    /// The cell's `Value` is `Value::Null` (a placeholder that keeps every
    /// column vector `len()` long), so the encoder must ask for the vector
    /// itself - rendering it here would put the cost the typed buffer just
    /// removed straight back into the checkpoint.
    ///
    /// The placeholder is also safe for the block filter: it builds no boundary
    /// on an embedding column (`fast_rough_filter::variant_of` returns `None`
    /// for it and `add_row` skips that slot).
    BorrowedTyped {
        values: &'a Vec<Value>,
        typed: &'a [(usize, Vec<f32>)],
    },
}

pub(crate) enum BufferedVectorCell {
    Typed(Vec<f32>),
    Stored(Value),
}

impl BufferedVectorCell {
    pub(crate) fn into_vector(self, bit: bool) -> Option<Vec<f32>> {
        self.into_vector_checked(bit).ok().flatten()
    }

    /// Checked form of [`Self::into_vector`]: `Ok(None)` is a NULL slot (a
    /// valid skip for coverage), while `Err(())` is an unreadable stored value
    /// that a caller advancing coverage must not silently skip.
    pub(crate) fn into_vector_checked(
        self,
        bit: bool,
    ) -> std::result::Result<Option<Vec<f32>>, ()> {
        match self {
            Self::Typed(vector) => Ok(Some(vector)),
            Self::Stored(Value::Null) => Ok(None),
            Self::Stored(value @ Value::Embedding { .. }) => {
                let _ = bit;
                crate::blocks::embedding_value_f32(&value)
                    .map(Some)
                    .ok_or(())
            }
            Self::Stored(_) => Err(()),
        }
    }
}

impl RowCells<'_> {
    /// One cell's stored text, rendered only for a row that is still `Value`s.
    fn cell_text(&self, col: usize) -> std::borrow::Cow<'_, str> {
        match self {
            RowCells::Borrowed(values) => value_cell_text(values, col),
            RowCells::Owned(cells) => value_cell_text(cells, col),
            // A slot has no text form to hand back: the encoder asks for
            // `slot()` first and only falls back here for a column the row
            // does not carry.
            RowCells::Slots(_) => std::borrow::Cow::Borrowed(""),
            RowCells::BorrowedTyped { values, .. } => value_cell_text(values, col),
        }
    }

    /// One cell's stored bytes, when the row already has them.
    fn cell_slot(&self, col: usize) -> Option<&[u8]> {
        match self {
            RowCells::Slots(slots) => slots.get(col).and_then(|s| s.as_deref()),
            RowCells::Borrowed(values) => match values.get(col) {
                Some(Value::Embedding { bytes, .. }) => Some(bytes.as_slice()),
                _ => None,
            },
            RowCells::Owned(values) => match values.get(col) {
                Some(Value::Embedding { bytes, .. }) => Some(bytes.as_slice()),
                _ => None,
            },
            RowCells::BorrowedTyped { values, .. } => match values.get(col) {
                Some(Value::Embedding { bytes, .. }) => Some(bytes.as_slice()),
                _ => None,
            },
        }
    }

    /// One cell's `f32`s, when the buffer kept the vector typed.
    fn cell_vector(&self, col: usize) -> Option<&[f32]> {
        match self {
            RowCells::BorrowedTyped { typed, .. } => typed
                .iter()
                .find(|(at, _)| *at == col)
                .map(|(_, vector)| vector.as_slice()),
            _ => None,
        }
    }
}

/// The embedding column a [`BlocksEngine::decode_vectors_of_block`] walk wants.
///
/// One argument for "which column, how wide, in which element type" instead of
/// five loose ones.
#[derive(Clone, Copy)]
pub(crate) struct EmbeddingColumn<'a> {
    /// The declared types (`IndexMeta`/table meta `types`), in column order.
    pub declared: &'a [String],
    /// The storage types, in column order.
    pub storage: &'a [i32],
    /// Position of the embedding column.
    pub col: usize,
    pub dim: usize,
    pub element_type: i32,
}

/// A `TENSOR`/`MULTIVECTOR` column of one block: the variable-length twin of
/// [`EmbeddingColumn`]. Its rows are slot/page pairs in the column's `.col` and
/// their tokens live in `col_{id}_out`, so a reader needs the outline as well
/// as the body.
#[derive(Clone, Copy)]
pub(crate) struct TensorColumn<'a> {
    /// The declared types (`IndexMeta`/table meta `types`), in column order.
    pub declared: &'a [String],
    /// The storage types, in column order.
    pub storage: &'a [i32],
    /// Position of the tensor column.
    pub col: usize,
}

fn value_cell_text(values: &[Value], col: usize) -> std::borrow::Cow<'_, str> {
    match values.get(col) {
        Some(value) => std::borrow::Cow::Owned(mirror_cell_text(value)),
        None => std::borrow::Cow::Borrowed(""),
    }
}

fn stored_cell_text(cells: &[String], col: usize) -> std::borrow::Cow<'_, str> {
    match cells.get(col) {
        Some(cell) => std::borrow::Cow::Borrowed(cell.as_str()),
        None => std::borrow::Cow::Borrowed(""),
    }
}

pub(crate) struct BoundedPage<'a> {
    pub end: usize,
    pub predicate: Option<&'a Expr>,
    pub predicate_columns: &'a [usize],
}

/// Where the block writer gets one cell's stored text.
///
/// The encoder walks a block column by column, so a caller never has to flatten
/// its rows into `Vec<Vec<String>>`: the mirror hands over `RowCells` (the
/// block's own text where it has one) and the schema paths hand over rows that
/// are already text.
trait CellSource {
    fn cell(&self, row: usize, col: usize) -> std::borrow::Cow<'_, str>;

    /// The cell's already-encoded slot, when the source has one.
    ///
    /// Only a [`RowCells::Slots`] row answers `Some`; every other source has to
    /// go through the text encoder, which is the byte-for-byte reference path.
    fn slot(&self, row: usize, col: usize) -> Option<&[u8]> {
        let _ = (row, col);
        None
    }

    fn varchar(&self, _row: usize, _col: usize) -> Option<&str> {
        None
    }

    /// The cell's `f32`s, when the source kept an embedding typed.
    fn vector(&self, row: usize, col: usize) -> Option<&[f32]> {
        let _ = (row, col);
        None
    }
}

impl CellSource for &[Vec<String>] {
    fn cell(&self, row: usize, col: usize) -> std::borrow::Cow<'_, str> {
        match self.get(row) {
            Some(cells) => stored_cell_text(cells, col),
            None => std::borrow::Cow::Borrowed(""),
        }
    }
}

impl CellSource for &[(usize, RowCells<'_>)] {
    fn cell(&self, row: usize, col: usize) -> std::borrow::Cow<'_, str> {
        match self.get(row) {
            Some((_, cells)) => cells.cell_text(col),
            None => std::borrow::Cow::Borrowed(""),
        }
    }

    fn slot(&self, row: usize, col: usize) -> Option<&[u8]> {
        self.get(row).and_then(|(_, cells)| cells.cell_slot(col))
    }

    fn varchar(&self, row: usize, col: usize) -> Option<&str> {
        let cells = match &self.get(row)?.1 {
            RowCells::Borrowed(cells) => *cells,
            RowCells::BorrowedTyped { values, .. } => values,
            RowCells::Owned(cells) => cells,
            RowCells::Slots(_) => return None,
        };
        match cells.get(col) {
            Some(Value::Str(value)) => Some(value),
            _ => None,
        }
    }

    fn vector(&self, row: usize, col: usize) -> Option<&[f32]> {
        self.get(row).and_then(|(_, cells)| cells.cell_vector(col))
    }
}

/// Calls `each` for every row of `rows` whose id falls in `[first, last)`.
///
/// `rows` is the write's whole row set, sorted by row id (the append buffer is,
/// and it is what a checkpoint passes), so a block's window is a contiguous
/// slice found by two binary searches - no scan, no per-row range check.
///
/// `ordered` is the caller's verdict on the whole slice, computed **once** per
/// write rather than per block: verifying it here walked each 8192-row window
/// again, and the block loop runs 1024 times on an 8 M-row `COPY`.
fn for_rows_in_window<'a>(
    rows: &'a [(usize, Vec<Value>)],
    first: usize,
    last: usize,
    ordered: bool,
    each: impl FnMut(&'a (usize, Vec<Value>)),
) {
    if rows.is_empty() {
        return;
    }
    if ordered {
        let start = rows.partition_point(|(seq, _)| *seq < first);
        let end = rows.partition_point(|(seq, _)| *seq < last);
        rows[start..end].iter().for_each(each);
    } else {
        rows.iter()
            .filter(|(seq, _)| *seq >= first && *seq < last)
            .for_each(each);
    }
}

/// Whether `rows` is sorted by row id, i.e. whether the window lookup is a
/// binary search rather than a filter.
fn is_id_ordered(rows: &[(usize, Vec<Value>)]) -> bool {
    rows.windows(2).all(|w| w[0].0 <= w[1].0)
}

/// What a tensor-index build produces: the chunk id, the number of documents,
/// the index, and the row each document came from (in document order).
type PlaidChunkBuild = (u32, usize, PlaidIndex, Vec<u64>);

/// The cells of one block, in row order, as the block reader renders them.
type BlockCellRows = Vec<(usize, Vec<String>)>;

/// What a document walk asks for after handing one document to its callback.
///
/// [`Engine::for_each_tensor_doc`] calls the callback with a document borrowed
/// from the block it fetched, so the callback cannot await. `Pause` is how it
/// asks the walk to stop *after* that borrow ends, so the caller can run
/// blocking work on what it accumulated and then resume from where the walk
/// stopped.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocStep {
    /// Keep walking.
    Continue,
    /// Stop before the next document; the walk reports where it stopped.
    Pause,
}

/// How a document walk ended, so a paused walk can be resumed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkEnd {
    /// Every document was visited.
    Finished,
    /// `DocStep::Pause` was returned; the walk can continue from the cursor.
    Paused(WalkCursor),
}

/// Where a paused walk stopped: enough to resume without re-visiting the
/// documents before it.
///
/// Three numbers, and all three are needed:
///
/// - `block` indexes into the block list the walk was built from. A value equal
///   to the list's length means the walk had left the blocks and was draining
///   the pending-row buffer.
/// - `within` is the position inside that block's own iteration - the live-slot
///   list for an `f32` column, the decoded cells for a rendered one, the row
///   index for the pending buffer. Without it a resumed walk restarts at the
///   block's first document and delivers everything before the pause again,
///   which is how an earlier version looped for ever.
/// - `seen` is how many documents the `skip` accounting had passed before the
///   one that paused, so a resumed walk neither re-counts nor skips.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalkCursor {
    pub block: usize,
    pub within: usize,
    pub seen: usize,
}

/// The stored text form of a column default: the same value `AddColumnsData`
impl Engine {
    /// Root of the C++-format block mirror. The C++ engine keeps the table
    /// data under `<data_dir>/data/db_{db}/…`, next to `<data_dir>/catalog`.
    pub(crate) fn blocks_root(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// Qualifies an unqualified table name with the session database, which is
    /// how the catalog and row keys are spelled.
    pub(crate) fn qualified_table(&self, table: &str) -> String {
        if table.contains('.') {
            table.to_string()
        } else {
            format!("{}.{}", self.current_db.lock().unwrap(), table)
        }
    }

    /// Where a column's trained `PQ`/`IVFPQ` codebook lives.
    pub(crate) fn multivector_codebook_path(
        &self,
        db_id: u64,
        table_id: u64,
        column_id: u64,
    ) -> PathBuf {
        self.blocks_root().join(format!(
            "db_{db_id}/tbl_{table_id}/multivector_col_{column_id}.codebook"
        ))
    }

    /// Reads a trained multivector codebook, through the per-engine cache.
    ///
    /// `Ok(None)` means the sidecar has not been written yet (the column has
    /// never been checkpointed); a present file whose header disagrees with the
    /// column type is an error rather than a silent fallback.
    pub(crate) fn load_multivector_codebook(
        &self,
        db_id: u64,
        table_id: u64,
        column_id: u64,
        codec: storage::definition::multivector::MultiVectorCodec,
        dim: usize,
    ) -> Result<Option<Arc<storage::definition::multivector::MultiVectorCodebook>>> {
        if !codec.is_pq() {
            return Ok(None);
        }
        let key = (db_id, table_id, column_id);
        if let Some(cached) = self
            .multivector_codebooks
            .lock()
            .unwrap()
            .get(&key)
            .filter(|cached| cached.matches(codec, dim))
            .cloned()
        {
            return Ok(Some(cached));
        }
        let path = self.multivector_codebook_path(db_id, table_id, column_id);
        let bytes = match storage::chunk_store::read_file(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let codebook = storage::definition::multivector::MultiVectorCodebook::from_codebook_bytes(
            &bytes, codec, dim,
        )?;
        let codebook = Arc::new(codebook);
        self.multivector_codebooks
            .lock()
            .unwrap()
            .insert(key, Arc::clone(&codebook));
        Ok(Some(codebook))
    }

    fn save_multivector_codebook(
        &self,
        db_id: u64,
        table_id: u64,
        column_id: u64,
        codebook: Arc<storage::definition::multivector::MultiVectorCodebook>,
    ) -> Result<()> {
        let path = self.multivector_codebook_path(db_id, table_id, column_id);
        if let Some(parent) = path.parent() {
            storage::definition::format::create_dir_all_synced(parent)
                .map_err(|e| Error::io(parent, e))?;
        }
        let bytes = codebook.codebook_bytes(codebook.dim as usize)?;
        storage::chunk_store::write_file(&path, &bytes).map_err(|e| Error::io(&path, e))?;
        self.multivector_codebooks
            .lock()
            .unwrap()
            .insert((db_id, table_id, column_id), codebook);
        Ok(())
    }

    /// Loads every column's trained codebook for a block encode/decode pass.
    pub(crate) fn resolve_column_codebooks(
        &self,
        db_id: u64,
        table_id: u64,
        ids: &[u64],
        types: &[String],
    ) -> Result<Vec<Option<Arc<storage::definition::multivector::MultiVectorCodebook>>>> {
        let mut out = Vec::with_capacity(types.len());
        for (col, type_text) in types.iter().enumerate() {
            if !type_text
                .trim_start()
                .to_ascii_uppercase()
                .starts_with("MULTIVECTOR")
            {
                out.push(None);
                continue;
            }
            let codec = storage::definition::multivector::codec_of_type_text(type_text)?;
            if !codec.is_pq() {
                out.push(None);
                continue;
            }
            let dim = tensor_shape(type_text).map(|(_, dim, _)| dim).unwrap_or(0);
            codec.validate_for_dim(dim)?;
            let column_id = ids.get(col).copied().unwrap_or(col as u64);
            out.push(self.load_multivector_codebook(db_id, table_id, column_id, codec, dim)?);
        }
        Ok(out)
    }

    /// Returns the cached codebook for one column, if the column is a trained
    /// multivector column. Used by the single-column fast paths.
    pub(crate) fn column_codebook(
        &self,
        meta: &catalog::TableMeta,
        db_id: u64,
        col: usize,
        type_text: &str,
    ) -> Result<Option<Arc<storage::definition::multivector::MultiVectorCodebook>>> {
        if !type_text
            .trim_start()
            .to_ascii_uppercase()
            .starts_with("MULTIVECTOR")
        {
            return Ok(None);
        }
        let codec = storage::definition::multivector::codec_of_type_text(type_text)?;
        if !codec.is_pq() {
            return Ok(None);
        }
        let dim = tensor_shape(type_text).map(|(_, dim, _)| dim).unwrap_or(0);
        codec.validate_for_dim(dim)?;
        let column_id = meta.ids.get(col).copied().unwrap_or(col as u64);
        self.load_multivector_codebook(db_id, meta.id, column_id, codec, dim)
    }

    /// Loads a column's codebook, or trains and persists one from the rows
    /// being encoded when this is the column's first block.
    #[allow(clippy::too_many_arguments)]
    fn ensure_column_codebook<S: CellSource>(
        &self,
        db_id: u64,
        table_id: u64,
        column_id: u64,
        col: usize,
        codec: storage::definition::multivector::MultiVectorCodec,
        dim: usize,
        rows: &S,
        row_count: usize,
    ) -> Result<Option<Arc<storage::definition::multivector::MultiVectorCodebook>>> {
        if !codec.is_pq() {
            return Ok(None);
        }
        let key = (db_id, table_id, column_id);
        // Serialize every writer that could create this column's sidecar. A
        // checkpoint and a COPY do not otherwise exclude each other, and two
        // trainers would race the same `.codebook` path with different
        // codebooks. Re-check the cache/sidecar after taking the exclusion: the
        // writer we waited behind may already have trained and saved one.
        let gate = self
            .multivector_codebook_locks
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
            .clone();
        let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(codebook) =
            self.load_multivector_codebook(db_id, table_id, column_id, codec, dim)?
        {
            return Ok(Some(codebook));
        }
        let limit = codec.training_sample_limit(dim);
        let mut samples: Vec<Vec<f32>> = Vec::new();
        for row in 0..row_count {
            if samples.len() >= limit {
                break;
            }
            if rows.slot(row, col).is_some() {
                continue;
            }
            let text = rows.cell(row, col);
            if text.eq_ignore_ascii_case("null") {
                continue;
            }
            for vector in storage::definition::format::parse_nested_f64(text.as_ref()) {
                if samples.len() >= limit {
                    break;
                }
                let mut token = Vec::with_capacity(dim);
                for k in 0..dim {
                    token.push(vector.get(k).copied().unwrap_or(0.0) as f32);
                }
                samples.push(token);
            }
        }
        if samples.is_empty() {
            return Ok(None);
        }
        let codebook = Arc::new(
            storage::definition::multivector::MultiVectorCodebook::train(codec, dim, &samples)?,
        );
        self.save_multivector_codebook(db_id, table_id, column_id, Arc::clone(&codebook))?;
        Ok(Some(codebook))
    }

    /// The rows a mirror rewrite should write, in row-id order.
    ///
    /// The block files are the authoritative copy of every row the current
    /// mirror covers, so a rewrite takes those rows from the blocks and only
    /// the rows appended since (or never mirrored) from the row journal. That
    /// keeps a commit-time re-mirror idempotent: it must not copy the journal
    /// back over cells the blocks already hold.
    /// One block's rows: the journal's values for the ids in the block's
    /// window, with the block already on disk winning for the ids it holds.
    ///
    /// The window is a contiguous run of `DEFAULT_BLOCK_CAPACITY` row ids
    /// (`segment << 32 | block * capacity + n`), which is exactly what the
    /// reference's block covers. Reading it this way is what bounds the mirror's
    /// memory: a table is mirrored block by block, the way the reference streams
    /// the rows through its buffer manager.
    #[allow(clippy::too_many_arguments)] // one argument per piece of the block layout it mirrors
    pub(crate) fn mirror_block_rows<'a>(
        &self,
        table: &str,
        meta: &catalog::TableMeta,
        types: &[i32],
        segment_id: u32,
        block_index: u16,
        start: u64,
        end: u64,
        extra: &'a [(usize, Vec<Value>)],
        extra_ordered: bool,
        typed: &'a std::collections::HashMap<usize, Vec<(usize, Vec<f32>)>>,
        fold_ts: u64,
    ) -> Result<Vec<(usize, RowCells<'a>)>> {
        let first = ((segment_id as usize) << 32) | start as usize;
        let last = ((segment_id as usize) << 32) | end as usize;
        // The write's row set already carries the append buffer: `extra` is
        // `merged`, which is `pending_rows` merged with the caller's rows. So a
        // block's rows are a window of `extra`, and asking `pending_range` for
        // them as well copied the same cells a second time - the profile showed
        // `Vec<Value>::clone` at 18%, and half of it was this second copy.
        // The window as an ordered `Vec`, not a `BTreeMap`: `extra_ordered`
        // says the rows already come sorted, so a map only adds one tree insert
        // per row (14% of the profile on an 8 M-row import, 1024 blocks over).
        let mut journal: Vec<(usize, &'a Vec<Value>)> = Vec::new();
        for_rows_in_window(extra, first, last, extra_ordered, |(seq, values)| {
            journal.push((*seq, values));
        });
        // The mirror is the authoritative copy of the rows it already holds
        // (`try_rows` prefers it for the same reason): a re-mirror must not
        // copy a lossy journal back over cells the blocks already have.
        let id = BlockId {
            db_id: self.database_id_of(table),
            table_id: meta.id,
            segment_id,
            block_id: block_index,
        };
        let root = self.blocks_root();
        // A column the block never got a file for is repaired before it is read:
        // the decode below treats a current column without data as unreadable,
        // not as empty.
        self.ensure_block_columns(table, meta, id)?;
        // A block that is not on disk yet is empty; a block that *is* there and
        // cannot be decoded is an error. Treating the second as the first made a
        // rewrite drop every row the block held, and the next write then failed
        // its "the chunk tiles the committed window" check.
        let version_file = root
            .join(storage::definition::format::block_dir(
                id.db_id,
                id.table_id,
                id.segment_id,
                id.block_id,
            ))
            .join(storage::definition::format::VERSION_FILE);
        let held = {
            // Take the patch read lock before opening the block: folding takes
            // the write lock around both the mapping invalidation and removing
            // the folded cells, so this ordering gives the decode a coherent
            // (block mapping, overlay) pair.
            let patch_handle = self.patch_handle(table);
            let patch_guard = patch_handle.read().unwrap();
            let fold_patch =
                (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, fold_ts));
            match self.block_map(table, &root, id) {
                Ok(block) => {
                    // Rewriting a block materialises the in-place updates it
                    // holds up to `fold_ts`: the cell is written into the file
                    // so the journal entry can be dropped. Cells newer than the
                    // watermark stay in the journal and are overlaid by readers.
                    let codebooks = self.resolve_column_codebooks(
                        id.db_id,
                        id.table_id,
                        &meta.ids,
                        &meta.types,
                    )?;
                    let decoded = match Self::decode_rows_of_values(
                        &meta.ids,
                        &meta.types,
                        types,
                        &codebooks,
                        id,
                        block.version(),
                        block.as_ref(),
                        None,
                        None,
                        None,
                        fold_patch,
                    ) {
                        Ok(rows) => rows,
                        Err(DecodeFailure::Codebook(error)) => return Err(error),
                        Err(DecodeFailure::Undecodable) => {
                            return Err(Error::Invalid(format!(
                                "table '{table}': block {segment_id}.{block_index} could not be decoded"
                            )))
                        }
                    };
                    decoded
                }
                Err(error) if version_file.exists() => {
                    return Err(Error::Storage(format!(
                        "table '{table}': block {segment_id}.{block_index} exists but cannot be opened: {error}"
                    )));
                }
                Err(_) => Vec::new(),
            }
        };
        let mut out: Vec<(usize, RowCells<'a>)> = Vec::with_capacity(held.len().max(journal.len()));
        // The block wins for the ids it already holds (a re-mirror must not copy
        // a journal back over cells the block has), so its rows go in first and
        // the window skips them.
        let from_block: std::collections::HashSet<usize> =
            held.iter().map(|(seq, _)| *seq).collect();
        for (seq, cells) in held {
            // Retain the block's SQL NULL and VARCHAR values as separate
            // variants until the column encoder writes the validity bitmap.
            out.push((seq, RowCells::Owned(cells)));
        }
        // Everything else in the window: the rows this write is publishing.
        out.extend(
            journal
                .into_iter()
                .filter(|(seq, _)| !from_block.contains(seq))
                .map(|(seq, cells)| match typed.get(&seq) {
                    Some(typed) => (
                        seq,
                        RowCells::BorrowedTyped {
                            values: cells,
                            typed: typed.as_slice(),
                        },
                    ),
                    None => (seq, RowCells::Borrowed(cells)),
                }),
        );
        out.sort_unstable_by_key(|(seq, _)| *seq);
        Ok(out)
    }

    /// Writes `table`'s rows into `{data_dir}/data/db_{db}/tbl_{id}/seg_0/…`
    /// in the C++ block layout, returning the number of rows written.
    ///
    /// Rows are chunked `DEFAULT_BLOCK_CAPACITY` (8192) per block, as C++ does.
    /// Async because its one production caller - a snapshot - runs on a
    /// runtime worker, and the block write takes the table's bottom gate.
    /// Synchronous callers (unit tests) use `block_on`.
    pub async fn write_blocks(&self, table: &str) -> Result<usize> {
        self.write_blocks_bounded_async(table, self.checkpoint_ts())
            .await
    }

    /// [`Self::write_blocks_bounded`] for an async caller: it awaits the
    /// table's bottom gate instead of blocking on it.
    pub async fn write_blocks_bounded_async(&self, table: &str, bound_ts: u64) -> Result<usize> {
        let turn = self.bottom_gate(table).lock_owned().await;
        let table = table.to_owned();
        self.flush_leaf(move |engine| {
            let _turn = turn;
            engine.write_blocks_bounded_locked(&table, bound_ts)
        })
        .await
    }

    /// [`Self::write_blocks`] with the checkpoint's upper bound spelled out.
    ///
    /// The reference's checkpoint writes the rows of the transactions that had
    /// finished at its `begin_ts` (`NewTxn::Checkpoint` -> `GetRowCnt1` ->
    /// `BlockVersion::GetRowCount(begin_ts)`), so a row id handed out by a
    /// transaction still in flight stays out of the files.
    pub fn write_blocks_bounded(&self, table: &str, bound_ts: u64) -> Result<usize> {
        // The reference's checkpoint flushes only the blocks whose data changed
        // since the last one (NewTxn::CheckpointTable writes a block when
        // block_lock->checkpoint_ts_ < min(checkpoint_ts, max_ts)), and a commit
        // writes only the blocks it appended to. So a bounded write is partial
        // too: the touched set is the blocks holding rows or deletes it carries.
        self.write_blocks_mode(table, &[], false, bound_ts)
    }

    /// [`Self::write_blocks_bounded`] for a caller that **already holds** the
    /// table's bottom gate (a checkpoint's per-table step).
    ///
    /// **The caller must hold that gate for as long as this runs.** It is what
    /// makes `bound_ts` complete: a commit that names its own ts as the bound
    /// (compaction, an import tail) is only safe because no later append can
    /// reach the buffer while the gate is held - see
    /// `docs/ALTER_CHECKPOINT_RACE.md` §5.13. Shortening the guard's scope to
    /// before the write turns `bound_ts` into a real hole.
    pub(crate) fn write_blocks_bounded_locked(&self, table: &str, bound_ts: u64) -> Result<usize> {
        self.write_blocks_mode(table, &[], false, bound_ts)
    }

    /// [`Self::write_blocks_bounded_locked`] as a **pure async** call: it awaits
    /// the table's bottom gate, then runs the write itself on the blocking pool.
    ///
    /// This is the shape a caller needs when the chain above it must not block -
    /// the reclaim fan-out dumps many tables concurrently, and a synchronous
    /// encode-and-write on a fan-out task would occupy a runtime worker for the
    /// whole of each block write.
    ///
    /// The gate is taken **here** (not by the caller) and held across the pool
    /// job, which is what keeps `bound_ts` complete: no later append can reach
    /// the buffer while the write runs.
    pub(crate) async fn write_blocks_bounded_locked_async(
        self: &std::sync::Arc<Self>,
        table: &str,
        bound_ts: u64,
    ) -> Result<usize> {
        let turn = self.bottom_gate(table).lock_owned().await;
        let engine = std::sync::Arc::clone(self);
        let table = table.to_string();
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                let _turn = turn;
                engine.write_blocks_mode(&table, &[], false, bound_ts)
            })
            .await
    }

    /// Writes only the blocks this commit's rows and deletes land in.
    ///
    /// That is the reference's `AppendInBlock` / `DeleteInBlock`: a `COPY` of a
    /// few rows into a growing segment touches one block, not the table.
    /// Writes the blocks this commit's rows landed in.
    ///
    /// **The caller already holds the table's bottom gate** - both commit
    /// bottoms (`commit_import_chunk`, the binary import's tail) take it before
    /// calling - so this must not take it again: the gate is a
    /// `tokio::sync::Mutex` and re-entering it self-locks. (The `HeldBottom`
    /// marker cannot be trusted here: one of these callers runs inside a
    /// `before_wal` callback that may execute on a different thread than the
    /// one that set it.)
    #[cfg(test)]
    pub(crate) fn write_blocks_commit(&self, table: &str, ts: u64) -> Result<usize> {
        self.write_blocks_mode(table, &[], false, ts)
    }

    /// Completes only the blocks named by the Import frame. In-flight
    /// appends and timestamps for other segments cannot clip these extents.
    pub(crate) fn publish_import_blocks(
        &self,
        table: &str,
        extents: &[(u32, usize)],
        ts: u64,
    ) -> Result<()> {
        let meta = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let db = self.database_id_of(table);
        let root = self.blocks_root();
        let table_key = self.table_key(table);
        let db_id = db.to_string();
        let table_id = meta.id.to_string();
        let store = self.storage.catalog.store();
        let mut segments = Vec::with_capacity(extents.len());
        for &(segment, rows) in extents {
            if rows == 0 {
                return Err(Error::Storage(format!(
                    "COPY reserved an empty segment {segment}"
                )));
            }
            let mut blocks = Vec::new();
            let mut segment_filter = crate::fast_rough_filter::Filters::new(&meta.types);
            for start in (0..rows).step_by(DEFAULT_BLOCK_CAPACITY) {
                let block = (start / DEFAULT_BLOCK_CAPACITY) as u16;
                let expected = (rows - start).min(DEFAULT_BLOCK_CAPACITY);
                let staged_filter = {
                    let tables = self.tables.lock().unwrap();
                    tables
                        .get(&table_key)
                        .and_then(|entry| entry.staged_import_blocks.get(&(segment, block)))
                        .filter(|staged| staged.rows == expected)
                        .map(|staged| staged.filter.clone())
                }
                .ok_or_else(|| {
                    Error::Storage(format!(
                        "COPY block {segment}/{block} was not staged completely"
                    ))
                })?;
                let dir = root.join(storage::format::block_dir(db, meta.id, segment, block));
                for (&id, ty) in meta.ids.iter().zip(&meta.types) {
                    let path = dir.join(storage::format::column_file(id));
                    std::fs::metadata(&path).map_err(|e| Error::io(&path, e))?;
                    if column_type_of(ty).is_some_and(is_var_buffer_type) {
                        let path = dir.join(storage::format::column_outline_file(id));
                        std::fs::metadata(&path).map_err(|e| Error::io(&path, e))?;
                    }
                }
                let version =
                    BlockVersionFile::new(&[(ts, expected as u32)], DEFAULT_BLOCK_CAPACITY);
                let path = dir.join(storage::format::VERSION_FILE);
                storage::format::write_synced_direct(&path, &version.encode())
                    .map_err(|e| Error::io(&path, e))?;
                self.block_written(BlockId {
                    db_id: db,
                    table_id: meta.id,
                    segment_id: segment,
                    block_id: block,
                });
                let tag = storage::catalog_format::catalog_block_tag_key(
                    &db_id,
                    &table_id,
                    segment,
                    block,
                    "fast_rough_filter",
                );
                store.put(tag.as_bytes(), &staged_filter.encode(ts.saturating_sub(1)))?;
                segment_filter.merge(&staged_filter);
                blocks.push(BlockRecord {
                    block_id: block,
                    commit_ts: ts,
                });
            }
            let tag = storage::catalog_format::catalog_segment_tag_key(
                &db_id,
                &table_id,
                segment,
                "fast_rough_filter",
            );
            store.put(tag.as_bytes(), &segment_filter.encode(ts.saturating_sub(1)))?;
            segments.push(SegmentRecord {
                segment_id: segment,
                create_ts: ts,
                first_delete_ts: UNCOMMIT_TS,
                blocks,
            });
        }
        crate::wal_bridge::publish_segments_merged(
            &self.storage.catalog,
            &SegmentSet {
                db_id,
                table_id,
                segments,
            },
        )?;
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&table_key) {
            entry.block_rows = None;
            entry.block_index = None;
        }
        Ok(())
    }

    /// Moves the blocks an import staged into the data directory.
    ///
    /// The reference's `NewTxn::Import` renames `TempDir/import<txn>/db_/…` onto
    /// `DataDir/…`, which is the step that makes the rows readable; the block
    /// files themselves were written while the transaction was still open.
    pub(crate) fn adopt_import_staging(&self, root: &std::path::Path) -> std::io::Result<usize> {
        if !root.exists() {
            return Ok(0);
        }
        let data = self.blocks_root();
        let mut moved = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                // The leaf is a `blk_` directory: its parent chain is the
                // `db_/tbl_/seg_` path the data dir must end up with.
                if name.starts_with("blk_") {
                    let rel = path.strip_prefix(root).expect("walk starts at root");
                    let target = data.join(rel);
                    if let Some(parent) = target.parent() {
                        storage::format::create_dir_all_synced(parent)?;
                    }
                    if target.exists() {
                        std::fs::remove_dir_all(&target)?;
                    }
                    std::fs::rename(&path, &target)?;
                    storage::format::sync_parent(&target)?;
                    moved += 1;
                } else if path.is_dir() {
                    stack.push(path);
                }
            }
        }
        Ok(moved)
    }

    /// Writes one **complete** block of an in-flight import into `root`.
    ///
    /// The column files are exactly what the commit's own write would produce
    /// for the same rows, so adopting them is a rename and nothing re-encodes.
    /// The `version` file is **not** written here: its `create` records need the
    /// commit's ts, which does not exist while the statement is still reading,
    /// and the commit writes it once for every block of the segment.
    ///
    /// Nothing is published: no `catalog|blk|…` record and no fast rough
    /// filter, so a staged block is invisible to a reader until the commit
    /// adopts the directory and publishes the segment.
    pub(crate) async fn write_import_block(
        &self,
        table: &str,
        root: &std::path::Path,
        segment_id: u32,
        block_id: u16,
        rows: Vec<(usize, RowCells<'static>)>,
    ) -> Result<()> {
        // Encoding a block (including training a PQ/IVFPQ codebook on the
        // column's first block) is CPU and file I/O, so the whole write runs on
        // the blocking pool rather than on the COPY/import worker.
        let engine = self.clone_owned();
        let table = table.to_string();
        let root = root.to_path_buf();
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                engine.write_import_block_sync(&table, &root, segment_id, block_id, &rows)
            })
            .await
    }

    fn write_import_block_sync(
        &self,
        table: &str,
        root: &std::path::Path,
        segment_id: u32,
        block_id: u16,
        rows: &[(usize, RowCells<'static>)],
    ) -> Result<()> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| {
                column_type_of(t).ok_or_else(|| {
                    Error::Invalid(format!(
                        "column type '{t}' is not supported by the C++ block writer"
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let layouts: Vec<ColumnLayout> = meta
            .types
            .iter()
            .zip(&types)
            .map(|(t, ct)| {
                layout_of(t, *ct)
                    .ok_or_else(|| Error::Invalid(format!("no .col layout for column type '{t}'")))
            })
            .collect::<Result<_>>()?;
        // An import block's bitmap covers exactly its rows, as the reference's
        // imported `DataBlock` does (`ColumnBody::build_with`'s import rule).
        let db_id = self.database_id_of(&table);
        let columns = self.encode_block_columns_rows(
            db_id,
            meta.id,
            &meta.types,
            &meta.ids,
            &types,
            &layouts,
            rows,
            Some(rows.len()),
        )?;
        let id = BlockId {
            db_id,
            table_id: meta.id,
            segment_id,
            block_id,
        };
        let dir = root.join(storage::definition::format::block_dir(
            id.db_id,
            id.table_id,
            id.segment_id,
            id.block_id,
        ));
        let outlines: Vec<_> = types
            .iter()
            .zip(meta.ids.iter())
            .filter(|(ty, _)| is_var_buffer_type(**ty))
            .map(|(_, id)| storage::format::column_outline_file(*id))
            .collect();
        storage::format::create_dir_all_synced(&dir).map_err(|e| Error::io(&dir, e))?;
        for col in &columns {
            storage::format::write_block_column_synced(root, id, col, false)
                .map_err(|e| Error::io(&dir, e))?;
        }
        // Variable-length columns always have an outline, including when
        // all values are inline and the outline is empty.
        for name in outlines {
            let path = dir.join(name);
            if !path.exists() {
                storage::format::write_synced(&path, b"").map_err(|e| Error::io(&path, e))?;
            }
        }
        Ok(())
    }

    /// One block's fast rough filter, read out of the block and never written
    /// back.
    ///
    /// A segment sealed by a write owes every one of its blocks a
    /// `blk|…|fast_rough_filter`, but a block the write did not touch has no
    /// reason to be re-encoded for it: the filter is a fold over the block's
    /// values, so reading them is enough. This is the port of the reference's
    /// `BuildFastRoughFilterTask::ExecuteOnNewSealedSegment`, which walks the
    /// segment's blocks through `NewCatalog::GetColumnVector(..., kReadOnly, …)`
    /// and writes only the filter records.
    ///
    /// `None` when the block cannot be mapped or decoded; the caller then leaves
    /// that block without a record, which the prefilter reads as "cannot prune"
    /// - the same answer a filter that was never built gives.
    fn block_filters_read_only(
        &self,
        table: &str,
        meta: &catalog::TableMeta,
        types: &[i32],
        id: BlockId,
    ) -> Result<Option<crate::fast_rough_filter::Filters>> {
        let root = self.blocks_root();
        let read_ts = crate::read_ts();
        let patch_handle = self.patch_handle(table);
        let patch_guard = patch_handle.read().unwrap();
        let patch = (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, read_ts));
        let Ok(block) = self.block_map(table, &root, id) else {
            return Ok(None);
        };
        let codebooks =
            self.resolve_column_codebooks(id.db_id, id.table_id, &meta.ids, &meta.types)?;
        let rows = match Self::decode_rows_of_values(
            &meta.ids,
            &meta.types,
            types,
            &codebooks,
            id,
            block.version(),
            block.as_ref(),
            None,
            None,
            None,
            patch,
        ) {
            Ok(rows) => rows,
            Err(DecodeFailure::Undecodable) => return Ok(None),
            Err(DecodeFailure::Codebook(error)) => return Err(error),
        };
        let mut filters = crate::fast_rough_filter::Filters::new(&meta.types);
        for (_, cells) in &rows {
            filters.add_row(cells);
        }
        Ok(Some(filters))
    }

    /// `full` rewrites every block; otherwise only the blocks this commit
    /// touched - the ones `extra`'s row ids land in and the ones that hold a
    /// slot the table's delete log marks (`AppendInBlock` / `DeleteInBlock`,
    /// `new_txn_data_impl.cpp:923` / `:1919`).
    /// The visibility bound of this write: only rows and deletes stamped at or
    /// before it are written.
    ///
    /// A **checkpoint** passes `self.checkpoint_ts()` (`current_ts()`), the
    /// newest commit that has finished - the rows of a transaction still in
    /// flight must stay out of the files.
    ///
    /// A **non-checkpoint** caller (a commit writing its own blocks:
    /// `write_blocks_commit`, `compact`) passes its own
    /// commit ts. When the value handed here happens to equal the caller's own
    /// commit ts, that is exactly the signal that this is not a checkpoint
    /// transaction: there are no foreign rows to bound out, only the caller's
    /// own, because it holds the table's `bottom_gate` across the write (see
    /// `docs/ALTER_CHECKPOINT_RACE.md` §5.13). `u64::MAX` is the explicit
    /// "no bound" spelling of the same case.
    pub(crate) fn write_blocks_mode(
        &self,
        table: &str,
        caller_rows: &[(usize, Vec<Value>)],
        full: bool,
        bound_ts: u64,
    ) -> Result<usize> {
        // The block writer runs under the **table's bottom gate**: the reference
        // writes a block's rows inside the table's bottom half (`AppendInBlock`),
        // so a checkpoint and an append of one table never write at the same
        // time while different tables proceed in parallel.
        //
        // A caller that is already the table's bottom must not re-enter the
        // gate. That is decided **by the caller**, not by `HeldBottom`: the
        // thread-local marker only describes the thread that entered it, and a
        // checkpoint's write now runs on a blocking-pool thread, where the
        // marker is absent - asking it there would take the gate a second time
        // and self-lock. `write_blocks_bounded` is the checkpoint entry: it
        // takes the gate. `write_blocks_flat` is for a caller that already
        // holds it (`flush_table`, the commit bottoms).
        // **No lock is taken here**: every caller already holds the table's
        // bottom gate. `write_blocks_mode` runs on a blocking thread (a
        // checkpoint leaf, a commit's bottom half, a snapshot's file copy), so
        // it must never touch a `tokio::sync::Mutex` - taking the gate is the
        // caller's job, and the async entry
        // (`write_blocks_bounded_async`) awaits it.
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        // The schema **as of the bound** (`NewTxn::Checkpoint` reads
        // `GetColumnDefs` at its begin ts), with each column's type, layout and
        // default taken from the record that was live then - **not** from
        // `meta`.
        //
        // `meta` is the *current* table. A column dropped since the bound is
        // gone from it, so `meta.at_ids(snapshot_ids)` would silently skip that
        // id (`TableMeta::at_ids` continues on an id it cannot find) and encode
        // the row one cell short; a column added since the bound would bring
        // its type and default along. Both are the same defect seen from
        // opposite sides, and `schema_at` is the one place that resolves the
        // whole column - id, order, type, default - on one timestamp.
        //
        // `bound_ts == u64::MAX` means "no bound" (a commit writing its own
        // blocks, see `write_blocks_commit`): the live table is the answer.
        let encode_meta = if bound_ts == u64::MAX {
            meta.clone()
        } else {
            self.storage
                .catalog
                .schema_at(&table, bound_ts)?
                .unwrap_or_else(|| meta.clone())
        };
        let repair_live_columns =
            meta.ids != encode_meta.ids && meta.ids.iter().any(|id| !encode_meta.ids.contains(id));
        let types: Vec<i32> = encode_meta
            .types
            .iter()
            .map(|t| {
                column_type_of(t).ok_or_else(|| {
                    Error::Invalid(format!(
                        "column type '{t}' is not supported by the C++ block writer"
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let layouts: Vec<ColumnLayout> = encode_meta
            .types
            .iter()
            .zip(&types)
            .map(|(t, ct)| {
                layout_of(t, *ct)
                    .ok_or_else(|| Error::Invalid(format!("no .col layout for column type '{t}'")))
            })
            .collect::<Result<_>>()?;

        // Every row the table ever wrote, *including* the deleted ones: the
        // reference's block is append-only, so a deleted row's cells stay in
        // the block and only the `version` file's `deleted_` array hides it
        // (`BlockVersion::Delete`). An UPDATE is a delete plus an append, so
        // its rewritten row sits at the end with a fresh id.
        //
        // The rows come one **block** at a time (`mirror_block_rows`), the way
        // the reference streams them through its buffer manager, so the
        // mirror's memory is a block and not a table. Rows the previous mirror
        // already covers keep their *block* values: the mirror is the
        // authoritative copy for them (a table can be re-mirrored on every
        // commit, and the row journal is allowed to be a lossy cache of the
        // same rows - `try_rows` prefers the blocks for exactly that
        // reason). New rows come from the journal.
        let mut block_rows: Vec<usize> = Vec::new();
        // `BlockVersion::Append` boundaries: one `create` per append, sized by
        // how many of that append's rows land in the block. Each carries the
        // append transaction's commit ts, like the reference
        // (`BlockVersion::Append(commit_ts, …)`, `new_txn_data_impl.cpp:957`).

        // Deleted row id -> the commit ts of the transaction that deleted it,
        // so the version file marks the block slot that holds it
        // (`BlockVersion::Delete`). A delete that commits after the checkpoint's
        // bound is not part of this write: the row is still visible at that ts
        // (`BlockVersion::save_to_file` drops the same entries).
        let delete_ts = self.delete_ts(&table);
        let deleted_at: std::collections::HashMap<usize, u64> = self
            .deleted_ids(&table)
            .iter()
            .enumerate()
            .map(|(k, id)| {
                let ts = delete_ts.get(k).copied().unwrap_or(0);
                (*id as usize, if ts == 0 { DELETED_MIRROR_TS } else { ts })
            })
            .filter(|(_, ts)| bound_ts == u64::MAX || *ts <= bound_ts)
            .collect();
        let db_id = self.database_id_of(&table);
        let root = self.blocks_root();
        let tkey = self.table_key(&table);
        // In-place update cells may be folded into the files this write
        // rewrites, but only up to the oldest timestamp any live reader may
        // still use (`patch_fold_ts`): a reader whose `read_ts` is below a
        // cell's commit ts must keep seeing the block's pre-update cell.
        let patch_handle = self.patch_handle(&table);
        let fold_ts = self.patch_fold_ts(bound_ts);
        let fold_candidates: std::collections::HashSet<u64> = {
            let journal = patch_handle.read().unwrap();
            let mut rows = std::collections::HashSet::new();
            if !journal.is_empty() {
                journal.for_each_folded(fold_ts, |row, _| {
                    rows.insert(row);
                });
            }
            rows
        };
        // Until this rewrite lands, every journal cell at or below the bound
        // may still be represented only in the WAL. Persist that replay floor
        // before touching block files so a crash mid-rewrite re-applies those
        // patch frames; the final marker below narrows it to the cells that
        // actually stayed unfolded (and removes it when none did).
        let pre_patch_floor = {
            let journal = patch_handle.read().unwrap();
            journal
                .min_ts_at_or_below(bound_ts)
                .map(|ts| ts.saturating_sub(1))
        };
        if pre_patch_floor.is_some() {
            self.write_table_patch_floor(&table, pre_patch_floor)?;
        }
        // Everything the commits since the last checkpoint appended is in the
        // table's append buffer; this write is the checkpoint, so it takes them
        // all. `caller_rows` carries the rows of a rewrite (a column change,
        // a replay, a compaction) that no commit buffered.
        let layout_total: u64 = self
            .segment_row_counts(&table)
            .iter()
            .map(|(_, rows)| *rows)
            .sum();
        // Nothing moved since the files were written: they are already the
        // newest copy, and re-encoding them would size the NULL bitmap from the
        // final row set instead of the append window the file was written with.
        let dirty = {
            let tables = self.tables.lock().unwrap();
            tables.get(&tkey).map(|e| e.mirror_dirty).unwrap_or(false)
        };
        if !dirty
            && self
                .block_index_for(&table)
                .map(|index| !index.lock().unwrap().is_empty())
                .unwrap_or(false)
        {
            return Ok(layout_total as usize);
        }
        // The write counter as it stands before any row is read: a commit that
        // lands while the mirror is being written bumps it, and the flag is only
        // cleared when nothing did (otherwise the new rows would look covered).
        //
        // `mirrored` is how many rows the files held after the last write. A
        // commit can only be *incremental* when that is known (a directory
        // opened afresh has no count until the first rewrite) and the table's
        // row set is the previous one plus this batch - otherwise another
        // transaction reserved ids that are not on disk yet, and the read side
        // has to keep merging the journal.
        let (epoch, prev_rows) = {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            entry.block_index = None;
            let prev = entry.block_rows.clone();
            entry.block_rows = None;
            (entry.mirror_epoch, prev)
        };
        // A whole-table write (a checkpoint, a restore, a column rewrite) rebuilds
        // every block. A commit only rewrites the blocks its rows and deletes
        // land in - the reference's AppendInBlock / DeleteInBlock.
        let partial = !full;
        // The mirror's file writes are serialised; the table lock is **not**
        // held across them (a commit takes the bottom gate before this, and the
        // checkpoint takes the table lock on its own, so holding both here in
        // the other order deadlocks the two threads).
        // Per table: everything this rewrite touches is that table's
        // directories and records, so another table proceeds alongside. The
        // registry lock is released before this one is taken.
        let mirror_lock = crate::blocks::misc::mirror_write_lock(&tkey);
        let _serialised = mirror_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Taken under the lock: a checkpoint that queued behind this one must
        // not see a stale snapshot of the append buffer, or its own rows would
        // be dropped from the files by the write that lands last.
        // Rows, not the columnar buffer: this write is positional (it encodes
        // against `encode_meta`), so it needs one row per id. The buffer is
        // columnar on disk-facing paths only (see `PendingRows`).
        // Read positionally against `encode_meta`, which is the schema this
        // write encodes: a cell the buffer holds for a column this bound does
        // not have is dropped here, and a column the bound has but the buffer
        // does not yields `null` (the row predates it).
        //
        // Cloned, not moved: the buffer outlives the write. `pending_rows` is
        // also what a reader sees before the block files land, so clearing it
        // here would hide the batch's rows from the scan path. The copy is per
        // write, and a write covers this checkpoint's window; the import path
        // bounds the buffer separately (`seal_pending_over_budget`).
        let encode_defaults: Vec<Value> = encode_meta
            .defaults
            .iter()
            .map(|d| {
                d.as_deref()
                    .map(|text| Value::from_literal(&default_literal(text)))
                    .unwrap_or(Value::Null)
            })
            .collect();
        // The buffered rows' embedding cells the append buffer still holds as
        // `f32`s, by row id, positioned against `encode_meta.ids` - the
        // layout `encode_block_columns_rows` walks.
        let mut typed_by_row: std::collections::HashMap<usize, Vec<(usize, Vec<f32>)>> =
            Default::default();
        let buffered: Vec<(usize, Vec<Value>)> = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&tkey) {
                Some(e) => (0..e.pending_rows.len())
                    .filter_map(|k| {
                        let (row, typed) =
                            e.pending_rows
                                .row_typed(k, &encode_meta.ids, &encode_defaults)?;
                        let seq = e.pending_rows.row_id(k);
                        if !typed.is_empty() {
                            typed_by_row.insert(seq, typed);
                        }
                        Some((seq, row))
                    })
                    .collect(),
                None => Vec::new(),
            }
        };
        let mut merged: Vec<(usize, Vec<Value>)> = caller_rows.to_vec();
        if !buffered.is_empty() {
            let have: std::collections::HashSet<usize> =
                merged.iter().map(|(seq, _)| *seq).collect();
            merged.extend(buffered.into_iter().filter(|(seq, _)| !have.contains(seq)));
        }
        if !typed_by_row.is_empty() {
            let have: std::collections::HashSet<usize> =
                caller_rows.iter().map(|(seq, _)| *seq).collect();
            typed_by_row.retain(|seq, _| !have.contains(seq));
        }
        let extra_ordered = is_id_ordered(&merged);
        let extra: &[(usize, Vec<Value>)] = &merged;
        let mut written = 0usize;
        // A row id carries its segment in the high 32 bits (`segment_id << 32 |
        // in-segment offset`). The reference writes one `seg_{id}/` directory
        // per segment, with the block ids restarting at 0, and a segment's
        // blocks tile `[0, rows)` - so the allocator's per-segment counts are
        // enough to know every block's id window without reading the table.
        let mut segments: Vec<SegmentRecord> = Vec::new();
        let mut global_pos = 0usize;
        // The append log and the segment map move under other commits: read
        // them under the write lock, or a checkpoint that queued behind another
        // one records `create` boundaries that stop short of the rows it wrote.
        let totals = self.append_totals(&table);
        let append_ts = self.append_ts(&table);
        let mut counts = self.segment_row_counts(&table);
        // A `create` in a block's `version` may only name a ts whose append the
        // block **holds in full**; that extent is per block, from the rows it
        // actually encodes (see [`Self::block_version_batches`]). The window
        // this write aimed at is deliberately not used: it is wider by exactly
        // the commits that landed mid-checkpoint, and naming their ts is what
        // made a restart skip their rows.
        // The reference decides per block, by ts: a block is flushed when
        // `record_ts < min(bound_ts, block_max_ts)` where `record_ts` is
        // the ts at which the block was last written and `block_max_ts` the
        // newest change it holds (NewTxn::CheckpointTable).
        let touched: std::collections::HashSet<(u32, u16)> = if partial {
            let mut newest: std::collections::HashMap<(u32, u16), u64> = Default::default();
            for (seq, _) in &merged {
                let key = block_of(*seq);
                // `append_ts_of` takes the full row id and does the
                // segment-to-ordinal conversion itself: the append log is
                // table-wide, the id's low half is segment-local.
                let ts =
                    append_ts_of(*seq as u64, &counts, &totals, &append_ts).unwrap_or(u64::MAX);
                let slot = newest.entry(key).or_insert(ts);
                *slot = (*slot).max(ts);
            }
            for id in deleted_at.keys() {
                let key = block_of(*id);
                let ts = deleted_at[id];
                let slot = newest.entry(key).or_insert(ts);
                *slot = (*slot).max(ts);
            }
            // A block holding an in-place update at or below the fold
            // watermark is rewritten like a deleted block: the rewrite folds
            // the cell into the file, so the rewrite itself is the event the
            // block's recorded timestamp has to reflect.
            for row in &fold_candidates {
                let key = block_of(*row as usize);
                let ts = fold_ts;
                let slot = newest.entry(key).or_insert(ts);
                *slot = (*slot).max(ts);
            }
            let mut set = std::collections::HashSet::new();
            for (key, ts) in newest {
                let record = self
                    .storage
                    .catalog
                    .store()
                    .get(
                        storage::catalog_format::catalog_block_key(
                            &db_id.to_string(),
                            &meta.id.to_string(),
                            key.0,
                            key.1,
                        )
                        .as_bytes(),
                    )?
                    .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
                    // No record means the block was never written: it has to be.
                    .unwrap_or(0);
                if record < bound_ts.min(ts) {
                    set.insert(key);
                }
            }
            set
        } else {
            std::collections::HashSet::new()
        };
        if counts.is_empty() && !merged.is_empty() {
            // The allocator's per-segment map is per-process; a table the
            // catalog just re-registered (a DDL, a rename) has none. The rows
            // the commit buffered still say how far each segment goes.
            let mut by_segment: std::collections::BTreeMap<u32, u64> = Default::default();
            for (seq, _) in &merged {
                let segment = (*seq >> 32) as u32;
                let offset = (*seq as u64 & 0xffff_ffff) + 1;
                by_segment
                    .entry(segment)
                    .and_modify(|e| *e = (*e).max(offset))
                    .or_insert(offset);
            }
            counts = by_segment.into_iter().collect();
        }
        counts.sort_unstable();
        // Every segment the table holds **before** the clip below. A commit that
        // landed after this write's bound has no block in it yet, and its
        // directory must survive the sweep that drops segments the rewrite did
        // not produce - otherwise a checkpoint that started before an import
        // committed deleted the block the import had just written, and the
        // segment was left with rows and no file.
        let mut known_segments: Vec<u32> = counts.iter().map(|(segment, _)| *segment).collect();
        known_segments.extend_from_slice(self.deferred_import_segments(db_id, meta.id));
        // `NewTxn::Checkpoint` writes the rows of the transactions that had
        // finished by `bound_ts`: a block holds the rows whose append was
        // stamped at or before it (`GetRowCnt1` -> `GetRowCount(begin_ts)`).
        // The allocator's per-segment count also covers ids handed out to a
        // transaction that has not committed yet, and those rows are in no
        // block, so the extent is clipped here. Because ids are allocated in
        // commit-ts order, the committed records are a prefix of the row ids.
        if bound_ts != u64::MAX {
            let committed = self.committed_rows(&table, bound_ts);
            let mut seen = 0usize;
            let mut clipped: Vec<(u32, u64)> = Vec::with_capacity(counts.len());
            for (segment_id, rows) in counts {
                let take = committed.saturating_sub(seen).min(rows as usize);
                seen += rows as usize;
                if take > 0 {
                    clipped.push((segment_id, take as u64));
                }
            }
            counts = clipped;
        }
        for (segment_id, seg_rows_total) in counts {
            let seg_start = global_pos;
            global_pos += seg_rows_total as usize;
            let mut blocks: Vec<BlockRecord> = Vec::new();
            // The ts the segment was created with: the commit ts of the append
            // that opened it (`TableMeta::AddSegmentWithID(commit_ts, …)`).
            let mut seg_create_ts = CPP_MIRROR_TS;
            // The reference's prefilter (`BuildFastRoughFilterTask`): one per
            // block and one per segment, built when the segment is **sealed**.
            // An import seals every segment it commits
            // (`PrepareCommitImport` -> `ExecuteOnNewSealedSegment`), an
            // `INSERT` only seals one that reaches `DEFAULT_SEGMENT_CAPACITY`
            // (`CommitBottomAppend`), and an unsealed segment has no filter at
            // all. A whole-table rewrite can leave fewer blocks than the
            // previous one, so it starts clean; a commit only rebuilds the tags
            // of the block it wrote.
            let block_count = (seg_rows_total as usize).div_ceil(DEFAULT_BLOCK_CAPACITY);
            let sealed = self
                .imported_extent(&table, segment_id, seg_rows_total)
                .is_some()
                || seg_rows_total as usize == Self::SEGMENT_ROW_CAPACITY;
            // A segment that is sealed by *this* write needs the prefilter of
            // every one of its blocks (`ExecuteOnNewSealedSegment` walks the
            // whole segment), and a segment sealed by an import may have had its
            // first blocks mirrored by an earlier checkpoint - so this write
            // owes those blocks a `blk|…|fast_rough_filter` record the reference
            // has.
            //
            // What it does **not** owe them is a re-encode. The reference reads
            // each block back (`NewCatalog::GetColumnVector(..., kReadOnly, …)`
            // in `BuildFastRoughFilterTask::ExecuteOnNewSealedSegment`) and never
            // writes a column file a second time. Forcing the incremental path
            // off here made a sealing write rewrite every block of the segment -
            // for an `INSERT` that fills a segment, 838 rows of blocks re-encoded
            // to add one row, and a full second pass over the segment's bytes.
            //
            // So the incremental path stays on, and the filter half is what the
            // seal adds: the block arm below folds an untouched block's bounds
            // into the segment's, reading them from the block instead of
            // re-encoding it.
            let last_block = block_count.saturating_sub(1) as u16;
            let already_recorded = self
                .storage
                .catalog
                .store()
                .get(
                    format!("seg|{}|{}|{}|fast_rough_filter", db_id, meta.id, segment_id)
                        .as_bytes(),
                )?
                .is_some();
            let seals_now = sealed && !already_recorded;
            // The whole-segment rewrite retires here. A segment sealed **now**
            // still keeps the incremental path: the seal is a filter record, not
            // a rewrite. The remaining term is the one case that genuinely needs
            // the whole segment re-encoded - a segment that is *already* sealed
            // and whose last block this write touches: the reference's
            // `CommitBottomAppend` rebuilds the segment filter from every block
            // when its tail moves, and the block arm alone would leave the
            // segment-level min/max stale.
            let seg_partial =
                partial && !(sealed && !seals_now && touched.contains(&(segment_id, last_block)));
            // The segment's block records are **not** swept here. Deleting them
            // before the rewrite republishes them leaves a window in which the
            // table has a segment and no blocks, and a concurrent query reads
            // that as `no blocks for table` - a committed table answering an
            // error. `Catalog::publish_segments` puts the new records first and
            // removes what this write did not produce afterwards.
            let mut seg_filters = crate::fast_rough_filter::Filters::new(&encode_meta.types);
            // Drain the segment block by block so each block's values are freed
            // once it is encoded: holding the whole table's decoded rows while
            // the texts are rendered doubled the transient on a long import.
            for block_index in 0..block_count {
                if seg_partial && !touched.contains(&(segment_id, block_index as u16)) {
                    // Untouched: its files and its `version` already say
                    // everything this commit would write, so only its catalog
                    // record is republished, with the ts it already carries.
                    let ts = self
                        .storage
                        .catalog
                        .store()
                        .get(
                            storage::catalog_format::catalog_block_key(
                                &db_id.to_string(),
                                &meta.id.to_string(),
                                segment_id,
                                block_index as u16,
                            )
                            .as_bytes(),
                        )?
                        .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
                        .unwrap_or(CPP_MIRROR_TS);
                    if block_index == 0 {
                        seg_create_ts = ts;
                    }
                    // A segment sealed by *this* write owes every block a
                    // `blk|…|fast_rough_filter` record, and owes the segment
                    // filter the fold over all of them. Neither needs the block
                    // re-encoded: the record is a fold over the block's values,
                    // so reading them - exactly what
                    // `ExecuteOnNewSealedSegment` does through
                    // `GetColumnVector(..., kReadOnly, …)` - produces the same
                    // bounds. A block written before an earlier seal already
                    // carries a record; that one is reused, since a block's
                    // contents never change once written.
                    if seals_now && sealed && !seg_filters.tracks_nothing() {
                        let block_id = BlockId {
                            db_id,
                            table_id: meta.id,
                            segment_id,
                            block_id: block_index as u16,
                        };
                        let key = format!(
                            "blk|{}|{}|{}|{}|fast_rough_filter",
                            db_id, meta.id, segment_id, block_index
                        );
                        let existing = self
                            .storage
                            .catalog
                            .store()
                            .get(key.as_bytes())?
                            .and_then(|record| crate::fast_rough_filter::Filters::decode(&record));
                        let filters = match existing {
                            Some(filters) => Some(filters),
                            None => {
                                let build_time = seg_create_ts.saturating_sub(1);
                                match self.block_filters_read_only(
                                    &table,
                                    &encode_meta,
                                    &types,
                                    block_id,
                                )? {
                                    Some(filters) => {
                                        let _ = self
                                            .storage
                                            .catalog
                                            .store()
                                            .put(key.as_bytes(), &filters.encode(build_time));
                                        Some(filters)
                                    }
                                    None => None,
                                }
                            }
                        };
                        // A block whose bytes cannot be read keeps no record; the
                        // prefilter then answers "cannot prune" for it, which is
                        // the same answer a missing record already gives. It must
                        // still be published as a block, so this does not `continue`.
                        if let Some(filters) = filters {
                            seg_filters.merge(&filters);
                        }
                    }
                    blocks.push(BlockRecord {
                        block_id: block_index as u16,
                        commit_ts: ts,
                    });
                    continue;
                }
                // `block_start` stays in the table-wide append order the
                // version batches are recorded in; the slot a deleted row
                // occupies is inside its own segment's block.
                let start = block_index * DEFAULT_BLOCK_CAPACITY;
                let end = (start + DEFAULT_BLOCK_CAPACITY).min(seg_rows_total as usize);
                let slot_base = seg_start + start;
                let first_id = ((segment_id as usize) << 32) | start;
                // Drop the mapping of this block **before** the rows are
                // merged: a mapped view of an older (shorter) file would make
                // the merge miss the rows the file holds, and the rewrite
                // would drop them.
                self.drop_block_map(BlockId {
                    db_id,
                    table_id: meta.id,
                    segment_id,
                    block_id: block_index as u16,
                });
                let chunk = self.mirror_block_rows(
                    &table,
                    &encode_meta,
                    &types,
                    segment_id,
                    block_index as u16,
                    start as u64,
                    end as u64,
                    extra,
                    extra_ordered,
                    &typed_by_row,
                    fold_ts,
                )?;
                // A block is addressed by slot: row *n* of block *b* is id
                // `segment << 32 | b * capacity + n`. The window is the
                // committed prefix, and ids are handed out in commit-ts order
                // (`SubmitForAllocation`), so the chunk must tile it exactly;
                // anything else means the row buffer lost a row, which must not
                // be written to disk as a shifted block.
                // Every id from `first_id` on has to be the next slot: a hole
                // means the row buffer lost a row, which must not reach disk as
                // a shifted block. A short tail is a **commit in flight**, not
                // a lost row: the append record is stamped while the
                // transaction commits (`reserve_rows_at`) and the rows join the
                // buffer afterwards, in the commit's bottom half
                // (`publish_encoded_rows` -> `AppendInBlock`), so a checkpoint
                // that reads the log between the two sees a window a few rows
                // wider than the data. The block is written for the rows that
                // exist; the rest stay buffered and the next checkpoint writes
                // them (the buffer keeps every row this write did not take).
                //
                // An **empty** block over a non-empty window is still an error:
                // that is not a racing tail, it is a window built from ids
                // nothing ever wrote.
                let contiguous = chunk
                    .iter()
                    .enumerate()
                    .all(|(slot, (seq, _))| *seq == first_id + slot);
                if !contiguous || chunk.len() > end - start || chunk.is_empty() {
                    return Err(Error::Invalid(format!(
                        "table '{table}': block {segment_id}.{block_index} holds {} of the {} rows \
                         committed at ts {bound_ts} (ids {}..{}, window {first_id}..{})",
                        chunk.len(),
                        end - start,
                        chunk.first().map(|(seq, _)| *seq).unwrap_or(0),
                        chunk.last().map(|(seq, _)| *seq).unwrap_or(0),
                        first_id + (end - start)
                    )));
                }
                block_rows.extend(
                    chunk
                        .iter()
                        .map(|(seq, _)| *seq)
                        .filter(|seq| !deleted_at.contains_key(seq)),
                );
                // A block opened by `COPY` keeps the reference's import-time
                // bitmap coverage (see `ColumnBody::build_with`).
                let bitmap_bits = self.block_bitmap_bits(&table, slot_base, chunk.len());
                // No row-major `texts` copy: the encoder walks the cells column
                // by column, so a block's whole row set stays as the block
                // already decoded it. The copy was 130 MB for one 8192-row block
                // of 2048-dim vectors, held next to the decode and the packed
                // columns at the peak of every checkpoint.
                let block_columns = self.encode_block_columns_rows(
                    db_id,
                    encode_meta.id,
                    &encode_meta.types,
                    &encode_meta.ids,
                    &types,
                    &layouts,
                    &chunk,
                    bitmap_bits,
                )?;
                let batches = self.block_version_batches(
                    &totals,
                    &append_ts,
                    slot_base,
                    chunk.len(),
                    // The rows this block **holds**, not the window the write
                    // aimed at. A commit that lands while the checkpoint walks
                    // widens the window but leaves its rows in the append
                    // buffer; naming its ts here would tell a restart's WAL
                    // replay that rows it never wrote are already on disk, and
                    // the tail was lost on the next open (1648 of 1800).
                    (slot_base + chunk.len()) as u64,
                );
                let mut version = BlockVersionFile::new(&batches, DEFAULT_BLOCK_CAPACITY);
                // The slot of a deleted row is its in-segment offset inside the
                // block (`BlockVersion::Delete`); the id window is the block's.
                for (seq, _) in &chunk {
                    if let Some(ts) = deleted_at.get(seq) {
                        version.delete(((*seq as u64 & 0xffff_ffff) - start as u64) as usize, *ts);
                    }
                }
                // The block's own record carries the ts of the append that
                // opened it, which is exactly the first `create` of its version
                // file (`SegmentMeta::AddBlockWithID(commit_ts, …)`).
                let block_ts = batches.first().map(|(ts, _)| *ts).unwrap_or(CPP_MIRROR_TS);
                if block_index == 0 {
                    seg_create_ts = block_ts;
                }
                let id = BlockId {
                    db_id,
                    table_id: meta.id,
                    segment_id,
                    block_id: block_index as u16,
                };
                // Only this block's file is about to be rewritten: its mapping
                // is stale, the rest of the table's are still good.
                self.drop_block_map(id);
                let block_dir =
                    storage::definition::format::block_dir(db_id, meta.id, segment_id, id.block_id);
                // A rewrite replaces the block's contents; a file the schema no
                // longer has must not survive next to it, or the reference
                // reads a column the catalog does not know.
                //
                // **`keep` is built from `encode_meta`, not from `meta`**, and
                // this is load-bearing: the sweep below *deletes* every file
                // this list does not name, and it runs **before** the write.
                // A column the bound still had but the live table no longer
                // does (a DROP after the bound) is written by this pass and
                // must survive; naming only the live columns would delete the
                // file this write just produced, silently turning "write the
                // pre-DROP schema" into "write nothing for that column".
                let mut keep: Vec<String> = vec![
                    storage::definition::format::VERSION_FILE.to_string(),
                    super::patch::ROW_REVISIONS_FILE.to_string(),
                ];
                for (i, id) in encode_meta.ids.iter().enumerate() {
                    keep.push(storage::definition::format::column_file(*id));
                    if encode_meta
                        .types
                        .get(i)
                        .and_then(|t| column_type_of(t))
                        .is_some_and(is_var_buffer_type)
                    {
                        keep.push(storage::definition::format::column_outline_file(*id));
                    }
                }
                if let Ok(entries) = std::fs::read_dir(root.join(&block_dir)) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !keep.contains(&name) {
                            let _ = storage::chunk_store::remove_file(entry.path());
                        }
                    }
                }
                storage::definition::format::write_block_synced(
                    &root,
                    id,
                    &block_columns,
                    &version,
                    true,
                )
                .map_err(|e| Error::Io {
                    path: root.join(&block_dir),
                    source: e,
                })?;
                // The sweep used the bound schema. An ADD that finished before
                // we took the gate may have lost its files, or this may be its
                // first block. Rebuild those defaults from the live schema and
                // the newly written version before releasing buffered rows.
                if repair_live_columns {
                    self.fill_missing_columns(&table, &meta, id, chunk.len())?;
                }
                // The reference opens an outline file for every variable-length
                // column (`ColumnMeta::FilePaths` lists `col_{id}_out` for a
                // kVarBuffer type) and aborts the whole read when it is missing,
                // even though the file is empty for a column whose data is inline.
                // `types` is `encode_meta`'s, so the id must be too: pairing
                // the bound's types with the live `meta.ids` is the reverse of
                // the defect above (`meta.ids[i]` can name another column, or
                // not exist once a DROP made `meta` shorter).
                for (i, ty) in types.iter().enumerate() {
                    if is_var_buffer_type(*ty) {
                        let path = root.join(&block_dir).join(
                            storage::definition::format::column_outline_file(encode_meta.ids[i]),
                        );
                        if !path.exists() {
                            storage::definition::format::write_synced(&path, b"")
                                .map_err(|e| Error::io(&path, e))?;
                        }
                    }
                }
                // Publish the replacement prefilter before removing the folded
                // patch cells: until that record is in place a scan on a
                // patched column still sees the journal and disables pruning.
                // If the put fails, keep the patches in the journal so the old
                // record remains protected; the next checkpoint retries both.
                let mut filter_published = true;
                if sealed {
                    let mut block_filters =
                        crate::fast_rough_filter::Filters::new(&encode_meta.types);
                    for (_, cells) in &chunk {
                        match cells {
                            RowCells::Borrowed(values) => block_filters.add_row(values.as_slice()),
                            RowCells::Owned(values) => block_filters.add_row(values),
                            // The typed cells are `Value::Null` here, and a
                            // filter skips a NULL cell - an embedding column is
                            // not one it bounds either way.
                            RowCells::BorrowedTyped { values, .. } => {
                                block_filters.add_row(values.as_slice())
                            }
                            // A staged block's filter is built by the import
                            // loop while it still has the rows, so this arm is
                            // never the source of one.
                            RowCells::Slots(_) => {}
                        }
                    }
                    // `segment_meta->begin_ts()` is the creating transaction's
                    // begin ts, one below its commit ts - the same for every
                    // block of the segment.
                    let build_time = seg_create_ts.saturating_sub(1);
                    if let Err(e) = self.storage.catalog.store().put(
                        format!(
                            "blk|{}|{}|{}|{}|fast_rough_filter",
                            db_id, meta.id, segment_id, block_index
                        )
                        .as_bytes(),
                        &block_filters.encode(build_time),
                    ) {
                        common::log_error!("[FRF] put failed: {e}");
                        filter_published = false;
                    }
                    seg_filters.merge(&block_filters);
                }
                // The files are the newest copy now: publish that to the mapping
                // cache. Dropping the mapping is not enough - a reader that
                // opened the directory while this write was in flight would
                // insert the block it saw, and every later read would keep
                // serving that mixture of two writes until the process
                // restarted. The generation bump makes that insert re-open.
                //
                // When this rewrite actually folds cells, hold the patch write
                // lock across the invalidation and journal removal: readers
                // hold the read lock across their mapping + decode, so they
                // observe either the old mapping with the overlay or the new
                // mapping without it, never an old mapping with the cells gone.
                let folded: Vec<u64> = if fold_candidates.is_empty() {
                    Vec::new()
                } else {
                    chunk
                        .iter()
                        .map(|(seq, _)| *seq as u64)
                        .filter(|seq| fold_candidates.contains(seq))
                        .collect()
                };
                if folded.is_empty() || !filter_published {
                    self.block_written(id);
                } else {
                    // Persist this block's row revisions before dropping the
                    // journal cells they replace, so a fold + reopen keeps a
                    // pre-patch locator stale without rewriting a whole-table
                    // revision sidecar on every commit.
                    self.write_block_row_revisions(&table, id)?;
                    let patch_handle = self.patch_handle(&table);
                    let mut journal = patch_handle.write().unwrap();
                    self.block_written(id);
                    journal.fold_rows(&folded, fold_ts);
                }
                blocks.push(BlockRecord {
                    block_id: block_index as u16,
                    commit_ts: block_ts,
                });
                written += chunk.len();
            }
            // `first_delete_ts` is the commit ts of the first delete that
            // touched this segment (`SegmentMeta::CommitFirstDeleteTS`): a
            // reader whose `begin_ts` is below it skips the block's delete
            // flags, so leaving it at UNCOMMIT_TS resurrects deleted rows.
            let segment_deleted = self
                .deleted_ids(&table)
                .iter()
                .any(|id| (*id >> 32) as u32 == segment_id);
            let first_delete_ts = if segment_deleted {
                self.delete_ts(&table)
                    .into_iter()
                    .filter(|ts| *ts != 0)
                    .min()
                    .unwrap_or(UNCOMMIT_TS)
            } else {
                UNCOMMIT_TS
            };
            // The segment filter is the record the seal exists to publish, so it
            // is written whenever this write seals an unsealed segment - not only
            // when the whole segment was re-encoded. `seg_filters` was folded
            // from the blocks this write encoded and, for the untouched ones,
            // from their own `blk|…|fast_rough_filter` records (the block arm
            // above), which is the same answer `ExecuteOnNewSealedSegment` gets
            // by reading those blocks.
            if sealed && seg_create_ts != CPP_MIRROR_TS && (seals_now || !seg_partial) {
                let _ = self.storage.catalog.store().put(
                    format!("seg|{}|{}|{}|fast_rough_filter", db_id, meta.id, segment_id)
                        .as_bytes(),
                    &seg_filters.encode(seg_create_ts.saturating_sub(1)),
                );
            }
            segments.push(SegmentRecord {
                segment_id,
                create_ts: seg_create_ts,
                first_delete_ts,
                blocks,
            });
        }
        // Drop the segment directories this rewrite did not produce. They are
        // removed *after* the new blocks are on disk so a concurrent reader
        // never finds the table's only block missing; a compaction renumbers
        // the rows into a new segment id, and leaving the source segment
        // behind would let the reference read a second copy of the data.
        let tbl_dir = root.join(format!("db_{db_id}/tbl_{}", meta.id));
        // A segment a compaction deprecated keeps its directory: the reference
        // only writes `drop|seg|…` and leaves the files for `Cleanup`
        // (`NewTxn::Compact` -> deprecated segment list; `Cleanup` removes
        // them). Deleting it here would make a reader at an older ts lose rows.
        let dropped = self
            .storage
            .catalog
            .dropped_segments(&db_id.to_string(), &meta.id.to_string())
            .unwrap_or_default();
        let live: Vec<String> = segments
            .iter()
            .map(|segment| format!("seg_{}", segment.segment_id))
            .chain(dropped.iter().map(|segment| format!("seg_{segment}")))
            .chain(
                known_segments
                    .iter()
                    .map(|segment| format!("seg_{segment}")),
            )
            .collect();
        if let Ok(entries) = std::fs::read_dir(&tbl_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("seg_") && !live.contains(&name) {
                    storage::chunk_store::remove_tree(entry.path());
                }
            }
        }
        // Publish the segment layer the C++ reader enumerates
        // (`catalog|seg|…` / `catalog|blk|…`, `GetTableSegments`): without it
        // the table opens with no segments and every query returns nothing.
        self.storage.catalog.publish_segments(&SegmentSet {
            db_id: db_id.to_string(),
            table_id: meta.id.to_string(),
            segments,
        })?;
        // The mirror has new block files; the table's block map must rescan.
        // Release the write lock before touching the table entry: the files are
        // on disk, and taking `tables` under `MIRROR_WRITE_LOCK` is what
        // inverts against the checkpoint's `tables` → mirror order.
        drop(_serialised);
        let final_patch_floor = {
            let journal = patch_handle.read().unwrap();
            journal
                .min_ts_at_or_below(bound_ts)
                .map(|ts| ts.saturating_sub(1))
        };
        if final_patch_floor != pre_patch_floor
            || (final_patch_floor.is_none() && self.has_table_patch_floor(&table))
        {
            self.write_table_patch_floor(&table, final_patch_floor)?;
        }
        // A cell still in the journal was not foldable yet (a reader with an
        // older `read_ts` is live): keep the table dirty so a later checkpoint
        // retries once that reader is gone. Read it before taking `tables`:
        // readers hold the journal guard while `note_table_access` takes
        // `tables`, so nesting `tables` -> journal would invert the lock order.
        let patches_left = !patch_handle.read().unwrap().is_empty();
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey.clone()).or_default();
        entry.block_index = None;
        // A whole-table rewrite rebuilt the row set from scratch; a commit only
        // wrote the blocks it touched, so its row set is the previous one with
        // this batch's rows added and its deletes removed.
        let written_ids: std::collections::HashSet<usize> = block_rows.iter().copied().collect();
        // A whole-table write replaces the row set; a commit adds the rows it
        // wrote to the previous set and drops the ones it deleted.
        let rows_now: Vec<usize> = if partial {
            let mut rows: Vec<usize> = prev_rows
                .as_ref()
                .map(|rows| rows.as_ref().clone())
                .unwrap_or_default();
            rows.extend(block_rows.iter().copied());
            rows.retain(|id| !deleted_at.contains_key(id));
            rows.sort_unstable();
            rows.dedup();
            rows
        } else {
            block_rows.clone()
        };
        entry.block_rows = Some(std::sync::Arc::new(rows_now.clone()));
        // What the files hold now: the row set this write walked.
        entry.mirror_rows = Some(rows_now.len() as u64);
        // The mark retires only when this write took **every** row it was
        // handed: a row outside the segment windows it walked (`counts` and the
        // append buffer disagreeing) is still only in memory, and a commit that
        // landed mid-flush is in the buffer too - the next read merges it.
        // Drop exactly the rows this write put in a block - `block_rows` is that
        // set, and a row the segment windows did not reach is not in it, so it
        // stays buffered for the next checkpoint. Clearing by the *input* set
        // would drop a row whose window was short; clearing the whole buffer
        // would drop the rows a concurrent commit added meanwhile.
        entry.retain_buffered(|seq| !written_ids.contains(&seq));
        // This write covered every row at or before its bound, so a column
        // retired at or before that bound will never be needed again: every
        // later checkpoint has a bound at least as large (`bound_ts` is
        // monotonic) and so will not select it. Dropping the cells here is what
        // keeps a table that keeps adding and dropping columns from growing.
        if bound_ts != u64::MAX {
            entry.pending_rows.forget_retired_before(bound_ts);
            entry.pending_bytes = entry.pending_rows.bytes();
        }
        // The mark retires only when nothing is left to write and no commit
        // landed while this one ran.
        let covered = entry.mirror_epoch == epoch && entry.pending_rows.is_empty();
        entry.mirror_dirty = !covered || patches_left;
        drop(tables);
        Ok(written)
    }

    /// The `BlockVersion::Append` batches for one block: one `(ts, rows)` per
    /// append, sized by how many of that append's rows the block holds.
    ///
    /// `totals` is the cumulative row count after every append and `ts` the
    /// commit ts of the transaction that made it; the two are aligned
    /// (`settle_append_ts`). `totals` is a hint for the mirror rather than
    /// committed state, so when it disagrees with the rows actually mirrored
    /// (a table written before the log existed, or an append the process lost)
    /// the block gets one create for all of them, which is what the mirror
    /// always wrote.
    pub(crate) fn block_version_batches(
        &self,
        totals: &[u64],
        ts: &[u64],
        block_start: usize,
        rows_in_block: usize,
        covered_rows: u64,
    ) -> Vec<(u64, u32)> {
        let end = block_start + rows_in_block;
        // A `create` may only name a ts whose append this write **covers**.
        // `totals`/`ts` are the commit journal, read under the table lock, and
        // the journal is written in a commit's top half while the segment map
        // that decides what gets walked moves in its bottom: a checkpoint that
        // lands in between sees an append whose rows it will not write. Naming
        // that append's ts on rows that *are* in the file is not a cosmetic
        // inaccuracy - `Engine::open` derives the row replay floor from these
        // `create` timestamps (`recover_blocks` -> `newest`), so a `kill -9`
        // then skips exactly the append it named and the batch is gone (the
        // `restart_test` checkpoint race: 8192 rows short after a restart).
        //
        // Nothing changes while the journal and the segment map agree, which
        // is every write whose rows are already placed.
        let ahead = totals.last().copied().unwrap_or(0) > covered_rows;
        let clamped =
            |i: usize| -> bool { !ahead || totals.get(i).is_some_and(|t| *t <= covered_rows) };
        // An append the previous process lost, or one made before the ts log
        // existed, has no commit ts of its own. The newest known ts is the
        // closest stand-in: it keeps the create visible to a reader at the
        // current ts, and puts it where the append order says it belongs. It
        // never comes from an append this write does not cover.
        let fallback = (0..ts.len())
            .rev()
            .filter(|i| clamped(*i))
            .map(|i| ts[i])
            .find(|t| *t != 0)
            .unwrap_or(CPP_MIRROR_TS);
        let mut batches: Vec<(u64, u32)> = Vec::new();
        let mut prev = 0u64;
        for (i, &total) in totals.iter().enumerate() {
            if total <= prev {
                continue;
            }
            let lo = prev.max(block_start as u64);
            let hi = total.min(end as u64);
            if hi > lo {
                let batch_ts = match ts.get(i).copied().unwrap_or(0) {
                    0 => fallback,
                    t if clamped(i) => t,
                    _ => fallback,
                };
                batches.push((batch_ts, (hi - lo) as u32));
            }
            prev = total;
            if total >= end as u64 {
                break;
            }
        }
        let sum: u64 = batches.iter().map(|(_, rows)| u64::from(*rows)).sum();
        if sum != rows_in_block as u64 {
            return vec![(fallback, rows_in_block as u32)];
        }
        batches
    }

    /// Encodes one block's rows (already rendered as text) into the column
    /// files, in the C++ layout.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_block_columns(
        &self,
        db_id: u64,
        table_id: u64,
        declared: &[String],
        column_ids: &[u64],
        types: &[i32],
        layouts: &[ColumnLayout],
        chunk: &[Vec<String>],
        bitmap_bits: Option<usize>,
    ) -> Result<Vec<BlockColumn>> {
        self.encode_block_columns_with(
            db_id,
            table_id,
            declared,
            column_ids,
            types,
            layouts,
            chunk.len(),
            bitmap_bits,
            chunk,
        )
    }

    /// [`Self::encode_block_columns`] for rows that are not all text yet.
    ///
    /// The mirror's rows are either the block's own stored text or `Value`s
    /// from the journal; the encoder asks for one cell at a time, so neither
    /// shape has to be flattened into `Vec<Vec<String>>` first.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_block_columns_rows(
        &self,
        db_id: u64,
        table_id: u64,
        declared: &[String],
        column_ids: &[u64],
        types: &[i32],
        layouts: &[ColumnLayout],
        chunk: &[(usize, RowCells<'_>)],
        bitmap_bits: Option<usize>,
    ) -> Result<Vec<BlockColumn>> {
        self.encode_block_columns_with(
            db_id,
            table_id,
            declared,
            column_ids,
            types,
            layouts,
            chunk.len(),
            bitmap_bits,
            chunk,
        )
    }

    /// The one column-at-a-time encoder both entry points above share.
    #[allow(clippy::too_many_arguments)]
    fn encode_block_columns_with<S: CellSource>(
        &self,
        db_id: u64,
        table_id: u64,
        declared: &[String],
        column_ids: &[u64],
        types: &[i32],
        layouts: &[ColumnLayout],
        row_count: usize,
        bitmap_bits: Option<usize>,
        rows: S,
    ) -> Result<Vec<BlockColumn>> {
        let mut block_columns = Vec::with_capacity(types.len());
        for (col, column_type) in types.iter().enumerate() {
            let kind = outline_kind(&declared[col]);
            // Resolved once per column, not once per cell: `embedding_shape`
            // upper-cases the type string, so the per-cell call allocated
            // 16.7 M `String`s on an 8 M-row `COPY`.
            let shape = embedding_shape(&declared[col]);
            let tensor = tensor_shape(&declared[col]);
            let codec = if *column_type == 14 {
                storage::definition::multivector::codec_of_type_text(&declared[col])?
            } else {
                storage::definition::multivector::MultiVectorCodec::raw()
            };
            let codebook = if codec.is_pq() {
                let dim = tensor.map(|(_, dim, _)| dim).unwrap_or(0);
                codec.validate_for_dim(dim)?;
                let column_id = column_ids.get(col).copied().unwrap_or(col as u64);
                self.ensure_column_codebook(
                    db_id, table_id, column_id, col, codec, dim, &rows, row_count,
                )?
            } else {
                None
            };
            let mut slots: Vec<Option<Vec<u8>>> = Vec::with_capacity(row_count);
            // Self-outlining columns build their own outline; the generic
            // packer produces one for varchar/json.
            let mut self_outline = Vec::new();
            for row in 0..row_count {
                // A row that already carries this column's slot skips the
                // text encoder entirely: the bytes it holds are what the
                // packer copies, and re-deriving them from text would round
                // the value through a `String` for nothing.
                if let Some(slot) = rows.slot(row, col) {
                    if codec.is_pq() && codebook.is_none() {
                        return Err(Error::Invalid(format!(
                            "multivector column '{}' has stored slots but no trained codebook",
                            declared[col]
                        )));
                    }
                    slots.push(Some(slot.to_vec()));
                    continue;
                }
                if *column_type == 9 {
                    if let Some(value) = rows.varchar(row, col) {
                        // Keep the SQL NULL marker in the validity bitmap.
                        // An actual varchar may have the same spelling.
                        slots.push(Some(value.as_bytes().to_vec()));
                        continue;
                    }
                }
                if *column_type == 22 {
                    if let Some(value) = rows.varchar(row, col) {
                        // JSON has the same ambiguity: the JSON scalar `null`
                        // is a value, only a missing cell is SQL NULL.
                        slots.push(crate::blocks::encode_json_cell(value)?);
                        continue;
                    }
                }
                // An embedding the append buffer kept typed: written from the
                // `f32`s, so the checkpoint pays neither the render nor the
                // parse the text route would.
                if let (Some((dim, elem)), Some(vector)) = (shape, rows.vector(row, col)) {
                    slots.push(Some(encode_embedding_f32(dim, elem, vector)));
                    continue;
                }
                let text = rows.cell(row, col);
                let text = text.as_ref();
                match kind {
                    OutlineKind::Tensor => slots.push(encode_tensor_slot(
                        &declared[col],
                        text,
                        codebook.as_deref(),
                        &mut self_outline,
                    )?),
                    OutlineKind::TensorArray => slots.push(encode_tensorarray_slot(
                        &declared[col],
                        text,
                        &mut self_outline,
                    )?),
                    OutlineKind::Sparse => {
                        slots.push(encode_sparse_slot(&declared[col], text, &mut self_outline)?)
                    }
                    OutlineKind::Array => {
                        slots.push(encode_array_slot(&declared[col], text, &mut self_outline)?)
                    }
                    OutlineKind::None => slots.push(encode_value_with_shape(
                        &declared[col],
                        shape,
                        *column_type,
                        text,
                    )?),
                }
            }
            let bytes: Vec<Option<&[u8]>> = slots.iter().map(|s| s.as_deref()).collect();
            let (body, packed_outline) = pack_column_with_coverage(
                *column_type,
                layouts[col],
                &bytes,
                DEFAULT_BLOCK_CAPACITY,
                bitmap_bits,
            )
            .map_err(|e| Error::Storage(format!("pack column {col}: {e}")))?;
            let outline = if kind == OutlineKind::None {
                packed_outline
            } else {
                self_outline
            };
            block_columns.push(BlockColumn {
                column_id: column_ids.get(col).copied().unwrap_or(col as u64),
                body,
                outline,
            });
        }
        Ok(block_columns)
    }

    /// Refreshes the C++ block mirror of `table` if it already has one.
    ///
    /// The reference writes a block's files while the append transaction
    /// commits (`AppendInBlock`), not at some later "flush", so a directory it
    /// leaves behind is always readable. A mirror that exists must behave the
    /// same way: a crash after a commit that only updated the catalog would
    /// leave `catalog|blk|…` records for a block with no files, and the
    /// reference aborts on that ("Failed to find object for local path
    /// …/blk_0/version", `MetaTableObject::RestoreTableCache`).
    ///
    /// A table without a mirror stays without one: its columns may not be
    /// expressible in the format, and `publish_segments` (inside
    /// [`Self::write_blocks`]) is what would make it visible to the
    /// reference in the first place.
    pub fn refresh_block_mirror(&self, table: &str) -> Result<()> {
        self.refresh_block_mirror_extra(table, &[])
    }

    /// [`Self::refresh_block_mirror`] with the rows the commit publishes.
    ///
    /// The reference writes a batch into its blocks as part of the commit
    /// (`AppendInBlock`), and the port keeps no `row:` keys for it, so the new
    /// rows have to reach the block writer directly - including the very first
    /// commit of a table, which creates the `tbl_{id}/seg_{id}/blk_{id}/`
    /// directories (the reference has no other place a row can live).
    pub(crate) fn refresh_block_mirror_extra(
        &self,
        table: &str,
        extra: &[(usize, Vec<Value>)],
    ) -> Result<()> {
        self.refresh_block_mirror_rows(table, extra, None)
            .map(|_| ())
    }

    /// [`Self::refresh_block_mirror_extra`], optionally skipping rows.
    ///
    /// `skip` names rows the caller is writing somewhere else (an import's
    /// staging files): they still feed the index hooks, but they must not enter
    /// the append buffer, or the same block would be resident twice - once in
    /// the caller's batch and once in the buffer - for the rest of the
    /// statement. Nothing else changes; a skipped row simply never becomes
    /// buffered, and the commit reads it from the staged file.
    ///
    /// Returns the rows that **did** enter the buffer.
    pub(crate) fn refresh_block_mirror_rows(
        &self,
        table: &str,
        extra: &[(usize, Vec<Value>)],
        skip: Option<&std::collections::HashSet<usize>>,
    ) -> Result<Vec<usize>> {
        if extra.is_empty() {
            return Ok(Vec::new());
        }
        let table = self.qualified_table(table);
        // No file I/O here: the rows go into the table's append buffer, which
        // is what the reference's `AppendInBlock` does to the block's
        // `BufferObject`. The block file is written by the checkpoint.
        let tkey = self.table_key(&table);
        // The reference casts every value to its column's type when it appends
        // it (DataBlock::AppendValue), so an out-of-range integer wraps to the
        // column's width and a float assigned to an integer column truncates.
        // Keeping the raw value would leave text the block writer cannot encode
        // and, later, a read that fails its own type check.
        let types = self.column_types(&table)?;
        let coercions: Vec<Coercion> = types.iter().map(|ty| coercion_of(ty)).collect();
        // Every row, coerced: the spann mem index below needs all of them, and
        // `skip` only decides what the append buffer keeps.
        let rows: Vec<(usize, Vec<Value>)> = extra
            .iter()
            .map(|(seq, row)| (*seq, coerce_row(row, &coercions)))
            .collect();
        let buffered: Vec<usize> = rows
            .iter()
            .map(|(seq, _)| *seq)
            .filter(|seq| skip.is_none_or(|skipped| !skipped.contains(seq)))
            .collect();
        // The buffer is keyed by column id, so each row's cells have to be
        // attributed to the schema **it was written under** - not to the table's
        // current one. The row id decides: `append_ts_of` gives the commit that
        // produced it, and `schema_at` gives the column order at that ts.
        //
        // Resolving the live schema once and reusing it for the whole batch is
        // the common case (every row of one commit shares it); a row with no
        // stamp (a replay rebuilt one) falls back to the live schema, which is
        // what wrote it.
        let totals = self.append_totals(&table);
        let stamps = self.append_ts(&table);
        let live = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let segments = self.segment_row_counts(&table);
        let ts_of =
            |seq: usize| -> Option<u64> { append_ts_of(seq as u64, &segments, &totals, &stamps) };
        let resolve = |ts: u64| -> Option<(Vec<u64>, Vec<Option<String>>)> {
            match self.storage.catalog.schema_at(&table, ts) {
                Ok(Some(m)) => Some((m.ids, m.defaults)),
                // A bound that resolves to nothing (or a catalog error) uses the
                // live schema: the batch was written by the commit that is
                // committing now, whose schema is the live one.
                _ => Some((live.ids.clone(), live.defaults.clone())),
            }
        };
        // spann's tail: the row goes **into the tree** (`docs/SPANN_DESIGN.md`
        // §0.0.3) - one descent plus a code, 208 B at 1536d, and the query
        // descends the same tree. The dump publishes a chunk over the segment and
        // empties the tail; it does not have to build the tree from scratch.
        let spann_columns: Vec<(u64, usize, usize, index::spann::Options)> = self
            .storage
            .catalog
            .indexes_of_table(&table)
            .unwrap_or_default()
            .into_iter()
            .filter(|im| im.index_type.eq_ignore_ascii_case("SPANN"))
            .filter_map(|im| {
                let position = self
                    .table_schema(&table)
                    .ok()?
                    .iter()
                    .position(|c| c == &im.column)?;
                let dims = self.spann_dims_of(&table, &im.column);
                let opts = crate::spann_mem::options_from(&im.options).ok()?;
                Some((im.id, position, dims, opts))
            })
            .collect();
        {
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(tkey.clone()).or_default();
            // Before `buffer_rows`, which consumes `rows`.
            for (index_id, column, dims, opts) in &spann_columns {
                if *dims == 0 {
                    continue;
                }
                let tail = entry.spann_mem.entry(*index_id).or_insert_with(|| {
                    crate::spann_mem::SpannTail::new_with_source(
                        *dims,
                        opts.clone(),
                        table.clone(),
                        *column,
                    )
                    .expect("a tail over a validated dimension")
                });
                let mut held = 0u64;
                for (seq, row) in &rows {
                    let Some(value) = row.get(*column) else {
                        continue;
                    };
                    let vector = embedding_value_f32(value).unwrap_or_else(|| {
                        crate::engine::state::parse_vec_f32(&mirror_cell_text(value))
                    });
                    if !vector.is_empty() && tail.insert(*seq as u64, &vector).is_ok() {
                        held += 1;
                    }
                }
                entry.bump_unsealed(*index_id, held);
            }
            // Only the rows the caller is not writing elsewhere: a staged block
            // must not also sit in the buffer, or the same 8192 rows stay
            // resident for the rest of the statement.
            let keep: std::collections::HashSet<usize> = buffered.iter().copied().collect();
            entry.buffer_rows(
                rows.into_iter().filter(|(seq, _)| keep.contains(seq)),
                ts_of,
                resolve,
                || (live.ids.clone(), live.defaults.clone()),
            );
            entry.note_write();
        }
        // Tail splits must re-encode from the raw column, never from a
        // dequantized code whose error bound no longer covers the row.
        self.spann_drain_table_fixups(&table, crate::spann_mem::BACKGROUND_FIXUP_BUDGET);
        Ok(buffered)
    }

    /// Mirrors every table into the C++ block layout.
    ///
    /// Called from [`Engine::flush`], so a normal clean shutdown leaves the data
    /// directory readable by the C++ engine. Tables whose columns are not yet
    /// packable (array/tensor/sparse/embedding) are skipped rather than
    /// mis-encoded.
    ///
    /// The unit of work is one **table** (plan §5.1): its blocks, its own
    /// indexes, its chunk layer, and the memory tails the fresh mirror makes
    /// redundant. A table's internal order is unchanged - blocks, then indexes,
    /// then the publish, then the tails, with `version` still the last file the
    /// block writer writes - and two tables share nothing, so they run side by
    /// side. The global steps (the checkpoint ts, the index-cache reload, the
    /// catalog layout, the final `store.flush`) stay in the caller.
    /// Returns whether **every** table's rows reached the mirror: a table whose
    /// columns are not packable keeps them buffered, and the caller must not
    /// treat the log below this bound as reclaimable for it.
    pub async fn flush_blocks(&self, bound_ts: u64) -> Result<bool> {
        let tables = self.storage.catalog.list_tables()?;
        self.flush_tables(&tables, bound_ts, checkpoint_workers())
            .await
    }

    /// The same checkpoint with an explicit worker count.
    ///
    /// [`Self::flush_blocks`] takes it from `INFINITY_CHECKPOINT_CONCURRENCY`;
    /// the scaling probe passes it directly, because a test cannot change a
    /// process-wide variable without racing the rest of the suite.
    pub(crate) async fn flush_tables(
        &self,
        tables: &[catalog::TableMeta],
        bound_ts: u64,
        workers: usize,
    ) -> Result<bool> {
        let workers = workers.min(tables.len()).max(1);
        if workers <= 1 {
            let mut all = true;
            for meta in tables {
                all &= self.flush_table(meta, bound_ts).await?;
            }
            return Ok(all);
        }
        // One table's checkpoint is an **async** unit: it waits for the
        // table's bottom gate (`.await`), then writes that table's blocks and
        // index chunks - and only those writes, each one a file write, go to
        // the blocking pool inside the body.
        //
        // A task needs an owned engine handle, so the fan-out runs when the
        // engine lives in an `Arc` (every serving path does); a bare `Engine`
        // (a unit test that opened a directory directly) takes the serial pass
        // below, which is the same work.
        if let Some(engine) = self.engine_handle() {
            let metas: Vec<catalog::TableMeta> = tables.to_vec();
            let all = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            let flag = std::sync::Arc::clone(&all);
            crate::fanout::for_each_async(metas, workers, move |meta| {
                let engine = engine.clone();
                let flag = std::sync::Arc::clone(&flag);
                async move {
                    if !engine.flush_table(&meta, bound_ts).await? {
                        flag.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                }
            })
            .await?;
            return Ok(all.load(std::sync::atomic::Ordering::Relaxed));
        }
        let mut all = true;
        for meta in tables {
            all &= self.flush_table(meta, bound_ts).await?;
        }
        Ok(all)
    }

    /// One table's share of a checkpoint.
    ///
    /// The table's bottom gate is held for the whole step: the block files it
    /// writes cover every row the table has at that moment, so the tails it
    /// clears afterwards are exactly the rows those files now hold (plan §5.2).
    /// An append queued behind the gate cannot slip a row in between.
    ///
    /// The shape is: **await the gate**, then hand each write to the blocking
    /// pool **one at a time** - the block mirror, then one call per index - and
    /// touch the in-memory registries only after each write came back. No
    /// `std::sync::Mutex` is held across an await, and no blocking pool thread
    /// ever runs more than one file write.
    /// Returns whether this table's rows reached the mirror; a table the mirror
    /// cannot encode keeps them buffered.
    async fn flush_table(&self, meta: &catalog::TableMeta, bound_ts: u64) -> Result<bool> {
        let packable = meta.types.iter().all(|t| column_type_of(t).is_some());
        if packable {
            self.write_blocks_bounded_async(&meta.name, bound_ts)
                .await?;
        }
        // **No index work here.** `NewTxn::CheckpointTable`
        // (`new_txn_data_impl.cpp:1438`) walks the table's blocks and flushes
        // each block's `version` and column files - it never touches an index.
        // An index reaches disk in its own `DumpIndex` transaction
        // (`NewTxn::DumpMemIndex` / `PopulateIndex`), which is the only place a
        // chunk is written and where its `GetAndSetNextChunkID` id and commit ts
        // come from. Rebuilding an index from the rows on every checkpoint
        // rewrote the whole table per tick (a measured `write_fulltext_index`
        // held a CPU for minutes while rows kept arriving) and invented chunk
        // records no dump transaction names.
        self.refresh_memindex_charge(&meta.name);
        Ok(packable)
    }

    /// Runs a block or chunk write on the blocking pool.
    ///
    /// `write` is exactly one table's block mirror or exactly one index's
    /// chunk write - the granularity a blocking thread should hold. When the
    /// engine has no `Arc` handle (a bare `Engine` in a unit test) the write
    /// runs in place; it is the same call either way.
    pub(crate) async fn flush_leaf<F, T>(&self, write: F) -> Result<T>
    where
        F: FnOnce(&Engine) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        match self.engine_handle() {
            Some(handle) => {
                crate::scheduler::scheduler()
                    .spawn_blocking(crate::engine::index_build::carry_chunk_ts(move || {
                        write(&handle)
                    }))
                    .await
            }
            None => write(self),
        }
    }

    /// Writes the encoded chunk and its directory entries on the blocking pool.
    async fn publish_chunk_file(path: PathBuf, bytes: Vec<u8>) -> Result<()> {
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                if let Some(dir) = path.parent() {
                    storage::format::create_dir_all_synced(dir).map_err(|e| Error::io(dir, e))?;
                }
                storage::format::write_synced(&path, &bytes).map_err(|e| Error::io(path, e))
            })
            .await
    }

    /// Mirrors each index's sealed chunk into `idx_{id}/seg_0/chunk_0.idx` and
    /// records it in the catalog. Best effort per index: a mirror this engine
    /// does not have simply publishes nothing.
    /// Re-stamps the index's published `idx_chunk|…|{chunk_id}` records with
    /// `ts`, the commit timestamp of the dump transaction that just sealed it.
    ///
    /// The reference writes that record inside the dump transaction itself
    /// (`SegmentIndexMeta::AddChunkIndexID1`). The port's mirror re-publishes the
    /// whole chunk layer at checkpoint time, so a dump that happens *after* the
    /// last checkpoint must touch the records it already published; the next
    /// mirror preserves the value from [`dump_ts_key`].
    pub(crate) fn stamp_chunk_ts(&self, table: &str, index: &str, ts: u64) -> Result<()> {
        self.stamp_chunk_ts_of(table, index, ts, |_, _, _| true)
    }

    /// [`Self::stamp_chunk_ts`] for a subset of the index's chunks.
    ///
    /// `keep(segment, chunk_id, current_value)` decides which id records are
    /// rewritten. An import uses it to stamp **only** the chunks it just
    /// wrote: the records of the earlier imports already name their own
    /// transactions, and rewriting those too shifted every one of them to the
    /// newest ts (they are per-import `AddChunkIndexID1` values, not one
    /// family-wide stamp).
    pub(crate) fn stamp_chunk_ts_of(
        &self,
        table: &str,
        index: &str,
        ts: u64,
        keep: impl Fn(u32, u64, &[u8]) -> bool,
    ) -> Result<()> {
        let table = self.qualified_table(table);
        let db_id = self.database_id_of(&table);
        let table_id = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .map(|m| m.id)
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_id = self.index_position(&table, index)?;
        let store = self.storage.catalog.store();
        let prefix = format!("idx_chunk|{db_id}|{table_id}|{index_id}|");
        let value = ts.to_string().into_bytes();
        for (key, current) in store.scan_prefix(prefix.as_bytes())? {
            let text = String::from_utf8_lossy(&key).to_string();
            // Only the id records (numeric suffix); `…|chunk_info` and
            // `…|next_chunk_id` are owned by the mirror.
            // `idx_chunk|{db}|{tbl}|{index}|{segment}|{chunk}`; `…|chunk_info`
            // and `…|next_chunk_id` have a non-numeric last field and are left
            // to the mirror.
            let mut parts = text[prefix.len()..].split('|');
            let (Some(segment), Some(id), None) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let (Ok(segment), Ok(id)) = (segment.parse::<u32>(), id.parse::<u64>()) else {
                continue;
            };
            if keep(segment, id, &current) {
                store.put(&key, &value)?;
            }
        }
        Ok(())
    }

    /// The C++ chunk of a SMVE or EMVB index, built from the table's rows the
    /// way the reference's memory dump builds it.
    ///
    /// SMVE: `u32 width, topk, embedding_dim, n_docs`, the `dim × width`
    /// projection matrix (the reference's `mt19937(42)` sequence, so the bytes
    /// match) and the BMP index (`BMPHandler::SaveToPtr`). EMVB:
    /// `EMVBIndex::SaveIndexInner`.
    /// The C++ chunk of the table's SMVE or EMVB index, **as it was dumped**:
    /// the memory index is built when the index is created and fed by every
    /// insert, and `flush()` dumps it into the segment files - the chunk is
    /// that dump, not a rebuild from the rows.
    pub(crate) async fn multivector_chunk(
        &self,
        table: &str,
        index_id: u64,
        kind: &str,
        segment: u32,
        start_row: usize,
    ) -> Option<(Vec<u8>, usize, u32)> {
        let key = self.table_key(table);
        let index = {
            let tables = self.tables.lock().unwrap();
            tables.get(&key)?.mv.get(&index_id).cloned()?
        };
        if kind.eq_ignore_ascii_case("SMVE") {
            let snapshot = {
                let guard = index.read().ok()?;
                let smve = guard.smve.as_ref()?;
                let docs = smve.docs();
                let mut start = start_row;
                if start > docs.len()
                    || (start > 0 && docs.get(start).map(|d| d.0 as usize) != Some(start))
                {
                    start = 0;
                }
                if start == docs.len() {
                    return None;
                }
                (
                    smve.width(),
                    smve.topk(),
                    smve.embedding_dim(),
                    start,
                    docs[start..].to_vec(),
                    smve.projection().to_vec(),
                )
            };
            return Some(
                crate::scheduler::scheduler()
                    .spawn_blocking(move || {
                        let (width, topk, embedding_dim, start, docs, projection) = snapshot;
                        let count = docs.len() as u32;
                        // Delta chunks omit the repeated projection matrix; only
                        // a full snapshot (start == 0) carries it.
                        let projection_len = if start == 0 {
                            (projection.len() * 4) as u32
                        } else {
                            0
                        };
                        let mut out = Vec::new();
                        for v in [width, topk, embedding_dim, count, projection_len] {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                        if projection_len != 0 {
                            for v in &projection {
                                out.extend_from_slice(&v.to_le_bytes());
                            }
                        }
                        out.extend_from_slice(&storage::bmp::encode_bmp_encoded(
                            index::sparse::BMP_BLOCK_SIZE,
                            storage::bmp::IdxWidth::I32,
                            &docs,
                            width as usize,
                        ));
                        (out, start, count)
                    })
                    .await,
            );
        }
        let guard = index.read().ok()?;
        {
            let emvb = guard.tail_emvb.lock().ok()?;
            if let Some(tail) = emvb.as_ref() {
                return Some((tail.data.encode(), 0, 0));
            }
            // The tail was sealed before this publish: `MultiVectorIndex::seal`
            // wrote the memory index's EMVB next to the raw-token segment
            // (`seg_{segment}_{n}_{docs}.emvb` in the index's own directory),
            // and that file is the same layout as the C++ chunk
            // (`EmvbData::encode`). Without it the mirror published no chunk at
            // all for an index nothing had searched yet.
            let prefix = format!("seg_{segment}_");
            let mut newest: Option<(u64, std::path::PathBuf)> = None;
            for entry in std::fs::read_dir(&guard.dir).ok()?.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with(&prefix) || !name.ends_with(".emvb") {
                    continue;
                }
                let ordinal = name[prefix.len()..]
                    .split('_')
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(0);
                if newest.as_ref().map(|(o, _)| ordinal > *o).unwrap_or(true) {
                    newest = Some((ordinal, entry.path()));
                }
            }
            newest
                .and_then(|(_, path)| storage::chunk_store::read_file(path).ok())
                .map(|bytes| (bytes, 0, 0))
        }
    }

    /// Share of a segment's rows that may be dead - published into a chunk,
    /// then deleted from the column - before the checkpoint asks for a rebuild.
    ///
    /// A delta appends a page; it never rewrites a leaf to drop a row, so dead
    /// rows accumulate until a rebuild. Without a bound they are scanned
    /// forever: a table that deletes and re-inserts the same volume grows a
    /// chain of tombstones nothing reclaims.
    pub(crate) const SPANN_DEAD_REBUILD_PERCENT: u64 = 20;

    /// Clean pages a delta checkpoint may keep for routing.
    ///
    /// The pages are one centroid plus child keys each (~6 KB at 1536d), so this
    /// is roughly 10k partitions - far more than a checkpoint's working set,
    /// and small enough that it does not scale with the segment.
    pub(crate) const SPANN_PAGE_BUDGET: usize = 64 << 20;

    /// Pages a delta checkpoint may hold **for writing**. A dirty page cannot be
    /// evicted, so this is what bounds the delta; when it is spent the remaining
    /// rows go back to the tail and the next checkpoint publishes them.
    pub(crate) const SPANN_DIRTY_BUDGET: usize = 512 << 20;

    /// [`Self::SPANN_PAGE_BUDGET`], as the running engine holds it.
    pub(crate) fn spann_page_budget(&self) -> usize {
        self.context
            .spann_page_budget
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// [`Self::SPANN_DIRTY_BUDGET`], as the running engine holds it.
    pub(crate) fn spann_dirty_budget(&self) -> usize {
        self.context
            .spann_dirty_budget
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Publishes one index's chunks for the dump transaction that sealed it:
    /// every record it writes carries that transaction's commit ts.
    ///
    /// The index is **named**, not optional. A record's ts is the commit of the
    /// dump that produced it, so a pass that mirrored a whole table would have
    /// to invent one for records it did not write - the `None` form did exactly
    /// that and had no caller left. The checkpoint publishes through
    /// [`Self::dump_index_transaction`], which names its index for this reason.
    pub(crate) async fn publish_index_chunks(
        &self,
        table: &str,
        table_id: u64,
        only: (&str, u64),
    ) -> Result<()> {
        self.publish_index_chunks_inner(table, table_id, only, false, None)
            .await
    }

    /// [`Self::publish_index_chunks`] that rebuilds each spann segment from the
    /// column instead of appending a delta.
    ///
    /// The optimize pass calls this for the states a delta cannot fix: a chain
    /// at the layer cap (each further delta is one more tree per query probe)
    /// and a segment whose published chain still holds rows the column deleted
    /// (a delta appends; only a rebuild drops). It runs on the background task,
    /// so the rebuild is not a checkpoint stall - which is why the checkpoint
    /// defers these two states to it.
    pub(crate) async fn publish_index_chunks_forced(
        &self,
        table: &str,
        table_id: u64,
        only: (&str, u64),
    ) -> Result<()> {
        self.publish_index_chunks_inner(table, table_id, only, true, None)
            .await
    }

    /// [`Self::publish_index_chunks`] restricted to `segments`, forcing a full
    /// rebuild for exactly those segments. The optimize pass uses this so one
    /// segment's dead rows or layer cap do not rebuild every segment's tree.
    pub(crate) async fn publish_index_chunks_for_segments(
        &self,
        table: &str,
        table_id: u64,
        only: (&str, u64),
        segments: &std::collections::HashSet<u32>,
    ) -> Result<()> {
        self.publish_index_chunks_inner(table, table_id, only, false, Some(segments))
            .await
    }

    async fn publish_index_chunks_inner(
        &self,
        table: &str,
        table_id: u64,
        only: (&str, u64),
        force_rebuild: bool,
        force_segments: Option<&std::collections::HashSet<u32>>,
    ) -> Result<()> {
        let mut indexes = self.storage.catalog.indexes_of_table(table)?;
        indexes.retain(|im| im.name == only.0);
        self.publish_index_chunks_of(
            table,
            table_id,
            &indexes,
            only,
            force_rebuild,
            force_segments,
        )
        .await
    }

    async fn publish_index_chunks_of(
        &self,
        table: &str,
        table_id: u64,
        indexes: &[catalog::IndexMeta],
        only: (&str, u64),
        force_rebuild: bool,
        force_segments: Option<&std::collections::HashSet<u32>>,
    ) -> Result<()> {
        // Before a checkpoint publishes a tail, run its queued splits with the
        // raw column as source so no published page carries a re-encoded code
        // whose error bound excludes the row it stands for.
        self.spann_drain_table_fixups(table, usize::MAX);
        let db_id = self.database_id_of(table);
        let root = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{table_id}"));
        // Chunks are keyed by `(index, segment)`: the reference writes each
        // segment's index under `idx_{id}/seg_{s}/` with its own chunk ids
        // (`SegmentIndexMeta::next_chunk_id` is per segment), so a table with
        // two segments has two independent chunk families per index.
        let mut segments = self.segment_row_counts(table);
        if segments.is_empty() {
            segments.push((0, 0));
        }
        let mut published = Vec::new();
        type BmpRemapRequest = (String, u64, u32, Vec<(u32, std::path::PathBuf)>);
        let mut bmp_remap_requests: Vec<BmpRemapRequest> = Vec::new();
        // spann indexes whose chunk was (re)written in this pass: their mem
        // index is the rows that chunk now covers, so it is cleared once the
        // records are appended below.
        let mut spann_ready: Vec<u64> = Vec::new();
        let mut spann_tails = std::collections::HashMap::new();
        // `(index id, segment, the chain that now answers for it)`: a delta
        // installs the chain it built, so neither the next query nor the next
        // checkpoint has to open the layers again.
        let mut spann_install: Vec<(u64, u32, std::sync::Arc<crate::spann_mem::FileChain>)> =
            Vec::new();
        // `(index name, segment, chunks it replaces, chunk ts)` - deprecated once the
        // replacement has a record, so `cleanup_index_chunks` can reclaim the bytes of
        // the superseded snapshot without a reader ever losing the one it has open.
        let mut spann_superseded: Vec<(String, u32, Vec<u32>, u64)> = Vec::new();
        // The BMP images every seal since the last publish produced, taken
        // **once**: `SparseIndex::pending` is drained by the first segment the
        // loop reaches, so a per-segment take left every later segment with an
        // empty list and it fell back to the block-by-block rebuild.
        //
        // Only the indexes **this call** publishes: a compaction publishes one
        // index per call, so draining every index's list here left the merged
        // segment's segment with nothing to write on the second call and it fell
        // back to the block-by-block rebuild.
        let bmp_pending: std::collections::HashMap<u64, Arc<Vec<PendingSparseChunk>>> = {
            let mut by_index: std::collections::HashMap<u64, Arc<Vec<PendingSparseChunk>>> =
                Default::default();
            let tables = self.tables.lock().unwrap();
            if let Some(entry) = tables.get(&self.table_key(table)) {
                for im in indexes {
                    if !im.index_type.eq_ignore_ascii_case("BMP") {
                        continue;
                    }
                    if only.0 != im.name {
                        continue;
                    }
                    let Some(shared) = entry.sparse.get(&im.id) else {
                        continue;
                    };
                    let mut guard = shared.write().unwrap_or_else(|p| p.into_inner());
                    if guard.pending.is_empty() {
                        continue;
                    }
                    by_index.insert(im.id, Arc::new(std::mem::take(&mut guard.pending)));
                }
            }
            by_index
        };
        for im in indexes {
            if im.table != table && im.table != self.qualified_table(table) {
                continue;
            }
            if only.0 != im.name {
                continue;
            }
            // The list already carries the C++ id; only a hand-written
            // record without one needs the lookup.
            let index_id = if im.id > 0 {
                im.id as usize
            } else {
                let Ok(id) = self.index_position(table, &im.name) else {
                    continue;
                };
                id
            };
            // Every chunk the index holds, not just the first: a chunk the
            // catalog does not list is invisible to the reference's readers.
            //
            // The chunk's granularity depends on the index kind. Full-text,
            // secondary and BMP chunks are **blocks** (100 + 100 rows inserted
            // into one block leave one chunk of 200 rows, because every dump
            // re-dumps the block it touches); HNSW/IVF/PLAID chunks are
            // **memory-index dumps** (the same insert leaves two chunks of 100
            // rows each). Measured, not assumed: a probe with two flushes over
            // one block gives `row_count` 200/200/200 for full-text, secondary
            // and BMP and 100+100 for HNSW.
            // Secondary and full-text writers record their own successful
            // publications. An on-disk file alone cannot prove that the
            // writer finished syncing its chunk.
            if crate::is_secondary_kind(&im.index_type)
                || im.index_type.eq_ignore_ascii_case("FULLTEXT")
            {
                continue;
            }
            let declared = self
                .table_schema(table)
                .ok()
                .and_then(|schema| {
                    let ci = schema.iter().position(|c| c == &im.column)?;
                    self.column_types(table).ok()?.get(ci).cloned()
                })
                .unwrap_or_default();
            // The chunk records this index already has, by first row id: a
            // re-dump of a block rewrites its own chunk under its own id
            // instead of appending a second one.
            let recorded_chunks = catalog::layout::read_index_chunks(
                self.storage.catalog.store().as_ref(),
                &db_id.to_string(),
                &table_id.to_string(),
                &index_id.to_string(),
            )
            .unwrap_or_default();
            let existing_chunks: std::collections::HashMap<u64, u32> = recorded_chunks
                .iter()
                .flat_map(|(_, chunks)| chunks)
                .map(|(id, info)| (info.base_row_id, *id as u32))
                .collect();
            for (segment, seg_rows) in &segments {
                if force_segments.is_some_and(|only_segments| !only_segments.contains(segment)) {
                    continue;
                }
                let force_rebuild =
                    force_rebuild || force_segments.is_some_and(|set| set.contains(segment));
                let seg_dir = root.join(format!("idx_{index_id}/seg_{segment}"));
                // A chunk's ts is the commit ts of the transaction whose dump
                // produced it. A segment filled by `COPY` was populated inside
                // the import transaction (`PopulateIndex`), so its chunks
                // carry the import's ts; a later explicit dump stamps its own.
                let chunk_ts = only.1;
                let chunks = if im.index_type.eq_ignore_ascii_case("BMP") {
                    // Rebuilt from the rows: the reference's chunk is the block and
                    // every dump extends it, while the port's spill files are per
                    // dump, so merging has to happen here. The id a record already
                    // named for a block is kept (`PopulateBMPIndexInner` and
                    // `DumpMemIndex` only *take* ids from `GetAndSetNextChunkID`).
                    let set = SegmentSet {
                        db_id: db_id.to_string(),
                        table_id: table_id.to_string(),
                        segments: Vec::new(),
                    };
                    let mut next_id = self.storage.catalog.take_next_chunk_id(
                        &set.db_id,
                        &set.table_id,
                        index_id as u64,
                        *segment,
                    )?;
                    // The bytes the seal just encoded, one image per dump: the
                    // reference's chunk **is** that image
                    // (`BMPHandler::SaveToPtr`), so nothing is rebuilt from the
                    // rows here.
                    let pending = bmp_pending.get(&(index_id as u64));
                    // A seal is the **only** source of a BMP chunk: its bytes
                    // are `BMPHandler::SaveToPtr`'s image, which is what the
                    // reference's chunk holds. So nothing to publish means
                    // nothing to write, whoever asked - a checkpoint (which
                    // never touches an index) or a reopen's rebuild (the chunks
                    // on disk already cover every row, so it seals nothing).
                    //
                    // The rows-derived form below is the one exception: a segment
                    // with **no** chunk at all, an index that has never been
                    // dumped. Deriving chunks over an existing family rewrote each
                    // recorded id with the block partition instead of the BMP's
                    // own document offsets, and a query lost the postings the
                    // wider chunk held (`test_mem_bmp`: seven `4`s became five;
                    // a reopen of a 35-row table wrote five 7-row chunks over the
                    // three the dumps had produced).
                    if pending.is_none_or(|chunks| chunks.is_empty())
                        && recorded_chunks
                            .iter()
                            .any(|(id, chunks)| id == segment && !chunks.is_empty())
                    {
                        continue;
                    }
                    if let Some(pending) = pending.filter(|chunks| !chunks.is_empty()).cloned() {
                        let segment = *segment;
                        let existing = existing_chunks.clone();
                        let (chunks, failed) = crate::scheduler::scheduler()
                            .spawn_blocking(move || {
                                publish_bmp_chunks(
                                    &seg_dir,
                                    &pending,
                                    segment,
                                    &existing,
                                    &mut next_id,
                                )
                            })
                            .await;
                        if !failed.is_empty() {
                            // Put the images nothing could write back at the
                            // **front** of the index's queue, so the next seal
                            // publication tries again: the queue they came from
                            // was drained, and a chunk with no record is lost
                            // rows once the process restarts.
                            let key = self.table_key(table);
                            if let Some(shared) = self
                                .tables
                                .lock()
                                .unwrap()
                                .get(&key)
                                .and_then(|e| e.sparse.get(&(index_id as u64)))
                                .cloned()
                            {
                                let mut guard = shared.write().unwrap_or_else(|p| p.into_inner());
                                let mut requeued = failed;
                                requeued.append(&mut guard.pending);
                                guard.pending = requeued;
                            }
                        }
                        chunks
                    } else {
                        let by_segment = self
                            .sparse_rows_by_block(table, &im.column, crate::index_block_size(im))
                            .remove(segment)
                            .unwrap_or_default();
                        let segment = *segment;
                        let bound = crate::sparse_declared_bound(&declared).unwrap_or(0);
                        let width = crate::sparse_idx_width(&declared);
                        let block_size = crate::index_block_size(im);
                        let existing = existing_chunks.clone();
                        crate::scheduler::scheduler()
                            .spawn_blocking(move || {
                                publish_bmp_chunks_from_rows(
                                    &seg_dir,
                                    by_segment,
                                    segment,
                                    bound,
                                    width,
                                    block_size,
                                    &existing,
                                    &mut next_id,
                                )
                            })
                            .await?
                    }
                } else if im.index_type.eq_ignore_ascii_case("PLAID") {
                    // `PopulatePlaidIndexInner` / `DumpSegmentMemIndex`'s
                    // `kPLAID`: the built memory index is dumped into the chunk
                    // the record names. `write_plaid_index` appends only the
                    // rows past the chunks already on disk, so the create-index
                    // publish writes the first chunk and a later dump the rest.
                    let before = catalog::layout::read_index_chunks(
                        self.storage.catalog.store().as_ref(),
                        &db_id.to_string(),
                        &table_id.to_string(),
                        &index_id.to_string(),
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .find(|(s, _)| *s == *segment)
                    .map(|(_, chunks)| chunks.len())
                    .unwrap_or(0);
                    let _ = self.seal_index_tail(table, im, None, None, false).await;
                    catalog::layout::read_index_chunks(
                        self.storage.catalog.store().as_ref(),
                        &db_id.to_string(),
                        &table_id.to_string(),
                        &index_id.to_string(),
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .find(|(s, _)| *s == *segment)
                    .map(|(_, chunks)| chunks)
                    .map(|chunks| {
                        // Only the chunks this publish could have written are
                        // stamped; the earlier ones keep their own ts.
                        chunks
                            .into_iter()
                            .skip(before)
                            .map(|(id, info)| IndexChunk {
                                chunk_id: id as u32,
                                base_name: info.base_name.clone(),
                                base_row_id: info.base_row_id,
                                row_count: info.row_count,
                                term_count: info.term_count,
                                index_size: info.index_size,
                                commit_ts: chunk_ts,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
                } else if im.index_type.eq_ignore_ascii_case("SMVE")
                    || im.index_type.eq_ignore_ascii_case("EMVB")
                {
                    // These two write their chunk through their own file worker
                    // in the reference (`smve_index_file_worker`,
                    // `emvb_index_file_worker`), but the file name is still
                    // `chunk_{id}.idx` with the id `GetAndSetNextChunkID` hands
                    // out (`ChunkIndexMeta::IndexFileName`) - never a literal
                    // `chunk_0`, which two dumps would share.
                    let mut existing: Vec<(u64, catalog::layout::ChunkInfo)> = recorded_chunks
                        .iter()
                        .find(|(seg, _)| seg == segment)
                        .map(|(_, chunks)| chunks.clone())
                        .unwrap_or_default();
                    existing.sort_by_key(|(id, info)| (info.base_row_id & 0xffff_ffff, *id));
                    let mut coverage = 0u64;
                    let mut chain_ok = true;
                    for (_, info) in &existing {
                        if info.base_row_id & 0xffff_ffff != coverage {
                            chain_ok = false;
                            break;
                        }
                        coverage = coverage.saturating_add(info.row_count);
                    }
                    let requested_start = if chain_ok && existing.len() < SMVE_MAX_DELTA_CHUNKS {
                        usize::try_from(coverage).unwrap_or(usize::MAX)
                    } else {
                        0
                    };
                    let Some((bytes, actual_start, count)) = self
                        .multivector_chunk(
                            table,
                            index_id as u64,
                            &im.index_type,
                            *segment,
                            requested_start,
                        )
                        .await
                    else {
                        continue;
                    };
                    if count == 0 {
                        continue;
                    }
                    let set = SegmentSet {
                        db_id: db_id.to_string(),
                        table_id: table_id.to_string(),
                        segments: Vec::new(),
                    };
                    let seg_shift = u64::from(*segment) << 32;
                    let (chunk_id, base_row_id, chunk_row_count) = if actual_start == 0 {
                        let chunk_id = if let Some((id, _)) = existing.last() {
                            *id as u32
                        } else {
                            self.storage.catalog.take_next_chunk_id(
                                &set.db_id,
                                &set.table_id,
                                index_id as u64,
                                *segment,
                            )?
                        };
                        let superseded: Vec<u32> = existing
                            .iter()
                            .filter(|(id, _)| *id != u64::from(chunk_id))
                            .map(|(id, _)| *id as u32)
                            .collect();
                        if !superseded.is_empty() {
                            spann_superseded.push((
                                im.name.clone(),
                                *segment,
                                superseded,
                                chunk_ts,
                            ));
                        }
                        (chunk_id, seg_shift, count)
                    } else {
                        let chunk_id = self.storage.catalog.take_next_chunk_id(
                            &set.db_id,
                            &set.table_id,
                            index_id as u64,
                            *segment,
                        )?;
                        (
                            chunk_id,
                            seg_shift | (actual_start as u64 & 0xffff_ffff),
                            count,
                        )
                    };
                    let index_size = bytes.len() as u64;
                    if Self::publish_chunk_file(
                        seg_dir.join(format!("chunk_{chunk_id}.idx")),
                        bytes,
                    )
                    .await
                    .is_err()
                    {
                        continue;
                    }
                    vec![IndexChunk {
                        chunk_id,
                        base_name: String::new(),
                        base_row_id,
                        row_count: u64::from(chunk_row_count),
                        term_count: 0,
                        index_size,
                        commit_ts: chunk_ts,
                    }]
                } else if im.index_type.eq_ignore_ascii_case("SPANN") {
                    // An operator cancel is taken at the segment boundary: the
                    // chunk being written is dropped unrecorded, so the old
                    // chain keeps answering and the next pass retries.
                    if self.spann_stats(index_id as u64).take_cancel() {
                        continue;
                    }
                    // A sealed
                    // segment is immutable, so a live chunk that already covers
                    // this segment's live rows **and was built with the catalog's
                    // options** is still the answer, and rebuilding it would only
                    // re-derive the same tree.
                    //
                    // The row count catches a delete (it lowers the live count)
                    // and a compaction (which renames the segment, leaving it
                    // without a chunk); the header catches an option change,
                    // which is the one case where the rows are identical but the
                    // tree is not.
                    // A segment whose **mem index** still holds rows is never
                    // reusable: the count test above cannot see an insert that a
                    // delete balanced (8192 rows in, 8192 out leaves the live
                    // count where the chunk left it), and reusing the chunk then
                    // publishes nothing - so the caller's "the dump cleared the
                    // mem index" never happens and the tail grows without bound.
                    // A row id names its segment in the high half
                    // (`seq = segment << 32 | offset`), so this is a scan of the
                    // (row-bounded) mem list, not of the table.
                    let pending_in_segment = {
                        let tables = self.tables.lock().unwrap();
                        tables
                            .get(&self.table_key(table))
                            .and_then(|entry| entry.spann_mem.get(&(index_id as u64)))
                            .is_some_and(|tail| tail.has_segment(*segment))
                    };
                    let opts = crate::spann_mem::options_from(&im.options).ok();
                    // The rows written since the last dump. When there are any,
                    // this checkpoint publishes *them* as a delta chunk instead of
                    // rebuilding the segment's tree.
                    let tail = {
                        let tables = self.tables.lock().unwrap();
                        tables
                            .get(&self.table_key(table))
                            .and_then(|entry| entry.spann_mem.get(&(index_id as u64)))
                            .cloned()
                    };
                    let pending_rows = tail.as_ref().map(|tail| tail.len()).unwrap_or(0);
                    // The segment's chunks, **newest first**: what a delta
                    // extends, and what the reuse test asks for coverage.
                    let mut live_chunks =
                        self.live_chunk_files(table, &im.name, *segment, &seg_dir);
                    live_chunks.sort_by_key(|a| std::cmp::Reverse(a.0));
                    // The chain that is already answering, if the handle holds one
                    // for this segment with exactly these chunks. Re-opening from
                    // the paths maps and validates every layer again - the base
                    // chunk is the same bytes it validated on the previous
                    // checkpoint - which is the per-layer cost of a dump.
                    let current = {
                        let tables = self.tables.lock().unwrap();
                        tables
                            .get(&self.table_key(table))
                            .and_then(|entry| entry.spann.get(&(index_id as u64)))
                            .and_then(|handle| match handle.as_ref() {
                                crate::spann_mem::SpannHandle::File(chains) => chains
                                    .iter()
                                    .find(|entry| entry.chain.segment() == *segment)
                                    .map(|entry| std::sync::Arc::clone(&entry.chain)),
                                crate::spann_mem::SpannHandle::Memory(_) => None,
                            })
                            .filter(|chain| chain.layers() == live_chunks.len())
                    };
                    let chain = current.or_else(|| {
                        let opts = opts.as_ref()?;
                        let paths: Vec<std::path::PathBuf> =
                            live_chunks.iter().map(|(_, path)| path.clone()).collect();
                        if paths.is_empty() {
                            return None;
                        }
                        storage::knn_index::spann::ChunkChain::open(&paths, opts)
                            .ok()
                            .map(std::sync::Arc::new)
                    });
                    // Rows the chain covers, from the **directories**: after a
                    // delta the newest chunk holds a few pages, so "the newest
                    // chunk's row count" can no longer stand for the segment.
                    let covered = chain.as_ref().map(|chain| chain.len()).unwrap_or(0);
                    // The header check still runs against the newest chunk - it is
                    // the one whose metric/encode/seed the query path will use.
                    let header_ok = live_chunks.first().is_some_and(|(_, path)| {
                        opts.as_ref().is_some_and(|opts| {
                            storage::knn_index::spann::read_header(path).is_ok_and(|h| {
                                h.metric == opts.metric
                                    && h.encode == opts.encode
                                    && h.seed == opts.seed
                            })
                        })
                    });
                    // `>=`, not `==`: `seg_rows` counts the column's rows, so a
                    // chain may still hold a row the column no longer does (its
                    // layer is live until a rebuild), and covering a removed row
                    // costs a tombstone check, not a wrong answer. A chain that
                    // covers *fewer* rows than the column holds is a gap, and only
                    // a rebuild closes it.
                    // Reuse is a statement about **pages**: the chain covers the
                    // segment and this build can read it. A deleted row is a
                    // tombstone the query path filters; reclaiming it is a
                    // rebuild, and rebuilds are compaction's job - the checkpoint
                    // does not scan the delete journal to find garbage, or every
                    // flush would pay `O(deletes)` to decide nothing new.
                    // A forced pass (compaction) rebuilds regardless of reuse:
                    // "the pages are current" is not the question it is asking.
                    let reusable = !force_rebuild
                        && pending_rows == 0
                        && !pending_in_segment
                        && covered as u64 >= *seg_rows
                        && header_ok;
                    if reusable {
                        // Nothing to publish: the catalog already lists the chain
                        // that covers this segment.
                        continue;
                    }
                    // The tree is rebuilt from the column and the chunk describes
                    // one snapshot of the segment, so a dump always makes the
                    // index cover every live row again.
                    let set = SegmentSet {
                        db_id: db_id.to_string(),
                        table_id: table_id.to_string(),
                        segments: Vec::new(),
                    };
                    let chunk_id = self.storage.catalog.take_next_chunk_id(
                        &set.db_id,
                        &set.table_id,
                        index_id as u64,
                        *segment,
                    )?;
                    let path = seg_dir.join(format!("chunk_{chunk_id}.idx"));
                    // The snapshots this rebuild replaces. They keep their bytes
                    // until `cleanup_index_chunks` runs, and going through
                    // `deprecate_chunks` is what keeps a reader that already mapped
                    // one of them valid: the marker only removes the record.
                    let superseded: Vec<u32> =
                        live_chunks.iter().map(|(id, _)| *id as u32).collect();
                    // A segment with no chunk yet (`CREATE INDEX`, or the first
                    // checkpoint) needs the full build. So does one whose chain is
                    // at the cap: a further delta is one more tree per query probe,
                    // and the rebuild is what retires the chain. `pending_rows == 0`
                    // means nothing is new, so a rebuild at that point is there to
                    // shrink (a delete lowered the live count) or to fold.
                    // The layer cap is the operator's `max_open_chunks_per_index`
                    // - the same knob the optimize pass reads - so the number
                    // `SHOW INDEX` prints is the number that decides a rebuild.
                    // A floor of two keeps a delta chain possible at all.
                    let max_layers = self.max_open_chunks_per_index().max(2);
                    let over_cap = live_chunks.len() >= max_layers;
                    // A rebuild is `O(rows · log(rows/max) · dims)` - minutes on
                    // a large segment - so it does not run inside the checkpoint
                    // that noticed it: the chain keeps answering, and the
                    // optimize pass (a background task) does the rebuild off the
                    // request path. Only a chain that covers **fewer** rows than
                    // the column holds is rebuilt here: there is no new row to
                    // publish as a delta, so deferring would leave the gap open.
                    let gap = (covered as u64) < *seg_rows;
                    // A chunk this build cannot read (another format version,
                    // another metric/encode/seed) is the third state that needs a
                    // full rewrite: `header_ok` was computed above, and it is
                    // exactly what `NeedsRebuild` reports for a version bump.
                    let stale = !header_ok;
                    if !force_rebuild
                        && chain.is_some()
                        && !gap
                        && (over_cap || stale)
                        && self.submit_spann_rebuild(table, table_id, &im.name, chunk_ts)
                    {
                        // Nothing to publish this pass: the old chain answers
                        // until the background rebuild installs the new one.
                        continue;
                    }
                    let rebuild = force_rebuild || chain.is_none() || pending_rows == 0 || over_cap;
                    let mut installed: Option<std::sync::Arc<crate::spann_mem::FileChain>> = None;
                    // An asynchronous build hands the rebuild to the background
                    // task and returns: the segment stays uncovered, the exact
                    // scan answers it, and the chain appears when the task
                    // finishes. Only the **first** build takes this path - a
                    // checkpoint's delta is cheap and stays inline.
                    if rebuild
                        && !force_rebuild
                        && chain.is_none()
                        && self
                            .context
                            .spann_async_build
                            .load(std::sync::atomic::Ordering::Relaxed)
                        && self.submit_spann_rebuild(table, table_id, &im.name, chunk_ts)
                    {
                        continue;
                    }
                    let (base_offset, row_count, index_size) = if rebuild {
                        // `spann_build_progress`: 0 is idle, non-zero is "a
                        // segment is being streamed". The build is a single
                        // call into the index crate, so this is the granularity
                        // an operator can act on - and `SHOW INDEX` reporting a
                        // stuck build is what makes a cancel useful.
                        let stats = self.spann_stats(index_id as u64);
                        stats.set_build_progress(1);
                        let table = table.to_owned();
                        let column = im.column.clone();
                        let options = im.options.clone();
                        let segment = *segment;
                        let path = path.clone();
                        let built = self
                            .flush_leaf(move |engine| {
                                storage::format::create_dir_all_synced(&seg_dir)
                                    .map_err(|e| Error::io(&seg_dir, e))?;
                                Ok(engine.spann_chunk(&table, &column, &options, segment, &path))
                            })
                            .await;
                        stats.set_build_progress(0);
                        let Ok(Some((size, covered_rows))) = built else {
                            continue;
                        };
                        (0, covered_rows, size)
                    } else {
                        let mut previous = recorded_chunks
                            .iter()
                            .find(|(s, _)| s == segment)
                            .map(|(_, entries)| entries.clone())
                            .unwrap_or_default();
                        let prefix = match crate::engine::index_build::chunk_prefix(
                            *segment,
                            &mut previous,
                            *seg_rows,
                        ) {
                            Ok(prefix) if prefix < *seg_rows => prefix,
                            Ok(_) => continue,
                            Err(reason) => {
                                common::log_error!("SPANN dump: {table}.{} segment {segment}: {reason}; skipping delta", im.name);
                                continue;
                            }
                        };
                        // §5.2-b/§5.3/§5.4: the rows written since the last dump
                        // are assigned into the tree the chain already holds (one
                        // descent, one leaf page each), leaves that crossed the
                        // size limit split against their **published** pages, and
                        // only the pages that changed are written.
                        let Some(tail) = &tail else { continue };
                        let Some(chain) = chain.as_ref() else {
                            continue;
                        };
                        let Some(opts) = opts.clone() else {
                            continue;
                        };
                        let Some(ci) = self
                            .table_schema(table)
                            .ok()
                            .and_then(|schema| schema.iter().position(|name| name == &im.column))
                        else {
                            continue;
                        };
                        // The new rows may still be in the append buffer, where
                        // the mapped column source refuses to answer
                        // (`vector_column` returns `None` for a buffered
                        // table). `BlockCursor::vectors` is the read the exact
                        // rescoring of a query uses: one decode per block the ids
                        // touch, and the buffer's text parsed for the rows that
                        // have no block yet.
                        let Some((dim, element_type)) = self
                            .column_types(table)
                            .ok()
                            .and_then(|types| types.get(ci).cloned())
                            .and_then(|decl| crate::blocks::embedding_shape(&decl))
                        else {
                            continue;
                        };
                        // The ids this segment's delta covers: its own rows that
                        // are not already dead. Another segment's rows stay
                        // `uncovered` (the tail is one tree for the whole index)
                        // until their own dump, and a deleted-before-publish row
                        // is skipped because a delete is a tombstone, not an
                        // un-append - re-inserting it would undo the delete.
                        let segment_base = u64::from(*segment) << 32;
                        let suffix = segment_base + prefix..segment_base + *seg_rows;
                        let ids: Vec<_> = tail
                            .row_ids()
                            .into_iter()
                            .filter(|id| suffix.contains(id))
                            .collect();
                        let Some(&last) = ids.last() else { continue };
                        let end_offset = u64::from(last as u32) + 1;
                        // The tree is **not** materialised: the pages are read
                        // through the chain as the descent visits them and
                        // dropped again under the byte budget, so a checkpoint
                        // of a few thousand rows into a 62k-partition segment
                        // allocates its own working set and not the directory.
                        let (delta, dirty, moved) = {
                            let mut tree = match index::spann::page_tree::PageTree::new(
                                dim,
                                opts.clone(),
                                index::spann::quantize::Rotation::new(dim, opts.seed),
                                chain.as_ref(),
                                u64::from(chain.root()),
                                chain.max_key() + 1,
                                self.spann_page_budget(),
                                self.spann_dirty_budget(),
                            ) {
                                Ok(tree) => tree,
                                Err(_) => continue,
                            };
                            let Ok(cursor) = self.block_cursor(table) else {
                                continue;
                            };
                            // `vectors` returns **owned** `f32` vectors, so asking it
                            // for a whole segment is `dim x 4` per row of peak heap -
                            // 6 KB at 1536d, six gigabytes at a million rows. Batches
                            // bound that to one batch, and the fixups read their rows
                            // back one at a time instead of keeping the segment.
                            const INSERT_BATCH: usize = 2048;
                            let cursor = std::cell::RefCell::new(cursor);
                            let lookup = |id: u64| -> Option<Vec<f32>> {
                                let mut cursor = cursor.borrow_mut();
                                cursor
                                    .vectors(ci, dim, element_type, &[id])
                                    .ok()?
                                    .pop()
                                    .map(|(_, vector)| vector)
                            };
                            let mut moved = 0u64;
                            let mut pending = ids.iter().copied().peekable();
                            let mut refused = false;
                            // The catalog counts physical slots. Read the entire proposed
                            // range, including live vectors absent from the tail snapshot.
                            'insert: for first in (prefix..end_offset).step_by(INSERT_BATCH) {
                                let stop = (first + INSERT_BATCH as u64).min(end_offset);
                                let batch: Vec<_> =
                                    (segment_base + first..segment_base + stop).collect();
                                let Ok((rows, complete)) = cursor.borrow_mut().vectors_checked(
                                    ci,
                                    dim,
                                    element_type,
                                    &batch,
                                ) else {
                                    refused = true;
                                    break;
                                };
                                if !complete {
                                    // A live slot in the proposed covered range
                                    // could not be read (missing block, decode
                                    // failure, malformed buffered cell). NULL
                                    // and deleted slots do not clear `complete`;
                                    // this path refuses the delta so the covered
                                    // prefix cannot advance over a live vector
                                    // absent from the chain.
                                    common::log_warn!(
                                        "spann: delta for segment {segment} refused: live vector in covered range could not be read"
                                    );
                                    refused = true;
                                    break;
                                }
                                for (seq, vector) in rows {
                                    let id = seq as u64;
                                    if tree.insert(id, &vector).is_err() {
                                        refused = true;
                                        break 'insert;
                                    }
                                    pending.next_if_eq(&id);
                                    moved += 1;
                                }
                                tree.run_fixups(Some(&lookup), 8);
                            }
                            // A refused delta leaves every pending row available for retry.
                            if refused || pending.peek().is_some() {
                                continue;
                            }
                            // Drain the fixups the last batch queued, then take the
                            // delta. `to_spann_delta` moves the slot columns out, so
                            // the peak here is one delta and not two.
                            tree.run_fixups(Some(&lookup), usize::MAX);
                            if !tree.is_dirty() {
                                continue;
                            }
                            let dirty: Vec<u32> =
                                tree.dirty_keys().iter().map(|key| *key as u32).collect();
                            let Some(delta) = tree.to_spann_delta() else {
                                continue;
                            };
                            (delta, dirty, moved)
                        };
                        let delta_path = path.clone();
                        let delta_segment = *segment;
                        let result = crate::scheduler::scheduler()
                            .spawn_blocking(move || {
                                storage::format::create_dir_all_synced(&seg_dir)?;
                                storage::knn_index::spann::write_dirty_to(
                                    &delta,
                                    &delta_path,
                                    delta_segment,
                                    &dirty,
                                )
                                .map_err(std::io::Error::other)
                            })
                            .await;
                        let Ok(size) = result else {
                            // The rows stay in the column, so the coverage check
                            // answers them through `uncovered` until the next
                            // checkpoint. Losing the tree is not losing the rows.
                            continue;
                        };
                        // The window between "the delta chunk is on disk" and "the
                        // catalog names it" is the one this path has to survive: a
                        // crash there leaves a file no record lists (cleanup sweeps
                        // it) and the rows in the column (the next checkpoint
                        // republishes them). `INFINITY_CRASH_SPANN_DELTA` makes that
                        // window reachable on purpose; `scripts/soak_kill9.sh` is
                        // its only caller. `abort` and not `exit`: the point is to
                        // die the way a `kill -9` does, with no destructors run.
                        if std::env::var_os("INFINITY_CRASH_SPANN_DELTA").is_some() {
                            eprintln!(
                                "spann: injected crash after writing chunk {chunk_id} \
                                 (segment {segment}) and before its record"
                            );
                            std::process::abort();
                        }
                        // §5.4's last step: the chain that now *includes* this
                        // layer has to cover the segment - every row once, no
                        // edge into a page no chunk holds, and exactly the rows
                        // the directories claim. A chain that fails is not
                        // recorded, so the old chain keeps answering and the rows
                        // this chunk would have carried stay `uncovered` (they
                        // are still in the column, so a query scores them
                        // exactly). Recording it would trade a slow query for a
                        // wrong one.
                        let Ok(layer) = storage::knn_index::spann::FileIndex::open(&path, &opts)
                        else {
                            continue;
                        };
                        let chain_after =
                            std::sync::Arc::new(chain.with_newest(std::sync::Arc::new(layer)));
                        // Directory work only: `len` sums the reachable leaves'
                        // member counts and `dangling` walks the child edges, so
                        // this costs partitions, not rows. `coverage()` would also
                        // read every leaf's slot page to look for a row in two
                        // leaves - a writer invariant the storage tests pin, and
                        // O(rows) page misses a checkpoint cannot pay.
                        let dangling = chain_after.dangling();
                        if !dangling.is_empty()
                            || chain_after.len() as u64 != covered as u64 + moved
                        {
                            common::log_warn!(
                                "spann: delta for segment {segment} refused: {} rows, \
                                 expected {}, dangling {dangling:?}",
                                chain_after.len(),
                                covered as u64 + moved,
                            );
                            self.spann_stats(index_id as u64).record_refused();
                            continue;
                        }
                        installed = Some(std::sync::Arc::new(crate::spann_mem::FileChain {
                            chain: chain_after,
                            covered: end_offset,
                        }));
                        (prefix, end_offset - prefix, size)
                    };
                    // The writer invariant "no row in two leaves" costs one slot
                    // read per row, which a delta cannot pay (the comment above
                    // the delta check explains it). A rebuild already streams
                    // the column, so it is the one place the check is
                    // affordable - behind a switch, because it doubles the
                    // rebuild's I/O. A duplicate here is a bug in the split
                    // path, and a `refused` counter is how it surfaces.
                    if rebuild && std::env::var_os("INFINITY_SPANN_VERIFY_COVERAGE").is_some() {
                        if let Some(opts) = opts.as_ref() {
                            if let Ok(layer) =
                                storage::knn_index::spann::FileIndex::open(&path, opts)
                            {
                                let chain = storage::knn_index::spann::ChunkChain::from_layers(
                                    vec![std::sync::Arc::new(layer)],
                                    opts,
                                );
                                let report = chain.coverage();
                                if !report.duplicates.is_empty() {
                                    eprintln!(
                                        "spann: segment {segment} rebuilt with {} rows in two \
                                         leaves: {:?}",
                                        report.duplicates.len(),
                                        &report.duplicates[..report.duplicates.len().min(8)]
                                    );
                                    self.spann_stats(index_id as u64).record_refused();
                                }
                            }
                        }
                    }
                    // `spann_rebuilds` / `spann_deltas`: which path this
                    // segment took, and how many dead rows it left behind (a
                    // rebuild reclaims them, a delta does not).
                    if rebuild {
                        // A rebuild drops the dead rows, so the gauge goes to
                        // zero: the tombstones stay in the delete journal until
                        // the next flush of that journal, but the tree no
                        // longer holds those rows.
                        self.spann_stats(index_id as u64).record_rebuild(0);
                    } else {
                        self.spann_stats(index_id as u64).record_delta(0);
                    }
                    // A delta leaves the older chunks of the segment live, so the
                    // chain keeps every row; only a rebuild supersedes them.
                    let superseded = if rebuild { superseded } else { Vec::new() };
                    // The new chunk is published below and is the one that has to
                    // survive; everything the segment listed before it is dead. The
                    // markers are written *after* the new record lands, so a crash in
                    // between leaves the old snapshot live rather than leaving the
                    // segment with none.
                    if !superseded.is_empty() {
                        spann_superseded.push((im.name.clone(), *segment, superseded, chunk_ts));
                    }
                    // A rebuild replaces the segment's answer wholesale, so the
                    // handle is dropped and lazily reloaded. A delta has the chain
                    // that now includes it in hand - installing that one is what
                    // keeps the next checkpoint (and the next query) from opening
                    // the same layers again.
                    if let Some(tail) = tail {
                        spann_tails.insert((index_id as u64, *segment), tail);
                    }
                    match installed {
                        Some(chain) => spann_install.push((index_id as u64, *segment, chain)),
                        None => spann_ready.push(index_id as u64),
                    }
                    vec![IndexChunk {
                        chunk_id,
                        base_name: String::new(),
                        base_row_id: (u64::from(*segment) << 32) | base_offset,
                        row_count,
                        term_count: 0,
                        index_size,
                        commit_ts: chunk_ts,
                    }]
                } else if im.index_type.eq_ignore_ascii_case("HNSW")
                    || im.index_type.eq_ignore_ascii_case("IVF")
                {
                    // Their dump transaction records physical row slots. File headers
                    // count vectors and cannot reconstruct a range containing NULLs.
                    continue;
                } else {
                    let deprecated = self.deprecated_chunk_ids(table, &im.name, *segment);
                    publish_chunk_files(&seg_dir, *seg_rows, *segment, &deprecated)
                };
                if chunks.is_empty() {
                    continue;
                }
                let chunks: Vec<_> = chunks
                    .into_iter()
                    .map(|c| IndexChunk {
                        commit_ts: chunk_ts,
                        ..c
                    })
                    .collect();
                if im.index_type.eq_ignore_ascii_case("BMP") {
                    // Defer mapping/installing until the chunk record commits:
                    // the previous flat/pending reader stays searchable if the
                    // catalog append below fails.
                    let chunk_dir = root.join(format!("idx_{index_id}/seg_{segment}"));
                    let paths: Vec<(u32, std::path::PathBuf)> = chunks
                        .iter()
                        .filter(|c| c.base_row_id >> 32 == u64::from(*segment))
                        .map(|c| {
                            (
                                (c.base_row_id & 0xffff_ffff) as u32,
                                chunk_dir.join(format!("chunk_{}.idx", c.chunk_id)),
                            )
                        })
                        .collect();
                    bmp_remap_requests.push((
                        self.table_key(table),
                        index_id as u64,
                        *segment,
                        paths,
                    ));
                }
                published.push(IndexSegment {
                    index_id: index_id as u64,
                    segment_id: *segment,
                    chunks,
                });
            }
        }
        if published.is_empty() {
            return Ok(());
        }
        // **Append**, never replace: the records a writer already published
        // under an id `GetAndSetNextChunkID` handed out are the chunk list, and
        // rewriting the whole list here would drop the ones whose ids differ
        // from the directory names this mirror happened to produce. Only a
        // chunk without a record is added (`AddNewChunkIndex1`).
        let set = SegmentSet {
            db_id: db_id.to_string(),
            table_id: table_id.to_string(),
            segments: Vec::new(),
        };
        for index in &published {
            let existing: std::collections::HashMap<u64, u64> = catalog::layout::read_index_chunks(
                self.storage.catalog.store().as_ref(),
                &set.db_id,
                &set.table_id,
                &index.index_id.to_string(),
            )
            .unwrap_or_default()
            .into_iter()
            .find(|(segment, _)| *segment == index.segment_id)
            .map(|(_, chunks)| {
                chunks
                    .into_iter()
                    .map(|(id, info)| (id, info.row_count))
                    .collect()
            })
            .unwrap_or_default();
            for chunk in &index.chunks {
                // A record that already exists is the chunk list; but the file
                // it names can have been rewritten in place, and then the
                // record's `row_count` is stale. A sparse dump reuses a block's
                // chunk id and grows the file from 100 to 200 rows, so treating
                // "the id is listed" as "the record is current" left the catalog
                // describing half the rows. Write when anything differs.
                if existing.get(&(chunk.chunk_id as u64)) == Some(&chunk.row_count) {
                    continue;
                }
                self.storage
                    .catalog
                    .append_index_chunk(&set, index, chunk)?;
                if let Some(tail) = spann_tails.get(&(index.index_id, index.segment_id)) {
                    tail.retire_range(chunk.base_row_id..chunk.base_row_id + chunk.row_count);
                }
            }
        }
        // Install mapped readers only after every chunk record has landed in the
        // catalog. A failed record append leaves the current flat/pending reader
        // searchable instead of exposing a mapped snapshot the catalog lost.
        for (key, index_id, segment, paths) in bmp_remap_requests {
            let shared = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(&key)
                    .and_then(|entry| entry.sparse.get(&index_id))
                    .cloned()
            };
            let Some(shared) = shared else {
                continue;
            };
            let width = {
                let guard = shared.read().unwrap_or_else(|p| p.into_inner());
                guard.width
            };
            let opened = crate::scheduler::scheduler()
                .spawn_blocking(move || {
                    paths
                        .into_iter()
                        .filter_map(|(first, path)| {
                            storage::bmp::BmpReader::open(&path, width)
                                .ok()
                                .map(|reader| (first, Arc::new(reader)))
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            if !opened.is_empty() {
                let mut guard = shared.write().unwrap_or_else(|p| p.into_inner());
                for (first, reader) in opened {
                    guard.install_mapped_reader(u64::from(segment), first, reader);
                }
            }
        }
        // The replacement is in the catalog now, so the snapshots it supersedes can
        // leave the segment's list: `Cleanup` deletes their bytes once no reader
        // holds them (`reclaim_deprecated_chunks`). One live chunk per segment is
        // then the invariant, which is why `merge_optimizable_indexes` needs no
        // SPANN branch - there is never a second chunk to fold.
        for (index_name, segment, superseded, ts) in spann_superseded {
            let _ = self.deprecate_chunks(table, &index_name, segment, &superseded, ts);
        }
        // The published chunks cover the rows the mem index was holding, and they
        // are the segment's tree now: the heap copy is exactly what a dump exists
        // to retire, so the handle is swapped for the mapped form here rather than
        // on the next query (`docs/SPANN_DESIGN.md` §6.4 - a checkpoint is where
        // the memory form hands over to the file form, as it is for HNSW).
        let mut spann_removed_heap = false;
        if !spann_install.is_empty() {
            let key = self.table_key(table);
            let mut tables = self.tables.lock().unwrap();
            if let Some(entry) = tables.get_mut(&key) {
                for (id, segment, chain) in std::mem::take(&mut spann_install) {
                    let Some(handle) = entry.spann.get(&id).cloned() else {
                        // Nothing mapped: the next query loads from the catalog,
                        // which already lists this chunk.
                        continue;
                    };
                    let crate::spann_mem::SpannHandle::File(chains) = handle.as_ref() else {
                        // A heap tree cannot answer for the chain the checkpoint
                        // just installed, and the tail rows it retired are no
                        // longer in the tail either. Drop the stale handle so
                        // the next query reloads the mapped chain from the
                        // catalog (which already lists this chunk) instead of
                        // answering short from the old heap snapshot.
                        entry.spann.remove(&id);
                        spann_removed_heap = true;
                        continue;
                    };
                    let mut chains = chains.clone();
                    match chains
                        .iter()
                        .position(|entry| entry.chain.segment() == segment)
                    {
                        Some(at) => chains[at] = chain,
                        None => chains.push(chain),
                    }
                    entry.spann.insert(
                        id,
                        std::sync::Arc::new(crate::spann_mem::SpannHandle::File(chains)),
                    );
                }
            }
        }
        if spann_removed_heap {
            self.refresh_memindex_charge(table);
        }
        if !spann_ready.is_empty() {
            let key = self.table_key(table);
            let mut ready = spann_ready;
            ready.sort_unstable();
            ready.dedup();
            for id in ready {
                if self.spann_lazy_load(table, id).await.is_some() {
                    continue;
                }
                // Nothing to map (every record of this pass failed to land): a
                // heap tree that no longer covers its segment would answer a
                // stale top-k, so it goes and the coverage check falls back to
                // the exact scan.
                let mut tables = self.tables.lock().unwrap();
                if let Some(entry) = tables.get_mut(&key) {
                    entry.spann.remove(&id);
                }
                drop(tables);
                self.refresh_memindex_charge(table);
            }
        }
        Ok(())
    }

    pub(crate) fn sparse_rows_by_block(
        &self,
        table: &str,
        column: &str,
        block_size: usize,
    ) -> std::collections::BTreeMap<
        u32,
        std::collections::BTreeMap<u64, Vec<storage::bmp::SparseDoc>>,
    > {
        let mut by_block = std::collections::BTreeMap::new();
        let Ok(schema) = self.table_schema(table) else {
            return by_block;
        };
        let Some(ci) = schema.iter().position(|c| c == column) else {
            return by_block;
        };
        let Ok(rows) = self.fetch_rows_with_ids_projected_all(table, ci) else {
            return by_block;
        };
        for (seq, cells) in rows {
            let Some(Value::Str(text)) = cells.get(ci) else {
                continue;
            };
            let entries: Vec<(i32, f32)> = crate::parse_sparse_str(text)
                .into_iter()
                .map(|(term, value)| (term as i32, value as f32))
                .collect();
            let row = seq as u64 & 0xffff_ffff;
            // The chunk is the **index's** block (`WITH (block_size = N)`,
            // `BMPAlg::block_fwd_`), not the table's 8192-row block storage
            // block. Dividing by 8192 put every one of `test_mem_bmp`'s 35 rows
            // in chunk 0, so the chunks' `base_row_id`s were all 0 and a
            // reopened index covered only the first 15 rows of them.
            let block_size = block_size.max(1) as u64;
            by_block
                .entry((seq >> 32) as u32)
                .or_default()
                .entry(row / block_size)
                .or_default()
                .push((row, entries));
        }
        by_block
    }

    /// Reads a table back from the C++ block layout.
    ///
    /// This is the interop direction §2.6.1 cares about: a `db_*/tbl_*/seg_*/`
    /// blk_*` directory written by the C++ engine (or by [`Self::write_blocks`])
    /// reconstructs the table. Values are inserted through the normal `INSERT`
    /// path, so declared types, defaults and indexes all behave as usual.
    pub async fn load_blocks(&self, table: &str) -> Result<usize> {
        let qualified = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&qualified)?
            .ok_or_else(|| Error::NotFound(format!("table '{qualified}'")))?;
        let (columns, rows) = self.read_blocks(table).await?;
        if rows.is_empty() {
            return Ok(0);
        }
        let mut values = Vec::with_capacity(rows.len());
        for row in &rows {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, v)| sql_literal(meta.types.get(i).map(String::as_str).unwrap_or(""), v))
                .collect();
            values.push(format!("({})", cells.join(",")));
        }
        let sql = format!(
            "INSERT INTO {qualified} ({}) VALUES {};",
            columns.join(", "),
            values.join(",")
        );
        // Awaited, not `execute_blocking`: this function is already `async`, and
        // the blocking adapter asserts it is off a runtime task - calling it
        // here would panic whenever `load_blocks` runs on a worker.
        self.execute(&sql).await?;
        Ok(rows.len())
    }

    /// Recovery on startup: restore every table's block mirror at the ids the
    /// mirror itself holds.
    ///
    /// Opening a directory is two sources of truth, exactly as in the
    /// reference: `RestoreTableCache` rebuilds the segments from the block
    /// metadata, then the WAL is replayed on top. The block metadata only
    /// records the rows a flush made durable — a crash right after an append
    /// leaves the block's `version` at the flushed count and the newer rows in
    /// the log — so the two have to be merged, not chosen between:
    ///
    /// * the replay already wrote the post-flush rows at their own ids, and
    /// * the mirror supplies the flushed ones, which are missing from the KV
    ///   store because their WAL records were truncated by the checkpoint.
    ///
    /// The restore therefore writes only the ids the store does not have, which
    /// also makes it idempotent: a cleanly closed directory restores nothing.
    /// A tombstoned slot is **not** written back - the block's `version` is what
    /// hides it, and a journal copy would make the two disagree on the next
    /// open (the ids still join the delete log, because a later rewrite re-marks
    /// the slot from there).
    ///
    /// A table whose columns the block format cannot express simply has no
    /// mirror; that (and only that) is skipped silently.
    /// Returns the newest timestamp the files carry: everything up to it is
    /// already in the blocks, so the WAL replay starts above it. The reference
    /// gets the same floor from its checkpoint record; with the row KV gone
    /// (plan C) the files are the only place it can come from.
    pub fn recover_blocks(&self) -> Result<u64> {
        Ok(self
            .recover_block_floors()?
            .values()
            .copied()
            .max()
            .unwrap_or(0))
    }

    /// The same rebuild, reported **per table**: the newest ts a table's block
    /// files already hold.
    ///
    /// A restart replays the WAL above this floor, and the floor has to be the
    /// table's own. One number for the whole engine is whatever the *fastest*
    /// table reached: a checkpoint that finished on table A raised it above
    /// rows table B still had only in its append buffer, and the replay skipped
    /// them - a tail of B lost at every reopen that raced a checkpoint
    /// (`ix_08: 238 rows after restart, expected 325`).
    pub fn recover_block_floors(&self) -> Result<std::collections::HashMap<String, u64>> {
        self.replay_block_floors(|_, _| true)
    }

    pub(crate) fn replay_block_floors(
        &self,
        mirrored: impl Fn(BlockId, u64) -> bool,
    ) -> Result<std::collections::HashMap<String, u64>> {
        Ok(self.replay_block_floors_with_ids(mirrored)?.0)
    }

    /// The same floors keyed both by the WAL's qualified table name (for
    /// append/delete replay) and by the stable `(db_id, table_id)` identity
    /// (so a patch frame still finds its table after a rename and never
    /// inherits another database's or a recreated table's floor).
    pub(crate) fn replay_block_floors_with_ids(
        &self,
        mirrored: impl Fn(BlockId, u64) -> bool,
    ) -> Result<(
        std::collections::HashMap<String, u64>,
        std::collections::HashMap<String, u64>,
    )> {
        let mut floors = std::collections::HashMap::new();
        let mut by_id = std::collections::HashMap::new();
        for meta in self.storage.catalog.list_tables()? {
            let floor = self.block_replay_floor(&meta.name, &mirrored)?;
            // The replay names a table the way the WAL does (`default_db.t`), so
            // the key has to be that form even when the catalog lists a bare one.
            let qualified = self.qualified_table(&meta.name);
            self.merge_legacy_table_row_revisions(&qualified)?;
            floors.insert(qualified.clone(), floor);
            let (db_name, _) = crate::engine::state::split_table_name(&qualified);
            let db_id = self.database_id(&db_name).to_string();
            by_id.insert(format!("{db_id}:{}", meta.id), floor);
        }
        Ok((floors, by_id))
    }

    /// Rebuilds a table's rows **and the append/delete journals** from its block
    /// files - the read side of the mirror, and what a restart has instead of a
    /// second KV.
    ///
    /// The reference keeps that history in the files themselves: a block's
    /// `version` holds one `create` per append (the transaction's ts and the
    /// cumulative row count) and one ts per deleted slot, and a sealed segment
    /// is the one it wrote a `fast_rough_filter` for. Rebuilding from those is
    /// what makes the port's checkpoint rewrite reproduce the same `version`
    /// bytes, and it is why `appends:`/`append_ts:`/`deletes:` do not have to be
    /// persisted anywhere the reference would not have them.
    pub(crate) fn restore_blocks(&self, table: &str) -> Result<u64> {
        self.block_replay_floor(table, &|_, _| true)
    }

    fn block_replay_floor(
        &self,
        table: &str,
        mirrored: &impl Fn(BlockId, u64) -> bool,
    ) -> Result<u64> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Ok(0);
        };
        let root = self.blocks_root();
        // A column the block format cannot express has no file, so this table
        // has nothing to restore. The types themselves are not needed: every
        // fact below comes from the blocks' `version` files.
        if meta.types.iter().any(|t| column_type_of(t).is_none()) {
            self.set_table_row_revisions(&table, Default::default());
            return Ok(0);
        }
        let blocks: Vec<BlockId> = self.visible_block_ids(&table);
        let mut revisions: std::collections::HashMap<u64, u64> = Default::default();
        let _writes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut appends: Vec<u64> = Vec::new();
        let mut append_ts: Vec<u64> = Vec::new();
        let mut appends_copy: Vec<u64> = Vec::new();
        let mut deletes: Vec<u64> = Vec::new();
        let mut delete_ts: Vec<u64> = Vec::new();
        let mut segment_rows: std::collections::BTreeMap<u32, u64> = Default::default();
        let mut segment_first_ts: std::collections::BTreeMap<u32, u64> = Default::default();
        let mut total = 0u64;
        let mut newest = 0u64;
        for id in &blocks {
            let rev_path = root
                .join(storage::definition::format::block_dir(
                    id.db_id,
                    id.table_id,
                    id.segment_id,
                    id.block_id,
                ))
                .join(super::patch::ROW_REVISIONS_FILE);
            self.load_block_row_revisions(&rev_path, &mut revisions)?;
            let Ok(block) = self.block_map(&table, &root, *id) else {
                continue;
            };
            let version = block.version();
            // Everything below comes from the `version` file alone: the
            // append boundaries, the row count and the tombstones are all
            // recorded there. Decoding the block's cells to find out how many
            // rows it holds read and rendered **every column of every row** -
            // on a 1M-row table that was most of the 30 s a reopen took.
            let row_count: usize = version
                .created
                .last()
                .map(|c| c.cumulative_row_count.max(0) as usize)
                .unwrap_or(0);
            let mut seen = 0u64;
            for create in version.created.iter() {
                let cumulative = create.cumulative_row_count.max(0) as u64;
                let added = cumulative.saturating_sub(seen);
                seen = cumulative;
                total += added;
                appends.push(total);
                append_ts.push(create.create_ts);
                appends_copy.push(0);
                // An import proves only that its own segment is durable. Its
                // timestamp cannot cover earlier buffered rows in other segments.
                if mirrored(*id, create.create_ts) {
                    newest = newest.max(create.create_ts);
                } else {
                    self.txn.observe_recovered_ts(create.create_ts);
                }
                segment_first_ts
                    .entry(id.segment_id)
                    .or_insert(create.create_ts);
            }
            *segment_rows.entry(id.segment_id).or_default() += row_count as u64;
            // `BlockVersion::Delete` keeps the cells and marks the slot, and
            // that mark is the whole tombstone - the block is the row's only
            // home, so nothing is written back to a row store.
            let base =
                ((id.segment_id as usize) << 32) | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY);
            for slot in 0..row_count.min(version.deleted.len()) {
                let ts = version.deleted.stamp(slot);
                if ts == 0 {
                    continue;
                }
                deletes.push((base + slot) as u64);
                delete_ts.push(ts);
                newest = newest.max(ts);
            }
        }
        // The journals are not written anywhere: they are derived from the same
        // files on demand (`Engine::ensure_journals`), which is why the port
        // needs no second KV. `segment_rows`/`segment_first_ts` only feed that
        // derivation now.
        //
        // A patch checkpoint whose fold was capped by a live reader leaves its
        // cells only in the WAL; the persisted floor caps this table's replay
        // floor so those Patch frames are not skipped as "already in blocks".
        self.set_table_row_revisions(&table, revisions);
        if let Some(cap) = self.load_table_patch_floor(&table)? {
            newest = newest.min(cap);
        }
        Ok(newest)
    }

    /// Applies the row commands a WAL replay found above the blocks' own floor:
    /// an append becomes rows in its block (`AppendInBlock`, with the frame's
    /// commit ts as the block's `create`), a delete becomes a mark on the slot
    /// the row occupies (`DeleteInBlock`).
    /// The reference's replay ends in exactly this shape - its `WalCmdAppendV2`
    /// carries the `DataBlock` that `AppendInBlock` writes - and it is why a
    /// recovered directory has no second copy of the rows anywhere.
    pub(crate) fn apply_replayed_rows(
        &self,
        appends: Vec<txn::ReplayedAppend>,
        deletes: Vec<txn::ReplayedDelete>,
        patches: Vec<txn::ReplayedPatch>,
    ) -> Result<()> {
        if appends.is_empty() && deletes.is_empty() && patches.is_empty() {
            return Ok(());
        }
        let mut order: Vec<String> = Vec::new();
        let mut rows: std::collections::HashMap<String, Vec<(usize, Vec<Value>)>> =
            Default::default();
        // Keep physical row order for the journal. COPY can put a later
        // segment on disk while earlier INSERTs still live only in the WAL.
        let mut recovered_batches: std::collections::HashMap<String, Vec<(usize, u64, u64)>> =
            Default::default();
        let mut on_disk_by_table: std::collections::HashMap<
            String,
            std::collections::HashSet<usize>,
        > = Default::default();
        // The schema each table went through, read once per table from the
        // catalog (see `Catalog::column_timeline`).
        let mut timelines: std::collections::HashMap<String, Vec<(u64, Vec<u64>)>> =
            Default::default();
        for append in &appends {
            let table = self.qualified_table(&append.table);
            // The frame names the table **id** it was written for. A snapshot
            // restore re-creates the table under a new id (and a dropped name
            // can come back the same way), so rows of a frame that names an
            // older id belong to a table that no longer exists - replaying them
            // appended the pre-restore rows on top of the restored ones.
            let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
                continue;
            };
            if append.table_id != u64::MAX && append.table_id != meta.id {
                continue;
            }
            // The ids the frame's cells belong to, and the ones the buffer
            // is positional against.
            let mut current_ids = meta.ids.clone();
            current_ids.sort_unstable();
            let timeline = timelines.entry(table.clone()).or_insert_with(|| {
                self.storage
                    .catalog
                    .column_timeline(&table)
                    .unwrap_or_default()
            });
            let frame_ids = ids_at(timeline, append.commit_ts, &current_ids);
            let types = meta.types.clone();
            // A row the block files already hold is not re-appended: the frame
            // may describe a commit that reached the blocks before the crash
            // (a DDL rewrite logs its rows and then writes them), and buffering
            // it again would show the row twice.
            let on_disk = match on_disk_by_table.entry(table.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let rows = self.read_blocks_including_deleted(&table)?;
                    entry.insert(rows.into_iter().map(|(seq, _)| seq).collect())
                }
            };
            // The cells are attributed to the ids the frame was written with,
            // **not** reordered onto the current schema: a cell whose column
            // was dropped since still belongs to that column, and a checkpoint
            // bounded before the DROP still has to write it
            // (`docs/ALTER_CHECKPOINT_RACE.md` §5). Reordering here discarded
            // it, which is what made a pre-DROP row read a value from the
            // wrong column once the buffer became columnar.
            // The frame's schema is resolved **once**: `schema_at` reads the
            // table, scans its column records and applies the drop markers, so
            // asking per row * per column turned a 65,536-row append into
            // 655,360 catalog reconstructions during recovery.
            let frame_schema = self
                .storage
                .catalog
                .schema_at(&table, append.commit_ts)
                .ok()
                .flatten();
            let frame_types: std::collections::HashMap<u64, String> = frame_schema
                .as_ref()
                .map(|m| m.ids.iter().copied().zip(m.types.iter().cloned()).collect())
                .unwrap_or_default();
            let live_types: std::collections::HashMap<u64, String> = current_ids
                .iter()
                .copied()
                .enumerate()
                .map(|(at, id)| (id, types.get(at).cloned().unwrap_or_default()))
                .collect();
            let mut attributed: Vec<(usize, std::collections::BTreeMap<u64, Value>)> =
                Vec::with_capacity(append.rows.len());
            // Typed FLOAT32 replay keeps the existing side-map fast path.
            let mut typed_vectors: Vec<(u64, usize, Vec<f32>)> = Vec::new();
            let declared_of = |id: &u64| -> String {
                frame_types
                    .get(id)
                    .cloned()
                    .or_else(|| live_types.get(id).cloned())
                    .unwrap_or_default()
            };
            match &append.rows {
                txn::ReplayedRows::Text(rows) => {
                    for (seq, text) in rows {
                        if on_disk.contains(&(*seq as usize)) {
                            continue;
                        }
                        let cells = common::row_text::split(text);
                        let mut placed: std::collections::BTreeMap<u64, Value> = Default::default();
                        for (at, id) in frame_ids.iter().enumerate() {
                            let Some(cell) = cells.get(at) else { break };
                            let declared = declared_of(id);
                            if let Ok(value) =
                                self.decode_cell(&table, &[declared], 0, cell.as_ref())
                            {
                                placed.insert(*id, value);
                            }
                        }
                        attributed.push((*seq as usize, placed));
                    }
                }
                txn::ReplayedRows::Typed { block, ranges } => {
                    if let Some(decoded) = storage::wal::block::to_data_block(block) {
                        let wal_columns = block;
                        let block = &decoded;
                        let held = block.row_count();
                        let columns: Vec<(u64, String, bool)> = frame_ids
                            .iter()
                            .enumerate()
                            .take(block.column_count())
                            .map(|(at_wal, id)| {
                                let declared = declared_of(id);
                                let wal_float32 = matches!(
                                    wal_columns[at_wal].data_type.type_info,
                                    storage::wal::ddl_def::TypeInfo::Embedding {
                                        element_type:
                                            storage::wal::ddl_def::EmbeddingDataType::Float,
                                        ..
                                    }
                                );
                                let embedding_float32 =
                                    crate::blocks::value_shape::embedding_shape(&declared)
                                        .map(|(_, code)| code == 6)
                                        .unwrap_or(false)
                                        && wal_float32;
                                (*id, declared, embedding_float32)
                            })
                            .collect();
                        let mut row = 0usize;
                        for (base, count) in ranges {
                            for offset in 0..*count {
                                let seq = base + offset;
                                let at_row = row;
                                row += 1;
                                if held > 0 && at_row >= held {
                                    continue;
                                }
                                if on_disk.contains(&(seq as usize)) {
                                    continue;
                                }
                                let mut placed: std::collections::BTreeMap<u64, Value> =
                                    Default::default();
                                for (at, (id, declared, embedding_float32)) in
                                    columns.iter().enumerate()
                                {
                                    let cell = block.get_value(at, at_row);
                                    if *embedding_float32 {
                                        if let Some(storage::data_block::BlockValue::Embedding(v)) =
                                            cell
                                        {
                                            typed_vectors.push((*id, seq as usize, v));
                                            placed.insert(*id, Value::Null);
                                        } else {
                                            placed.insert(
                                                *id,
                                                Self::replay_cell_value(cell, declared),
                                            );
                                        }
                                        continue;
                                    }
                                    let value = Self::replay_embedding_cell(
                                        &wal_columns[at],
                                        at_row,
                                        declared,
                                    )
                                    .unwrap_or_else(|| Self::replay_cell_value(cell, declared));
                                    placed.insert(*id, value);
                                }
                                attributed.push((seq as usize, placed));
                            }
                        }
                    }
                }
            }
            let Some((first, _)) = attributed.first() else {
                continue;
            };
            recovered_batches.entry(table.clone()).or_default().push((
                *first,
                attributed.len() as u64,
                append.commit_ts,
            ));
            // Straight into the columnar buffer, with the attribution the frame
            // gave: the live schema only supplies the defaults a row's own
            // schema could not.
            let live_defaults = self.table_defaults(&table).unwrap_or_default();
            // recover_mem_index fills the SPANN tail after replay, once the
            // buffered rows and the persisted chunk coverage are both known.
            {
                let mut tables = self.tables.lock().unwrap();
                let entry = tables.entry(self.table_key(&table)).or_default();
                entry.buffer_attributed_rows(attributed, &current_ids, &live_defaults);
                for (column_id, rows) in typed_vectors.into_iter().fold(
                    std::collections::BTreeMap::new(),
                    |mut acc, (id, seq, v)| {
                        acc.entry(id).or_insert_with(Vec::new).push((seq, v));
                        acc
                    },
                ) {
                    entry.pending_rows.put_vectors(column_id, rows);
                }
                entry.pending_bytes = entry.pending_rows.bytes();
                entry.note_write();
            }
            if !rows.contains_key(&table) {
                order.push(table.clone());
            }
        }
        for (table, batches) in recovered_batches {
            self.load_journals(&table, batches);
        }
        for delete in &deletes {
            let table = self.qualified_table(&delete.table);
            // A tombstone for an id the table no longer has (see the append
            // loop) cannot mark a row of the table that exists now.
            match self.storage.catalog.get_table_by_name(&table) {
                Ok(Some(meta)) if delete.table_id == u64::MAX || delete.table_id == meta.id => {}
                _ => continue,
            }
            let ids: Vec<usize> = delete.row_ids.iter().map(|id| *id as usize).collect();
            self.note_deleted_ids(&table, &ids);
            self.settle_delete_ts(&table, ids.len(), delete.commit_ts);
            if !rows.contains_key(&table) {
                order.push(table.clone());
            }
            rows.entry(table).or_default();
        }
        for table in order {
            let extra = rows.remove(&table).unwrap_or_default();
            self.refresh_block_mirror_extra(&table, &extra)?;
        }
        for patch in &patches {
            // An in-place update cell: the frame carries the rewritten row's
            // typed block and the column ids to take from it. The row is not
            // appended or deleted; the cell goes to the patch journal at the
            // frame's commit ts, exactly like the live bottom half does.
            //
            // Resolve by stable table identity when the frame carries one: a
            // table renamed after this frame was written no longer answers to
            // `patch.table`, and a different table may now own that old name.
            // Never let the old name redirect the patch to that other table.
            if patch.table_id == u64::MAX {
                continue;
            }
            let old_name = self.qualified_table(&patch.table);
            let db = old_name
                .split_once('.')
                .map(|(db, _)| db.to_string())
                .unwrap_or_else(|| self.current_db.lock().unwrap().clone());
            if self.database_id(&db).to_string() != patch.db_id {
                continue;
            }
            let Some(meta) = self
                .storage
                .catalog
                .tables_of_database(&db)
                .ok()
                .and_then(|tables| tables.into_iter().find(|t| t.id == patch.table_id))
            else {
                continue;
            };
            if meta.id != patch.table_id {
                continue;
            }
            let table = if meta.name.contains('.') {
                meta.name.clone()
            } else {
                format!("{db}.{}", meta.name)
            };
            let Some(block) = storage::wal::block::to_data_block(&patch.block) else {
                continue;
            };
            let declared: Vec<String> = patch
                .columns
                .iter()
                .map(|column_id| {
                    meta.ids
                        .iter()
                        .position(|id| id == column_id)
                        .and_then(|at| meta.types.get(at).cloned())
                        .unwrap_or_default()
                })
                .collect();
            let mut cells: Vec<(u64, u64, Value)> = Vec::new();
            for (row_index, row) in patch.row_ids.iter().enumerate() {
                if row_index >= block.row_count() {
                    break;
                }
                for (col_index, &column_id) in patch.columns.iter().enumerate() {
                    if col_index >= block.column_count() {
                        continue;
                    }
                    let declared_type = declared.get(col_index).map(String::as_str).unwrap_or("");
                    let value = patch
                        .block
                        .get(col_index)
                        .and_then(|column| {
                            Self::replay_embedding_cell(column, row_index, declared_type)
                        })
                        .unwrap_or_else(|| {
                            Self::replay_cell_value(
                                block.get_value(col_index, row_index),
                                declared_type,
                            )
                        });
                    cells.push((*row, column_id, value));
                }
            }
            self.note_patched_cells(&table, &cells, patch.commit_ts)?;
            let mut changed_names: Vec<String> = Vec::new();
            for &column_id in &patch.columns {
                if let Some(at) = meta.ids.iter().position(|id| *id == column_id) {
                    if let Some(name) = meta.columns.get(at) {
                        changed_names.push(name.clone());
                    }
                }
            }
            self.mark_secondary_indexes_stale_for_columns(&table, &changed_names)?;
        }
        Ok(())
    }

    /// A matching embedding slot from a WAL column's raw bytes, bypassing the
    /// f32-narrowing `to_data_block` decode.
    fn replay_embedding_cell(
        column: &storage::wal::block::BlockColumn,
        row: usize,
        declared: &str,
    ) -> Option<Value> {
        let (dim, elem) = embedding_shape(declared)?;
        let declared_type = crate::wal_bridge::data_type_of_text(declared)?;
        if column.data_type.logical_type != storage::wal::ddl_def::LogicalType::Embedding
            || column.data_type.type_info != declared_type.type_info
        {
            return None;
        }
        if column.nulls.contains(&(row as u32)) {
            return Some(Value::Null);
        }
        let storage::wal::block::ColumnValues::Embedding { data } = &column.values else {
            return None;
        };
        let width = storage::definition::format::embedding_size(elem, dim);
        let start = row.checked_mul(width)?;
        let bytes = data.get(start..start.checked_add(width)?)?;
        Some(Value::Embedding {
            dimension: dim,
            element_type: elem,
            bytes: bytes.to_vec(),
        })
    }

    /// One typed cell of a replayed frame as the `Value` the append buffer holds.
    ///
    /// Every arm has to be **exactly** what the old render-to-text-and-split
    /// round trip produced: the buffer is what a query sees before the next
    /// checkpoint, and what the checkpoint encodes back into the block.
    fn replay_cell_value(value: Option<storage::data_block::BlockValue>, declared: &str) -> Value {
        use storage::data_block::BlockValue;
        let Some(value) = value else {
            return Value::Null;
        };
        if let Some((dimension, element_type)) = embedding_shape(declared) {
            let column_type = column_type_of(declared).unwrap_or(10);
            let encode_text = |text: &str| match encode_value_with_shape(
                declared,
                Some((dimension, element_type)),
                column_type,
                text,
            ) {
                Ok(Some(bytes)) => Value::Embedding {
                    dimension,
                    element_type,
                    bytes,
                },
                Ok(None) => Value::Null,
                Err(_) => Value::Embedding {
                    dimension,
                    element_type,
                    bytes: vec![
                        0u8;
                        storage::definition::format::embedding_size(element_type, dimension,)
                    ],
                },
            };
            return match &value {
                BlockValue::Null => Value::Null,
                BlockValue::Embedding(vector) => Value::Embedding {
                    dimension,
                    element_type,
                    bytes: encode_embedding_f32(dimension, element_type, vector),
                },
                BlockValue::Str(text) => encode_text(text),
                other => encode_text(&txn::cell_text(other)),
            };
        }
        let keeps = keeps_cell_text(declared);
        let is_json = crate::engine::types::is_json_type(declared);
        if is_json {
            return match value {
                BlockValue::Null => Value::Null,
                BlockValue::Str(text) => Value::Str(text),
                other => Value::Str(txn::cell_text(&other)),
            };
        }
        match value {
            BlockValue::Null => Value::Null,
            // The typed frame distinguishes SQL NULL from a stored VARCHAR.
            BlockValue::Str(text) if keeps => Value::Str(text),
            BlockValue::Str(text) => parse_owned_value(text),
            BlockValue::Bool(v) => Value::Bool(v),
            BlockValue::TinyInt(v) => Value::Int(v as i64),
            BlockValue::SmallInt(v) => Value::Int(v as i64),
            BlockValue::Int32(v) => Value::Int(v as i64),
            BlockValue::Int(v) => Value::Int(v),
            // Keep the binary32 value widened to `f64` instead of rendering it
            // to text (which would parse "0.1" back as the f64 nearest 0.1,
            // not the f32 value the block stores).
            BlockValue::Float(v) => Value::Float(v as f64),
            BlockValue::Double(v) => Value::Float(v),
            other => {
                let text = txn::cell_text(&other);
                if keeps {
                    if text.eq_ignore_ascii_case("null") {
                        Value::Null
                    } else {
                        Value::Str(text)
                    }
                } else {
                    parse_owned_value(text)
                }
            }
        }
    }

    /// `NewTxn::AddColumnsData` (`new_txn_data_impl.cpp:1195`): every block the
    /// table already has gains one file per added column, filled with that
    /// column's default for the rows the block holds.
    ///
    /// The reference writes **only** the added columns' files
    /// (`AddColumnsDataInBlock` -> `NewCatalog::AddNewBlockColumn` plus the
    /// default fill) and leaves every other column file and the block's
    /// `version` untouched: `{column_id}.col` names the column **id**, ids are
    /// never recycled, so adding a column needs no rewrite and no renumbering.
    /// Re-encoding the whole block instead (what the port did) rewrote every
    /// existing column of every block, which is O(rows) work for an O(blocks)
    /// change and left the block's `version` different from the reference's.
    pub(crate) fn add_column_blocks(&self, table: &str) -> Vec<(u32, u16, usize, Option<usize>)> {
        let table = self.qualified_table(table);
        let mut out = Vec::new();
        let mut global_pos = 0usize;
        for (segment_id, seg_rows_total) in self.block_segment_row_counts(&self.table_key(&table)) {
            let block_count = (seg_rows_total as usize).div_ceil(DEFAULT_BLOCK_CAPACITY);
            for block_index in 0..block_count {
                let start = block_index * DEFAULT_BLOCK_CAPACITY;
                let end = (start + DEFAULT_BLOCK_CAPACITY).min(seg_rows_total as usize);
                // The bitmap coverage a rewrite of this block would use, so an
                // imported block keeps its import bitmap. It comes from the
                // append journal, which is derived from the block files under
                // the **current** schema: this read has to happen before the
                // DDL stages the new column.
                let bitmap_bits = self.block_bitmap_bits(&table, global_pos + start, end - start);
                out.push((segment_id, block_index as u16, end - start, bitmap_bits));
            }
            global_pos += seg_rows_total as usize;
        }
        out
    }

    /// Materialises a column the block does not have yet, with its default.
    ///
    /// `AddColumnsData` does this for every block that exists when the `ALTER`
    /// runs. A block the checkpoint writes afterwards, or one the block index
    /// did not know at the time, can still miss a column - and then every decode
    /// of it fails, because a current column without a file is not "empty", it
    /// is unreadable. Repairing it here (only files that are *absent*, never an
    /// existing value) is the same statement applied late.
    fn ensure_block_columns(
        &self,
        table: &str,
        meta: &catalog::TableMeta,
        id: BlockId,
    ) -> Result<()> {
        let Some(version) = self.read_block_version(id) else {
            return Ok(());
        };
        let rows = version
            .created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0);
        self.fill_missing_columns(table, meta, id, rows)
    }

    fn fill_missing_columns(
        &self,
        table: &str,
        meta: &catalog::TableMeta,
        id: BlockId,
        rows: usize,
    ) -> Result<()> {
        let root = self.blocks_root();
        if rows == 0 {
            return Ok(());
        }
        let dir = root.join(storage::definition::format::block_dir(
            id.db_id,
            id.table_id,
            id.segment_id,
            id.block_id,
        ));
        let missing: Vec<usize> = (0..meta.ids.len())
            .filter(|i| {
                !dir.join(storage::definition::format::column_file(meta.ids[*i]))
                    .exists()
            })
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "table '{table}': a column the block format cannot express"
                ))
            })?;
        let layouts: Vec<ColumnLayout> = meta
            .types
            .iter()
            .zip(&types)
            .map(|(t, ct)| {
                layout_of(t, *ct)
                    .ok_or_else(|| Error::Invalid(format!("no .col layout for column type '{t}'")))
            })
            .collect::<Result<_>>()?;
        let defaults = &meta.defaults;
        let columns = self.encode_block_columns(
            id.db_id,
            id.table_id,
            &missing
                .iter()
                .map(|i| meta.types[*i].clone())
                .collect::<Vec<_>>(),
            &missing.iter().map(|i| meta.ids[*i]).collect::<Vec<_>>(),
            &missing.iter().map(|i| types[*i]).collect::<Vec<_>>(),
            &missing.iter().map(|i| layouts[*i]).collect::<Vec<_>>(),
            &vec![
                missing
                    .iter()
                    .map(|i| match defaults.get(*i).and_then(|d| d.as_deref()) {
                        Some(d) => mirror_cell_text(&Value::from_literal(&default_literal(d))),
                        None => mirror_cell_text(&Value::Null),
                    })
                    .collect::<Vec<String>>();
                rows
            ],
            None,
        )?;
        self.drop_block_maps(meta.id);
        for (column, &i) in columns.iter().zip(&missing) {
            let dir = storage::definition::format::write_block_column(&root, id, column).map_err(
                |e| Error::Io {
                    path: root.clone(),
                    source: e,
                },
            )?;
            // The reference opens the outline even when the default fits inline.
            if is_var_buffer_type(types[i]) && column.outline.is_empty() {
                let path = dir.join(storage::definition::format::column_outline_file(
                    column.column_id,
                ));
                if !path.exists() {
                    storage::definition::format::write_synced(&path, b"")
                        .map_err(|e| Error::io(&path, e))?;
                }
            }
        }
        Ok(())
    }

    /// [`Self::add_column_files`] for an **async** caller (`ALTER TABLE ADD
    /// COLUMN`, whose commit effects run on a runtime worker).
    ///
    /// The gate is awaited rather than bridged with `block_on`: a `block_on` on
    /// a worker would park the very thread that has to make progress elsewhere
    /// in the same statement.
    pub(crate) async fn add_column_files_async(
        &self,
        table: &str,
        first: usize,
        blocks: &[(u32, u16, usize, Option<usize>)],
    ) -> Result<()> {
        let bottom = self.bottom_gate(table).lock_owned().await;
        let table = table.to_owned();
        let blocks = blocks.to_vec();
        self.flush_leaf(move |engine| {
            let _bottom = bottom;
            engine.add_column_files_inner(&table, first, &blocks)
        })
        .await
    }

    fn add_column_files_inner(
        &self,
        table: &str,
        first: usize,
        blocks: &[(u32, u16, usize, Option<usize>)],
    ) -> Result<()> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Ok(());
        };
        if first >= meta.types.len() {
            return Ok(());
        }
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| {
                column_type_of(t).ok_or_else(|| {
                    Error::Invalid(format!(
                        "column type '{t}' is not supported by the C++ block writer"
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let layouts: Vec<ColumnLayout> = meta
            .types
            .iter()
            .zip(&types)
            .map(|(t, ct)| {
                layout_of(t, *ct)
                    .ok_or_else(|| Error::Invalid(format!("no .col layout for column type '{t}'")))
            })
            .collect::<Result<_>>()?;
        let defaults = self.table_defaults(&table)?;
        // The cell text the mirror would write for the default: the same
        // `Value` -> text round trip a rewrite used, so the bytes match.
        let cells: Vec<String> = (first..meta.types.len())
            .map(|i| match defaults.get(i).and_then(|d| d.as_deref()) {
                Some(d) => mirror_cell_text(&Value::from_literal(&default_literal(d))),
                None => mirror_cell_text(&Value::Null),
            })
            .collect();
        let db_id = self.database_id_of(&table);
        let root = self.blocks_root();
        // The caller's list comes from the block index, which does not know a
        // block the checkpoint wrote but has not published yet. Such a block
        // would never get the new column file, and every later decode of it
        // fails (`{id}.col` missing is an error, not "the column is empty").
        // Take the union with what the directory holds.
        let mut work: Vec<(u32, u16, usize, Option<usize>)> = blocks.to_vec();
        let table_root = root
            .join(format!("db_{db_id}"))
            .join(format!("tbl_{}", meta.id));
        if let Ok(segments) = std::fs::read_dir(&table_root) {
            for segment in segments.flatten() {
                let name = segment.file_name().to_string_lossy().to_string();
                let Some(segment_id) = name
                    .strip_prefix("seg_")
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                let Ok(block_dirs) = std::fs::read_dir(segment.path()) else {
                    continue;
                };
                for block_dir in block_dirs.flatten() {
                    let name = block_dir.file_name().to_string_lossy().to_string();
                    let Some(block_id) = name
                        .strip_prefix("blk_")
                        .and_then(|s| s.parse::<u16>().ok())
                    else {
                        continue;
                    };
                    if work
                        .iter()
                        .any(|(s, b, _, _)| *s == segment_id && *b == block_id)
                    {
                        continue;
                    }
                    let id = BlockId {
                        db_id,
                        table_id: meta.id,
                        segment_id,
                        block_id,
                    };
                    let Some(version) = self.read_block_version(id) else {
                        continue;
                    };
                    let rows = version
                        .created
                        .last()
                        .map(|c| c.cumulative_row_count as usize)
                        .unwrap_or(0);
                    if rows == 0 {
                        continue;
                    }
                    work.push((segment_id, block_id, rows, None));
                }
            }
        }
        if work.is_empty() {
            // No segment: the column's catalog record is all there is to write
            // (`AddColumnsData` returns early on the same condition).
            return Ok(());
        }
        for (segment_id, block_index, rows, bitmap_bits) in &work {
            {
                let id = BlockId {
                    db_id,
                    table_id: meta.id,
                    segment_id: *segment_id,
                    block_id: *block_index,
                };
                self.drop_block_maps(meta.id);
                for (k, i) in (first..meta.types.len()).enumerate() {
                    let chunk: Vec<Vec<String>> =
                        (0..*rows).map(|_| vec![cells[k].clone()]).collect();
                    let columns = self.encode_block_columns(
                        db_id,
                        meta.id,
                        &meta.types[i..i + 1],
                        &meta.ids[i..i + 1],
                        &types[i..i + 1],
                        &layouts[i..i + 1],
                        &chunk,
                        *bitmap_bits,
                    )?;
                    let dir =
                        storage::definition::format::write_block_column(&root, id, &columns[0])
                            .map_err(|e| Error::Io {
                                path: root.clone(),
                                source: e,
                            })?;
                    // The reference opens an outline file for every
                    // variable-length column and aborts the read when it is
                    // missing, even when the file is empty.
                    if is_var_buffer_type(types[i]) {
                        let path = dir.join(storage::definition::format::column_outline_file(
                            meta.ids[i],
                        ));
                        if !path.exists() {
                            storage::definition::format::write_synced(&path, b"")
                                .map_err(|e| Error::io(&path, e))?;
                        }
                    }
                }
            }
        }
        self.invalidate_block_mirror(&table);
        Ok(())
    }

    /// The rows still in the append buffer have no block file yet, so
    /// `AddColumnsData` never reaches them (it walks the table's segments);
    /// the reference's block **buffer** gains the column instead. Append the
    /// default cell to each buffered row, so the mirror writes it with the
    /// block.
    pub(crate) fn patch_buffered_add_columns(&self, table: &str, ids: &[u64], defaults: &[Value]) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&key) else {
            return;
        };
        // Keyed by id, so this is one vector per new column rather than a
        // positional rewrite of every row: the buffer's other columns are not
        // touched at all.
        for (id, default) in ids.iter().zip(defaults) {
            entry.pending_rows.add_column(*id, default.clone());
        }
        entry.pending_bytes = entry.pending_rows.bytes();
    }

    /// The buffer half of `DropColumnsData`: the column is **retired by id**.
    ///
    /// Its cells stay until a checkpoint bounded at or after `retired_at` has
    /// run (`PendingRows::forget_retired_before`): a bound before the DROP
    /// still has to write that column, and this buffer is the only copy of the
    /// rows that never reached a block. Removing the cells here is what used to
    /// shift every later column one slot left.
    pub(crate) fn patch_buffered_drop_column(&self, table: &str, id: u64, retired_at: u64) {
        let key = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&key) else {
            return;
        };
        entry.pending_rows.retire(id, retired_at);
    }

    /// `Cleanup` for an `ALTER TABLE … DROP COLUMN`: removes the block column
    /// files the `drop|blk_col|` markers name.
    ///
    /// `DropColumnsData` writes one marker per block and leaves the file
    /// (`new_txn_data_impl.cpp:1403`); the reference never deletes the marker,
    /// only the file, and neither does this. The marker carries the column def
    /// the block had, so the id of the file to remove is in its key.
    pub(crate) fn remove_dropped_columns(&self, page: Vec<(Vec<u8>, Vec<u8>)>) {
        let root = self.blocks_root();
        let mut touched: Vec<u64> = Vec::new();
        for (k, _) in page {
            let key = String::from_utf8_lossy(&k).to_string();
            let Some(rest) = key.strip_prefix("drop|blk_col|") else {
                continue;
            };
            // `{db_id}/{table_id}/{segment_id}/{block_id}/{column_def}`
            let mut parts = rest.splitn(5, '/');
            let (Some(db), Some(table), Some(seg), Some(block), Some(def)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                continue;
            };
            // `{"column_id":N,"column_name":…}`
            let Some(id) = def
                .split("\"column_id\":")
                .nth(1)
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            let dir = root.join(format!("db_{db}/tbl_{table}/seg_{seg}/blk_{block}"));
            for name in [
                storage::definition::format::column_file(id),
                storage::definition::format::column_outline_file(id),
            ] {
                if dir.join(&name).exists() {
                    let _ = storage::chunk_store::remove_file(dir.join(&name));
                }
            }
            if let Ok(table_id) = table.parse::<u64>() {
                touched.push(table_id);
            }
        }
        touched.sort_unstable();
        touched.dedup();
        for table_id in touched {
            self.drop_block_maps(table_id);
        }
    }

    /// Whether `seq` names a row a delete may hide: a live slot of a visible
    /// block.
    ///
    /// The reference decides this from the block's `BlockOffset` and `version`;
    /// with the rows in the blocks there is no key to look up.
    /// Test-only, like the [`crate::EngineTxn`] `DELETE` path it serves.
    #[cfg(test)]
    pub(crate) fn row_is_present(&self, table: &str, seq: usize) -> bool {
        let table = self.qualified_table(table);
        // Every check below reads the engine's state *in place*: this runs once
        // per row of a bulk `DELETE`/`UPDATE`, and cloning the delete journal
        // and the append buffer per row made a 5k-row statement quadratic
        // (300 us/row against 16 us/row with nothing buffered).
        if self.is_deleted(&table, seq) {
            return false;
        }
        // A row a commit appended since the last checkpoint is in the table's
        // append buffer, not in a block file: it exists all the same
        // (`DeleteInBlock` addresses the same slot whether or not the block has
        // been written out yet).
        if self.pending_contains(&table, seq) {
            return true;
        }
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return false;
        };
        let id = BlockId {
            db_id: self.database_id_of(&table),
            table_id: meta.id,
            segment_id: (seq >> 32) as u32,
            block_id: ((seq & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY) as u16,
        };
        if !self.visible_block_ids(&table).contains(&id) {
            return false;
        }
        // The block's mapping is shared, so a bulk statement reads each
        // `version` file once instead of once per row.
        let Ok(block) = self.block_map(&table, &self.blocks_root(), id) else {
            return false;
        };
        let version = block.version();
        let slot = (seq & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY;
        if slot >= Self::visible_rows_of(version) {
            return false;
        }
        version.deleted.stamp(slot) == 0
    }

    /// Whether `seq` is in the table's append buffer. Scans it in place - no
    /// copy of the rows, which is what a per-row caller can afford.
    /// Test-only: reached only through [`Self::row_is_present`].
    #[cfg(test)]
    pub(crate) fn pending_contains(&self, table: &str, seq: usize) -> bool {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| entry.pending_rows.index_of(seq).is_some())
            .unwrap_or(false)
    }

    /// Whether the delete journal holds `seq`.
    ///
    /// One hash lookup into the journal's set. The journal itself is a `Vec`
    /// and used to be scanned here, which a bulk `DELETE`/`UPDATE` pays once
    /// per row (`row_is_present`) and made the statement quadratic in the
    /// journal's length.
    pub(crate) fn is_deleted(&self, table: &str, seq: usize) -> bool {
        self.deleted_set(table).contains(seq as u64)
    }

    /// The blocks a reader may see: the table's block index minus every segment
    /// a compaction deprecated, in `(segment, block)` order.
    ///
    /// This is the **only** place visibility is decided, so the scan, the
    /// per-block range and the row count cannot disagree. A compaction keeps
    /// the source segments' files and records and hides them with `drop|seg|…`
    /// alone, so a reader that misses the mark returns the merged rows *and*
    /// the source rows: 40,960 rows for a 32,768-row table.
    pub(crate) fn visible_block_ids(&self, table: &str) -> Vec<BlockId> {
        self.visible_block_ids_inner(table)
    }

    pub(crate) fn visible_block_ids_inner(&self, table: &str) -> Vec<BlockId> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Vec::new();
        };
        let db_id = self.database_id_of(&table);
        // Through the catalog, not the raw store: a compaction marks the
        // source segments inside its transaction, and a read afterwards must
        // see those marks even before the checkpoint writes them through.
        //
        // A mark only hides its segment from readers that started after it. A
        // compaction records the drops with its commit ts and publishes the
        // merged blocks afterwards, so a reader at an older ts - a query that was
        // already running - must keep the source segments: its full-text index
        // still names their rows, and hiding them turned every hit into a row
        // that could not be fetched (`0` rows on a table full of matches).
        // `u64::MAX` (a checkpoint, an index rebuild, `Cleanup`) applies them all.
        let read_ts = crate::read_ts();
        let mut dropped: std::collections::HashSet<u32> = self
            .storage
            .catalog
            .dropped_segments_with_ts(&db_id.to_string(), &meta.id.to_string())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, ts)| *ts <= read_ts)
            .map(|(segment, _)| segment)
            .collect();
        dropped.extend(self.deferred_import_segments(db_id, meta.id));
        let Some(index) = self.block_index_for(&table) else {
            return Vec::new();
        };
        let index = index.lock().unwrap();
        index
            .metas()
            .filter(|meta| !dropped.contains(&meta.id.segment_id))
            .map(|meta| meta.id)
            .collect()
    }

    pub(crate) fn read_block_version(&self, id: BlockId) -> Option<BlockVersionFile> {
        let dir = self
            .blocks_root()
            .join(storage::definition::format::block_dir(
                id.db_id,
                id.table_id,
                id.segment_id,
                id.block_id,
            ));
        // Mapped like every other block file: the delete section is 64 KiB per
        // block, and this is called per block by the scans that walk a table.
        let map =
            storage::mapped::MappedFile::open(dir.join(storage::definition::format::VERSION_FILE))
                .ok()?;
        let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> = std::sync::Arc::new(map);
        BlockVersionFile::decode_mapped(backing.as_ref().as_ref(), std::sync::Arc::clone(&backing))
            .ok()
    }

    /// The rows a block's `version` makes visible: its created rows minus the
    /// slots marked deleted (`BlockVersion::GetRowCount`).
    /// How many rows of `version` exist at `read_ts` (`cumulative_row_count` of
    /// the newest `create` the reader can see).
    pub(crate) fn created_at(version: &BlockVersionFile, read_ts: u64) -> usize {
        // Backwards, because the answer is the newest create that has landed -
        // and a mapped section reads each record in place, so walking from the
        // end touches only the ones this read_ts needed.
        (0..version.created.len())
            .rev()
            .filter_map(|index| version.created.get(index))
            .find(|c| c.create_ts <= read_ts)
            .map(|c| c.cumulative_row_count.max(0) as usize)
            .unwrap_or(0)
    }

    /// Whether slot `slot` of the block is visible at `read_ts`.
    pub(crate) fn slot_visible(
        version: &BlockVersionFile,
        slot: usize,
        created_at: usize,
        read_ts: u64,
    ) -> bool {
        if slot >= created_at {
            return false;
        }
        match version.deleted.stamp(slot) {
            0 => true,
            deleted => deleted > read_ts,
        }
    }

    pub(crate) fn visible_rows_of(version: &BlockVersionFile) -> usize {
        let created = version
            .created
            .last()
            .map(|c| c.cumulative_row_count.max(0) as usize)
            .unwrap_or(0);
        let deleted = (0..created.min(version.deleted.len()))
            .filter(|slot| version.deleted.stamp(*slot) != 0)
            .count();
        created.saturating_sub(deleted)
    }

    /// `create_ts` and `delete_ts` of every row the blocks hold, keyed by the
    /// row's storage sequence.
    ///
    /// The `version` file keeps one create record per append
    /// (`VersionCreate::cumulative_row_count` is the block-local extent that
    /// append reached) and one delete stamp per slot. That is exactly what the
    /// reference's `CREATE_TIMESTAMP()`/`DELETE_TIMESTAMP()` read
    /// (`BlockVersion::GetCreateTS`/`GetDeleteTS`, folded into
    /// `NewCatalog::GetCreateTSVector`): a row's create stamp is the commit ts
    /// of the append that wrote it, and `0` means "not deleted".
    ///
    /// A row the blocks do not hold (one still in the append buffer) is absent
    /// from the map; the caller decides what to answer for it.
    pub(crate) fn row_timestamps(
        &self,
        table: &str,
    ) -> std::collections::HashMap<usize, (u64, u64)> {
        let mut out = std::collections::HashMap::new();
        for id in self.visible_block_ids(table) {
            let Some(version) = self.read_block_version(id) else {
                continue;
            };
            let created = version
                .created
                .last()
                .map(|c| c.cumulative_row_count.max(0) as usize)
                .unwrap_or(0);
            let base = id.block_id as usize * DEFAULT_BLOCK_CAPACITY;
            // Walk the create records once: they are sorted by
            // `cumulative_row_count`, so a running index assigns each slot the
            // stamp of the append that reached past it.
            let mut record = 0usize;
            let mut extent = version
                .created
                .get(0)
                .map(|c| c.cumulative_row_count.max(0) as usize)
                .unwrap_or(0);
            for offset in 0..created {
                while offset >= extent {
                    record += 1;
                    match version.created.get(record) {
                        Some(next) => extent = next.cumulative_row_count.max(0) as usize,
                        None => break,
                    }
                }
                let create_ts = version
                    .created
                    .get(record)
                    .map(|c| c.create_ts)
                    .unwrap_or(0);
                let delete_ts = version.deleted.stamp(offset);
                out.insert(base + offset, (create_ts, delete_ts));
            }
        }
        out
    }

    /// Rows reserved in each segment, read off the blocks: a segment's extent is
    /// its last block's window end (`block * capacity + created`), deleted rows
    /// included - the reference keeps a block append-only, so its `version` says
    /// how far the segment was written even when slots were later marked.
    ///
    /// This is the layout a directory whose rows live only in the blocks still
    /// has: the allocator's in-memory map is empty after a restart, and the row
    /// journal holds nothing to derive it from.
    pub(crate) fn block_segment_row_counts(&self, table: &str) -> Vec<(u32, u64)> {
        let mut out: std::collections::BTreeMap<u32, u64> = Default::default();
        for id in self.visible_block_ids(table) {
            let Some(version) = self.read_block_version(id) else {
                continue;
            };
            let created = version
                .created
                .last()
                .map(|c| c.cumulative_row_count.max(0) as u64)
                .unwrap_or(0);
            let end = u64::from(id.block_id) * DEFAULT_BLOCK_CAPACITY as u64 + created;
            out.entry(id.segment_id)
                .and_modify(|e| *e = (*e).max(end))
                .or_insert(end);
        }
        out.into_iter().collect()
    }

    /// Segment extents for the SPANN uncovered-range probe, derived without
    /// decoding row values.
    ///
    /// The allocator's `segments` map is the normal runtime source. When it is
    /// absent (a directory opened without allocator history), `segment_row_counts`
    /// falls back to `fetch_rows_including_deleted`, an O(rows) walk that must
    /// not sit on every query probe; here the fallback reads block `version`
    /// metadata (created slots) and the append buffer's row-id extents instead.
    pub(crate) fn spann_probe_segment_extents(&self, table: &str) -> Vec<(u32, u64)> {
        let key = self.table_key(table);
        let tracked: Vec<(u32, u64)> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| {
                entry
                    .segments
                    .values()
                    .map(|segment| (segment.id, u64::from(segment.rows)))
                    .collect()
            })
            .unwrap_or_default();
        if !tracked.is_empty() {
            let mut tracked = tracked;
            tracked.sort_unstable();
            return tracked;
        }
        let mut counts: std::collections::BTreeMap<u32, u64> =
            self.block_segment_row_counts(&key).into_iter().collect();
        for (segment, rows) in self.buffered_segment_extents(&key) {
            counts
                .entry(segment)
                .and_modify(|extent| *extent = (*extent).max(rows))
                .or_insert(rows);
        }
        counts.into_iter().collect()
    }

    /// The rows the block mirror holds, in the very blocks a scan reads.
    ///
    /// The count follows the same visible set and the same `version` the scan
    /// decodes, so `count(*)`-style counters and a full scan of the same table
    /// cannot disagree - which they did while one side walked every block
    /// directory (deprecated segments included) and the other skipped the
    /// segments `drop|seg|…` had deprecated.
    ///
    /// A stale mirror answers nothing at all: after a compaction the merged
    /// segment is still only in the journal, and a number derived from the old
    /// files would describe rows that have moved.
    pub fn visible_row_count(&self, table: &str) -> Result<usize> {
        self.block_visible_row_count(table)
    }

    /// The rows the block files make visible, whether or not they are current.
    ///
    /// Counts written slots and pending row IDs without reading column values.
    pub(crate) fn block_visible_row_count(&self, table: &str) -> Result<usize> {
        let mut rows = 0usize;
        self.walk_visible_rows(table, |_| {
            rows += 1;
            Ok(())
        })?;
        Ok(rows)
    }

    /// The live row ids the scan would read, without decoding a single cell.
    ///
    /// Same walk as [`Self::block_visible_row_count`] - one function, so the
    /// two cannot disagree about which rows exist. The vector scan uses it to
    /// ask "which rows does the index not cover" (`docs/SPANN_DESIGN.md`
    /// §9.7): before this, an index that covered all but a handful of rows made
    /// the query decode the whole table.
    pub(crate) fn live_row_ids(&self, table: &str) -> std::collections::HashSet<usize> {
        let mut out = std::collections::HashSet::new();
        // The PG budget latches an error before each collection grows.
        // Preserve the infallible native entry point and discard partial ids.
        let scanned = self.walk_visible_rows(table, |seq| {
            materialization::reserve_elements::<usize>(1)?;
            out.insert(seq);
            Ok(())
        });
        scanned.map_or_else(|_| Default::default(), |()| out)
    }

    /// Sorted live row ids, cached for the current statement (whose read
    /// timestamp is fixed, so every mask in it sees the same population).
    pub(crate) fn cached_live_row_ids(&self, table: &str) -> Result<std::sync::Arc<Vec<usize>>> {
        let cache = crate::engine::state::query_cache_handle();
        if let Some(cache) = &cache {
            if let Some(rows) = cache.cached_live_rows(table) {
                return Ok(rows);
            }
        }
        let ids = self.live_row_ids(table);
        materialization::reserve_elements::<usize>(ids.len())?;
        let mut live: Vec<usize> = ids.into_iter().collect();
        live.sort_unstable();
        let live = std::sync::Arc::new(live);
        if let Some(cache) = &cache {
            cache.store_live_rows(table, std::sync::Arc::clone(&live));
        }
        Ok(live)
    }

    /// The live row ids inside the half-open `ranges` (sorted, non-overlapping):
    /// what a SPANN uncovered-range probe scores exactly.
    ///
    /// Unlike [`Self::live_row_ids`] this skips every block that does not
    /// intersect a range, so a gap of a thousand rows behind a sealed segment
    /// costs the blocks that hold those rows rather than the table.
    pub(crate) fn live_row_ids_in_ranges(&self, table: &str, ranges: &[(u64, u64)]) -> Vec<usize> {
        let mut out = Vec::new();
        if ranges.is_empty() {
            return out;
        }
        let scanned = self.walk_visible_rows_in(table, Some(ranges), |seq| {
            materialization::reserve_elements::<usize>(1)?;
            out.push(seq);
            Ok(())
        });
        scanned.map_or_else(|_| Default::default(), |()| out)
    }

    /// Hands every live row id of `table` to `sink`, in block then buffer order.
    ///
    /// The count answers the same question the scan does, so it is taken at the
    /// same timestamp - including which deletes have happened.
    fn walk_visible_rows(&self, table: &str, sink: impl FnMut(usize) -> Result<()>) -> Result<()> {
        self.walk_visible_rows_in(table, None, sink)
    }

    fn walk_visible_rows_in(
        &self,
        table: &str,
        ranges: Option<&[(u64, u64)]>,
        mut sink: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let in_ranges = |seq: u64| -> bool {
            match ranges {
                None => true,
                Some(ranges) => {
                    let at = ranges.partition_point(|(start, _)| *start <= seq);
                    at > 0 && seq < ranges[at - 1].1
                }
            }
        };
        let touches = |lo: u64, hi: u64| -> bool {
            match ranges {
                None => true,
                Some(ranges) => ranges.iter().any(|(start, end)| *start < hi && *end > lo),
            }
        };
        let read_ts = crate::read_ts();
        let deleted = self.tombstone_set_at(table, read_ts).unwrap_or_default();
        let key = self.table_key(table);
        let pending: Vec<usize> = {
            let tables = self.tables.lock().unwrap();
            if let Some(entry) = tables.get(&key) {
                let rows = &entry.pending_rows;
                materialization::reserve_elements::<(usize, bool)>(rows.len())?;
                (0..rows.len()).map(|index| rows.row_id(index)).collect()
            } else {
                Vec::new()
            }
        };
        // Pending IDs are sorted. Mark those covered by each written block,
        // including its deleted slots, before counting the unmirrored tail.
        let mut mirrored = vec![false; pending.len()];
        for id in self.visible_block_ids(table) {
            let Some(version) = self.read_block_version(id) else {
                continue;
            };
            let created = Self::created_at(&version, read_ts);
            let base = (id.segment_id as u64) << 32
                | (u64::from(id.block_id) * DEFAULT_BLOCK_CAPACITY as u64);
            if !touches(base, base + created as u64) {
                continue;
            }
            for slot in 0..created {
                if !Self::slot_visible(&version, slot, created, read_ts) {
                    continue;
                }
                // A delete the checkpoint has not written yet is in the table's
                // delete log and not in the block's `version`; a delete it has
                // written is in both, and counting it twice would under-report.
                let seq = base | slot as u64;
                if in_ranges(seq) && !deleted.contains(seq) {
                    sink(seq as usize)?;
                }
            }
            if !pending.is_empty() {
                let first = pending.partition_point(|seq| (*seq as u64) < base);
                let end = pending.partition_point(|seq| (*seq as u64) < base + created as u64);
                mirrored[first..end].fill(true);
            }
        }
        // Rows a commit appended since the last checkpoint live in the append
        // buffer, not in a file yet.
        let view = self.append_view(table, read_ts);
        for (seq, is_mirrored) in pending.into_iter().zip(mirrored) {
            if is_mirrored
                || !in_ranges(seq as u64)
                || deleted.contains(seq as u64)
                || view.as_ref().is_some_and(|view| !view.covers(seq, read_ts))
            {
                continue;
            }
            sink(seq)?;
        }
        Ok(())
    }

    /// `NewCatalog::GetBlockVisibleRange` for one block of a visible segment:
    /// the rows its `version` makes visible. A deprecated segment has no
    /// visible block at all.
    pub fn block_visible_range(
        &self,
        table: &str,
        segment: u32,
        block: u16,
    ) -> Option<(usize, usize)> {
        let id = self
            .visible_block_ids(table)
            .into_iter()
            .find(|id| id.segment_id == segment && u32::from(id.block_id) == u32::from(block))?;
        let version = self.read_block_version(id)?;
        Some((0, Self::visible_rows_of(&version)))
    }

    /// Reads one row by its storage id, one block at a time.
    ///
    /// The id names the segment, the block and the slot
    /// (`segment << 32 | block * capacity + slot`), so a lookup touches one
    /// block instead of walking the table: a compaction moves every row of its
    /// sources, and materialising the table once per row would make it
    /// quadratic. The block is decoded once and kept while the caller walks the
    /// rows in order, so a segment costs one decode per block and O(1) memory -
    /// the reference's scan streams through the buffer manager the same way.
    ///
    /// Journal first: a row written after the last checkpoint (and every row
    /// while the mirror is dirty) is there, and so is its tombstone.
    pub(crate) fn block_cursor(&self, table: &str) -> Result<BlockCursor<'_>> {
        BlockCursor::new(self, table)
    }

    /// Maps a block, sharing one mapping per block with every other reader in
    /// the process.
    ///
    /// The reference's block read goes through `BufferManager::Get`, which reads
    /// the block into an owned buffer and evicts it by budget. A sealed block's
    /// files never change, so the port maps them instead: the pages stay in the
    /// page cache (which is what the budget was approximating) and the mapping
    /// is shared, not copied. A block the index does not know yet (written
    /// between its open and this read) is mapped from its directory.
    /// [`Self::decode_block_cells`] with its block fetch moved off the worker.
    ///
    /// The decode itself is CPU over bytes the block already holds, so only the
    /// map can block - and on the common path it is a cache hit that returns
    /// without yielding.
    async fn decode_block_cells_async(
        &self,
        table: &str,
        root: &std::path::Path,
        meta: &catalog::TableMeta,
        types: &[i32],
        id: BlockId,
        wanted: Option<&[usize]>,
    ) -> Result<Option<Vec<(usize, Vec<String>)>>> {
        // Ensure the mapping is in place first, off the worker; the sync call
        // below then finds it and does no I/O.
        let _ = self
            .block_map_async(table.to_string(), root.to_path_buf(), id)
            .await;
        self.decode_block_cells(table, root, meta, types, id, wanted)
    }

    /// The mapping for `id` when it is already resident, without opening
    /// anything. Used by [`Self::block_map_async`] to keep a hit off the pool.
    fn block_map_cached(&self, id: BlockId) -> Option<Arc<MappedBlock>> {
        self.context.block_maps.lock().unwrap().get(&id)
    }

    /// [`Self::block_map`] with the file open moved off the worker.
    ///
    /// A cache hit needs no I/O, so it is answered inline and costs an await
    /// that never yields. A miss opens and maps the file - real blocking I/O -
    /// and that part runs on the blocking pool. Both go through `block_map`
    /// afterwards so the cache, the budget and the generation check stay in one
    /// place.
    ///
    /// `table` and `root` are owned rather than borrowed because a
    /// `spawn_blocking` closure must be `'static`; the caller in
    /// `for_each_tensor_doc` has both as owned values already.
    async fn block_map_async(
        &self,
        table: String,
        root: std::path::PathBuf,
        id: BlockId,
    ) -> std::io::Result<Arc<MappedBlock>> {
        // A hit is the common case for a second pass over the same column, and
        // it must not be handed to the pool: the mapping is already there.
        if self.block_map_cached(id).is_some() {
            return self.block_map(&table, &root, id);
        }
        let Some(engine) = self.engine_handle() else {
            // No `Arc` around this engine (a unit test that built one directly):
            // there is no pool to hand it to, and no worker to protect either.
            return self.block_map(&table, &root, id);
        };
        crate::scheduler::scheduler()
            .spawn_blocking(move || engine.block_map(&table, &root, id))
            .await
    }

    pub(crate) fn block_map(
        &self,
        table: &str,
        root: &Path,
        id: BlockId,
    ) -> std::io::Result<Arc<MappedBlock>> {
        // Charge this access to the table, for the age arm of the reclaim
        // fusion. Done here because every block read passes through, on both the
        // hit and the miss path.
        self.note_table_access(table);
        // No budget here: the symbols in this cache cost an `Arc` each, and the
        // mappings behind them are bounded by the table-level reclaim one layer
        // down (`docs/MAP_MANAGER_PLAN.md` §3.0).
        let mut generation = {
            let mut maps = self.context.block_maps.lock().unwrap();
            if let Some(block) = maps.get(&id) {
                self.context
                    .block_map_hits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(block);
            }
            maps.generation(&id)
        };
        self.context
            .block_map_misses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A write replaces a block's files in place, so an open that overlaps
        // one can read a `version` from before the write and column bodies from
        // after it. `generation` is the counter the writer bumps once its files
        // have landed: if it moved while this mapping was being made, the
        // mapping describes no single write and is opened again instead of
        // cached. Three attempts to let a busy block settle, then the mapping is
        // returned uncached rather than looping behind the writer.
        for _ in 0..3 {
            let block = match self.block_index_for(table) {
                Some(index) => {
                    let index = index.lock().unwrap();
                    match index.get_block(&id) {
                        Ok((_, block)) => block,
                        Err(_) => Arc::new(MappedBlock::open(root, id)?),
                    }
                }
                None => Arc::new(MappedBlock::open(root, id)?),
            };
            // Another reader may have resolved the block while this one did the
            // I/O: keep the first symbol, so a block has exactly one in the
            // process. (The mapping itself is deduped a layer down, by inode.)
            let mut maps = self.context.block_maps.lock().unwrap();
            let current = maps.generation(&id);
            if current == generation {
                return Ok(maps.insert(id, block));
            }
            generation = current;
        }
        MappedBlock::open(root, id).map(Arc::new)
    }

    /// The current rewrite generation of `id`. A cached mapping is only valid
    /// while this matches the generation recorded when it was opened.
    pub(crate) fn block_generation(&self, id: BlockId) -> u64 {
        self.context.block_maps.lock().unwrap().generation(&id)
    }

    /// Marks a block as rewritten: its files have just been replaced, so the
    /// mappings describing the old ones must not be served again.
    ///
    /// Call **after** the write lands. Bumping the generation first is what
    /// makes the invalidation safe against a reader that opened the directory
    /// mid-write: [`Self::block_map`] compares the generation it started from
    /// with the one it finds when inserting, and re-opens on a mismatch.
    pub(crate) fn block_written(&self, id: BlockId) {
        let mut maps = self.context.block_maps.lock().unwrap();
        maps.bump_generation(id);
    }

    /// Drops every block symbol of `table_id` and gives the table's idle
    /// mappings back: the block files under it changed (a rewrite, a
    /// compaction, a delete), so neither the ids nor the page cache describe
    /// the table any more.
    ///
    /// Two actions, not one atomic step (`docs/MAP_MANAGER_PLAN.md` §3.1): the
    /// symbols live here, the mappings one layer down. That is fine - with the
    /// symbols gone the next reader resolves the block again, so a mapping that
    /// outlives the call only holds address space a moment longer.
    pub(crate) fn drop_block_maps(&self, table_id: u64) {
        self.context
            .block_maps
            .lock()
            .unwrap()
            .retain_table(table_id);
        storage::mapped::unmap_idle_of(table_id);
    }

    /// Drops the mapping of one block, for a rewrite that only touches that
    /// block.
    ///
    /// [`Self::drop_block_maps`] drops the whole table's, which is what a
    /// compaction needs (it rewrites every block). A block-at-a-time write must
    /// not: the loop re-maps the next block anyway, so dropping the table's
    /// mappings turns one `COPY` into "unmap everything, map one, unmap
    /// everything, …". Measured on an 8 M-row import that was the remaining
    /// 76% of the profile after the row lookup was made a slice.
    pub(crate) fn drop_block_map(&self, id: BlockId) {
        self.context.block_maps.lock().unwrap().remove(&id);
    }

    /// The append/delete/import journals a table's block files record.
    ///
    /// The reference keeps this history in the files themselves: one `create`
    /// per append and one ts per deleted slot in each block's `version`, and a
    /// segment's prefilter for its import extent. The KV copies are therefore
    /// only a cache, and a fresh process rebuilds them here.
    ///
    /// Returns `(appends, append_ts, append_copy, deletes, delete_ts, imports)`
    /// with `imports` as `(segment, rows, first create ts)`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn journals_from_blocks(
        &self,
        table: &str,
        mut replayed: Vec<(usize, u64, u64)>,
    ) -> (
        Vec<u64>,
        Vec<u64>,
        Vec<u64>,
        Vec<u64>,
        Vec<u64>,
        Vec<(u32, u64, u64)>,
    ) {
        let table = self.qualified_table(table);
        let db_id = self.database_id_of(&table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Default::default();
        };
        let root = self.blocks_root();
        let merging = !replayed.is_empty();
        let mut appends = Vec::new();
        let mut append_ts = Vec::new();
        let mut append_copy = Vec::new();
        let mut deletes = Vec::new();
        let mut delete_ts = Vec::new();
        let mut segment_rows: std::collections::BTreeMap<u32, u64> = Default::default();
        let mut segment_first_ts: std::collections::BTreeMap<u32, u64> = Default::default();
        let mut total = 0u64;
        for id in self.visible_block_ids(&table) {
            let Ok(block) = self.block_map(&table, &root, id) else {
                continue;
            };
            let version = block.version();
            // The `version` alone answers everything here: `created` gives the
            // append totals, its last record the block's row count, and
            // `deleted` the tombstones by slot. Decoding the block's cells - the
            // 1536-d embedding of every row - was 125 s of a fresh process's
            // first query on a 500k-row table, for a journal that never read a
            // cell.
            let rows = version
                .created
                .last()
                .map(|c| c.cumulative_row_count.max(0) as u64)
                .unwrap_or(0);
            let mut seen = 0u64;
            for create in version.created.iter() {
                let cumulative = create.cumulative_row_count.max(0) as u64;
                let added = cumulative.saturating_sub(seen);
                seen = cumulative;
                if merging {
                    let start = ((id.segment_id as usize) << 32)
                        + id.block_id as usize * DEFAULT_BLOCK_CAPACITY
                        + (cumulative - added) as usize;
                    replayed.push((start, added, create.create_ts));
                } else {
                    total += added;
                    appends.push(total);
                    append_ts.push(create.create_ts);
                    append_copy.push(0);
                }
                segment_first_ts
                    .entry(id.segment_id)
                    .or_insert(create.create_ts);
            }
            *segment_rows.entry(id.segment_id).or_default() += rows;
            let base = ((id.segment_id as u64) << 32)
                | (u64::from(id.block_id) * DEFAULT_BLOCK_CAPACITY as u64);
            for slot in 0..rows as usize {
                if let Some(ts) = Some(version.deleted.stamp(slot)).filter(|t| *t != 0) {
                    deletes.push(base | slot as u64);
                    delete_ts.push(ts);
                }
            }
        }
        replayed.sort_unstable_by_key(|&(first, _, _)| first);
        for (_, added, ts) in replayed {
            total += added;
            appends.push(total);
            append_ts.push(ts);
            append_copy.push(0);
        }
        let mut imports = Vec::new();
        for (segment, rows) in &segment_rows {
            let sealed = self
                .storage
                .catalog
                .store()
                .get(format!("seg|{db_id}|{}|{segment}|fast_rough_filter", meta.id).as_bytes())
                .ok()
                .flatten()
                .is_some();
            if !sealed {
                continue;
            }
            let first = segment_first_ts.get(segment).copied().unwrap_or(0);
            imports.push((*segment, *rows, first));
        }
        (appends, append_ts, append_copy, deletes, delete_ts, imports)
    }

    /// Reads the block mirror back, returning `(columns, rows)`.
    ///
    /// This never consults the KV store, so a successful read proves the mirror
    /// carries the table on its own.
    pub async fn read_blocks(&self, table: &str) -> Result<(Vec<String>, Vec<Vec<String>>)> {
        let (columns, rows) = self.read_blocks_wanted(table, None, &[]).await?;
        Ok((columns, rows.into_iter().map(|(_, cells)| cells).collect()))
    }

    /// Like [`Self::read_blocks`] but decodes only `wanted` columns; the
    /// others are returned as `"null"`. This is the column-projected read path
    /// for `SELECT id, name` (plan #87).
    pub async fn read_blocks_selected(
        &self,
        table: &str,
        wanted: &[usize],
    ) -> Result<(Vec<String>, Vec<Vec<String>>)> {
        let (columns, rows) = self.read_blocks_wanted(table, Some(wanted), &[]).await?;
        Ok((columns, rows.into_iter().map(|(_, cells)| cells).collect()))
    }

    /// [`Self::read_blocks_selected`] plus block pruning: a block whose
    /// `blk|…|fast_rough_filter` record proves the predicate cannot match is
    /// not read at all (C++ `FastRoughFilter::MayContain`, applied per block by
    /// the scan).
    pub async fn read_blocks_pruned(
        &self,
        table: &str,
        wanted: &[usize],
        prune: &[crate::fast_rough_filter::PruneCond],
    ) -> Result<BlockRows> {
        // An empty `wanted` is "every column", not "none": the caller that
        // projects nothing wants the whole row, which is what the plain
        // `read_blocks` did before it was folded into this one.
        let wanted = (!wanted.is_empty()).then_some(wanted);
        self.read_blocks_wanted(table, wanted, prune).await
    }

    /// [`Self::read_blocks_pruned`] with the cells already decoded to
    /// `Value`: what a scan reads, so it does not parse the text back.
    ///
    /// The decode runs on the CPU pool (`spawn_cpu`) and this awaits it, so the
    /// statement task keeps its worker while a wide block is decoded
    /// (plan 6.13).
    pub async fn read_blocks_pruned_values(
        &self,
        table: &str,
        wanted: &[usize],
        prune: &[crate::fast_rough_filter::PruneCond],
    ) -> Result<BlockValueRows> {
        let wanted = (!wanted.is_empty()).then_some(wanted);
        self.read_blocks_values(table, wanted, prune, None, None)
            .await
    }

    /// [`Self::read_blocks_pruned_values`] with a row predicate applied
    /// while the rows are built: a rejected row never becomes a `Vec`.
    pub async fn read_blocks_filtered_values(
        &self,
        table: &str,
        wanted: &[usize],
        prune: &[crate::fast_rough_filter::PruneCond],
        keep: &(dyn Fn(&[Value]) -> bool + Sync),
    ) -> Result<BlockValueRows> {
        self.read_blocks_values(table, Some(wanted), prune, Some(keep), None)
            .await
    }

    /// [`Self::read_blocks_pruned_values`] restricted to `rows`: a row the
    /// index did not return is skipped before its cells are decoded, so an
    /// indexed query costs its candidates rather than the table.
    pub async fn read_blocks_candidates_values(
        &self,
        table: &str,
        wanted: &[usize],
        rows: &std::collections::HashSet<usize>,
    ) -> Result<BlockValueRows> {
        // `None` = every column: a result row carries all of them, and asking for
        // a column subset here would pad the rest with NULL.
        let wanted = (!wanted.is_empty()).then_some(wanted);
        self.read_blocks_values(table, wanted, &[], None, Some(rows))
            .await
    }

    /// Every row the blocks hold, tombstoned slots included.
    ///
    /// The index mirrors are built from a column and keep deleted rows (the
    /// reference's chunks count every document a segment ever held), so this is
    /// the block counterpart of [`Engine::fetch_rows_including_deleted`].
    pub(crate) fn read_blocks_including_deleted(
        &self,
        table: &str,
    ) -> Result<Vec<(usize, Vec<String>)>> {
        self.read_blocks_including_deleted_from(table, 0)
    }

    /// [`Self::read_blocks_including_deleted`] from row id `first` on.
    ///
    /// Blocks below `first` are never decoded, so a reopened engine can index
    /// only the rows its sealed chunks do not cover - the reference's
    /// `MemoryIndexer` does the same when it starts past a dumped segment.
    pub(crate) fn read_blocks_including_deleted_from(
        &self,
        table: &str,
        first: usize,
    ) -> Result<Vec<(usize, Vec<String>)>> {
        self.read_blocks_including_deleted_wanted(table, first..usize::MAX, None)
    }

    /// [`Self::read_blocks_including_deleted_from`] for a **column subset**.
    ///
    /// No column outside `wanted` is decoded; the slots it does not name come
    /// back as `null`, so a row keeps its schema positions. This exists because
    /// an index recovery wants **one** column of the table and the full walk
    /// renders all of them: a MULTIVECTOR cell is one `fmt_f32_cpp` per float
    /// it holds, so three secondary indexes reopening over an unprojected read
    /// cost 1.4 GB of tensor text each (rgrep's 62 k-row table, minutes of a
    /// cold open, sampled inside `parse_value` copying them).
    pub(crate) fn read_blocks_including_deleted_wanted(
        &self,
        table: &str,
        rows: std::ops::Range<usize>,
        wanted: Option<&[usize]>,
    ) -> Result<Vec<(usize, Vec<String>)>> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Ok(Vec::new());
        };
        let Some(types) = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(Vec::new());
        };
        let root = self.blocks_root();
        let mut out = Vec::new();
        for id in self.visible_block_ids(&table) {
            // A block covers `segment << 32 | block * capacity` for
            // `DEFAULT_BLOCK_CAPACITY` rows, so its end decides whether it can
            // be skipped without decoding it.
            let block_first = (u64::from(id.segment_id) << 32)
                + u64::from(id.block_id) * DEFAULT_BLOCK_CAPACITY as u64;
            if block_first + DEFAULT_BLOCK_CAPACITY as u64 <= rows.start as u64
                || block_first >= rows.end as u64
            {
                continue;
            }
            if let Some(cells) =
                self.decode_block_cells(&table, &root, &meta, &types, id, wanted)?
            {
                out.extend(cells.into_iter().filter(|(seq, _)| rows.contains(seq)));
            }
        }
        // The buffer half reads only the columns the caller named, for the same
        // reason the block half does: materialising a whole row here rendered
        // every column of it (a tensor column float by float) and then dropped
        // all but `wanted`.
        match wanted {
            Some(wanted) => {
                let order = self.table_schema_ids(&table).unwrap_or_default();
                let fill = self.fill_values(&table, &order);
                let key = self.table_key(&table);
                let tables = self.tables.lock().unwrap();
                if let Some(e) = tables.get(&key) {
                    for k in 0..e.pending_rows.len() {
                        let seq = e.pending_rows.row_id(k);
                        if !rows.contains(&seq) {
                            continue;
                        }
                        // The row stays **column-aligned** (the block half
                        // returns one slot per schema column, `None` for the
                        // ones it did not decode): a caller indexes `cells` by
                        // the schema position, so a shortened row would read
                        // another column's value.
                        materialization::reserve_elements::<(usize, Vec<String>)>(1)?;
                        materialization::reserve_elements::<String>(order.len())?;
                        let mut cells = Vec::with_capacity(order.len());
                        for (col, id) in order.iter().enumerate() {
                            if !wanted.contains(&col) {
                                cells.push(String::new());
                                continue;
                            }
                            // A row replayed under an older schema has no
                            // cell for a column the current schema names:
                            // fall back to that column's default (the same
                            // fill `PendingRows::row` applies), never to an
                            // empty string the index would take as text.
                            let value = e.pending_rows.read_cell(k, *id, fill.get(col))?;
                            if let Some(std::borrow::Cow::Owned(value)) = &value {
                                materialization::reserve_values([value])?;
                            }
                            cells.push(value.as_deref().map(mirror_cell_text).unwrap_or_default());
                        }
                        out.push((seq, cells));
                    }
                }
            }
            None => {
                for (seq, values) in self.pending_rows_of(&table) {
                    if !rows.contains(&seq) {
                        continue;
                    }
                    out.push((seq, values.iter().map(mirror_cell_text).collect()));
                }
            }
        }
        out.sort_by_key(|(seq, _)| *seq);
        Ok(out)
    }

    /// Number of rows the block mirror currently holds, over every visible
    /// segment and with the deleted slots taken out.
    ///
    /// The old version of this walked `seg_0` only and counted a block's
    /// created rows, so after a compaction it reported the *deprecated* source
    /// segment (8,192) while a scan of the same table returned the merged
    /// segment's 32,768 - the "40,960 vs 32,768" divergence between the two
    /// row counts.
    pub fn mirror_block_row_count(&self, table: &str) -> Result<usize> {
        self.visible_row_count(table)
    }

    /// The cells of one mirror block, in row order, as the block reader renders
    /// them (`null` for a NULL slot).
    ///
    /// A block covers a fixed `DEFAULT_BLOCK_CAPACITY` window of its segment, so
    /// row `n` of block `b` is the id `segment << 32 | b * capacity + n` - the id
    /// the reference stored it under.
    pub(crate) fn decode_block_cells(
        &self,
        table: &str,
        root: &Path,
        meta: &catalog::TableMeta,
        types: &[i32],
        id: BlockId,
        wanted: Option<&[usize]>,
    ) -> Result<Option<BlockCellRows>> {
        let patch_handle = self.patch_handle(table);
        let patch_guard = patch_handle.read().unwrap();
        let patch =
            (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, crate::read_ts()));
        let Ok(block) = self.block_map(table, root, id) else {
            return Ok(None);
        };
        let codebooks =
            self.resolve_column_codebooks(id.db_id, id.table_id, &meta.ids, &meta.types)?;
        match Self::decode_rows_of(
            &meta.ids,
            &meta.types,
            types,
            &codebooks,
            id,
            block.version(),
            block.as_ref(),
            wanted,
            patch,
        ) {
            Ok(rows) => Ok(Some(rows)),
            Err(DecodeFailure::Undecodable) => Ok(None),
            Err(DecodeFailure::Codebook(error)) => Err(error),
        }
    }

    /// One block's visible rows, as a scan step: map it, decode it, then drop
    /// the slots the block's `version` hides *at the statement's* `read_ts`.
    ///
    /// This is the unit `read_blocks_values` fans out over tokio tasks (plan
    /// 6.13.2): it touches no shared mutable state - the mapping is an `Arc`,
    /// the column bytes are immutable - so blocks decode in parallel and the
    /// row order is restored by the caller's `zip` with its block list.
    #[allow(clippy::too_many_arguments)] // one argument per piece of the block it reads
    fn decode_block_visible(
        &self,
        table: &str,
        root: &Path,
        meta: &catalog::TableMeta,
        types: &[i32],
        id: BlockId,
        wanted: Option<&[usize]>,
        keep: RowFilter<'_>,
        rows_wanted: Option<&std::collections::HashSet<usize>>,
        read_ts: u64,
    ) -> BlockDecode {
        let patch_handle = self.patch_handle(table);
        let patch_guard = patch_handle.read().unwrap();
        let patch = (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, read_ts));
        let Ok(block) = self.block_map(table, root, id) else {
            return BlockDecode::OpenFailed;
        };
        let codebooks =
            match self.resolve_column_codebooks(id.db_id, id.table_id, &meta.ids, &meta.types) {
                Ok(codebooks) => codebooks,
                Err(error) => return BlockDecode::Failed(error),
            };
        Self::decode_block_visible_mapped(
            meta,
            types,
            &codebooks,
            id,
            &block,
            wanted,
            keep,
            rows_wanted,
            read_ts,
            patch,
        )
    }

    /// [`Self::decode_block_visible`] over a block that is **already mapped**.
    ///
    /// This half is the pure-CPU leaf a scan fans out: no lock is taken
    /// (`block_map` would take two: the mapping cache's and the table's block
    /// index, and an `mmap` on a miss), and the bytes it reads are an immutable
    /// mapping. Splitting it out is what lets the parallel decode be
    /// `map_cpu_bound` instead of a blocking-pool fan-out, where a leaf that
    /// takes a lock competes with the scans parked on the same pool.
    #[allow(clippy::too_many_arguments)] // one argument per piece of the block it reads
    fn decode_block_visible_mapped(
        meta: &catalog::TableMeta,
        types: &[i32],
        codebooks: &ColumnCodebooks,
        id: BlockId,
        block: &storage::buffer::mapped_block::MappedBlock,
        wanted: Option<&[usize]>,
        keep: RowFilter<'_>,
        rows_wanted: Option<&std::collections::HashSet<usize>>,
        read_ts: u64,
        patch: Option<PatchRead<'_>>,
    ) -> BlockDecode {
        let version = block.version();
        let cells = match Self::decode_rows_of_values(
            &meta.ids,
            &meta.types,
            types,
            codebooks,
            id,
            version,
            block,
            wanted,
            keep,
            rows_wanted,
            patch,
        ) {
            Ok(cells) => cells,
            Err(DecodeFailure::Undecodable) => return BlockDecode::DecodeFailed,
            Err(DecodeFailure::Codebook(error)) => return BlockDecode::Failed(error),
        };
        // A deleted slot keeps its cells in the block file (the reference hides
        // it with the version, it does not rewrite the block), so the scan
        // drops it here - the same slots `visible_row_count` subtracts, which
        // is what keeps the two numbers equal.
        //
        // The verdict is taken at the statement's `begin_ts`
        // (`BlockVersion::GetRowCount(begin_ts)`): a slot created after it does
        // not exist yet, and one deleted after it is still there.
        //
        // The slot comes from the row id, not from the position in `cells`: a
        // `keep` predicate drops rejected rows during the decode, so the k-th
        // surviving row is not the k-th slot and enumerating the survivors let
        // a deleted row through whenever some live low slot took its place.
        let created_at = Self::created_at(version, read_ts);
        BlockDecode::Rows(
            cells
                .into_iter()
                .filter(|(seq, _)| {
                    let slot = (*seq as u64 & 0xffff_ffff) as usize % DEFAULT_BLOCK_CAPACITY;
                    Self::slot_visible(version, slot, created_at, read_ts)
                })
                .collect(),
        )
    }

    /// The cells of one block, given its files - the decoder both the engine's
    /// cached reader and the block-backed row source use, so a scan reads
    /// exactly what a rewrite writes.
    #[allow(clippy::too_many_arguments)] // one argument per piece of the block it reads
    pub(crate) fn decode_rows_of(
        ids: &[u64],
        type_text: &[String],
        types: &[i32],
        codebooks: &ColumnCodebooks,
        id: BlockId,
        version: &storage::definition::format::BlockVersionFile,
        columns: &dyn BlockColumns,
        wanted: Option<&[usize]>,
        patch: Option<PatchRead<'_>>,
    ) -> std::result::Result<Vec<(usize, Vec<String>)>, DecodeFailure> {
        let rows = Self::decode_rows_of_values(
            ids, type_text, types, codebooks, id, version, columns, wanted, None, None, patch,
        )?;
        Ok(rows
            .into_iter()
            .map(|(seq, cells)| (seq, cells.iter().map(mirror_cell_text).collect()))
            .collect())
    }

    /// The rows of one block, as the `Value`s the engine works with.
    ///
    /// A scalar cell (`INT8..INT64`, `FLOAT`, `DOUBLE`, the 16-bit floats, a
    /// `BOOL`) is built from its slot directly. Rendering it to text and parsing
    /// it back - what the block mirror used to do for every cell - cost a
    /// `format!` and a re-parse per cell; the types that only exist as text
    /// (varchar, json, date, tensor, sparse, ...) keep the text form, and its
    /// parse, because that is also what a rewrite writes.
    #[allow(clippy::too_many_arguments)] // one argument per piece of the decoded row
    pub(crate) fn decode_rows_of_values(
        ids: &[u64],
        type_text: &[String],
        types: &[i32],
        codebooks: &ColumnCodebooks,
        id: BlockId,
        version: &storage::definition::format::BlockVersionFile,
        columns: &dyn BlockColumns,
        wanted: Option<&[usize]>,
        keep: RowFilter<'_>,
        rows_wanted: Option<&std::collections::HashSet<usize>>,
        patch: Option<PatchRead<'_>>,
    ) -> std::result::Result<DecodedRows, DecodeFailure> {
        let bounded = materialization::active();
        // The columns this table has an in-place patch for: computed once per
        // block so a table without patches pays one hash lookup per column and
        // never one per cell.
        let patched_cols: Option<Vec<bool>> = patch.map(|p| {
            (0..types.len())
                .map(|col| {
                    let column_id = ids.get(col).copied().unwrap_or(col as u64);
                    p.has_column(column_id)
                })
                .collect()
        });
        let row_count: usize = version
            .created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0);
        // Everything a cell needs from its **column** - the body split, the
        // outline kind, the layout and the outline bytes - is the same for
        // every row. Splitting the body per cell copied the whole block's
        // `[data][bitmap]` once per cell, which made a block read
        // O(rows x block_bytes): 40,000 rows spent 68% of the time in memmove.
        struct Prepared<'a> {
            /// Borrowed slices of the block: splitting a body is arithmetic, and
            /// copying it made a ten-row query allocate and copy every column
            /// body of every block it touched (~160 KB per query here).
            body_data: &'a [u8],
            body_null: &'a [u8],
            kind: OutlineKind,
            outline: &'a [u8],
            shape: Option<(usize, i32)>,
            layout: ColumnLayout,
            /// The `PQ`/`IVFPQ` codec for a compact multivector column.
            pq_codec: Option<storage::definition::multivector::MultiVectorCodec>,
        }
        let mut prepared: Vec<Option<Prepared>> = Vec::with_capacity(types.len());
        for (col, column_type) in types.iter().enumerate() {
            if let Some(wanted) = wanted {
                if !wanted.contains(&col) {
                    prepared.push(None);
                    continue;
                }
            }
            let column_id = ids.get(col).copied().unwrap_or(col as u64);
            let (body, outline) = columns
                .column(column_id)
                .ok_or(DecodeFailure::Undecodable)?;
            let layout =
                layout_of(&type_text[col], *column_type).ok_or(DecodeFailure::Undecodable)?;
            let (body_data, body_null) =
                storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
            let kind = outline_kind(&type_text[col]);
            if bounded && kind != OutlineKind::None && row_count > 0 {
                materialization::reserve(outline.len().saturating_mul(64))
                    .map_err(|_| DecodeFailure::Undecodable)?;
            }
            let pq_codec = if kind == OutlineKind::Tensor {
                storage::definition::multivector::codec_of_type_text(&type_text[col])
                    .ok()
                    .filter(|codec| codec.is_pq())
            } else {
                None
            };
            prepared.push(Some(Prepared {
                body_data,
                body_null,
                kind,
                outline,
                shape: embedding_shape(&type_text[col]),
                layout,
                pq_codec,
            }));
        }
        // One row buffer for the whole block: a row the predicate rejects never
        // becomes its own `Vec`, which is what a selective scan spent most of
        // its time allocating.
        let mut scratch: Vec<Value> = Vec::with_capacity(types.len());
        let count = rows_wanted.map_or(row_count, |rows| rows.len().min(row_count));
        materialization::reserve(count.saturating_mul(size_of::<(usize, Vec<Value>)>()))
            .map_err(|_| DecodeFailure::Undecodable)?;
        let mut out = Vec::with_capacity(count);
        // The slots of this block the index kept, ascending. Row ids inside a
        // block are consecutive, so a cursor over a sorted list answers "is this
        // slot wanted" in O(1) amortised - a `HashSet` test per slot hashed
        // 2048 integers per block, which `perf` showed inside this loop.
        let wanted_slots: Option<Vec<usize>> = rows_wanted.map(|rows| {
            let base =
                ((id.segment_id as usize) << 32) | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY);
            let mut slots: Vec<usize> = rows
                .iter()
                .filter(|seq| **seq >= base && **seq < base + DEFAULT_BLOCK_CAPACITY)
                .map(|seq| *seq - base)
                .collect();
            slots.sort_unstable();
            slots
        });
        // An index answered: only the slots it kept are decoded, so the loop
        // walks *those* slots instead of the block's whole window. Scanning
        // `0..row_count` and testing each slot cost a point read 8192
        // iterations to decode one row (~8 us per row on an index scan).
        let mut all_at = 0usize;
        let mut kept_at = 0usize;
        loop {
            let row = match &wanted_slots {
                Some(slots) => {
                    // The index may name a row this block does not hold: a row
                    // committed after the block was written lives in the append
                    // buffer, and a recovered engine merges it from there. Slots
                    // are sorted ascending, so the first one at or past the
                    // block's row count ends the walk -- decoding it anyway read
                    // past the column bodies and produced zeroed values (a
                    // recovered row came back as `c1 = 0`).
                    let mut found = None;
                    while let Some(slot) = slots.get(kept_at) {
                        kept_at += 1;
                        if *slot < row_count {
                            found = Some(*slot);
                            break;
                        }
                    }
                    match found {
                        Some(slot) => slot,
                        None => break,
                    }
                }
                None => {
                    if all_at >= row_count {
                        break;
                    }
                    all_at += 1;
                    all_at - 1
                }
            };
            let seq = ((id.segment_id as usize) << 32)
                | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY + row);
            if bounded {
                materialization::reserve(types.len().saturating_mul(64))
                    .map_err(|_| DecodeFailure::Undecodable)?;
            }
            scratch.clear();
            let cells = &mut scratch;
            for (col, column_type) in types.iter().enumerate() {
                let Some(column) = prepared[col].as_ref() else {
                    cells.push(Value::Null);
                    continue;
                };
                let column_id = ids.get(col).copied().unwrap_or(col as u64);
                // Apply a visible in-place update before the stored-cell
                // decode, including the bounded VARCHAR fast path below: that
                // path returns early and would otherwise show the old text (or
                // miss a patch that replaces non-null text with NULL).
                if patched_cols.as_ref().is_some_and(|cols| cols[col]) {
                    if let Some(value) = patch.and_then(|p| p.get(seq as u64, column_id)) {
                        let owned;
                        let value = if let Some((dim, elem)) = column.shape {
                            match value {
                                Value::Null => value,
                                Value::Embedding { .. } => {
                                    if bounded {
                                        if let Value::Embedding { bytes, .. } = value {
                                            materialization::reserve(
                                                bytes.len().saturating_mul(64),
                                            )
                                            .map_err(|_| DecodeFailure::Undecodable)?;
                                        }
                                    }
                                    value
                                }
                                other => {
                                    let renders_null = matches!(
                                        other,
                                        Value::Str(text) if text.eq_ignore_ascii_case("null")
                                    );
                                    if bounded && !renders_null {
                                        let width =
                                            storage::definition::format::embedding_size(elem, dim);
                                        materialization::reserve(width.saturating_mul(64))
                                            .map_err(|_| DecodeFailure::Undecodable)?;
                                    }
                                    let rendered;
                                    let text = match other {
                                        Value::Str(text) => text.as_str(),
                                        _ => {
                                            rendered = other.to_slt_string();
                                            rendered.as_str()
                                        }
                                    };
                                    match encode_value_with_shape(
                                        &type_text[col],
                                        Some((dim, elem)),
                                        *column_type,
                                        text,
                                    ) {
                                        Ok(Some(bytes)) => {
                                            owned = Value::Embedding {
                                                dimension: dim,
                                                element_type: elem,
                                                bytes,
                                            };
                                        }
                                        Ok(None) => owned = Value::Null,
                                        Err(_) => {
                                            owned = Value::Embedding {
                                                dimension: dim,
                                                element_type: elem,
                                                bytes: vec![
                                                    0u8;
                                                    storage::definition::format::embedding_size(
                                                        elem, dim,
                                                    )
                                                ],
                                            };
                                        }
                                    }
                                    &owned
                                }
                            }
                        } else {
                            if bounded {
                                match value {
                                    Value::Str(text) => {
                                        let factor = if *column_type == 22 { 64 } else { 2 };
                                        materialization::reserve(text.len().saturating_mul(factor))
                                            .map_err(|_| DecodeFailure::Undecodable)?;
                                    }
                                    Value::Embedding { bytes, .. } => {
                                        materialization::reserve(bytes.len().saturating_mul(64))
                                            .map_err(|_| DecodeFailure::Undecodable)?;
                                    }
                                    _ => {}
                                }
                            }
                            value
                        };
                        cells.push(value.clone());
                        continue;
                    }
                }
                let body_data = column.body_data;
                let body_null = column.body_null;
                let outline = column.outline;
                if bounded
                    && !(body_null.len() > row / 8 && body_null[row / 8] & (1 << (row % 8)) == 0)
                {
                    if column.kind == OutlineKind::None
                        && matches!(column.layout, ColumnLayout::VarLen(16))
                    {
                        let bytes = varchar_slot_bytes(body_data, row, outline)
                            .ok_or(DecodeFailure::Undecodable)?;
                        let factor = if *column_type == 22 { 64 } else { 2 };
                        materialization::reserve(bytes.len().saturating_mul(factor))
                            .map_err(|_| DecodeFailure::Undecodable)?;
                        if *column_type == 9 {
                            let text = std::str::from_utf8(bytes)
                                .map_err(|_| DecodeFailure::Undecodable)?;
                            cells.push(Value::Str(text.to_owned()));
                            continue;
                        }
                    } else if let (Some(_), ColumnLayout::Fixed(width)) =
                        (column.shape, column.layout)
                    {
                        materialization::reserve(width.saturating_mul(64))
                            .map_err(|_| DecodeFailure::Undecodable)?;
                    }
                }
                let value =
                    if body_null.len() > row / 8 && body_null[row / 8] & (1 << (row % 8)) == 0 {
                        Value::Null
                    } else if let Some((dim, elem)) = column.shape {
                        // An embedding cell keeps its raw stored bytes all the
                        // way to the Thrift writer, matching the C++ columnar
                        // path. Rendering 1024 floats to decimal text here only
                        // for the server to parse them back was the whole cost
                        // of returning a vector column.
                        let width = storage::definition::format::embedding_size(elem, dim);
                        let at = row * width;
                        match body_data.get(at..at + width) {
                            Some(bytes) => Value::Embedding {
                                dimension: dim,
                                element_type: elem,
                                bytes: bytes.to_vec(),
                            },
                            None => Value::Null,
                        }
                    } else if column.kind == OutlineKind::None {
                        match column.layout {
                            ColumnLayout::CompactBit => {
                                match body_data.get(row / 8).map(|b| b & (1 << (row % 8)) != 0) {
                                    Some(bit) => Value::Bool(bit),
                                    None => Value::Null,
                                }
                            }
                            ColumnLayout::Fixed(width) => {
                                match decode_scalar_value(*column_type, width, body_data, row) {
                                    Some(value) => value,
                                    // A fixed layout this decoder does not cover
                                    // (`DATE`, `TIME`, `DATETIME`): keep the text.
                                    None => decode_value_shaped(
                                        &type_text[col],
                                        *column_type,
                                        body_data,
                                        row,
                                        outline,
                                        column.shape,
                                    )
                                    .map(parse_owned_value)
                                    .unwrap_or(Value::Null),
                                }
                            }
                            ColumnLayout::VarLen(_) => decoded_text_value(
                                decode_value_shaped(
                                    &type_text[col],
                                    *column_type,
                                    body_data,
                                    row,
                                    outline,
                                    column.shape,
                                ),
                                *column_type,
                            ),
                        }
                    } else {
                        // Tensor / sparse / array slots point into the column's
                        // outline; their cells exist only as text.
                        let text = match column.kind {
                            OutlineKind::Tensor => {
                                let at = row * 8;
                                let slot = body_data.get(at..at + 8).unwrap_or(&[]);
                                if let Err(error) = check_multivector_codebook(
                                    &type_text[col],
                                    column.pq_codec,
                                    tensor_slot_count(slot),
                                    codebooks.get(col).and_then(|c| c.as_deref()),
                                ) {
                                    return Err(DecodeFailure::Codebook(error));
                                }
                                decode_tensor_value(
                                    &type_text[col],
                                    slot,
                                    outline,
                                    codebooks.get(col).and_then(|c| c.as_deref()),
                                )
                            }
                            OutlineKind::TensorArray => {
                                let at = row * 8;
                                decode_tensorarray_value(
                                    &type_text[col],
                                    body_data.get(at..at + 8).unwrap_or(&[]),
                                    outline,
                                )
                            }
                            OutlineKind::Sparse => {
                                let at = row * 16;
                                decode_sparse_value(
                                    &type_text[col],
                                    body_data.get(at..at + 16).unwrap_or(&[]),
                                    outline,
                                )
                            }
                            OutlineKind::Array => {
                                let at = row * 8;
                                decode_array_value(
                                    &type_text[col],
                                    body_data.get(at..at + 8).unwrap_or(&[]),
                                    outline,
                                )
                            }
                            OutlineKind::None => None,
                        };
                        text.map(parse_owned_value).unwrap_or(Value::Null)
                    };
                cells.push(value);
            }
            match keep {
                Some(keep) => {
                    if keep(cells) {
                        out.push((seq, cells.clone()));
                    }
                }
                // No predicate: the row takes its buffer with it, which is the
                // one allocation a scanned row always paid.
                None => {
                    out.push((seq, std::mem::take(&mut scratch)));
                    scratch = Vec::with_capacity(types.len());
                }
            }
        }
        Ok(out)
    }

    /// The embedding column of `rows_wanted` as `f32`, one block at a time.
    ///
    /// [`Self::decode_rows_of_values`] answers the same slots as **text** - the
    /// form a result row needs and the form a vector query used to parse back
    /// into numbers (measured: 240 us read + 27 us parse per 1536d row, which
    /// made the exact rescoring of a rerank pool the whole query). This walks the
    /// same slots for one embedding column and stops at the numbers.
    ///
    /// NULL slots are skipped: a rerank has no distance to a missing vector, and
    /// `decode_rows_of_values` answers `Value::Null` for them as well.
    /// One block's `EMBEDDING(FLOAT, d)` body and the slots a scan should
    /// score, **without decoding**: the body is the mapped bytes and a row's
    /// payload is `slots` × `dim` little-endian `f32`.
    ///
    /// This is [`Self::decode_vectors_of_block`]'s zero-allocation form. The
    /// owned decode allocates a `Vec<f32>` per row - 1M of them, 512 MB moved,
    /// 64% of a SIFT 1M scan in the profile. A caller that only scores can read
    /// the row straight out of the mapping with `chunks_exact(4)`, so this hands
    /// back the body and the slot list and lets the caller score in place.
    ///
    /// Only a plain `f32` column has this form; anything else returns `None` and
    /// the caller takes the owned decode.
    pub(crate) fn block_f32_body<'a>(
        &self,
        ids: &[u64],
        vector: EmbeddingColumn<'_>,
        version: &storage::definition::format::BlockVersionFile,
        columns: &'a dyn BlockColumns,
    ) -> Option<(&'a [u8], Vec<usize>)> {
        if vector.element_type != 6 {
            return None;
        }
        let row_count: usize = version
            .created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0);
        let column_id = ids.get(vector.col).copied().unwrap_or(vector.col as u64);
        let (body, _outline) = columns.column(column_id)?;
        let layout = layout_of(
            vector.declared.get(vector.col)?,
            *vector.storage.get(vector.col)?,
        )?;
        let (body_data, body_null) =
            storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
        let width = vector.dim.checked_mul(4)?;
        let mut slots: Vec<usize> = Vec::with_capacity(row_count.min(64));
        for slot in 0..row_count {
            if version.deleted.stamp(slot) != 0 {
                continue;
            }
            let null = body_null.len() > slot / 8 && body_null[slot / 8] & (1 << (slot % 8)) == 0;
            if null {
                continue;
            }
            if body_data.len() < (slot + 1).checked_mul(width)? {
                continue;
            }
            slots.push(slot);
        }
        Some((body_data, slots))
    }

    /// A tensor column's slot array and outline, plus the slots that hold a
    /// non-empty row.
    ///
    /// The slot is `u64 { count : 16; offset : 48 }` and the payload is the raw
    /// concatenation in `col_{id}_out`, so one row's tokens are
    /// `outline[offset .. offset + count * dim * 4]` - readable as `&[f32]`
    /// without rendering the row to text.
    pub(crate) fn block_tensor_body<'a>(
        &self,
        ids: &[u64],
        tensor: TensorColumn<'_>,
        version: &storage::definition::format::BlockVersionFile,
        columns: &'a dyn BlockColumns,
    ) -> Option<(&'a [u8], &'a [u8], Vec<usize>)> {
        let row_count: usize = version
            .created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0);
        let column_id = ids.get(tensor.col).copied().unwrap_or(tensor.col as u64);
        let (body, outline) = columns.column(column_id)?;
        let layout = layout_of(
            tensor.declared.get(tensor.col)?,
            *tensor.storage.get(tensor.col)?,
        )?;
        let (body_data, body_null) =
            storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
        let mut slots: Vec<usize> = Vec::with_capacity(row_count.min(64));
        for slot in 0..row_count {
            if version.deleted.stamp(slot) != 0 {
                continue;
            }
            if body_null.len() > slot / 8 && body_null[slot / 8] & (1 << (slot % 8)) == 0 {
                continue;
            }
            let at = slot.checked_mul(8)?;
            let word = u64::from_le_bytes(body_data.get(at..at + 8)?.try_into().ok()?);
            if word & 0xffff == 0 {
                continue;
            }
            slots.push(slot);
        }
        Some((body_data, outline, slots))
    }

    pub(crate) fn decode_vectors_of_block(
        ids: &[u64],
        vector: EmbeddingColumn<'_>,
        id: BlockId,
        version: &storage::definition::format::BlockVersionFile,
        columns: &dyn BlockColumns,
        // The block's slots to decode, ascending, or `None` for every slot the
        // version created. A slice, not a `HashSet`: the exact full scan has the
        // slots already in order, and hashing them was most of its cost.
        rows_wanted: Option<&[usize]>,
    ) -> Option<Vec<(usize, Vec<f32>)>> {
        let mut failed = false;
        Self::decode_vectors_of_block_checked(
            ids,
            vector,
            id,
            version,
            columns,
            rows_wanted,
            &mut failed,
        )
    }

    /// [`Self::decode_vectors_of_block`] that reports whether any requested
    /// live slot could not be decoded. NULL slots are skipped as valid skips;
    /// a requested slot past the block's created range, a missing column body
    /// or a failed decode sets `failed` so a coverage publisher can refuse to
    /// advance its covered prefix silently.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decode_vectors_of_block_checked(
        ids: &[u64],
        vector: EmbeddingColumn<'_>,
        id: BlockId,
        version: &storage::definition::format::BlockVersionFile,
        columns: &dyn BlockColumns,
        rows_wanted: Option<&[usize]>,
        failed: &mut bool,
    ) -> Option<Vec<(usize, Vec<f32>)>> {
        let row_count: usize = version
            .created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0);
        let column_id = ids.get(vector.col).copied().unwrap_or(vector.col as u64);
        let (body, _outline) = columns.column(column_id)?;
        let layout = layout_of(
            vector.declared.get(vector.col)?,
            *vector.storage.get(vector.col)?,
        )?;
        let (body_data, body_null) =
            storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
        let base =
            ((id.segment_id as usize) << 32) | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY);
        let slots: Vec<usize> = match rows_wanted {
            Some(wanted) => wanted
                .iter()
                .filter(|seq| **seq >= base && **seq < base + DEFAULT_BLOCK_CAPACITY)
                .map(|seq| *seq - base)
                .collect(),
            // The block's own visible range, already ascending.
            None => (0..row_count).collect(),
        };
        let mut out = Vec::with_capacity(slots.len());
        for row in slots {
            if row >= row_count {
                *failed = true;
                continue;
            }
            if body_null.len() > row / 8 && body_null[row / 8] & (1 << (row % 8)) == 0 {
                continue;
            }
            let Some(values) =
                decode_embedding_f32(body_data, row, vector.dim, vector.element_type)
            else {
                *failed = true;
                continue;
            };
            out.push((base + row, values));
        }
        Some(out)
    }

    /// The append log as a reader needs it: one snapshot of the records, the
    /// stamps and the segment bases, taken **once** per scan (a per-row lookup
    /// would allocate three vectors per row).
    pub(crate) fn append_view(&self, table: &str, read_ts: u64) -> Option<AppendView> {
        if read_ts == u64::MAX {
            return None;
        }
        Some(AppendView {
            totals: self.append_totals(table),
            stamps: self.append_ts(table),
            bases: self.segment_row_counts(table),
        })
    }

    /// [`Self::pending_rows_of`] restricted to the id window `[first, last)`,
    /// in row-id order.
    /// How many rows sit in the append buffer - the rows written since the
    /// last checkpoint, which the block files do not hold yet.
    ///
    /// Cheap enough for a gate that runs on a timer (the rows themselves are
    /// not copied), unlike [`Self::pending_rows_of`].
    pub(crate) fn buffered_row_count(&self, table: &str) -> usize {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.pending_rows.len())
            .unwrap_or(0)
    }

    /// The per-segment extent of the rows the append buffer holds.
    ///
    /// A directory reopened after a crash keeps its rows in two places: the
    /// block files, up to the newest `create` their `version` files name
    /// ([`Self::block_segment_row_counts`]), and the append buffer the WAL
    /// replay refilled. The segment map is built from the first at open, and
    /// the mirror sizes its block window from that map - so a map that stops
    /// at the on-disk extent leaves every replayed row in the buffer, and the
    /// checkpoint still claims its timestamp for the log that held them.
    ///
    /// Ids only: the buffer is columnar, and materialising the cells here
    /// would copy the table's whole unflushed tail on every open.
    pub(crate) fn buffered_segment_extents(&self, table: &str) -> Vec<(u32, u64)> {
        let key = self.table_key(table);
        let mut out: std::collections::BTreeMap<u32, u64> = Default::default();
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Vec::new();
        };
        for k in 0..entry.pending_rows.len() {
            let seq = entry.pending_rows.row_id(k) as u64;
            let end = (seq & 0xffff_ffff) + 1;
            out.entry((seq >> 32) as u32)
                .and_modify(|e| *e = (*e).max(end))
                .or_insert(end);
        }
        out.into_iter().collect()
    }

    /// The row ids the append buffer holds, without materialising a cell.
    ///
    /// A walk that only needs to know *which* rows are buffered (a row count, a
    /// visibility merge) must not pay for the cells: materialising a row renders
    /// a typed vector to text, and the count reads none of it.
    pub(crate) fn pending_row_ids(&self, table: &str) -> Vec<usize> {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.pending_rows.row_ids().to_vec())
            .unwrap_or_default()
    }

    /// Snapshot one vector column from the buffer. Typed payloads and
    /// text fallbacks come from the same lock acquisition and only the
    /// requested column is cloned.
    pub(crate) fn pending_vector_cells(
        &self,
        table: &str,
        idx: usize,
        ids: Option<&std::collections::HashSet<usize>>,
    ) -> Result<Vec<(usize, BufferedVectorCell)>> {
        let key = self.table_key(table);
        let order = self.table_schema_ids(table).unwrap_or_default();
        let Some(&col_id) = order.get(idx) else {
            return Ok(Vec::new());
        };
        let declared = self.column_types(table).unwrap_or_default();
        let decl = declared.get(idx).map(String::as_str).unwrap_or("");
        let fill = self.fill_values(table, &order);
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Ok(Vec::new());
        };
        let rows = &entry.pending_rows;
        let mut cells = Vec::new();
        let mut push_cell = |k| {
            materialization::reserve_elements::<(usize, BufferedVectorCell)>(1)?;
            let seq = rows.row_id(k);
            let value = match rows.vector(col_id, seq) {
                Some(vector) => {
                    materialization::reserve(std::mem::size_of_val(vector))?;
                    BufferedVectorCell::Typed(vector.to_vec())
                }
                None => {
                    let value = rows
                        .cell(k, col_id)
                        .or_else(|| fill.get(idx).map(std::borrow::Cow::Borrowed))
                        .unwrap_or(std::borrow::Cow::Borrowed(&Value::Null));
                    materialization::reserve_values([value.as_ref()])?;
                    let value = Self::pending_embedding_value(decl, value.as_ref())
                        .unwrap_or_else(|| value.into_owned());
                    BufferedVectorCell::Stored(value)
                }
            };
            cells.push((seq, value));
            Ok::<(), Error>(())
        };
        match ids {
            Some(ids) => ids
                .iter()
                .filter_map(|seq| rows.index_of(*seq))
                .try_for_each(&mut push_cell)?,
            None => (0..rows.len()).try_for_each(push_cell)?,
        }
        Ok(cells)
    }

    /// The rows the commits since the last checkpoint appended, by row id
    /// (the reference's `BufferObject` for the blocks they land in).
    pub(crate) fn pending_rows_of(&self, table: &str) -> Vec<(usize, Vec<Value>)> {
        // Query paths with a fallible return use `pending_rows_for_query`.
        // An exhausted PG scope records the same failure at the statement
        // boundary when a native caller can only return rows.
        self.pending_rows_for_query(table).unwrap_or_default()
    }

    pub(crate) fn pending_rows_for_query(&self, table: &str) -> Result<DecodedRows> {
        self.collect_pending_rows(table, materialization::active())
    }

    /// Converts a buffered embedding cell to its raw typed bytes so a query
    /// result never has to render it as text. `declared` comes from the live
    /// schema, aligned with the row's column position.
    fn pending_embedding_value(declared: &str, value: &Value) -> Option<Value> {
        let (dimension, element_type) = embedding_shape(declared)?;
        match value {
            Value::Null | Value::Embedding { .. } => None,
            other => {
                let rendered;
                let text = match other {
                    Value::Str(text) => text.as_str(),
                    _ => {
                        rendered = other.to_slt_string();
                        rendered.as_str()
                    }
                };
                let column_type = column_type_of(declared).unwrap_or(10);
                match encode_value_with_shape(
                    declared,
                    Some((dimension, element_type)),
                    column_type,
                    text,
                ) {
                    Ok(Some(bytes)) => Some(Value::Embedding {
                        dimension,
                        element_type,
                        bytes,
                    }),
                    Ok(None) => Some(Value::Null),
                    Err(_) => Some(Value::Embedding {
                        dimension,
                        element_type,
                        bytes: vec![
                            0u8;
                            storage::definition::format::embedding_size(
                                element_type,
                                dimension,
                            )
                        ],
                    }),
                }
            }
        }
    }

    fn pending_typed_embedding(declared: &str, vector: &[f32]) -> Value {
        let (dimension, element_type) = embedding_shape(declared).unwrap_or((vector.len(), 6));
        Value::Embedding {
            dimension,
            element_type,
            bytes: encode_embedding_f32(dimension, element_type, vector),
        }
    }

    fn pending_embedding_conversion_bytes(declared: &str, value: &Value) -> Option<usize> {
        let (dimension, element_type) = embedding_shape(declared)?;
        match value {
            Value::Null | Value::Embedding { .. } => None,
            Value::Str(text) if text.eq_ignore_ascii_case("null") => None,
            _ => Some(storage::definition::format::embedding_size(
                element_type,
                dimension,
            )),
        }
    }

    fn pending_row_for_query(
        pending: &crate::engine::state::PendingRows,
        k: usize,
        order: &[u64],
        fill: &[Value],
        declared: &[String],
        wanted: Option<&[usize]>,
        bounded: bool,
    ) -> Result<Option<Vec<Value>>> {
        if k >= pending.len() {
            return Ok(None);
        }
        let selected = |pos: usize| wanted.is_none_or(|wanted| wanted.contains(&pos));
        if bounded {
            let raw_cells = order.iter().enumerate().map(|(pos, id)| {
                if !selected(pos) || pending.vector_at(k, *id).is_some() {
                    return &Value::Null;
                }
                pending
                    .raw_cell(k, *id)
                    .or_else(|| fill.get(pos))
                    .unwrap_or(&Value::Null)
            });
            materialization::reserve_values(raw_cells)?;
            for (pos, id) in order.iter().enumerate() {
                if !selected(pos) {
                    continue;
                }
                if let Some(vector) = pending.vector_at(k, *id) {
                    materialization::reserve(
                        crate::engine::state::PendingRows::vector_text_bytes(vector),
                    )?;
                } else {
                    let raw = pending
                        .raw_cell(k, *id)
                        .or_else(|| fill.get(pos))
                        .unwrap_or(&Value::Null);
                    let decl = declared.get(pos).map(String::as_str).unwrap_or("");
                    if let Some(bytes) = Self::pending_embedding_conversion_bytes(decl, raw) {
                        materialization::reserve(bytes)?;
                        if !matches!(raw, Value::Str(_)) {
                            materialization::reserve(64)?;
                        }
                    }
                }
            }
        }
        let mut row = Vec::with_capacity(order.len());
        for (pos, id) in order.iter().enumerate() {
            if !selected(pos) {
                row.push(Value::Null);
                continue;
            }
            if let Some(vector) = pending.vector_at(k, *id) {
                let decl = declared.get(pos).map(String::as_str).unwrap_or("");
                row.push(Self::pending_typed_embedding(decl, vector));
                continue;
            }
            let raw = pending
                .raw_cell(k, *id)
                .or_else(|| fill.get(pos))
                .unwrap_or(&Value::Null);
            let value = declared
                .get(pos)
                .and_then(|decl| Self::pending_embedding_value(decl, raw))
                .unwrap_or_else(|| raw.clone());
            row.push(value);
        }
        Ok(Some(row))
    }

    fn collect_pending_rows(&self, table: &str, bounded: bool) -> Result<DecodedRows> {
        let key = self.table_key(table);
        // A reader is positional against the table's **live** schema: that is
        // the `Vec<Value>` every caller of this method destructures by index.
        let order = self.table_schema_ids(table).unwrap_or_default();
        let fill = self.fill_values(table, &order);
        let declared = self.column_types(table).unwrap_or_default();
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for k in 0..entry.pending_rows.len() {
            let Some(row) = Self::pending_row_for_query(
                &entry.pending_rows,
                k,
                &order,
                &fill,
                &declared,
                None,
                bounded,
            )?
            else {
                continue;
            };
            rows.push((entry.pending_rows.row_id(k), row));
        }
        Ok(rows)
    }

    /// Identify the buffered rows in a batch without reading their cells.
    pub(crate) fn buffered_row_ids_for(
        &self,
        table: &str,
        ids: &std::collections::HashSet<usize>,
    ) -> std::collections::HashSet<usize> {
        let key = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Default::default();
        };
        ids.iter()
            .copied()
            .filter(|seq| entry.pending_rows.index_of(*seq).is_some())
            .collect()
    }

    /// The buffered rows among `ids`, looked up once for the whole batch: the
    /// per-row `pending_row` paid a `table_key` (a formatted, lowercased
    /// string) and a lock for every id.
    ///
    /// The walk runs over `ids`, not over the buffer: the buffer holds every
    /// row written since the last checkpoint, so scanning it made a query that
    /// needs ten rows pay for the whole table (`pending_pos` / the id-sorted
    /// buffer answer a lookup in O(1)/O(log n)).
    pub(crate) fn buffered_rows_for(
        &self,
        table: &str,
        ids: &std::collections::HashSet<usize>,
    ) -> Result<std::collections::HashMap<usize, Vec<Value>>> {
        let key = self.table_key(table);
        // The caller indexes the row by **position** against the live schema,
        // so the cells are laid out in that order here - not the buffer's own.
        let order = self.table_schema_ids(table).unwrap_or_default();
        let fill = self.fill_values(table, &order);
        let declared = self.column_types(table).unwrap_or_default();
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Ok(Default::default());
        };
        if entry.pending_rows.is_empty() {
            return Ok(Default::default());
        }
        let mut rows = std::collections::HashMap::new();
        let bounded = materialization::active();
        for &seq in ids {
            let Some(k) = entry.pending_rows.index_of(seq) else {
                continue;
            };
            if let Some(values) = Self::pending_row_for_query(
                &entry.pending_rows,
                k,
                &order,
                &fill,
                &declared,
                None,
                bounded,
            )? {
                rows.insert(seq, values);
            }
        }
        Ok(rows)
    }
    /// One row of the append buffer. The point-read path must not clone the
    /// whole buffer (a 20k-row insert made every search pay for 20k rows), and
    /// it must not scan it either: the buffer keeps a `seq -> position` map, so
    /// this is one lookup plus the row's own clone.
    pub(crate) fn pending_row(&self, table: &str, seq: usize) -> Option<Vec<Value>> {
        let key = self.table_key(table);
        // The row is rendered in the **live** schema, which is what every reader
        // of this accessor encodes against: a column dropped since stays in the
        // buffer but must not take a slot, or the retired value lands in the
        // surviving column's position.
        let (order, fill) = self
            .storage
            .catalog
            .get_table_by_name(table)
            .ok()
            .flatten()
            .map(|meta| {
                let fill = meta
                    .defaults
                    .iter()
                    .map(|d| {
                        d.as_deref()
                            .map(|text| Value::from_literal(&default_literal(text)))
                            .unwrap_or(Value::Null)
                    })
                    .collect::<Vec<_>>();
                (meta.ids, fill)
            })
            .unwrap_or_default();
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.buffered_row(seq, &order, &fill))
    }

    /// The stored text of one buffered row, for the paths that read a table the
    /// block cursor cannot serve (a table whose columns have no block layout has
    /// nothing but the append buffer).
    pub(crate) fn pending_row_text(&self, table: &str, seq: usize) -> Result<Option<Vec<u8>>> {
        if self.is_deleted(table, seq) {
            return Ok(None);
        }
        let Some(values) = self.pending_row(table, seq) else {
            return Ok(None);
        };
        let types = self.column_types(table)?;
        let literals: Vec<Literal> = values
            .iter()
            .map(|v| Literal::Str(mirror_cell_text(v)))
            .collect();
        Ok(Some(
            self.encode_row_stored(table, &literals, &types)?
                .into_bytes(),
        ))
    }

    /// The append buffer as a scan reads it, **already in `Value`s**.
    ///
    /// This is the table whose rows have not reached a checkpoint yet - the
    /// shape a fresh import leaves behind, and what the SDK benchmark measures.
    /// The generic path renders every cell to text (`mirror_cell_text`) and the
    /// caller parses it back, so a row that is already a `Value` pays two
    /// allocations per cell; here it is cloned once and used as it is.
    ///
    /// `None` means the table has blocks, and the caller takes the block path
    /// (where the same rows may be shadowed by a block's cells).
    pub(crate) fn buffered_rows_values(
        &self,
        table: &str,
        wanted: Option<&[usize]>,
    ) -> Result<Option<DecodedRows>> {
        let table = self.qualified_table(table);
        if !self.visible_block_ids(&table).is_empty() {
            return Ok(None);
        }
        let key = self.table_key(&table);
        if self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| entry.pending_rows.is_empty())
            .unwrap_or(true)
        {
            return Ok(None);
        }
        let read_ts = crate::read_ts();
        let dead = self.tombstone_set_at(&table, read_ts).unwrap_or_default();
        let view = self.append_view(&table, read_ts);
        // The buffer is cloned cell by cell under its own lock: cloning the
        // whole row first (`pending_rows_of`) copied the columns this read does
        // not want - a 20,000-row point filter copied 20,000 varchar strings to
        // throw them away.
        // The caller indexes the row by **position**, so materialise it in the
        // live schema's column order.
        let order = self.table_schema_ids(&table).unwrap_or_default();
        let fill = self.fill_values(&table, &order);
        let declared = self.column_types(&table).unwrap_or_default();
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return Ok(None);
        };
        materialization::reserve(
            entry
                .pending_rows
                .len()
                .saturating_mul(size_of::<(usize, Vec<Value>)>()),
        )?;
        let mut out: Vec<(usize, Vec<Value>)> = Vec::with_capacity(entry.pending_rows.len());
        let bounded = materialization::active();
        for k in 0..entry.pending_rows.len() {
            let seq = entry.pending_rows.row_id(k);
            if dead.contains(seq as u64) {
                continue;
            }
            if let Some(view) = &view {
                if !view.covers(seq, read_ts) {
                    continue;
                }
            }
            let Some(values) = Self::pending_row_for_query(
                &entry.pending_rows,
                k,
                &order,
                &fill,
                &declared,
                wanted,
                bounded,
            )?
            else {
                continue;
            };
            out.push((seq, values));
        }
        drop(tables);
        out.sort_by_key(|(seq, _)| *seq);
        Ok(Some(out))
    }

    /// The rows whose `bounds` column falls in range, read straight out of the
    /// blocks: a `DELETE`/`UPDATE` needs the row ids, not the rows, and
    /// materialising 100k `Value` rows to find 5k of them was most of the
    /// statement.
    pub(crate) fn row_ids_in_bounds(
        &self,
        table: &str,
        bounds: &ColumnBounds,
    ) -> Option<Vec<usize>> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()?;
        let root = self.blocks_root();
        let read_ts = crate::read_ts();
        // The bounds scan reads the raw fixed-width bytes: when the column has
        // in-place updates, those bytes are the pre-update cells. Returning
        // `None` sends the caller to the decoded rows (with the patch overlay).
        if let Some(column_id) = meta.ids.get(bounds.pos).copied() {
            let patch_handle = self.patch_handle(&table);
            if patch_handle.read().unwrap().has_column(column_id) {
                return None;
            }
        }
        let mut out: Vec<usize> = Vec::new();
        for id in self.visible_block_ids(&table) {
            let Ok(block) = self.block_map(&table, &root, id) else {
                break;
            };
            let version = block.version();
            let row_count: usize = version
                .created
                .last()
                .map(|c| c.cumulative_row_count as usize)
                .unwrap_or(0);
            let created_at = Self::created_at(version, read_ts);
            let scan = Self::column_scan(&block, &meta, &types, bounds)?;
            for slot in 0..row_count {
                if !Self::slot_visible(version, slot, created_at, read_ts) || !scan.matches(slot) {
                    continue;
                }
                out.push(
                    ((id.segment_id as usize) << 32)
                        | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY + slot),
                );
            }
        }
        // Rows above the last checkpoint are buffered as `Value`s; the same
        // bounds are applied to them directly.
        let dead = self.tombstone_set_at(&table, read_ts).unwrap_or_default();
        let lo = bounds.lo.as_ref();
        let hi = bounds.hi.as_ref();
        for (seq, values) in self.pending_rows_of(&table) {
            if dead.contains(seq as u64) {
                continue;
            }
            let Some(value) = values.get(bounds.pos) else {
                continue;
            };
            if matches!(value, Value::Null) {
                continue;
            }
            let low = lo.is_none_or(|lo| {
                matches!(
                    value.partial_cmp_value(lo),
                    Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                )
            });
            let high = hi.is_none_or(|hi| {
                matches!(
                    value.partial_cmp_value(hi),
                    Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                )
            });
            if low && high {
                out.push(seq);
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
    /// Every visible row of `table` for the columns at `wanted`, as typed
    /// column buffers.
    ///
    /// The caller decides what to do with them (filter, sort, project); this
    /// only decodes, in column order, skipping the rows the block's version and
    /// the tombstone set hide.
    /// The bounds check for one block, or `None` when the column cannot be
    /// read that way (var-length, a 16-bit float, no layout).
    pub(crate) fn column_scan<'a>(
        block: &'a MappedBlock,
        meta: &catalog::TableMeta,
        types: &[i32],
        bounds: &ColumnBounds,
    ) -> Option<ColumnScan<'a>> {
        let column_type = *types.get(bounds.pos)?;
        let column_id = meta.ids.get(bounds.pos).copied()?;
        let declared = meta.types.get(bounds.pos)?;
        let layout = layout_of(declared, column_type)?;
        let (body, _) = <MappedBlock as storage::format::BlockColumns>::column(block, column_id)?;
        let (data, nulls) =
            storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
        let number = |value: &Value| -> Option<Num> {
            match value {
                Value::Float(f) => Some(Num::F(*f)),
                Value::Int(i) => Some(Num::I(*i)),
                _ => None,
            }
        };
        Some(ColumnScan {
            data,
            nulls,
            layout,
            column_type,
            lo: match &bounds.lo {
                Some(value) => Some(number(value)?),
                None => None,
            },
            hi: match &bounds.hi {
                Some(value) => Some(number(value)?),
                None => None,
            },
        })
    }

    pub(crate) fn read_columns_batch(
        &self,
        table: &str,
        wanted: &[usize],
        bounds: Option<&ColumnBounds>,
    ) -> Result<Option<Batch>> {
        Ok(self
            .read_columns_with_limit(table, wanted, bounds, None, None)?
            .map(|(_, batch)| batch))
    }

    /// Like [`Self::read_columns_batch`], also returning the row ids in the
    /// same order. Returns `None` if a block cannot be mapped, never a partial
    /// batch.
    pub(crate) fn read_columns_batch_with_ids(
        &self,
        table: &str,
        wanted: &[usize],
    ) -> Result<Option<(Vec<usize>, Batch)>> {
        self.read_columns_with_limit(table, wanted, None, None, None)
    }

    pub(crate) fn read_columns_batch_bounded(
        &self,
        table: &str,
        wanted: &[usize],
        bounds: Option<&ColumnBounds>,
        limit: &mut Materialization,
        page: Option<&BoundedPage<'_>>,
    ) -> Result<Option<Batch>> {
        let result = self.read_columns_with_limit(table, wanted, bounds, Some(limit), page)?;
        limit.check()?;
        Ok(result.map(|(_, batch)| batch))
    }

    fn read_columns_with_limit(
        &self,
        table: &str,
        wanted: &[usize],
        bounds: Option<&ColumnBounds>,
        limit: Option<&mut Materialization>,
        page: Option<&BoundedPage<'_>>,
    ) -> Result<Option<(Vec<usize>, Batch)>> {
        let mut budget = limit
            .map(ColumnBudget::Explicit)
            .or_else(|| materialization::current().map(ColumnBudget::Request));
        let mut codebook_error = None;
        let result = self.read_columns_with_limit_opt(
            table,
            wanted,
            bounds,
            budget.as_mut(),
            page,
            &mut codebook_error,
        );
        // A failed charge stops the optional decoder. Propagate it before
        // callers can interpret None as permission to try a row scan.
        if let Some(ColumnBudget::Request(memory)) = budget {
            memory.lock().unwrap().check()?;
        }
        match codebook_error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    fn read_columns_with_limit_opt(
        &self,
        table: &str,
        wanted: &[usize],
        bounds: Option<&ColumnBounds>,
        mut limit: Option<&mut ColumnBudget<'_>>,
        page: Option<&BoundedPage<'_>>,
        codebook_error: &mut Option<Error>,
    ) -> Option<(Vec<usize>, Batch)> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()?;
        let root = self.blocks_root();
        let read_ts = crate::read_ts();
        let blocks = self.visible_block_ids(&table);
        let dead = self.tombstone_set_at(&table, read_ts).unwrap_or_default();
        let patch_handle = self.patch_handle(&table);
        let db_id = self.database_id_of(&table);
        let codebooks = match self.resolve_column_codebooks(db_id, meta.id, &meta.ids, &meta.types)
        {
            Ok(codebooks) => codebooks,
            Err(error) => {
                *codebook_error = Some(error);
                return None;
            }
        };
        let page_full = |rows| page.is_some_and(|page| rows >= page.end);
        let predicate = page.and_then(|page| {
            page.predicate
                .map(|predicate| (predicate, page.predicate_columns))
        });
        let mut filter_row = predicate.map_or_else(Vec::new, |_| vec![Value::Null; types.len()]);
        let mut seqs: Vec<usize> = Vec::new();
        let mut data: Vec<ColumnData> = wanted
            .iter()
            .map(|pos| column_buffer(&meta.types[*pos]))
            .collect();
        let mut out_of_order = false;
        let mut last = 0usize;
        let mut shown_slots: Vec<usize> = Vec::new();
        for id in &blocks {
            if page_full(seqs.len()) {
                break;
            }
            if let Some(limit) = limit.as_deref_mut() {
                limit.charge(0)?;
            }
            let patch_guard = patch_handle.read().unwrap();
            let read_patch =
                (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, read_ts));
            let Ok(block) = self.block_map(&table, &root, *id) else {
                // Never answer a partial batch: a bounded scan would under-fill
                // the page and a mask could silently drop a whole block's rows.
                return None;
            };
            let version = block.version();
            let row_count: usize = version
                .created
                .last()
                .map(|c| c.cumulative_row_count as usize)
                .unwrap_or(0);
            let created_at = Self::created_at(version, read_ts);
            let seq_base = ((id.segment_id as u64) << 32)
                | (u64::from(id.block_id) * DEFAULT_BLOCK_CAPACITY as u64);
            // A predicate on a fixed-width column is applied here, on the
            // mapped bytes: decoding every row into `Value`s and comparing
            // afterwards is what made a filtered scan cost more than an
            // unfiltered one. A column with committed in-place updates cannot
            // use the raw bytes (they still hold the pre-update cells): the
            // filter falls back to the decoded values.
            let scan = bounds.and_then(|bounds| {
                let column_id = meta.ids.get(bounds.pos).copied()?;
                if read_patch.is_some_and(|p| p.has_column(column_id)) {
                    return None;
                }
                Self::column_scan(&block, &meta, &types, bounds)
            });
            // The slots this block shows, ascending: one pass over the
            // version decides them and every column decodes just those.
            shown_slots.clear();
            let mut filter_outlines_charged = false;
            for slot in 0..row_count {
                if page_full(seqs.len()) {
                    break;
                }
                if Self::slot_visible(version, slot, created_at, read_ts) {
                    let seq = ((id.segment_id as usize) << 32)
                        | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY + slot);
                    if dead.contains(seq as u64) {
                        continue;
                    }
                    if let Some(scan) = &scan {
                        if !scan.matches(slot) {
                            continue;
                        }
                    }
                    if let Some((predicate, positions)) = predicate {
                        for &pos in positions {
                            let mut column = column_buffer(&meta.types[pos]);
                            match Self::decode_block_column_limited(
                                &meta.ids,
                                &meta.types,
                                &types,
                                &codebooks,
                                block.as_ref(),
                                pos,
                                &[slot],
                                &mut column,
                                limit.as_deref_mut(),
                                !filter_outlines_charged,
                                seq_base,
                                read_patch,
                            ) {
                                Ok(Some(())) => {}
                                Ok(None) => return None,
                                Err(error) => {
                                    *codebook_error = Some(error);
                                    return None;
                                }
                            }
                            filter_row[pos] = column.value_at(0);
                        }
                        filter_outlines_charged = true;
                        if !predicate.eval_predicate(&filter_row) {
                            continue;
                        }
                    }
                    if let Some(limit) = limit.as_deref_mut() {
                        limit.charge(32)?;
                    }
                    shown_slots.push(slot);
                    if seq < last {
                        out_of_order = true;
                    }
                    last = seq;
                    seqs.push(seq);
                }
            }
            for (out, pos) in wanted.iter().enumerate() {
                match Self::decode_block_column_limited(
                    &meta.ids,
                    &meta.types,
                    &types,
                    &codebooks,
                    block.as_ref(),
                    *pos,
                    &shown_slots,
                    &mut data[out],
                    limit.as_deref_mut(),
                    !filter_outlines_charged
                        || predicate.is_none_or(|(_, columns)| !columns.contains(pos)),
                    seq_base,
                    read_patch,
                ) {
                    Ok(Some(())) => {}
                    Ok(None) => return None,
                    Err(error) => {
                        *codebook_error = Some(error);
                        return None;
                    }
                }
            }
        }
        // Rows a commit appended since the last checkpoint live in the append
        // buffer; they are `Value`s, so they are appended as they are. The
        // buffer is walked in place: copying it first cost a full row copy per
        // scan (20k buffered rows made every query 20 ms slower).
        let view = self.append_view(&table, read_ts);
        let order = self.table_schema_ids(&table).unwrap_or_default();
        let fill = self.fill_values(&table, &order);
        let declared = self.column_types(&table).unwrap_or_default();
        let buffered_empty = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&self.table_key(&table))
                .map(|entry| entry.pending_rows.is_empty())
                .unwrap_or(true)
        };
        if !buffered_empty {
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&self.table_key(&table));
            for (pending, index) in entry.into_iter().flat_map(|entry| {
                (0..entry.pending_rows.len()).map(|index| (&entry.pending_rows, index))
            }) {
                if page_full(seqs.len()) {
                    break;
                }
                if index % DEFAULT_BLOCK_CAPACITY == 0 {
                    if let Some(limit) = limit.as_deref_mut() {
                        limit.charge(0)?;
                    }
                }
                let seq = pending.row_id(index);
                if dead.contains(seq as u64) {
                    continue;
                }
                if let Some(view) = &view {
                    if !view.covers(seq, read_ts) {
                        continue;
                    }
                }
                let cell = |pos: usize, limit: Option<&mut ColumnBudget<'_>>| {
                    let col_id = order.get(pos).copied();
                    if let Some(limit) = limit {
                        if let Some(vector) = col_id.and_then(|id| pending.vector_at(index, id)) {
                            limit.charge(crate::engine::state::PendingRows::vector_text_bytes(
                                vector,
                            ))?;
                        }
                    }
                    let value = col_id
                        .and_then(|id| {
                            if let Some(vector) = pending.vector_at(index, id) {
                                let decl = declared.get(pos).map(String::as_str).unwrap_or("");
                                return Some(std::borrow::Cow::Owned(
                                    Self::pending_typed_embedding(decl, vector),
                                ));
                            }
                            let raw = pending.cell(index, id)?;
                            let converted = declared
                                .get(pos)
                                .and_then(|d| Self::pending_embedding_value(d, raw.as_ref()));
                            Some(match converted {
                                Some(value) => std::borrow::Cow::Owned(value),
                                None => raw,
                            })
                        })
                        .or_else(|| fill.get(pos).map(std::borrow::Cow::Borrowed));
                    Some(value)
                };
                if let Some((predicate, positions)) = predicate {
                    for &pos in positions {
                        let value = cell(pos, limit.as_deref_mut())?;
                        if let Some(limit) = limit.as_deref_mut() {
                            let bytes = match value.as_deref() {
                                Some(Value::Str(value)) => value.len().saturating_mul(2),
                                Some(Value::Embedding { bytes, .. }) => {
                                    bytes.len().saturating_mul(2)
                                }
                                _ => 0,
                            };
                            limit.charge(32usize.saturating_add(bytes))?;
                        }
                        filter_row[pos] = value
                            .map(std::borrow::Cow::into_owned)
                            .unwrap_or(Value::Null);
                    }
                    if !predicate.eval_predicate(&filter_row) {
                        continue;
                    }
                }
                if seq < last {
                    out_of_order = true;
                }
                last = seq;
                if let Some(limit) = limit.as_deref_mut() {
                    limit.charge(32)?;
                }
                seqs.push(seq);
                for (out, pos) in wanted.iter().enumerate() {
                    let value = cell(*pos, limit.as_deref_mut())?;
                    if let Some(limit) = limit.as_deref_mut() {
                        let bytes = match value.as_deref() {
                            Some(Value::Str(value)) => value.len().saturating_mul(2),
                            Some(Value::Embedding { bytes, .. }) => bytes.len().saturating_mul(2),
                            _ => 0,
                        };
                        limit.charge(32usize.saturating_add(bytes))?;
                    }
                    match value {
                        Some(v) => data[out].push_value(&v),
                        None => data[out].push_null(),
                    }
                }
            }
        }
        if blocks.is_empty() && seqs.is_empty() && limit.is_none() {
            return None;
        }
        let row_count = seqs.len();
        if out_of_order && row_count > 0 {
            let mut order: Vec<usize> = (0..row_count).collect();
            order.sort_by_key(|i| seqs[*i]);
            let sorted_seqs: Vec<usize> = order.iter().map(|&i| seqs[i]).collect();
            seqs = sorted_seqs;
            for column in &mut data {
                if let Some(limit) = limit.as_deref_mut() {
                    limit.charge(column.allocated_bytes())?;
                }
                *column = permute_column(column, &order);
            }
        }
        Some((
            seqs,
            Batch::new(
                wanted
                    .iter()
                    .map(|pos| meta.columns.get(*pos).cloned().unwrap_or_default())
                    .collect(),
                data,
                row_count,
            ),
        ))
    }
    /// The rows at `rows` only, decoded in rowid order, as typed column
    /// buffers.
    ///
    /// The indexed-lookup counterpart of read_columns_batch: that one decodes
    /// every visible row of the table, which is right for a scan and wrong for a
    /// secondary-index lookup that already knows the few rows it matched. Each
    /// block named by a rowid is read and decoded once, and the decoder's
    /// visibility mask is narrowed to the requested slots, so the emitted cells
    /// line up one-for-one with the sorted run of rowids.
    pub(crate) fn read_columns_batch_for_rows(
        &self,
        table: &str,
        wanted: &[usize],
        rows: &[u64],
    ) -> Result<Option<Batch>> {
        let mut codebook_error = None;
        let result = self.read_columns_batch_for_rows_opt(table, wanted, rows, &mut codebook_error);
        match codebook_error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    fn read_columns_batch_for_rows_opt(
        &self,
        table: &str,
        wanted: &[usize],
        rows: &[u64],
        codebook_error: &mut Option<Error>,
    ) -> Option<Batch> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()?;
        let root = self.blocks_root();
        let read_ts = crate::read_ts();
        let dead = self.tombstone_set_at(&table, read_ts).unwrap_or_default();
        // Only the buffered rows this read asks for are copied out of the
        // append buffer: an index lookup names a handful of ids, and cloning
        // the whole buffer for them made every lookup pay for the buffer's
        // size (20k rows = 20 ms per query).
        // Nothing is buffered for a table that was checkpointed, and building
        // the membership set anyway hashed every id of every lookup (11% of a
        // 1000-row indexed range query).
        let buffered: std::collections::HashMap<usize, Vec<Value>> = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&self.table_key(&table)) {
                Some(entry) if !entry.pending_rows.is_empty() => {
                    let requested: std::collections::HashSet<usize> =
                        rows.iter().map(|seq| *seq as usize).collect();
                    (0..entry.pending_rows.len())
                        .filter_map(|k| {
                            let seq = entry.pending_rows.row_id(k);
                            if !requested.contains(&seq) {
                                return None;
                            }
                            let values = Self::pending_row_for_query(
                                &entry.pending_rows,
                                k,
                                &meta.ids,
                                &[],
                                &meta.types,
                                None,
                                false,
                            )
                            .ok()??;
                            Some((seq, values))
                        })
                        .collect()
                }
                _ => Default::default(),
            }
        };
        let blocks = self.visible_block_ids(&table);
        let patch_handle = self.patch_handle(&table);
        let db_id = self.database_id_of(&table);
        let codebooks = match self.resolve_column_codebooks(db_id, meta.id, &meta.ids, &meta.types)
        {
            Ok(codebooks) => codebooks,
            Err(error) => {
                *codebook_error = Some(error);
                return None;
            }
        };

        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|i| rows[*i]);

        let mut data: Vec<ColumnData> = wanted
            .iter()
            .map(|pos| column_buffer(&meta.types[*pos]))
            .collect();
        let mut count = 0usize;

        let mut at = 0usize;
        while at < order.len() {
            let seq = rows[order[at]] as usize;
            let segment_id = (seq >> 32) as u32;
            let offset = (seq as u64) & 0xffff_ffff;
            let block_index = (offset / DEFAULT_BLOCK_CAPACITY as u64) as u16;
            let mut end = at + 1;
            while end < order.len() {
                let s = rows[order[end]] as usize;
                let o = (s as u64) & 0xffff_ffff;
                if (s >> 32) as u32 != segment_id
                    || (o / DEFAULT_BLOCK_CAPACITY as u64) as u16 != block_index
                {
                    break;
                }
                end += 1;
            }
            let slots: Vec<usize> = (at..end)
                .map(|k| ((rows[order[k]] & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY as u64) as usize)
                .collect();
            let decoded = blocks
                .iter()
                .find(|b| b.segment_id == segment_id && b.block_id == block_index)
                .and_then(|id| {
                    let patch_guard = patch_handle.read().unwrap();
                    let read_patch =
                        (!patch_guard.is_empty()).then(|| PatchRead::new(&patch_guard, read_ts));
                    let block = self.block_map(&table, &root, *id).ok()?;
                    let version = block.version();
                    let row_count: usize = version
                        .created
                        .last()
                        .map(|c| c.cumulative_row_count as usize)
                        .unwrap_or(0);
                    let created_at = Self::created_at(version, read_ts);
                    // Only the candidate slots this block holds, and only the
                    // ones its `version` still shows: the decoder walks that
                    // list, never the block's whole window.
                    let shown: Vec<usize> = slots
                        .iter()
                        .copied()
                        .filter(|slot| {
                            *slot < row_count
                                && Self::slot_visible(version, *slot, created_at, read_ts)
                        })
                        .collect();
                    let mut cols: Vec<ColumnData> = wanted
                        .iter()
                        .map(|pos| column_buffer(&meta.types[*pos]))
                        .collect();
                    let seq_base = ((segment_id as u64) << 32)
                        | (u64::from(block_index) * DEFAULT_BLOCK_CAPACITY as u64);
                    for (o, pos) in wanted.iter().enumerate() {
                        match Self::decode_block_column(
                            &meta.ids,
                            &meta.types,
                            &types,
                            &codebooks,
                            block.as_ref(),
                            *pos,
                            &shown,
                            &mut cols[o],
                            seq_base,
                            read_patch,
                        ) {
                            Ok(Some(())) => {}
                            Ok(None) => return None,
                            Err(error) => {
                                *codebook_error = Some(error);
                                return None;
                            }
                        }
                    }
                    Some((cols, shown))
                });
            // The decoder emits only the *shown* slots of this run, in
            // ascending slot order, so the k-th shown slot is the k-th row of
            // its output. A hidden slot shortens the output and would shift
            // every later row, so each slot is mapped through the same
            // visibility the decoder used - not through its own position.
            let visible_run: Vec<Option<usize>> = match &decoded {
                Some((_, shown)) => {
                    let mut emitted = 0usize;
                    slots
                        .iter()
                        .map(|slot| {
                            // `shown` is ascending, so a pointer walk answers
                            // "was this slot emitted" in O(1) amortised.
                            if shown.get(emitted) == Some(slot) {
                                let at_emitted = emitted;
                                emitted += 1;
                                Some(at_emitted)
                            } else {
                                None
                            }
                        })
                        .collect()
                }
                None => vec![None; slots.len()],
            };
            for k in at..end {
                let s = rows[order[k]] as usize;
                let is_dead = dead.contains(s as u64);
                let run_index = visible_run[k - at];
                count += 1;
                for (o, pos) in wanted.iter().enumerate() {
                    let cell = if is_dead {
                        None
                    } else if let (Some((cols, _)), Some(ri)) = (&decoded, run_index) {
                        Some(cols[o].value_at(ri))
                    } else {
                        // Either the block does not hold this slot at all (the
                        // row was written after the last checkpoint, so its
                        // slot is past the block's `row_count`), or the version
                        // hides it. The append buffer decides: a buffered row
                        // is the row, and only a genuinely absent one is NULL.
                        // Checking the buffer only when `decoded` was `None`
                        // made a row inserted after a checkpoint read as NULL
                        // through an indexed lookup, because the block for its
                        // slot existed but did not cover it yet.
                        buffered.get(&s).and_then(|v| v.get(*pos).cloned())
                    };
                    match cell {
                        Some(v) => data[o].push_value(&v),
                        None => data[o].push_null(),
                    }
                }
            }
            at = end;
        }

        Some(Batch::new(
            wanted
                .iter()
                .map(|pos| meta.columns.get(*pos).cloned().unwrap_or_default())
                .collect(),
            data,
            count,
        ))
    }
    /// Appends one column of a decoded block to `out`, skipping the rows the
    /// version hides.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decode_block_column(
        ids: &[u64],
        type_text: &[String],
        types: &[i32],
        codebooks: &ColumnCodebooks,
        columns: &dyn BlockColumns,
        pos: usize,
        // The block's slots to emit, ascending: every visible slot for a scan,
        // the index's candidates for a lookup. Walking them costs the kept
        // rows, not the block's whole window.
        slots: &[usize],
        out: &mut ColumnData,
        seq_base: u64,
        patch: Option<PatchRead<'_>>,
    ) -> Result<Option<()>> {
        Self::decode_block_column_limited(
            ids, type_text, types, codebooks, columns, pos, slots, out, None, true, seq_base, patch,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_block_column_limited(
        ids: &[u64],
        type_text: &[String],
        types: &[i32],
        codebooks: &ColumnCodebooks,
        columns: &dyn BlockColumns,
        pos: usize,
        slots: &[usize],
        out: &mut ColumnData,
        limit: Option<&mut ColumnBudget<'_>>,
        charge_outline: bool,
        seq_base: u64,
        patch: Option<PatchRead<'_>>,
    ) -> Result<Option<()>> {
        let mut codebook_error = None;
        let result = Self::decode_block_column_limited_opt(
            ids,
            type_text,
            types,
            codebooks,
            columns,
            pos,
            slots,
            out,
            limit,
            charge_outline,
            seq_base,
            patch,
            &mut codebook_error,
        );
        match codebook_error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_block_column_limited_opt(
        ids: &[u64],
        type_text: &[String],
        types: &[i32],
        codebooks: &ColumnCodebooks,
        columns: &dyn BlockColumns,
        pos: usize,
        slots: &[usize],
        out: &mut ColumnData,
        mut limit: Option<&mut ColumnBudget<'_>>,
        charge_outline: bool,
        seq_base: u64,
        patch: Option<PatchRead<'_>>,
        codebook_error: &mut Option<Error>,
    ) -> Option<()> {
        let column_type = types.get(pos)?;
        let column_id = ids.get(pos).copied().unwrap_or(pos as u64);
        let patch = patch.filter(|p| p.has_column(column_id));
        let (raw_body, raw_outline) = columns.column(column_id)?;
        let layout = layout_of(&type_text[pos], *column_type)?;
        let (data, null_bitmap) =
            storage::definition::format::split_body_refs(raw_body, DEFAULT_BLOCK_CAPACITY, layout);
        let kind = outline_kind(&type_text[pos]);
        let shape = embedding_shape(&type_text[pos]);
        let pq_codec = if kind == OutlineKind::Tensor {
            storage::definition::multivector::codec_of_type_text(&type_text[pos])
                .ok()
                .filter(|codec| codec.is_pq())
        } else {
            None
        };
        if charge_outline && kind != OutlineKind::None && !slots.is_empty() {
            if let Some(limit) = limit.as_deref_mut() {
                limit.charge(raw_outline.len().saturating_mul(64))?;
            }
        }
        for row in slots.iter().copied() {
            if let Some(limit) = limit.as_deref_mut() {
                limit.charge(32)?;
            }
            // A committed in-place update replaces the decoded cell (including
            // turning a stored value into SQL NULL and back). The loop's
            // fixed 32-byte charge stays; a variable-length replacement also
            // charges its payload exactly as a stored VARCHAR/JSON cell does.
            if let Some(p) = patch {
                if let Some(value) = p.get(seq_base + row as u64, column_id) {
                    let owned;
                    let value = if let Some((dim, elem)) = shape {
                        match value {
                            Value::Null => value,
                            Value::Embedding { .. } => {
                                if let Some(limit) = limit.as_deref_mut() {
                                    if let Value::Embedding { bytes, .. } = value {
                                        limit.charge(bytes.len().saturating_mul(64))?;
                                    }
                                }
                                value
                            }
                            other => {
                                let renders_null = matches!(
                                    other,
                                    Value::Str(text) if text.eq_ignore_ascii_case("null")
                                );
                                let width = storage::definition::format::embedding_size(elem, dim);
                                if let Some(limit) = limit.as_deref_mut() {
                                    if !renders_null {
                                        limit.charge(width.saturating_mul(64))?;
                                    }
                                }
                                let rendered;
                                let text = match other {
                                    Value::Str(text) => text.as_str(),
                                    _ => {
                                        rendered = other.to_slt_string();
                                        rendered.as_str()
                                    }
                                };
                                match encode_value_with_shape(
                                    &type_text[pos],
                                    Some((dim, elem)),
                                    *column_type,
                                    text,
                                ) {
                                    Ok(Some(bytes)) => {
                                        owned = Value::Embedding {
                                            dimension: dim,
                                            element_type: elem,
                                            bytes,
                                        };
                                    }
                                    Ok(None) => owned = Value::Null,
                                    Err(_) => {
                                        owned = Value::Embedding {
                                            dimension: dim,
                                            element_type: elem,
                                            bytes: vec![0u8; width],
                                        };
                                    }
                                }
                                &owned
                            }
                        }
                    } else {
                        if let Some(limit) = limit.as_deref_mut() {
                            match value {
                                Value::Str(text) => {
                                    let factor = if *column_type == 22 { 64 } else { 2 };
                                    limit.charge(text.len().saturating_mul(factor))?;
                                }
                                Value::Embedding { bytes, .. } => {
                                    limit.charge(bytes.len().saturating_mul(64))?;
                                }
                                _ => {}
                            }
                        }
                        value
                    };
                    out.push_value(value);
                    continue;
                }
            }
            let null = null_bitmap.len() > row / 8 && null_bitmap[row / 8] & (1 << (row % 8)) == 0;
            if null {
                out.push_null();
                continue;
            }
            if let Some(limit) = limit.as_deref_mut() {
                if matches!(layout, ColumnLayout::VarLen(16)) {
                    let bytes = varchar_slot_bytes(data, row, raw_outline)?;
                    let factor = if *column_type == 22 { 64 } else { 2 };
                    limit.charge(bytes.len().saturating_mul(factor))?;
                    if *column_type == 9 {
                        // PostgreSQL derives NULL from the on-disk validity bitmap.
                        // A valid varchar cell may contain the four bytes "null".
                        let ColumnData::Utf8 { text, .. } = out else {
                            return None;
                        };
                        text.push(std::str::from_utf8(bytes).ok()?);
                        out.push_valid(true);
                        continue;
                    }
                } else if shape.is_some() {
                    if let ColumnLayout::Fixed(width) = layout {
                        limit.charge(width.saturating_mul(64))?;
                    }
                }
            }
            if let Some((dim, elem)) = shape {
                let width = storage::definition::format::embedding_size(elem, dim);
                let at = row * width;
                match data.get(at..at + width) {
                    Some(bytes) => out.push_embedding(dim, elem, bytes),
                    None => out.push_null(),
                }
                continue;
            }
            // A tensor / multivector / sparse / array cell is a slot into the
            // column's outline: the value exists only as text, and `Utf8` is the
            // buffer its declared type maps to (`column_buffer`). Declining the
            // column here made a one-column projection of such a table fall back
            // to the whole operator chain (`try_projection` -> `None`), which is
            // what the multivector round-trip test catches. The row path decodes
            // the same slots (`decode_rows_of`), so both agree on the text.
            if kind != OutlineKind::None {
                let text = match kind {
                    OutlineKind::Tensor => {
                        let at = row * 8;
                        let slot = data.get(at..at + 8).unwrap_or(&[]);
                        if let Err(error) = check_multivector_codebook(
                            &type_text[pos],
                            pq_codec,
                            tensor_slot_count(slot),
                            codebooks.get(pos).and_then(|c| c.as_deref()),
                        ) {
                            *codebook_error = Some(error);
                            return None;
                        }
                        decode_tensor_value(
                            &type_text[pos],
                            slot,
                            raw_outline,
                            codebooks.get(pos).and_then(|c| c.as_deref()),
                        )
                    }
                    OutlineKind::TensorArray => {
                        let at = row * 8;
                        decode_tensorarray_value(
                            &type_text[pos],
                            data.get(at..at + 8).unwrap_or(&[]),
                            raw_outline,
                        )
                    }
                    OutlineKind::Sparse => {
                        let at = row * 16;
                        decode_sparse_value(
                            &type_text[pos],
                            data.get(at..at + 16).unwrap_or(&[]),
                            raw_outline,
                        )
                    }
                    OutlineKind::Array => {
                        let at = row * 8;
                        decode_array_value(
                            &type_text[pos],
                            data.get(at..at + 8).unwrap_or(&[]),
                            raw_outline,
                        )
                    }
                    OutlineKind::None => None,
                };
                out.push_value(&text.map(parse_owned_value).unwrap_or(Value::Null));
                continue;
            }
            // A text column is written straight into its buffer: the cell never
            // becomes a `Value` and, for varchar, never a `String` either.
            if matches!(out, ColumnData::Utf8 { .. }) {
                let ColumnData::Utf8 { text, .. } = out else {
                    unreachable!()
                };
                let ok = decode_text_cell(
                    &type_text[pos],
                    *column_type,
                    layout,
                    data,
                    row,
                    raw_outline,
                    text,
                )?;
                // The cell is in the text buffer, so the bitmap owes one bit:
                // appended here it stays the same length as the buffer, which a
                // "patch the last bit" call could not guarantee.
                out.push_valid(ok);
                continue;
            }
            let value = match kind {
                OutlineKind::None => match layout {
                    ColumnLayout::CompactBit => data
                        .get(row / 8)
                        .map(|b| Value::Bool(b & (1 << (row % 8)) != 0))
                        .unwrap_or(Value::Null),
                    ColumnLayout::Fixed(width) => {
                        match decode_scalar_value(*column_type, width, data, row) {
                            Some(v) => v,
                            None => decode_value_shaped(
                                &type_text[pos],
                                *column_type,
                                data,
                                row,
                                raw_outline,
                                shape,
                            )
                            .map(parse_owned_value)
                            .unwrap_or(Value::Null),
                        }
                    }
                    ColumnLayout::VarLen(_) => decoded_text_value(
                        decode_value_shaped(
                            &type_text[pos],
                            *column_type,
                            data,
                            row,
                            raw_outline,
                            shape,
                        ),
                        *column_type,
                    ),
                },
                _ => return None,
            };
            out.push_value(&value);
        }
        Some(())
    }
    /// Every row of the table as the engine works with it: the block files'
    /// cells (decoded by `decode_rows_of_values`) plus the append buffer's,
    /// which are `Value`s already.
    pub(crate) async fn read_blocks_values(
        &self,
        table: &str,
        wanted: Option<&[usize]>,
        prune: &[crate::fast_rough_filter::PruneCond],
        keep: RowFilter<'_>,
        rows_wanted: Option<&std::collections::HashSet<usize>>,
    ) -> Result<BlockValueRows> {
        self.read_blocks_values_at(table, wanted, prune, keep, rows_wanted, crate::read_ts())
            .await
    }

    /// [`Self::read_blocks_values`] with the statement's read timestamp passed
    /// **by value**.
    ///
    /// The read timestamp lives in a thread-local, which is correct only while
    /// the statement stays on its own thread. Decoding now runs on the blocking
    /// pool, where that thread-local does not exist and would read
    /// `u64::MAX` - i.e. every row would look visible, including rows deleted
    /// after the statement began. Taking the timestamp before the dispatch and
    /// passing it in keeps the snapshot semantics intact.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn read_blocks_values_at(
        &self,
        table: &str,
        wanted: Option<&[usize]>,
        prune: &[crate::fast_rough_filter::PruneCond],
        keep: RowFilter<'_>,
        rows_wanted: Option<&std::collections::HashSet<usize>>,
        read_ts: u64,
    ) -> Result<BlockValueRows> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let types: Vec<i32> = meta
            .types
            .iter()
            .map(|t| {
                column_type_of(t).ok_or_else(|| {
                    Error::Invalid(format!(
                        "column type '{t}' is not supported by the C++ block reader"
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let db_id = self.database_id_of(&table);
        let root = self.blocks_root();

        let mut rows: Vec<(usize, Vec<Value>)> = Vec::new();
        // The mirror is segmented (`seg_{id}/blk_{n}`), and a row's id carries
        // its segment in the high 32 bits, so the block map - not a hardcoded
        // `seg_0` - decides what a row's id is. Reading only `seg_0` here made
        // a compacted table (whose rows live in the next segment id) come back
        // at the wrong ids, and the restore then wrote a second copy of every
        // row.
        // A compaction leaves the source segments' directories in place (the
        // reference keeps them until `Cleanup`), so the block index still lists
        // them. A reader must skip them, exactly as the reference skips a
        // segment whose `drop|seg|` ts is at or below its `begin_ts`.
        let blocks: Vec<BlockId> = self.visible_block_ids(&table);
        // A table whose first commit has not reached a checkpoint yet has no
        // block file at all: its rows are in the append buffer, and that is
        // still a readable table.
        //
        // An index already named the rows, so the buffer is probed for those
        // ids only. Cloning the whole buffer here is O(table) per query: a
        // 200k-row table kept every row in the append buffer until its first
        // checkpoint, and each KNN query deep-cloned all of them (each row
        // carrying its embedding text) before dropping all but ten. That was
        // the query path's cost, not the graph search (measured 33.6 ms vs
        // 0.38 ms for the same search called directly).
        let buffered: std::collections::HashMap<usize, Vec<Value>> = match rows_wanted {
            Some(rows) => self.buffered_rows_for(&table, rows)?,
            None => self.pending_rows_for_query(&table)?.into_iter().collect(),
        };
        if blocks.is_empty() && buffered.is_empty() {
            return Err(Error::NotFound(format!("no blocks for table '{table}'")));
        }
        // Resolve the conditions once against the schema; a column the record
        // does not cover (vector/sparse/tensor/bool) keeps its condition and
        // `may_contain` answers `true` for it.
        // A block's prefilter bounds are recomputed only when the block is
        // rewritten; a column with an in-place update (still overlaid from the
        // journal) has stale bounds here. Drop its conditions from the prune
        // set - the remaining columns' bounds are still valid, and the
        // predicate re-checks every row of a kept block.
        let patched_columns: Vec<bool> = {
            let patch_handle = self.patch_handle(&table);
            let journal = patch_handle.read().unwrap();
            meta.ids.iter().map(|id| journal.has_column(*id)).collect()
        };
        let resolved: Vec<(usize, crate::fast_rough_filter::PruneOp, expression::Value)> = prune
            .iter()
            .filter_map(|cond| {
                meta.columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(&cond.column))
                    .map(|i| (i, cond.op, cond.value.clone()))
            })
            .filter(|(i, _, _)| !patched_columns.get(*i).copied().unwrap_or(false))
            .collect();
        // The blocks that survive pruning and the index's row filter, in scan
        // order. Selecting them is serial (each test is a catalog read), the
        // decoding that follows is not (plan 6.13.2).
        let mut candidates: Vec<(usize, BlockId)> = Vec::new();
        for (at, id) in blocks.into_iter().enumerate() {
            if !resolved.is_empty() {
                // Skip a block the prefilter rules out without reading a single
                // column file.
                let key = format!(
                    "blk|{}|{}|{}|{}|fast_rough_filter",
                    db_id, meta.id, id.segment_id, id.block_id
                );
                if let Ok(Some(record)) = self.storage.catalog.store().get(key.as_bytes()) {
                    if let Some(filters) = crate::fast_rough_filter::Filters::decode(&record) {
                        if !filters.may_contain_all(&resolved) {
                            #[cfg(test)]
                            PRUNED_BLOCKS.with(|n| n.set(n.get() + 1));
                            continue;
                        }
                    }
                }
            }
            // An index answered: a block that holds none of the wanted rows is
            // never read. Skipping the row *decode* (below) still paid for the
            // block read, its version file and its column bodies - on a 20k-row
            // table a ten-row result touched twenty blocks.
            if let Some(rows) = rows_wanted {
                let any = rows.iter().any(|seq| {
                    ((*seq >> 32) as u32) == id.segment_id
                        && (*seq as u64 & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY as u64
                            == u64::from(id.block_id)
                });
                if !any {
                    continue;
                }
            }
            candidates.push((at, id));
        }
        // A rewrite replaces a block's files; a mapping that failed once can
        // succeed on a fresh generation. Giving up here answers `no blocks for
        // table` for a table that has them.
        let map = |id: BlockId| -> Option<Arc<crate::blocks::MappedBlock>> {
            match self.block_map(&table, &root, id) {
                Ok(block) => Some(block),
                Err(_) => {
                    self.block_written(id);
                    self.block_map(&table, &root, id).ok()
                }
            }
        };
        let decode = |id: BlockId, keep: RowFilter<'_>| {
            self.decode_block_visible(
                &table,
                &root,
                &meta,
                &types,
                id,
                wanted,
                keep,
                rows_wanted,
                read_ts,
            )
        };
        // A predicate is `&dyn Fn`, which is not `Sync`, so the parallel path
        // only exists when there is none. It is also the common case: a scan
        // without a pushed-down equality decodes plain (plan 6.13.2).
        //
        // A table with in-place patches takes the sequential path: its decode
        // must hold the patch read lock across the block mapping and decode to
        // stay coherent with a checkpoint folding the journal, and a read guard
        // cannot be shared across the CPU fan-out workers.
        let has_patches = !self.patch_handle(&table).read().unwrap().is_empty();
        let decoded: Vec<BlockDecode> = match keep {
            None if !has_patches
                && !self.patch_update_enabled()
                && candidates.len() > 1
                && self.engine_handle().is_some()
                && !materialization::active()
                && !crate::fanout::on_a_runtime_worker() =>
            {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .min(candidates.len());
                // **Map first, decode after.** `block_map` takes the mapping
                // cache's lock and the table's block-index lock, and on a miss
                // it `mmap`s the block's files - I/O. That is not a pure-CPU
                // leaf, and handing it to the fan-out made every decoder wait
                // while holding one of those locks on a pool that other scans
                // are parked on. The mappings are fetched here, in block order,
                // on this thread; what fans out below only reads immutable
                // mapped bytes.
                //
                // A block that cannot be mapped keeps its slot as `None`, so the
                // results still line up with `candidates` and the walk below
                // ends the scan at the same place the sequential one does.
                let mapped: Vec<(usize, BlockId, Option<Arc<MappedBlock>>)> = candidates
                    .iter()
                    .map(|(at, id)| (*at, *id, map(*id)))
                    .collect();
                // The body needs its inputs owned (a task outlives this frame):
                // the schema, the types and the row filter are cloned once for
                // the whole scan, not per block.
                let meta_owned = meta.clone();
                let types_owned = types.clone();
                let wanted_owned = wanted.map(|w| w.to_vec());
                let rows_owned = rows_wanted.cloned();
                let codebooks =
                    self.resolve_column_codebooks(db_id, meta.id, &meta.ids, &meta.types)?;
                let patch_handle = self.patch_handle(&table);
                let decoded =
                    crate::fanout::map_cpu_bound(mapped, workers, move |(at, id, block)| {
                        let value = match &block {
                            None => BlockDecode::OpenFailed,
                            Some(block) => {
                                let patch_guard = patch_handle.read().unwrap();
                                let patch = (!patch_guard.is_empty())
                                    .then(|| PatchRead::new(&patch_guard, read_ts));
                                Self::decode_block_visible_mapped(
                                    &meta_owned,
                                    &types_owned,
                                    &codebooks,
                                    id,
                                    block,
                                    wanted_owned.as_deref(),
                                    None,
                                    rows_owned.as_ref(),
                                    read_ts,
                                    patch,
                                )
                            }
                        };
                        Ok((at, value))
                    })
                    .await;
                match decoded {
                    Ok(values) => values.into_iter().map(|(_, value)| value).collect(),
                    // A lost task is not a decode failure: fall back to the
                    // sequential walk so a scan never answers "no rows" for an
                    // engine-side scheduling error.
                    Err(_) => candidates.iter().map(|(_, id)| decode(*id, None)).collect(),
                }
            }
            _ => candidates.iter().map(|(_, id)| decode(*id, keep)).collect(),
        };
        materialization::check_active()?;
        for ((at, _id), decoded) in candidates.into_iter().zip(decoded) {
            match decoded {
                BlockDecode::Rows(cells) => rows.extend(cells),
                BlockDecode::Failed(error) => return Err(error),
                // The first block that cannot be opened is "no blocks for this
                // table"; one that opened but did not decode, or any failure
                // after the first block, ends the scan - exactly the split the
                // sequential walk made.
                BlockDecode::OpenFailed if at == 0 => {
                    return Err(Error::NotFound(format!("no blocks for table '{table}'")))
                }
                BlockDecode::OpenFailed | BlockDecode::DecodeFailed => break,
            }
        }
        // Rows a commit appended since the last checkpoint are in the table's
        // append buffer, not in a file yet: the scan reads them over the blocks
        // (the reference's `BufferObject` merge), tombstoned ones excluded.
        let pending = buffered;
        if !pending.is_empty() {
            let have: std::collections::HashSet<usize> = rows.iter().map(|(seq, _)| *seq).collect();
            // One snapshot of the append log and the deletes for the whole
            // buffer, not one per row.
            let dead = self.tombstone_set_at(&table, read_ts).unwrap_or_default();
            let view = self.append_view(&table, read_ts);
            for (seq, values) in pending {
                if have.contains(&seq) || dead.contains(seq as u64) {
                    continue;
                }
                if let Some(view) = &view {
                    if !view.covers(seq, read_ts) {
                        continue;
                    }
                }
                let cells: Vec<Value> = values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| match wanted {
                        Some(w) if !w.contains(&i) => Value::Null,
                        _ => v.clone(),
                    })
                    .collect();
                if keep.is_some_and(|keep| !keep(&cells)) {
                    continue;
                }
                rows.push((seq, cells));
            }
            rows.sort_by_key(|(seq, _)| *seq);
        }
        Ok((meta.columns.clone(), rows))
    }

    /// [`Self::read_blocks_values`] as the canonical cell text, which is what
    /// the index builders and the block-mirror dump compare against.
    pub(crate) async fn read_blocks_wanted(
        &self,
        table: &str,
        wanted: Option<&[usize]>,
        prune: &[crate::fast_rough_filter::PruneCond],
    ) -> Result<BlockRows> {
        let (columns, rows) = self
            .read_blocks_values(table, wanted, prune, None, None)
            .await?;
        Ok((
            columns,
            rows.into_iter()
                .map(|(seq, cells)| (seq, cells.iter().map(mirror_cell_text).collect()))
                .collect(),
        ))
    }

    /// The C++ index id of `index_name` within `table`: the id the catalog
    /// handed out at `CREATE INDEX` (`IndexMeta::id`, a per-table counter
    /// starting at 1).
    ///
    /// This **must** be the catalog's id and not the index's position in some
    /// list: the catalog publishes the id in `catalog|idx|{db}|{tbl}|{name}|{ts}`
    /// and the reference reads the chunk of an index from `idx_{id}/seg_0/`, so
    /// a mirror that numbered the indexes differently wrote one index's chunk
    /// into another's directory (the HNSW chunk landed under the sparse
    /// index) and the reference then read the sparse chunk with the HNSW
    /// parser and aborted.
    pub(crate) fn index_position(&self, table: &str, index_name: &str) -> Result<usize> {
        let id = self
            .storage
            .catalog
            .index_by_name(table, index_name)?
            .map(|im| im.id)
            .filter(|id| *id > 0)
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}' on '{table}'")))?;
        Ok(id as usize)
    }

    /// The vectors of `table`'s `column` as `(row id, vector)`, optionally
    /// restricted to one segment.
    ///
    /// The label is the **in-segment** offset (`seq as u32`): the reference's
    /// per-segment index is handed `SegmentOffset`s, and a chunk under
    /// `idx_{id}/seg_{s}/` is read back with the segment prepended.
    pub(crate) async fn column_vectors(
        &self,
        table: &str,
        column: &str,
        segment: Option<u32>,
    ) -> Result<VectorRows> {
        let schema = self.table_schema(table)?;
        let col_idx = schema
            .iter()
            .position(|c| c == column)
            .ok_or_else(|| Error::NotFound(format!("column '{column}' on '{table}'")))?;
        let mut out = Vec::new();
        for (seq, row) in self.fetch_rows_with_ids(table).await? {
            if let Some(only) = segment {
                if (seq >> 32) as u32 != only {
                    continue;
                }
            }
            if let Some(cell) = row.get(col_idx) {
                if let Some(vector) = embedding_value_f32(cell) {
                    out.push((seq as u32, vector));
                }
            }
        }
        Ok(out)
    }

    /// `dense_index_building_worker`: the reference's dense-index pool size,
    /// `hardware_concurrency() / 2` clamped to at least 2 (`config_impl.cpp:516-518`).
    pub(crate) fn hnsw_build_workers(&self) -> usize {
        if let Some(n) = std::env::var("INFINITY_HNSW_BUILD_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
        {
            return n;
        }
        std::thread::available_parallelism()
            .map(|count| count.get() / 2)
            .unwrap_or(1)
            .max(2)
    }

    /// The cells of `column` in every row the block mirror holds, tombstoned
    /// slots included - the reference's `IndexBuilder` reads the column, not the
    /// table, and decodes only that column's body.
    pub(crate) fn read_block_column_including_deleted(
        &self,
        table: &str,
        column: usize,
    ) -> Result<Vec<(usize, String)>> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Ok(Vec::new());
        };
        let Some(types) = meta
            .types
            .iter()
            .map(|t| column_type_of(t))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(Vec::new());
        };
        let root = self.blocks_root();
        let wanted = [column];
        let mut out = Vec::new();
        for id in self.visible_block_ids(&table) {
            if let Some(cells) =
                self.decode_block_cells(&table, &root, &meta, &types, id, Some(&wanted))?
            {
                for (seq, mut cells) in cells {
                    let text = if column < cells.len() {
                        std::mem::take(&mut cells[column])
                    } else {
                        String::new()
                    };
                    out.push((seq, text));
                }
            }
        }
        for (seq, values) in self.pending_rows_of(&table) {
            if let Some(v) = values.get(column) {
                out.push((seq, mirror_cell_text(v)));
            }
        }
        out.sort_by_key(|(seq, _)| *seq);
        Ok(out)
    }

    /// Builds a C++ HNSW `chunk_0.idx` body for `column`'s vectors (task #70).
    ///
    /// The graph is built by the engine's own `HnswIndex` and serialized with the
    /// C++ layout (§9.2): 56-byte header, plain vector region, graph region, then
    /// the `u32` label array. Byte-identity with a C++-built index is not
    /// required — the offsets are explicit, so the C++ loader reads it.
    pub(crate) async fn hnsw_chunk(
        &self,
        table: &str,
        column: &str,
        options: &HnswOptions,
        segment: u32,
        offsets: std::ops::Range<u64>,
    ) -> Result<(usize, Vec<u8>)> {
        let mut vectors = self.column_vectors(table, column, Some(segment)).await?;
        vectors.retain(|(offset, _)| offsets.contains(&u64::from(*offset)));
        if vectors.is_empty() {
            return Err(Error::Invalid(format!(
                "no vectors to index in '{table}.{column}'"
            )));
        }
        let dim = vectors[0].1.len();
        let mut index = HnswIndex::with_encoding(
            dim,
            options.m,
            options.ef_construction,
            options.ef_construction.max(64),
            options.metric,
            options.encoding,
        );
        // Train LVQ/LS mean/RaBitQ centroid and the LSG averages on the whole
        // column, then build the graph with the trained store.
        let rows: Vec<Vec<f32>> = vectors.iter().map(|(_, v)| v.clone()).collect();
        index.train_store(&rows, options.lsg);
        let labels: Vec<u32> = vectors.iter().map(|(label, _)| *label).collect();
        // Bucket-parallel construction, as the reference does on its dense-index
        // pool; a store that is not plain keeps the serial path.
        index.add_batch(&rows, self.hnsw_build_workers()).await;
        Ok(encode_hnsw_chunk_from(&index, &labels))
    }

    /// The HNSW options of `index_name` (`metric`, `encode`, `build_type`,
    /// `lsg_config`).
    pub(crate) fn hnsw_options(&self, table: &str, index_name: &str) -> HnswOptions {
        let Some(im) = self
            .storage
            .catalog
            .index_by_name(table, index_name)
            .ok()
            .flatten()
        else {
            return HnswOptions::default();
        };
        let opt = |name: &str| {
            im.options
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        let metric = index::vector::Metric::parse(&opt("metric").unwrap_or_else(|| "l2".into()));
        let encoding = index::vector::HnswEncoding::parse(&opt("encode").unwrap_or_default());
        let lsg = if opt("build_type")
            .map(|v| v.eq_ignore_ascii_case("lsg"))
            .unwrap_or(false)
        {
            Some(
                opt("lsg_config")
                    .and_then(|v| index::lsg::LsgConfig::parse(&v))
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        HnswOptions {
            m: opt("M").and_then(|v| v.parse().ok()).unwrap_or(16),
            ef_construction: opt("EF_CONSTRUCTION")
                .and_then(|v| v.parse().ok())
                .unwrap_or(200),
            metric,
            encoding,
            lsg,
        }
    }

    /// Writes `table`'s index as a C++ HNSW chunk file under
    /// `{data_dir}/data/db_{db}/tbl_{tbl}/idx_{id}/seg_0/chunk_{n}.idx`,
    /// returning how many vectors were written (task #70).
    ///
    /// A chunk is only written when the mirror has none yet: re-writing it on
    /// every checkpoint would not match the reference, which appends a chunk per
    /// memory-index dump.
    pub async fn write_hnsw_index(&self, table: &str, index_name: &str) -> Result<usize> {
        self.write_hnsw_chunk(table, index_name, false, false)
            .await
            .map(|written| written.0)
    }

    /// Appends a fresh chunk, as the reference's memory-index dump does. Rows
    /// added since the previous dump end up in the new chunk.
    pub async fn dump_hnsw_index(&self, table: &str, index_name: &str) -> Result<usize> {
        self.write_hnsw_chunk(table, index_name, true, false)
            .await
            .map(|written| written.0)
    }

    /// The optimize merge: rebuilds the graph over every live row and appends
    /// it as the newest chunk, which then supersedes the incremental ones.
    ///
    /// Returns the segments it wrote a chunk for - the entries an optimize
    /// transaction records (`OptimizeIndexTxnStore::entries_`).
    pub(crate) async fn merge_hnsw_index(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Vec<ChunkRewrite>> {
        self.write_hnsw_chunk(table, index_name, false, true)
            .await
            .map(|written| written.1)
    }

    pub(crate) async fn write_hnsw_chunk(
        &self,
        table: &str,
        index_name: &str,
        new_chunk: bool,
        force_append: bool,
    ) -> Result<(usize, Vec<ChunkRewrite>)> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_id = self.index_position(&table, index_name)?;
        let index_meta = self
            .storage
            .catalog
            .index_by_name(&table, index_name)?
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}'")))?;
        let column = index_meta.column.clone();
        // One dump of this index at a time. `flush_lock` is taken for **reading**
        // by every dump and deliberately lets a bulk FLUSH seal many indexes at
        // once, so it does not exclude a checkpoint's `DumpMemIndex` from an
        // insert's capacity dump on the same index: both read the one graph and
        // write a chunk each, and `knn_scan::all_covered`'s label count then sees
        // the same row twice, believes the index covers the table, and answers
        // short (`ix_31: HNSW self-query 1168`).
        let dump_gate = self.derived_dump_gate(meta.id, index_meta.id);
        let _dump_held = dump_gate.lock().await;
        // A MULTIVECTOR holds several sub-vectors per row; the C++ mirror is a
        // single-vector graph, so there is nothing to write for it.
        if let Some(i) = meta.columns.iter().position(|c| c == &column) {
            if meta
                .types
                .get(i)
                .map(|t| t.trim().to_ascii_uppercase().starts_with("MULTIVECTOR"))
                .unwrap_or(false)
            {
                return Err(Error::Invalid(format!(
                    "no single-vector HNSW mirror for multivector column '{column}'"
                )));
            }
        }
        // A checkpoint dumps the **memory segment** (rows since the previous
        // dump), not a graph rebuilt from every row: rebuilding cost O(table)
        // memory and time on every checkpoint and was the Gate C OOM driver.
        // The full rebuild remains the fallback when materialising the mirror
        // explicitly (`new_chunk == false`), e.g. after a restart.
        //
        //
        // Each segment owns a graph, so a dump reads **that segment's** memory
        // form and writes its own chunk: the earlier limitation ("a graph built
        // over every row cannot be split") is gone with the per-segment key.
        let tkey = self.table_key(&table);
        let segments = self.segment_row_counts(&table);
        let segments = if segments.is_empty() {
            vec![(0, 0)]
        } else {
            segments
        };
        let mut prefixes = if new_chunk || force_append {
            self.recovery_prefixes(&index_meta, &meta, false)?
        } else {
            Default::default()
        };
        // Reuse a resident graph only if all its labels belong to this segment's unsealed tail.
        let mut from_memory = std::collections::BTreeMap::new();
        if new_chunk {
            let mems: Vec<(
                u32,
                std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>,
            )> = self
                .tables
                .lock()
                .unwrap()
                .get(&tkey)
                .map(|e| {
                    e.hnsw_mem
                        .iter()
                        .filter(|((id, _), _)| *id == index_id as u64)
                        .map(|((_, seg), m)| (*seg, std::sync::Arc::clone(m)))
                        .collect()
                })
                .unwrap_or_default();
            for (segment, mem) in mems {
                // `try_lock`, not `lock().await`: this is a synchronous dump
                // path that only reads the graph's row list. A graph the build
                // is still filling is skipped, which is the same answer an
                // empty graph gives.
                let Ok(mem) = mem.try_lock() else { continue };
                if mem.is_empty() {
                    continue;
                }
                let Some(prefix) = prefixes.get(&segment).copied().unwrap_or(Some(0)) else {
                    continue;
                };
                if !mem
                    .rows()
                    .iter()
                    .all(|seq| seq >> 32 == u64::from(segment) && u64::from(*seq as u32) >= prefix)
                {
                    common::log_error!("HNSW dump: {table}.{index_name} graph contains labels outside segment {segment} tail starting at {prefix}; skipping segment");
                    prefixes.insert(segment, None);
                    continue;
                }
                let labels: Vec<u32> = mem.rows().iter().map(|&seq| seq as u32).collect();
                let end = u64::from(*labels.iter().max().unwrap()) + 1;
                let (count, chunk) = encode_hnsw_chunk_from(mem.index(), &labels);
                from_memory.insert(segment, (chunk, count, end));
            }
        }
        let db_id = self.database_id_of(&table);
        let options = self.hnsw_options(&table, index_name);
        let mut written = 0usize;
        let mut rewrites: Vec<ChunkRewrite> = Vec::new();
        for (segment, rows) in &segments {
            let dir = self.blocks_root().join(format!(
                "db_{db_id}/tbl_{}/idx_{index_id}/seg_{segment}",
                meta.id
            ));
            // The chunk family is the catalog's (`GetChunkIDs1`), not the
            // directory's: a file whose record `Cleanup` removed must not raise
            // the next id, and an id a record already names must never be
            // handed out again (`GetAndSetNextChunkID` only moves forward).
            let set = self.index_segment_set(&table);
            let catalog_chunks: Vec<(u64, std::path::PathBuf)> = self
                .catalog_index_files(&table, index_id as u64)
                .into_iter()
                .filter(|(seg, _, _)| *seg == *segment)
                .map(|(_, id, path)| (id, path))
                .collect();
            let chunks: Vec<(u64, std::path::PathBuf)> = if catalog_chunks.is_empty() {
                // A C++ directory this port has not published: the files are
                // the only record, and adopting them keeps their ids.
                hnsw_chunks(&dir)
            } else {
                catalog_chunks
            };
            // A checkpoint only mirrors an index that has no chunk yet. Check
            // that before building: the build decodes every row and graph,
            // which on a long import is the dominant transient (Gate C RSS)
            // and is discarded here anyway.
            if !new_chunk && !force_append && !chunks.is_empty() {
                continue;
            }
            let Some(sealed_end) = prefixes.get(segment).copied().unwrap_or(Some(0)) else {
                continue;
            };
            // Optimize merges only sealed chunks. Rows past their end still
            // belong to the memory graph and must enter top-k exactly once.
            let (prefix, limit) = if force_append {
                if chunks.len() < 2 {
                    continue;
                }
                (0, sealed_end)
            } else {
                (sealed_end, *rows)
            };
            if prefix >= limit {
                continue;
            }
            let (chunk, count, end) = match from_memory.remove(segment) {
                Some(built) => built,
                None => {
                    let Ok((count, chunk)) = self
                        .hnsw_chunk(&table, &column, &options, *segment, prefix..limit)
                        .await
                    else {
                        continue;
                    };
                    (chunk, count, limit)
                }
            };
            let span = end - prefix;
            let base_row_id = (u64::from(*segment) << 32) | prefix;
            // `GetAndSetNextChunkID`: take the id and raise the counter in one
            // batch, before the chunk is written. Reading it here and recording
            // it below handed the same id out twice when the process died in
            // between: the orphan `chunk_N.idx` was still on disk, so the next
            // dump wrote its chunk over it instead of appending a new one.
            let chunk_id = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id as u64,
                *segment,
            )?;
            let index_size = chunk.len() as u64;
            Self::publish_chunk_file(dir.join(format!("chunk_{chunk_id}.idx")), chunk).await?;
            // `AddNewChunkIndex1`: the reader enumerates this record, not the
            // directory, so the dump publishes the chunk it just wrote.
            self.record_chunk(
                &set,
                crate::engine::RecordedChunk {
                    index_id: index_id as u64,
                    chunk_id,
                    segment: *segment,
                    base_row_id,
                    row_count: span,
                    index_size,
                },
            )?;
            written += count;
            // The chunks this one supersedes: the reference's
            // `deprecate_chunks_`, which its optimize transaction removes from
            // the segment's chunk list.
            rewrites.push(ChunkRewrite {
                segment: *segment,
                chunk_id,
                base_row_id,
                row_count: span as u32,
                deprecate_ids: chunks.iter().map(|(id, _)| *id as u32).collect(),
            });
        }
        Ok((written, rewrites))
    }

    /// Whether `column` is a `MULTIVECTOR`, whose mirror has no single-vector
    /// graph in this build.
    pub(crate) fn multivector_column(&self, table: &str, column: &str) -> bool {
        let Ok(meta) = self
            .storage
            .catalog
            .get_table_by_name(&self.qualified_table(table))
        else {
            return false;
        };
        let Some(meta) = meta else {
            return false;
        };
        meta.columns
            .iter()
            .position(|c| c == column)
            .and_then(|i| meta.types.get(i))
            .is_some_and(|t| t.trim().to_ascii_uppercase().starts_with("MULTIVECTOR"))
    }

    /// Optimizes every vector mirror: HNSW chunks are merged when the newest
    /// one does not cover all live rows and the merge is affordable, PLAID
    /// chunks are folded into one by [`Self::merge_plaid_index`] (the
    /// reference's `OptimizeIndexInner` `kPLAID` case) as soon as a second
    /// chunk exists. A mirror that is already merged is left untouched, so
    /// repeated optimize ticks are no-ops.
    ///
    /// `OptimizationProcessor::NewNotifyOptimize`: **one** transaction for the
    /// whole pass, opened before the pass looks at any index and committed even
    /// when it merged nothing (`OptimizeAllIndexes` -> `CommitTxn`; an empty
    /// `OptimizeIndexTxnStore` still spends its commit ts and writes an entry
    /// without commands). The store records one entry per index segment the
    /// pass rewrote, so two merges never run together and a merge meets the
    /// appends and updates on its table. A failed pass is rolled back; a lost
    /// conflict is logged and left alone, which is what the processor does.
    pub async fn optimize_index_chunks(&self) -> Result<()> {
        self.run_admitted(|engine| Box::pin(engine.optimize_index_chunks_owned()))
            .await
    }

    async fn optimize_index_chunks_owned(&self) -> Result<()> {
        let turn = self.txn.reserve_commit_ts();
        let ts = turn.ts();
        let mut txn = self.txn.begin();
        let mut entries: Vec<OptimizeEntry> = Vec::new();
        let outcome = self.merge_optimizable_indexes(&mut entries).await;
        // `OptimizeIndexTxnStore::ToWalEntry`: one `WalCmdDumpIndexV2` per
        // entry, carrying the merged chunk and the chunks it supersedes. The
        // reference's `dump_cause_` is not part of the frame. A failed pass never
        // gets here with its entries: it is rolled back.
        let commands = match &outcome {
            Ok(()) => self.optimize_index_commands(&entries)?,
            Err(_) => Vec::new(),
        };
        // The deprecations the commit has to publish: `RemoveChunkIDs` takes the
        // superseded chunks out of the segment's chunk list and one
        // `drop|idx_chunk|…` marker per id stays behind for `Cleanup`. The
        // entries are moved into the transaction, so keep the list here.
        let cleanup_new_chunks: Vec<(String, String, u32, Vec<u32>)> = entries
            .iter()
            .filter_map(|entry| {
                let ids: Vec<u32> = entry.chunk_infos.iter().map(|c| c.chunk_id).collect();
                (!ids.is_empty())
                    .then(|| (entry.table.clone(), entry.index.clone(), entry.segment, ids))
            })
            .collect();
        let deprecations: Vec<(String, String, u32, Vec<u32>)> = entries
            .iter()
            .map(|entry| {
                (
                    entry.table.clone(),
                    entry.index.clone(),
                    entry.segment,
                    entry.deprecate_ids.clone(),
                )
            })
            .collect();
        txn.set_op(TxnOp::OptimizeIndex { entries });
        if !commands.is_empty() {
            txn.set_typed_commands(commands);
        }
        match outcome {
            Ok(()) => match self.txn.commit_at(txn, ts).await {
                Ok(_) => {
                    // `RemoveChunkIDs(deprecate_ids)` + `PrepareCommitDumpIndex`
                    // of the reference: the merged chunk is what the segment holds
                    // from now on, so the chunks it replaced leave the chunk list,
                    // but their bytes stay on disk until `Cleanup` deletes them.
                    for (table, index, segment, ids) in &deprecations {
                        // The merge is already committed, so a failed
                        // deprecation must not turn the pass into an error:
                        // the superseded chunks stay readable (a retry would
                        // merge them again), which is noisier than losing
                        // them but never loses a row.
                        if let Err(error) = self.deprecate_chunks(table, index, *segment, ids, ts) {
                            common::log_error!(
                                "optimize: deprecating the chunks {index} superseded failed: {error}"
                            );
                        }
                        self.refresh_sparse_chunks_after_optimize(table, index, *segment);
                    }
                    // The decoded graphs of the superseded chunks are no longer
                    // part of the index; reconcile the in-memory set now instead
                    // of at the next checkpoint.
                    self.reload_vector_indexes();
                    // The full-text half of `OptimizeIndexInner`
                    // (`new_txn_index_impl.cpp:349-353` → `OptimizeFtIndex`).
                    // A full-text chunk is only its three files — the chunk list
                    // *is* the directory — so this rewrite carries no catalog
                    // entry and therefore runs after the vector commit: a failed
                    // merge leaves the source chunks readable instead of rolling
                    // back the vector work.
                    if let Err(error) = self.optimize_all_fulltext_indexes_async().await {
                        common::log_error!(
                            "optimize: merging the full-text chunks failed: {error}"
                        );
                    }
                    // The secondary half of `OptimizeIndexInner`
                    // (`new_txn_index_impl.cpp:336-340`): a segment with more than
                    // one chunk folds them into one. Like the full-text rewrite its
                    // catalog records are derived from the files, so it also runs
                    // after the vector commit.
                    if let Err(error) = self.optimize_all_secondary_indexes().await {
                        common::log_error!(
                            "optimize: merging the secondary chunks failed: {error}"
                        );
                    }
                    Ok(())
                }
                // A concurrent merge (or a drop that took the index away) is a
                // conflict; `NewNotifyOptimize` logs it and leaves the chunks as
                // they are.
                Err(Error::TxnConflict(_)) | Err(Error::TxnConflictNoRetry(_)) => Ok(()),
                Err(error) => Err(error),
            },
            Err(error) => {
                // A failed pass never commits its OptimizeIndex entries; discard
                // any merged chunk records/files recorded earlier in this pass
                // so they cannot linger beside their still-live source chunks.
                for (table, index, segment, ids) in &cleanup_new_chunks {
                    let _ = self.deprecate_chunks(table, index, *segment, ids, ts);
                }
                self.txn.rollback(txn)?;
                Err(error)
            }
        }
    }

    /// `OptimizeIndexTxnStore::ToWalEntry`: the command per entry.
    pub(crate) fn optimize_index_commands(&self, entries: &[OptimizeEntry]) -> Result<Vec<WalCmd>> {
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let table = entry.table.as_str();
            let Some(meta) = self.storage.catalog.get_table_by_name(table)? else {
                continue;
            };
            let (db_name, table_name) = crate::split_table_name(table);
            out.push(WalCmd::DumpIndex {
                db_name,
                db_id: self.database_id_of(table).to_string(),
                table_name,
                table_id: meta.id.to_string(),
                index_name: entry.index.clone(),
                index_id: self.index_position(table, &entry.index)?.to_string(),
                segment_id: entry.segment,
                chunk_infos: entry.chunk_infos.clone(),
                deprecate_ids: entry.deprecate_ids.clone(),
                table_key: self.table_key(table),
            });
        }
        Ok(out)
    }

    /// The merge half of an optimize pass, recording what it rewrote.
    pub(crate) async fn merge_optimizable_indexes(
        &self,
        entries: &mut Vec<OptimizeEntry>,
    ) -> Result<()> {
        for im in self.storage.catalog.list_indexes()? {
            if im.index_type.eq_ignore_ascii_case("BMP") {
                let Some(meta) = self.storage.catalog.get_table_by_name(&im.table)? else {
                    continue;
                };
                let publication = self.derived_dump_gate(meta.id, im.id).lock_owned().await;
                let table = im.table.clone();
                let index = im.name.clone();
                let rewrites = self
                    .flush_leaf(move |engine| {
                        let _publication = publication;
                        engine.merge_bmp_index(&table, &index)
                    })
                    .await?;
                for rewrite in rewrites {
                    entries.push(self.optimize_entry(&im.table, &im.name, &rewrite));
                }
                continue;
            }
            if im.index_type.eq_ignore_ascii_case("PLAID") {
                let Some(meta) = self.storage.catalog.get_table_by_name(&im.table)? else {
                    continue;
                };
                let publication = self.derived_dump_gate(meta.id, im.id).lock_owned().await;
                let table = im.table.clone();
                let index = im.name.clone();
                let rewrite = self
                    .flush_leaf(move |engine| {
                        let _publication = publication;
                        engine.merge_plaid_index(&table, &index)
                    })
                    .await?;
                if let Some(rewrite) = rewrite {
                    entries.push(self.optimize_entry(&im.table, &im.name, &rewrite));
                }
                continue;
            }
            if !im.index_type.eq_ignore_ascii_case("HNSW") {
                continue;
            }
            // A MULTIVECTOR column has no single-vector graph in this build, so
            // its mirror has nothing to merge (`write_hnsw_chunk` refuses
            // it); skipping it keeps one such index from failing the pass.
            if self.multivector_column(&im.table, &im.column) {
                continue;
            }
            // The rows an optimize would merge are the *live* ones: a table
            // whose writes have not been checkpointed (or whose rows were just
            // replayed from the WAL) keeps them in the append buffer, and the
            // block files hold none of them yet.
            let Ok(rows) = self.row_count(&im.table) else {
                continue;
            };
            let rows = rows + self.buffered_row_count(&im.table);
            let Some(dir) = self.hnsw_dir(&im.table, &im.name) else {
                continue;
            };
            let chunks = self.live_chunk_files(&im.table, &im.name, 0, &dir);
            if chunks.len() < 2 {
                // `INF_FT_TRACE=opt` reports the skip: a table that keeps its
                // incremental chunks while the test that waits for a merge sees
                // the files on disk is either not catalogued yet (the count here
                // comes from `SegmentIndexIDs -> ChunkIDs`) or was never counted.
                if crate::engine::text_index::ft_trace_enabled("opt") {
                    common::log_info!(
                        "[OPT] {}.{} skip: {} live chunk(s), {} row(s)",
                        im.table,
                        im.name,
                        chunks.len(),
                        rows
                    );
                }
                continue;
            }
            let covered = self
                .hnsw_chunk_path(&im.table, &im.name)
                .ok()
                // Only the header's `cur_vec_num` is needed, so the chunk is
                // **mapped** and just the header decoded: `read_file` pulled
                // the whole graph into a `Vec` to read one `u64`, and a mapping
                // faults in only the header's page.
                .and_then(|p| {
                    storage::chunk_store::chunk_store()
                        .open(std::path::Path::new(&p))
                        .ok()
                })
                .and_then(|mapped| knn_format::HnswHeader::decode(&mapped).ok())
                .map(|(header, _)| header.cur_vec_num as usize)
                .unwrap_or(0);
            if covered >= rows {
                // The newest chunk already claims every live row: nothing to
                // merge. `INF_FT_TRACE=opt` prints both numbers, because an
                // over-counted `rows` (a replayed append buffer added to rows a
                // chunk already covers) parks the index here for good.
                if crate::engine::text_index::ft_trace_enabled("opt") {
                    common::log_info!(
                        "[OPT] {}.{} skip: newest chunk covers {covered} of {rows} row(s)",
                        im.table,
                        im.name
                    );
                }
                continue;
            }
            // A merge holds the vectors, the rebuilt graph and the encoded
            // chunk at the same time. On a multi-gigabyte table that transient
            // is larger than the whole memory budget (C++ streams it through
            // the buffer manager), so leave the incremental chunks alone
            // rather than rebuilding the table every tick.
            let dim = self
                .table_schema(&im.table)
                .ok()
                .and_then(|s| s.iter().position(|c| c == &im.column))
                .and_then(|ci| {
                    self.column_types(&im.table)
                        .ok()
                        .and_then(|t| t.get(ci).cloned())
                })
                .and_then(|t| crate::type_dim(&t))
                .unwrap_or(0);
            let rebuild_bytes = rows.saturating_mul(dim).saturating_mul(4 * 3 + 64);
            if rebuild_bytes > 1024 * 1024 * 1024 {
                continue;
            }
            for rewrite in self.merge_hnsw_index(&im.table, &im.name).await? {
                entries.push(self.optimize_entry(&im.table, &im.name, &rewrite));
            }
        }
        Ok(())
    }

    /// The `OptimizeIndexStoreEntry` for one rewritten chunk: the reference's
    /// `new_chunk_infos_` (one entry, from `ChunkIndexMetaInfo`) and
    /// `deprecate_chunks_`.
    pub(crate) fn optimize_entry(
        &self,
        table: &str,
        index_name: &str,
        rewrite: &ChunkRewrite,
    ) -> OptimizeEntry {
        OptimizeEntry {
            table: self.qualified_table(table),
            index: index_name.to_string(),
            segment: rewrite.segment,
            chunk_infos: vec![storage::wal_entry::WalChunkIndexInfo {
                chunk_id: rewrite.chunk_id,
                base_name: String::new(),
                base_row_id: storage::wal_entry::WalRowId::new(
                    rewrite.segment,
                    (rewrite.base_row_id & 0xffff_ffff) as u32,
                ),
                row_count: rewrite.row_count,
                term_count: 0,
                index_size: 0,
                deprecate_ts: u64::MAX,
            }],
            deprecate_ids: rewrite.deprecate_ids.clone(),
        }
    }

    /// Drops `idx_{id}/seg_{s}` directories whose segment no longer exists.
    ///
    /// Compaction merges the source segments into a new segment id and the
    /// reference deletes their index chunks with them; a `seg_{s}` directory
    /// left behind still holds a full copy of the index and would be read back
    /// as a second one.
    pub(crate) async fn prune_dead_segment_index_dirs(&self) -> Result<()> {
        for meta in self.storage.catalog.list_tables()? {
            let db_id = self.database_id_of(&meta.name);
            let tbl_dir = self
                .blocks_root()
                .join(format!("db_{db_id}/tbl_{}", meta.id));
            // The block index is what a reader enumerates, and it survives a
            // restart; the allocator's map does not (`segment_ids` is empty for
            // a directory this process merely opened), and an empty set here
            // deletes every live chunk directory.
            let mut live_segments: Vec<u32> = self
                .visible_block_ids(&meta.name)
                .into_iter()
                .map(|id| id.segment_id)
                .collect();
            if live_segments.is_empty() {
                live_segments = self.segment_ids(&meta.name).await;
            }
            live_segments.extend_from_slice(self.deferred_import_segments(db_id, meta.id));
            live_segments.sort_unstable();
            live_segments.dedup();
            let live: Vec<String> = live_segments
                .into_iter()
                .map(|segment| format!("seg_{segment}"))
                .collect();
            let Ok(entries) = std::fs::read_dir(&tbl_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("idx_") {
                    continue;
                }
                let Ok(inner) = std::fs::read_dir(entry.path()) else {
                    continue;
                };
                for sub in inner.flatten() {
                    let seg = sub.file_name().to_string_lossy().to_string();
                    if seg.starts_with("seg_") && !live.contains(&seg) {
                        storage::chunk_store::remove_tree(sub.path());
                    }
                }
            }
            // The full-text chunks live in their own directory, named after the
            // row id they start at (`fulltext/<table>.<column>/ft_{row:016x}*`).
            // A compaction renumbers the rows it takes, so the chunks of the
            // segments it deprecated name ids nothing owns; the loader skips
            // them, and this is what finally removes them - the reference does
            // the same in `Cleanup` (`CleanChunkIndex`), which is why its reader
            // can be built from the catalog alone.
            let fulltext_root = self.dir.join("fulltext");
            let own_prefix = format!("{}.", meta.name.replace('/', "_"));
            if let Ok(entries) = std::fs::read_dir(&fulltext_root) {
                for entry in entries.flatten() {
                    let index_dir = entry.path();
                    if !index_dir.is_dir() {
                        continue;
                    }
                    // `fulltext/<db>.<table>.<column>`: only this table's.
                    let dir_name = index_dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if !dir_name.starts_with(&own_prefix) {
                        continue;
                    }
                    let Ok(files) = std::fs::read_dir(&index_dir) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let name = file.file_name().to_string_lossy().to_string();
                        let Some(hex) = name
                            .strip_prefix("ft_")
                            .and_then(|rest| rest.split('.').next())
                            .and_then(|rest| rest.split('_').next())
                        else {
                            continue;
                        };
                        let Ok(row) = u64::from_str_radix(hex, 16) else {
                            continue;
                        };
                        if !live.contains(&format!("seg_{}", row >> 32)) {
                            let _ = storage::chunk_store::remove_file(file.path());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Reclaims the chunk bytes an optimize deprecated, and - as a safety net
    /// for a directory whose deprecation marker is missing - the chunks a
    /// merged chunk plainly supersedes.
    ///
    /// The reference splits the two halves: the optimize commit takes the
    /// superseded chunks out of the segment's chunk list and leaves a
    /// `drop|idx_chunk|…` marker, and `Cleanup` deletes the files those markers
    /// name (`CleanChunkIndex` -> `ChunkIndexMeta::UninitSet`). This is that
    /// second half.
    pub async fn cleanup_index_chunks(&self) -> Result<()> {
        self.prune_dead_segment_index_dirs().await?;
        for im in self.storage.catalog.list_indexes()? {
            if im.index_type.eq_ignore_ascii_case("PLAID") {
                let Some(meta) = self.storage.catalog.get_table_by_name(&im.table)? else {
                    continue;
                };
                let gate = self.derived_dump_gate(meta.id, im.id);
                // Keep the catalog snapshot and unlink sweep in the same
                // critical section as the writer's file-to-record publication.
                let Ok(_publication) = gate.try_lock() else {
                    continue;
                };
                let Ok(mirror) = self.plaid_mirror(&im.table, &im.name) else {
                    continue;
                };
                self.reclaim_deprecated_chunks(&im.table, &im.name, 0, &mirror.dir)?;
                // The safety net: a merge that ran before the markers existed
                // leaves a chunk whose record is gone but whose bytes are not.
                // Reclaim by **record**, never by document count: "the newest
                // chunk holds at least as many documents as the older ones"
                // also matches a plain incremental chain, and acting on it
                // deleted the bytes of chunks whose records were still live. A
                // mirror of 706 + 939 documents for a 1645-row table lost the
                // first chunk at every shutdown, so the merged count never
                // matched the rows and every query rebuilt the index from the
                // table instead of mapping the chunks.
                let live: std::collections::HashSet<String> = self
                    .live_chunk_files(&im.table, &im.name, 0, &mirror.dir)
                    .into_iter()
                    .filter_map(|(_, path)| {
                        path.file_name().map(|n| n.to_string_lossy().to_string())
                    })
                    .collect();
                if let Ok(entries) = std::fs::read_dir(&mirror.dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string())
                        else {
                            continue;
                        };
                        if !(name.starts_with("chunk_") && name.ends_with(".idx")) {
                            continue;
                        }
                        if !live.contains(&name) {
                            let _ = storage::chunk_store::remove_file(&path);
                        }
                    }
                }
                continue;
            }
            // A dump replaces the segment's snapshot and deprecates the one it
            // supersedes (`publish_index_chunks`), so those files have to be
            // reclaimed here - without this branch the bytes of every superseded
            // chunk stayed on disk forever.
            if im.index_type.eq_ignore_ascii_case("SPANN") {
                for (segment, _) in self.segment_row_counts(&im.table) {
                    let Some(dir) = self.spann_chunk_dir(&im.table, &im.name, segment) else {
                        continue;
                    };
                    self.reclaim_deprecated_chunks(&im.table, &im.name, segment, &dir)?;
                    // The crash window's leftovers: a checkpoint syncs
                    // `chunk_{n}.idx` before it appends the record that names it,
                    // so a kill in between leaves a file nothing references.
                    // Only a **stale** file is swept, never one a write is still
                    // producing: the grace is longer than any chunk write and a
                    // live chunk's mtime keeps moving only while it is written,
                    // so an in-flight layer is never mistaken for an orphan.
                    const ORPHAN_GRACE_SECS: u64 = 600;
                    let live: std::collections::HashSet<u64> = self
                        .live_chunk_files(&im.table, &im.name, segment, &dir)
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    let deprecated = self.deprecated_chunk_ids(&im.table, &im.name, segment);
                    let now = std::time::SystemTime::now();
                    let mut orphans = 0u64;
                    for (id, path) in hnsw_chunks(&dir) {
                        if live.contains(&id) || deprecated.contains(&id) {
                            continue;
                        }
                        let stale = std::fs::metadata(&path)
                            .and_then(|meta| meta.modified())
                            .ok()
                            .and_then(|at| now.duration_since(at).ok())
                            .is_some_and(|age| age.as_secs() >= ORPHAN_GRACE_SECS);
                        if stale && storage::chunk_store::remove_file(&path).is_ok() {
                            orphans += 1;
                        }
                    }
                    if orphans > 0 {
                        self.spann_stats(im.id).record_orphans(orphans);
                    }
                }
                continue;
            }
            if im.index_type.eq_ignore_ascii_case("BMP") {
                let Some(meta) = self.storage.catalog.get_table_by_name(&im.table)? else {
                    continue;
                };
                let db_id = self.database_id_of(&im.table);
                let root = self
                    .blocks_root()
                    .join(format!("db_{db_id}/tbl_{}/idx_{}", meta.id, im.id));
                let mut seg_ids: Vec<u32> = std::fs::read_dir(&root)
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.ok()?.file_name().to_string_lossy().to_string();
                        name.strip_prefix("seg_").and_then(|s| s.parse().ok())
                    })
                    .collect();
                seg_ids.sort_unstable();
                seg_ids.dedup();
                for segment in seg_ids {
                    let dir = root.join(format!("seg_{segment}"));
                    self.reclaim_deprecated_chunks(&im.table, &im.name, segment, &dir)?;
                }
                continue;
            }
            if !im.index_type.eq_ignore_ascii_case("HNSW") {
                continue;
            }
            let Ok(rows) = self.row_count(&im.table) else {
                continue;
            };
            let Some(dir) = self.hnsw_dir(&im.table, &im.name) else {
                continue;
            };
            self.reclaim_deprecated_chunks(&im.table, &im.name, 0, &dir)?;
            // The catalog's list, so a chunk a merge already took out of it is
            // not read back here.
            let chunks = self.live_chunk_files(&im.table, &im.name, 0, &dir);
            let covered = self
                .hnsw_chunk_path(&im.table, &im.name)
                .ok()
                // Only the header's `cur_vec_num` is needed, so the chunk is
                // **mapped** and just the header decoded: `read_file` pulled
                // the whole graph into a `Vec` to read one `u64`, and a mapping
                // faults in only the header's page.
                .and_then(|p| {
                    storage::chunk_store::chunk_store()
                        .open(std::path::Path::new(&p))
                        .ok()
                })
                .and_then(|mapped| knn_format::HnswHeader::decode(&mapped).ok())
                .map(|(header, _)| header.cur_vec_num as usize)
                .unwrap_or(0);
            // The newest chunk covers the table only when it is a merged
            // chunk; incremental dumps cover just their own rows. A committed
            // optimize already dropped the chunks it superseded (the entry's
            // `deprecate_ids`), so this is the fallback for a crash between that
            // commit and the deletion.
            if covered < rows {
                continue;
            }
            if let Some((keep, _)) = chunks.last() {
                for (id, path) in &chunks {
                    if id != keep {
                        let _ = storage::chunk_store::remove_file(path);
                    }
                }
                // A dump writes `chunk_{id}.idx` and records it afterwards, so a
                // kill in that window leaves a file no record names. The kept
                // chunk covers every row, so a file below its id can never be
                // read again - sweep it instead of letting it pile up. Ids are
                // taken monotonically, so a dump writing right now is always
                // above `keep` and is left alone.
                for (id, path) in hnsw_chunks(&dir) {
                    if id < *keep {
                        let _ = storage::chunk_store::remove_file(&path);
                    }
                }
            }
        }
        // Cleanup is also the moment an idle index gives its pages back: the
        // slot bytes are page cache, not heap, and an index nothing queried
        // since the previous pass should not keep them resident.
        let _ = self.spann_release_pages();
        // Over the ceiling, give back everything: chunk pages are not the only
        // resident bytes - the column's block files are, and a container's
        // `memory_limit` kills the process before the kernel reclaims them.
        let limit = self
            .context
            .memory_limit
            .load(std::sync::atomic::Ordering::Relaxed);
        if limit > 0 && crate::engine::state::process_rss_bytes() > limit {
            let _ = self.spann_release_pages_forced();
            // Every index reader maps through `MappedFile`, so the registry
            // reaches the block files, the text segments and the secondary
            // structures without walking (and opening) the data directory -
            // which is what this used to do, on every pass, while already over
            // the limit.
            storage::mapped::release_mapped_pages(usize::MAX);
        }
        Ok(())
    }

    /// The directory holding `table`'s HNSW mirror, if the table exists.
    pub(crate) fn hnsw_dir(&self, table: &str, index_name: &str) -> Option<PathBuf> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let index_id = self.index_position(&table, index_name).ok()?;
        let db_id = self.database_id_of(&table);
        Some(
            self.blocks_root()
                .join(format!("db_{db_id}/tbl_{}/idx_{index_id}/seg_0", meta.id)),
        )
    }

    /// The chunk ids of one segment index that an optimize deprecated and
    /// `cleanup_index_chunks` has not reclaimed yet: the reference's
    /// `drop|idx_chunk|…` markers (`PrepareCommitDumpIndex`,
    /// `new_txn_index_impl.cpp:3043`).
    pub(crate) fn deprecated_chunk_ids(
        &self,
        table: &str,
        index_name: &str,
        segment: u32,
    ) -> std::collections::HashSet<u64> {
        let table = self.qualified_table(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Default::default();
        };
        let Ok(index_id) = self.index_position(&table, index_name) else {
            return Default::default();
        };
        let db_id = self.database_id_of(&table);
        catalog::layout::deprecated_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
            segment,
        )
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
    }

    /// The chunks of one segment that are still part of the index, from the
    /// catalog's chunk list (`GetChunkIDs1`).
    ///
    /// The reference never enumerates a directory for this: `ColumnIndexReader`
    /// walks `SegmentIndexIDs -> ChunkIDs`, and an optimize's `RemoveChunkIDs`
    /// makes a superseded chunk unreachable the moment it leaves the list, even
    /// though its bytes are still on disk until `Cleanup`. Reading the
    /// directory instead would hand the merged chunk's siblings back to a
    /// query, and would raise the next id off a file no record names any more.
    pub(crate) fn live_chunk_files(
        &self,
        table: &str,
        index_name: &str,
        segment: u32,
        _dir: &Path,
    ) -> Vec<(u64, PathBuf)> {
        let table = self.qualified_table(table);
        let Ok(index_id) = self.index_position(&table, index_name) else {
            return Vec::new();
        };
        self.catalog_index_files(&table, index_id as u64)
            .into_iter()
            .filter(|(seg, _, _)| *seg == segment)
            .map(|(_, id, path)| (id, path))
            .collect()
    }

    /// `SegmentIndexMeta::RemoveChunkIDs` + `PrepareCommitDumpIndex`: the
    /// chunks leave the segment's chunk list and one `drop|idx_chunk|…` marker
    /// is written per id, so `Cleanup` can delete the bytes later. Nothing on
    /// disk is touched here - that is the reference's split, and it is what
    /// keeps the chunk files readable until `cleanup_index_chunks` runs.
    pub(crate) fn deprecate_chunks(
        &self,
        table: &str,
        index_name: &str,
        segment: u32,
        chunk_ids: &[u32],
        ts: u64,
    ) -> Result<()> {
        if chunk_ids.is_empty() {
            return Ok(());
        }
        let table = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table)? else {
            // A `DROP` took the table while the optimize transaction was
            // running: its chunk records went with it.
            return Ok(());
        };
        let index_id = self.index_position(&table, index_name)?;
        let db_id = self.database_id_of(&table);
        catalog::layout::deprecate_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
            segment,
            chunk_ids,
            ts,
        )?;
        Ok(())
    }

    /// `Cleanup`'s half of a deprecation: delete the bytes of every chunk a
    /// `drop|idx_chunk|…` marker names, then drop the marker together with the
    /// chunk's record. A crash in between leaves the marker, so the next
    /// cleanup retries; the other order would make a leftover file look live
    /// again.
    pub(crate) fn reclaim_deprecated_chunks(
        &self,
        table: &str,
        index_name: &str,
        segment: u32,
        dir: &Path,
    ) -> Result<()> {
        let deprecated = self.deprecated_chunk_ids(table, index_name, segment);
        if deprecated.is_empty() {
            return Ok(());
        }
        let mut gone = Vec::new();
        for id in deprecated {
            let path = dir.join(format!("chunk_{id}.idx"));
            // Always ask the store, never `path.exists()`: on an object profile
            // the bytes live in an object and the logical path may be absent
            // while the chunk is still there. The id joins `gone` - and its
            // deprecation marker is cleared - only when the store reports the
            // bytes as removed (a missing local file alone is that success).
            if storage::chunk_store::remove_file(&path).is_ok() {
                gone.push(id);
            }
        }
        if gone.is_empty() {
            return Ok(());
        }
        let table = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table)? else {
            return Ok(());
        };
        let Ok(index_id) = self.index_position(&table, index_name) else {
            return Ok(());
        };
        let db_id = self.database_id_of(&table);
        catalog::layout::reclaim_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
            segment,
            &gone,
        )?;
        Ok(())
    }

    /// The newest chunk file of `table`'s HNSW mirror.
    pub(crate) fn hnsw_chunk_path(&self, table: &str, index_name: &str) -> Result<PathBuf> {
        let dir = self
            .hnsw_dir(table, index_name)
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}'")))?;
        self.live_chunk_files(table, index_name, 0, &dir)
            .pop()
            .map(|(_, p)| p)
            .ok_or_else(|| Error::NotFound(format!("no HNSW mirror at {}", dir.display())))
    }

    /// Writes `table`'s full-text index as the C++ `.dic`/`.pos`/`.len` chunk
    /// family under `{data_dir}/data/db_{db}/tbl_{tbl}/idx_{id}/seg_0/`,
    /// returning the number of documents indexed.
    pub fn write_fulltext_index(&self, table: &str, index_name: &str) -> Result<usize> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let im = self
            .storage
            .catalog
            .index_by_name(&table, index_name)?
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}'")))?;
        let col = meta
            .columns
            .iter()
            .position(|c| c == &im.column)
            .ok_or_else(|| Error::NotFound(format!("column '{}'", im.column)))?;
        let index_id = self.index_position(&table, index_name)?;
        let db_id = self.database_id_of(&table);
        let tokenizer = self.index_tokenizer(&table, &im.column);
        // The reference's chunk keeps a deleted row: an UPDATE's old row stays
        // in the chunk it was written to and only the block's `version` hides
        // it, so the corpus the chunk indexes is every row ever appended.
        let rows = self.fetch_rows_including_deleted(&table)?;
        // The reference seals one chunk per **mem-index dump**, covering the
        // rows appended since the previous one and split at block boundaries;
        // the files are named `ft_{:016x}` after the chunk's first row id
        // (`new_txn_index_impl.cpp:860`). A 20000-row insert therefore ends up
        // as `ft_0000000000000000`, `ft_0000000000002000`,
        // `ft_0000000000004000`, and a second run that appended 110 rows to a
        // 100-row table as a single `ft_0000000000000064` - not as a rewrite
        // of the first chunk.
        //
        // The index is **per segment**: `MemoryIndexer` is constructed with
        // `segment_index_meta.GetSegmentIndexDir()` and a base row id whose
        // high bits are the segment, so an import into a second segment writes
        // `idx_{id}/seg_1/ft_0000000100000000.*` rather than extending the
        // first segment's chunk.
        let mut by_segment: std::collections::BTreeMap<u32, Vec<&(usize, Vec<Value>)>> =
            Default::default();
        for row in rows.iter() {
            by_segment
                .entry((row.0 as u64 >> 32) as u32)
                .or_default()
                .push(row);
        }
        let mut written = 0usize;
        for (segment, seg_rows) in by_segment {
            let dir = self.blocks_root().join(format!(
                "db_{db_id}/tbl_{}/idx_{index_id}/seg_{segment}",
                meta.id
            ));
            storage::format::create_dir_all_synced(&dir).map_err(|e| Error::Io {
                path: dir.clone(),
                source: e,
            })?;
            // How many documents the chunks already on disk cover: a dump only
            // indexes the rows past them. A chunk that claims more rows than
            // the segment has (the table shrank) is dropped instead. The file
            // name carries the full `RowID`, so the count has to be taken from
            // the in-segment offset.
            let mut base = 0usize;
            let mut stale = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.starts_with("ft_") {
                        continue;
                    }
                    stale.push(path.clone());
                    let Some(hex) = name
                        .strip_prefix("ft_")
                        .and_then(|n| n.strip_suffix(".len"))
                    else {
                        continue;
                    };
                    let Ok(start) = u64::from_str_radix(hex, 16) else {
                        continue;
                    };
                    let docs = std::fs::metadata(&path)
                        .map(|m| m.len() / 4)
                        .unwrap_or_default();
                    base = base.max(((start & 0xffff_ffff) + docs) as usize);
                }
            }
            if base > seg_rows.len() {
                for path in &stale {
                    let _ = storage::chunk_store::remove_file(path);
                }
                base = 0;
            }
            // The rows of `segment` are cut into chunks the way the reference
            // cuts them:
            //
            // * an **imported** extent is dumped once per `mem_index_capacity`
            //   (`PopulateFtIndexInner` checks the size after each block), so an
            //   import smaller than the capacity is a single chunk spanning
            //   every block of the segment;
            // * rows appended later (or a segment no `COPY` wrote) are dumped
            //   per **physical block** (`offset / 8192`): the memory indexer is
            //   handed one block at a time, and a block keeps its `base_row_id`
            //   even when rows in it were deleted.
            let mut ranges: Vec<Vec<&(usize, Vec<Value>)>> = Vec::new();
            let imported = self.imported_extent(&table, segment, seg_rows.len() as u64);
            let tail_start = match imported {
                Some(head) if base < head as usize => {
                    let capacity = self.memindex_capacity().max(1);
                    let head = head as usize;
                    let mut start = base;
                    let mut at = base;
                    let mut accumulated = 0usize;
                    while at < head {
                        let take = (head - at).min(DEFAULT_BLOCK_CAPACITY);
                        at += take;
                        accumulated += take;
                        if accumulated >= capacity {
                            ranges.push(seg_rows[start..at].to_vec());
                            start = at;
                            accumulated = 0;
                        }
                    }
                    if at > start {
                        ranges.push(seg_rows[start..at].to_vec());
                    }
                    at
                }
                _ => base,
            };
            let mut by_block: std::collections::BTreeMap<u64, Vec<&(usize, Vec<Value>)>> =
                Default::default();
            for row in seg_rows.iter().skip(tail_start) {
                by_block
                    .entry((row.0 as u64 & 0xffff_ffff) / DEFAULT_BLOCK_CAPACITY as u64)
                    .or_default()
                    .push(row);
            }
            ranges.extend(by_block.into_values());
            for block_rows in ranges {
                // The chunk is named after the row it starts at, which is the
                // block's first row only when the dump began on a block
                // boundary. The name carries the whole `RowID` - segment in
                // the high 32 bits - which is what the reference's
                // `MemoryIndexer` uses as its base name.
                let base_row_id = block_rows[0].0 as u64;
                // term -> (document ordinal, the term's position in the
                // document), in term order (the FST requires sorted keys). The
                // document ordinal restarts at zero in every chunk: the
                // chunk's `base_row_id` is what puts it back on the segment's
                // row ids (`MemoryIndexer::doc_count_` counts rows within the
                // chunk).
                let mut postings: std::collections::BTreeMap<String, Vec<(u32, u32)>> =
                    std::collections::BTreeMap::new();
                let mut lengths: Vec<u32> = Vec::with_capacity(block_rows.len());
                for (doc, (_, row)) in block_rows.iter().enumerate() {
                    let text = row.get(col).map(|v| v.to_slt_string()).unwrap_or_default();
                    let terms = crate::tokenize_index_positions(&text, &tokenizer);
                    lengths.push(terms.len() as u32);
                    for (t, position) in terms {
                        postings.entry(t).or_default().push((doc as u32, position));
                    }
                }

                let (dic, pos, len) = encode_fulltext_chunk(&postings, &lengths);
                let base = storage::definition::format::fulltext_base_name(base_row_id, None);
                for (name, bytes) in [
                    (format!("{base}.dic"), &dic),
                    (format!("{base}.pos"), &pos),
                    (format!("{base}.len"), &len),
                ] {
                    let path = dir.join(&name);
                    storage::definition::format::write_synced(&path, bytes)
                        .map_err(|e| Error::Io { path, source: e })?;
                }
                written += block_rows.len();
            }
        }
        Ok(written)
    }

    /// Reads back a mirror written by [`Self::write_hnsw_index`], returning
    /// `(row id, vector)` pairs **without** consulting the index metadata.
    pub fn read_hnsw_index(&self, table: &str, index_name: &str) -> Result<VectorRows> {
        let table = self.qualified_table(table);
        let path = self.hnsw_chunk_path(&table, index_name)?;
        // Mapped, not read: the decode borrows the mapping, so the load's
        // transient peak is the decoded graph alone rather than the file plus
        // the graph. `chunk_store().open` keeps the object-store mode working.
        let mapped = storage::chunk_store::chunk_store()
            .open(std::path::Path::new(&path))
            .map_err(|_| Error::NotFound(format!("no HNSW mirror at {}", path.display())))?;
        // The mapping itself, handed to the index so a `Plain` store can read
        // the vectors in place instead of decoding them into a second copy.
        let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> = std::sync::Arc::new(mapped);
        let parts = self
            .read_hnsw_chunk_parts(&table, index_name, backing.as_ref().as_ref())
            .ok_or_else(|| Error::Invalid("bad HNSW chunk".to_string()))?;
        let index = HnswIndex::from_chunk_parts(index::vector::ChunkParts {
            dims: parts.dims,
            m: parts.m.max(1) as usize,
            ef_search: (parts.ef as usize).max(64),
            metric: parts.options.metric,
            encoding: parts.options.encoding,
            meta: parts.store_meta,
            records: parts.records,
            backing: Some(backing.clone()),
            n: parts.n,
            levels: Vec::new(),
            // Reading the vectors only; the graph is not consulted. A zeroed
            // geometry names no records, so `MappedGraph::get` returns `None`
            // for every node.
            graph: index::vector::MappedGraph::empty(),
            entry: None,
            max_level: 0,
        })
        .ok_or_else(|| Error::Invalid("bad HNSW store".to_string()))?;
        Ok((0..parts.n)
            .zip(parts.labels.iter().copied())
            .map(|(i, label)| (label, index.vector(i)))
            .collect())
    }

    /// The decoded pieces of an HNSW chunk: header, one row id per vector (in
    /// node order), the vectors themselves, and the graph.
    #[allow(clippy::type_complexity)]
    /// Decodes one HNSW chunk with the encoding/metric recorded in the
    /// catalog. The store meta length and the record size follow from those
    /// options and the dimension stored in the meta.
    pub(crate) fn read_hnsw_chunk_parts<'a>(
        &self,
        table: &str,
        index_name: &str,
        bytes: &'a [u8],
    ) -> Option<HnswChunkParts<'a>> {
        let options = self.hnsw_options(table, index_name);
        if bytes.len() < 32 {
            return None;
        }
        let u64_at = |at: usize| -> Option<u64> {
            bytes
                .get(at..at + 8)
                .and_then(|b| b.try_into().ok())
                .map(u64::from_le_bytes)
        };
        let m = u64_at(0)?;
        let ef = u64_at(8)?;
        let n = u64_at(16)? as usize;
        let dims = u64_at(24)? as usize;
        let meta_len = hnsw_store_meta_len(dims, options.metric, options.encoding);
        let record_size = hnsw_record_size(dims, options.encoding);
        let chunk = knn_format::decode_hnsw_chunk_ext(
            bytes,
            meta_len,
            record_size,
            knn_format::VERTEX_L0_SIZE,
            knn_format::VERTEX_LX_SIZE,
        )
        .ok()?;
        let graph = knn_format::graph_geometry(
            chunk.graph,
            chunk.cur_vec_num as usize,
            chunk.mmax0,
            chunk.mmax,
        )
        .ok()?;
        Some(HnswChunkParts {
            m,
            ef,
            n,
            dims,
            max_layer: chunk.max_layer.max(0) as usize,
            enterpoint: (chunk.enterpoint >= 0).then_some(chunk.enterpoint as usize),
            store_meta: chunk.store_meta,
            records: chunk.vectors,
            graph,
            graph_at: chunk.graph_at,
            labels: chunk.labels,
            options,
        })
    }

    pub(crate) fn assemble_loaded_index<'a>(
        parts: HnswChunkParts<'a>,
        chunk_id: u64,
        stamp: (u64, u64),
        // The mapping `parts.records` points into, so a `Plain` store can read
        // the vectors in place instead of decoding a second copy of them.
        backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
    ) -> Option<LoadedVectorIndex> {
        if parts.n == 0 {
            return None;
        }
        // Each vertex's level is how many upper layers it appears in: the CSR
        // offsets for layer 0 count every vertex, so the level is one less than
        // the number of layers whose offset grew at this node.
        // The chunk has no level array: a vertex's level is how many upper
        // No per-node level vector: `HnswIndex::level_of` reads the count out of
        // the vertex's level-0 record, which is in the mapping. Building this
        // `Vec<usize>` was `n * 8` bytes of heap per chunk and one walk of every
        // vertex's layers at load, for an answer four bytes of page already
        // carried (`docs/MAP_MANAGER_PLAN.md` §13.2).
        let levels: Vec<usize> = Vec::new();
        let entry = parts.enterpoint.map(|e| e.min(parts.n.saturating_sub(1)));
        // The flat region is already the CSR the index searches with, so it is
        // moved straight in. Rebuilding a nested `Vec<Vec<Vec<usize>>>` here
        // allocated one `Vec` per vertex and copied every neighbour twice.
        // The adjacency is mapped, not held, so it costs no heap; the figure is
        // only for the buffer budget's accounting.
        let graph_bytes = parts.graph.len;
        // The charge is what the chunk *maps*: records, labels and the graph
        // region. `levels` is gone, and every other byte here is page cache
        // behind the mapping rather than heap.
        let bytes = parts.records.len() + parts.labels.len() * 4 + graph_bytes;
        let index = HnswIndex::from_chunk_parts(index::vector::ChunkParts {
            dims: parts.dims,
            m: parts.m.max(1) as usize,
            ef_search: (parts.ef as usize).max(64),
            metric: parts.options.metric,
            encoding: parts.options.encoding,
            meta: parts.store_meta,
            records: parts.records,
            backing: Some(backing.clone()),
            n: parts.n,
            levels,
            graph: index::vector::MappedGraph::new(
                backing.clone(),
                parts.graph_at,
                parts.graph.l0_stride,
                parts.graph.lx_stride,
                parts.graph.upper_at,
                parts.graph.vertex_count,
                parts.graph.max_layer,
            ),
            entry,
            max_level: parts.max_layer,
        })?;
        Some(LoadedVectorIndex {
            index: HnswHandler::from_index(index),
            labels: {
                // A window, not a copy: the labels are `u32`s inside the chunk
                // mapping and the `Arc` a few lines up keeps it mapped.
                let ptr = parts.labels.as_ptr();
                let len = parts.labels.len();
                blocks::index_chunk::Labels::Mapped(blocks::index_chunk::MappedLabels::new(
                    backing, ptr, len,
                ))
            },
            chunk_id,
            bytes,
            stamp,
        })
    }

    /// Loads `index_name`'s persisted HNSW graph into an in-memory index, so
    /// `SEARCH MATCH VECTOR` can walk the graph that is on disk (plan #70).
    pub fn load_vector_index(&self, table: &str, index_name: &str) -> Result<LoadedVectorIndex> {
        let table = self.qualified_table(table);
        let path = self.hnsw_chunk_path(&table, index_name)?;
        // Mapped, not read: the decode borrows the mapping, so the load's
        // transient peak is the decoded graph alone rather than the file plus
        // the graph. `chunk_store().open` keeps the object-store mode working.
        let mapped: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> = std::sync::Arc::new(
            storage::chunk_store::chunk_store()
                .open(std::path::Path::new(&path))
                .map_err(|_| Error::NotFound(format!("no HNSW mirror at {}", path.display())))?,
        );
        // The parts borrow the mapping through the `Arc`, so both live as long
        // as the index does.
        let parts = self
            .read_hnsw_chunk_parts(&table, index_name, mapped.as_ref().as_ref())
            .ok_or_else(|| Error::Invalid("bad HNSW chunk".to_string()))?;
        Self::assemble_loaded_index(parts, 0, file_stamp(&path), std::sync::Arc::clone(&mapped))
            .ok_or_else(|| Error::Invalid("HNSW mirror has no vectors".to_string()))
    }

    /// Every sealed HNSW chunk of `index_name`, oldest first. The reference
    /// keeps one graph per segment (`chunk_{n}.idx`); a query searches each and
    /// merges. Missing/undecodable chunks are skipped so one bad segment cannot
    /// disable the index.
    pub fn load_vector_indexes(&self, table: &str, index_name: &str) -> Vec<LoadedVectorIndex> {
        self.load_vector_indexes_after(table, index_name, None)
    }

    /// Loads only the chunks written after `after` (all when `None`), so a
    /// checkpoint reload does not re-decode graphs it already holds in memory.
    pub fn load_vector_indexes_after(
        &self,
        table: &str,
        index_name: &str,
        after: Option<u64>,
    ) -> Vec<LoadedVectorIndex> {
        let table = self.qualified_table(table);
        let Some(dir) = self.hnsw_dir(&table, index_name) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (chunk_id, path) in self.live_chunk_files(&table, index_name, 0, &dir) {
            if after.is_some_and(|a| chunk_id <= a) {
                continue;
            }
            // Mapped for the same reason as `load_vector_index`.
            let Ok(mapped) = storage::chunk_store::chunk_store()
                .open(std::path::Path::new(&path))
                .map(|m| std::sync::Arc::new(m) as std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>)
            else {
                continue;
            };
            let Some(parts) =
                self.read_hnsw_chunk_parts(&table, index_name, mapped.as_ref().as_ref())
            else {
                continue;
            };
            if let Some(loaded) = Self::assemble_loaded_index(
                parts,
                chunk_id,
                file_stamp(&path),
                std::sync::Arc::clone(&mapped),
            ) {
                out.push(loaded);
            }
        }
        out
    }

    /// The `chunk_{id}.idx` ids currently on disk for `index_name`. A merged
    /// chunk replaces the chunks cleanup deleted, so the in-memory set must be
    /// reconciled with this list (the reference's buffer manager only holds
    /// live index buffers).
    pub fn hnsw_chunk_ids(&self, table: &str, index_name: &str) -> Vec<u64> {
        let table = self.qualified_table(table);
        let Some(dir) = self.hnsw_dir(&table, index_name) else {
            return Vec::new();
        };
        self.live_chunk_files(&table, index_name, 0, &dir)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// Decodes one on-disk chunk by id.
    pub fn load_vector_index_chunk(
        &self,
        table: &str,
        index_name: &str,
        chunk_id: u64,
    ) -> Option<LoadedVectorIndex> {
        let table = self.qualified_table(table);
        let dir = self.hnsw_dir(&table, index_name)?;
        let path = self
            .live_chunk_files(&table, index_name, 0, &dir)
            .into_iter()
            .find(|(id, _)| *id == chunk_id)
            .map(|(_, path)| path)?;
        // A cold probe can reload a chunk by id. Keep the store's mapping so
        // that probe need not copy the graph and its vectors into the heap.
        let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> =
            std::sync::Arc::new(storage::chunk_store::chunk_store().open(&path).ok()?);
        let parts = self.read_hnsw_chunk_parts(&table, index_name, backing.as_ref().as_ref())?;
        materialization::reserve_elements::<LoadedVectorIndex>(1).ok()?;
        materialization::reserve_elements::<u8>(parts.store_meta.len()).ok()?;
        Self::assemble_loaded_index(
            parts,
            chunk_id,
            file_stamp(&path),
            std::sync::Arc::clone(&backing),
        )
    }

    /// `chunk_id -> (file size, mtime seconds)` for the live chunks.
    pub fn hnsw_chunk_stamps(
        &self,
        table: &str,
        index_name: &str,
    ) -> std::collections::HashMap<u64, (u64, u64)> {
        let table = self.qualified_table(table);
        let Some(dir) = self.hnsw_dir(&table, index_name) else {
            return Default::default();
        };
        self.live_chunk_files(&table, index_name, 0, &dir)
            .into_iter()
            .map(|(id, path)| (id, file_stamp(&path)))
            .collect()
    }

    /// Builds the spann chunk body for `column`: one tree over every live row of
    /// the table, serialised by `storage::knn_index::spann::write`.
    ///
    /// The dump **rebuilds** instead of sealing an in-memory tail
    /// (`docs/SPANN_DESIGN.md` §9.4's `index_delta_mode = rebuild`). That costs
    /// `O(rows · log(rows/max) · dims)` per dump and needs no tail bookkeeping,
    /// and it is what makes every chunk a complete snapshot of the segment.
    pub(crate) fn spann_chunk(
        &self,
        table: &str,
        column: &str,
        options: &[(String, String)],
        segment: u32,
        path: &std::path::Path,
    ) -> Option<(u64, u64)> {
        let ci = self
            .table_schema(table)
            .ok()?
            .iter()
            .position(|c| c == column)?;
        // Out-of-core and per segment: the column is streamed into a scratch
        // file, the tree is built over a mapping of it, and the chunk is
        // streamed straight to `path`. Neither the text (~15 KB/row at 1536d)
        // nor the `f32` column (6 KB/row) nor the serialised chunk (208 B/row)
        // has to be resident, and a dump only ever holds one segment's tree.
        let opts = crate::spann_mem::options_from(options).ok()?;
        // §18's degradation, on the dump side: a segment below `min_rows` stays
        // `flat`. Publishing a tree for a handful of rows would put a k-means on
        // every checkpoint for a table the exact scan answers in one pass, and
        // the rows stay visible either way (they are live rows of the segment,
        // so `knn_candidates` scores them through `uncovered`).
        let rows = self
            .segment_row_counts(table)
            .into_iter()
            .find(|(seg, _)| *seg == segment)
            .map(|(_, rows)| rows as usize)
            .unwrap_or(0);
        if rows < opts.min_rows {
            return None;
        }
        // A tree this process already holds over exactly this segment is
        // **serialised** instead of rebuilt. `CREATE INDEX` and the first
        // checkpoint both want "the tree over the segment's rows", and the
        // build is the expensive half (`docs/checkpoint.md` §5 item 3); the
        // build below stays for the states that have no tree - a restart, or a
        // compaction that merged several segments into one.
        if let Some(size) = self.spann_write_memory_tree(table, column, segment, rows, path) {
            return Some((size, rows as u64));
        }
        self.spann_write_chunk(table, ci, opts, segment, path)
    }

    /// Writes the in-memory tree for `(table, column)` as `segment`'s chunk,
    /// when that tree holds exactly this segment's rows.
    ///
    /// `write_to` refuses a row id from another segment, so a merged tree can
    /// never be mislabelled; the length check catches the other direction - a
    /// tree built before the segment grew would publish a chunk that covers
    /// less than the segment holds, and the chain would then answer `covered`
    /// for rows it does not have.
    pub(crate) fn spann_write_memory_tree(
        &self,
        table: &str,
        column: &str,
        segment: u32,
        rows: usize,
        path: &std::path::Path,
    ) -> Option<u64> {
        let qualified = self.qualified_table(table);
        let index_id = self
            .storage
            .catalog
            .indexes_of_table(&qualified)
            .ok()?
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case("SPANN"))?
            .id;
        let handle = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&self.table_key(&qualified))
                .and_then(|entry| entry.spann.get(&index_id))
                .cloned()
        }?;
        let crate::spann_mem::SpannHandle::Memory(tree) = handle.as_ref() else {
            return None;
        };
        if tree.len() != rows {
            return None;
        }
        storage::knn_index::spann::write_to(tree.as_ref(), path, segment).ok()
    }

    /// Builds a C++ IVF `chunk_0.idx` body (plain storage, `kPlain`) for
    /// `column`'s vectors: a deterministic k-means partitions them into
    /// `centroid_count` parts (task #70).
    /// The IVF chunk of one segment from in-segment offset `from` on.
    ///
    /// `PopulateIvfIndexInner` builds from the segment's blocks, but the
    /// **incremental** dump the quota and the append path perform covers only
    /// the rows written since the previous dump of that segment
    /// (`IVFIndexInMem::GetChunkIndexMetaInfo` reports `begin_row_id_` and
    /// `input_row_count_`). The offsets stay segment-relative
    /// (`RowID(segment, offset)`), so starting at `from` is what makes the
    /// second chunk's `base_row_id` follow the first's.
    pub(crate) async fn ivf_chunk_from(
        &self,
        table: &str,
        column: &str,
        options: &IvfOptions,
        segment: Option<u32>,
        offsets: std::ops::Range<u64>,
    ) -> Result<(usize, Vec<u8>)> {
        let mut vectors = self.column_vectors(table, column, segment).await?;
        vectors.retain(|(label, _)| offsets.contains(&u64::from(*label)));
        if vectors.is_empty() {
            return Err(Error::Invalid(format!(
                "no vectors to index in '{table}.{column}'"
            )));
        }
        let dim = vectors[0].1.len();
        // C++ `IVF_Index_Data::Train`: `min(sqrt(n) * ratio, n / min_points)`,
        // raised to 1 when that underflows (`ivf_index_data_impl.cpp:195-201`).
        let k = ((vectors.len() as f64).sqrt() * options.ratio as f64)
            .min((vectors.len() / options.min_points.max(1)) as f64) as usize;
        let k = k.clamp(1, vectors.len());
        // Deterministic seeding: pick k evenly spaced vectors.
        let mut centroids: Vec<Vec<f32>> = (0..k)
            .map(|c| vectors[c * vectors.len() / k].1.clone())
            .collect();
        let mut assign = vec![0usize; vectors.len()];
        for _ in 0..10 {
            let mut changed = false;
            for (i, (_, v)) in vectors.iter().enumerate() {
                let mut best = 0;
                let mut best_d = f32::INFINITY;
                for (c, cent) in centroids.iter().enumerate() {
                    let d = index::vector::l2_sq(v, cent);
                    if d < best_d {
                        best_d = d;
                        best = c;
                    }
                }
                if assign[i] != best {
                    assign[i] = best;
                    changed = true;
                }
            }
            // Recompute each centroid as the mean of its members.
            let mut sums = vec![vec![0.0f64; dim]; k];
            let mut counts = vec![0usize; k];
            for (i, (_, v)) in vectors.iter().enumerate() {
                counts[assign[i]] += 1;
                for (d, x) in v.iter().enumerate() {
                    sums[assign[i]][d] += *x as f64;
                }
            }
            for c in 0..k {
                if counts[c] > 0 {
                    centroids[c] = sums[c]
                        .iter()
                        .map(|s| (*s / counts[c] as f64) as f32)
                        .collect();
                }
            }
            if !changed {
                break;
            }
        }

        let header = knn_format::IvfChunkHeader {
            row_count: vectors.len() as u32,
            embedding_count: vectors.len() as u32,
            dimension: dim as u32,
            centroid_count: k as u32,
        };
        if options.storage.eq_ignore_ascii_case("scalar_quantization")
            || options.storage.eq_ignore_ascii_case("product_quantization")
        {
            let flat: Vec<f32> = centroids.iter().flatten().copied().collect();
            let chunk = if options.storage.eq_ignore_ascii_case("scalar_quantization") {
                Self::encode_ivf_scalar_quantized(
                    &header,
                    &flat,
                    &vectors,
                    &assign,
                    options.sq_bits,
                )?
            } else {
                Self::encode_ivf_product_quantized(&header, &flat, &vectors, &assign, options)?
            };
            return Ok((vectors.len(), chunk));
        }
        let mut parts = vec![knn_format::IvfPlainPart::default(); k];
        for (i, (label, v)) in vectors.iter().enumerate() {
            let part = &mut parts[assign[i]];
            part.segment_offsets.push(*label);
            for x in v {
                part.vectors.extend_from_slice(&x.to_le_bytes());
            }
        }
        let flat: Vec<f32> = centroids.into_iter().flatten().collect();
        let chunk = knn_format::encode_ivf_plain_chunk(&header, &flat, &parts)
            .map_err(|e| Error::Invalid(format!("cannot encode IVF chunk: {e}")))?;
        Ok((vectors.len(), chunk))
    }

    /// Scalar-quantized chunk (`IVF_Part_Storage_SQ`): train the shared
    /// `(a, b)` affine parameters on the residuals
    /// (`IVF_Parts_Storage_Info<kScalarQuantization>`), then store each
    /// vector's codes plus its `dot_v_e` (`AppendOneEmbedding`).
    pub(crate) fn encode_ivf_scalar_quantized(
        header: &knn_format::IvfChunkHeader,
        centroids: &[f32],
        vectors: &[(u32, Vec<f32>)],
        assign: &[usize],
        sq_bits: u8,
    ) -> Result<Vec<u8>> {
        let dim = header.dimension as usize;
        let residuals: Vec<Vec<f32>> = vectors
            .iter()
            .zip(assign)
            .map(|((_, v), part)| {
                let at = part * dim;
                v.iter()
                    .zip(&centroids[at..at + dim])
                    .map(|(x, c)| x - c)
                    .collect()
            })
            .collect();
        let (a, b) = index::ivf::train_scalar_quantization(&residuals, dim, sq_bits);
        let mut parts: Vec<knn_format::IvfSqPart> = (0..header.centroid_count)
            .map(|_| knn_format::IvfSqPart {
                segment_offsets: Vec::new(),
                codes: Vec::new(),
                dot_v_e: Vec::new(),
            })
            .collect();
        for (i, (label, v)) in vectors.iter().enumerate() {
            let (codes, dot_v_e) =
                index::ivf::encode_scalar_quantized(v, &residuals[i], &a, &b, sq_bits);
            let part = &mut parts[assign[i]];
            part.segment_offsets.push(*label);
            part.codes.extend_from_slice(&codes);
            part.dot_v_e.push(dot_v_e);
        }
        knn_format::encode_ivf_sq_chunk(header, centroids, &a, &b, &parts, sq_bits)
            .map_err(|e| Error::Invalid(format!("cannot encode IVF chunk: {e}")))
    }

    /// Product-quantized chunk (`IVF_Part_Storage_PQ`): train one codebook per
    /// subspace on the residuals, store one code per subspace and the
    /// `-0.5 * ||c||^2` weights the search formulas need.
    pub(crate) fn encode_ivf_product_quantized(
        header: &knn_format::IvfChunkHeader,
        centroids: &[f32],
        vectors: &[(u32, Vec<f32>)],
        assign: &[usize],
        options: &IvfOptions,
    ) -> Result<Vec<u8>> {
        let dim = header.dimension as usize;
        let residuals: Vec<Vec<f32>> = vectors
            .iter()
            .zip(assign)
            .map(|((_, v), part)| {
                let at = part * dim;
                v.iter()
                    .zip(&centroids[at..at + dim])
                    .map(|(x, c)| x - c)
                    .collect()
            })
            .collect();
        let (real, codewords, norms) = index::ivf::train_product_quantization(
            &residuals,
            dim,
            options.pq_subspace_num,
            options.pq_bits,
        );
        let word_size = if options.pq_bits > 12 { 2 } else { 1 };
        let mut parts: Vec<knn_format::IvfPqPart> = (0..header.centroid_count)
            .map(|_| knn_format::IvfPqPart {
                segment_offsets: Vec::new(),
                last_code_id: 0,
                codes: Vec::new(),
                word_size,
            })
            .collect();
        for (i, (label, _)) in vectors.iter().enumerate() {
            let codes = index::ivf::encode_product_quantized(
                &residuals[i],
                dim,
                options.pq_subspace_num,
                real,
                &codewords,
            );
            let part = &mut parts[assign[i]];
            part.segment_offsets.push(*label);
            index::ivf::pq_append_codes(
                &mut part.codes,
                part.last_code_id as usize,
                &codes,
                options.pq_bits,
            );
            part.last_code_id += options.pq_subspace_num as u64;
        }
        let codebook = knn_format::IvfPqCodebook {
            real_subspace_centroid_num: real as u32,
            codewords,
            subspace_weights: norms,
        };
        knn_format::encode_ivf_pq_chunk(header, centroids, &codebook, &parts)
            .map_err(|e| Error::Invalid(format!("cannot encode IVF chunk: {e}")))
    }

    /// Decodes one product-quantized chunk into a searchable segment.
    pub(crate) fn decode_ivf_pq_chunk(
        bytes: &[u8],
        options: &IvfOptions,
    ) -> Option<index::ivf::IvfSegment> {
        if bytes.len() < 20 {
            return None;
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let dim = u32_at(8) as usize;
        let centroid_count = u32_at(12) as usize;
        if dim == 0 || centroid_count == 0 {
            return None;
        }
        let real = u32_at(16 + centroid_count * dim * 4) as usize;
        let word_size = if options.pq_bits > 12 { 2 } else { 1 };
        let chunk = knn_format::decode_ivf_pq_chunk(
            bytes,
            word_size,
            dim * real,
            real * options.pq_subspace_num,
        )
        .ok()?;
        let parts = chunk
            .parts
            .into_iter()
            .map(|part| index::ivf::IvfPqPartData {
                offsets: part.segment_offsets,
                codes: part.codes,
            })
            .collect();
        Some(index::ivf::IvfSegment::Product(index::ivf::IvfPqIndex {
            dims: dim,
            centroids: chunk.centroids,
            centroid_count,
            subspace_num: options.pq_subspace_num,
            real_centroid_num: chunk.codebook.real_subspace_centroid_num as usize,
            codewords: chunk.codebook.codewords,
            norms_neg_half: chunk.codebook.subspace_weights,
            bits: options.pq_bits,
            parts,
        }))
    }

    /// `PopulateIvfIndexInner`: writes one chunk per segment covering the
    /// segment's **whole** vector set.
    ///
    /// This is the shape a compaction and an import use - `PopulateIndex` is
    /// handed a `SegmentMeta` and builds from its blocks, so the chunk's
    /// `base_row_id` is `RowID(segment, 0)` and its row count the segment's.
    /// A `DumpIndex` is the other shape: it dumps the segment's **memory
    /// index** and therefore only the rows written since the previous dump
    /// ([`Self::write_ivf_tail`]).
    pub async fn write_ivf_index(&self, table: &str, index_name: &str) -> Result<usize> {
        self.write_ivf_chunks(table, index_name, false).await
    }

    /// `DumpMemIndex` -> `DumpSegmentMemIndex`'s IVF case: one chunk covering
    /// the rows the segment's memory index buffered.
    pub async fn write_ivf_tail(&self, table: &str, index_name: &str) -> Result<usize> {
        self.write_ivf_chunks(table, index_name, true).await
    }

    async fn write_ivf_chunks(&self, table: &str, index_name: &str, tail: bool) -> Result<usize> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_id = self.index_position(&table, index_name)?;
        let index = self
            .storage
            .catalog
            .index_by_name(&table, index_name)?
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}'")))?;
        let prefixes = if tail {
            self.recovery_prefixes(&index, &meta, true)?
        } else {
            Default::default()
        };
        let column = index.column;
        let options = self.ivf_storage_option(&table, index_name);
        // One chunk per segment: the reference trains and dumps per segment
        // (`PopulateIvfIndexInner` is handed a `SegmentMeta`), and the chunk's
        // offsets are in-segment (`RowID(segment, offset)`).
        let db_id = self.database_id_of(&table);
        let mut segments = self.segment_row_counts(&table);
        if segments.is_empty() {
            segments.push((0, 0));
        }
        let mut written = 0usize;
        let set = self.index_segment_set(&table);
        for (segment, rows) in segments {
            if rows == 0 {
                continue;
            }
            // A dump writes the segment's **memory index** and nothing else,
            // exactly as HNSW and full-text do: `IVFIndexInMem` is created at
            // `AppendMemIndex`'s `base_row_id` and holds the rows appended since
            // that segment's last dump, so the chunk is the serialisation of
            // what is buffered (`IVFIndexInMem::GetChunkIndexMetaInfo` ->
            // `ChunkIndexMetaInfo{begin_row_id_, input_row_count_}`).
            //
            // The segment's **whole** set is written once, by `CREATE INDEX`'s
            // `PopulateIndex(…, kCreateIndex)` (`write_ivf_index`, `tail =
            // false`), which materialises the first chunk before any dump runs.
            // That is the arrangement HNSW and full-text already use: their
            // create-index statement fills the memory index, and every later
            // dump serialises the tail. Writing the whole segment here instead
            // made a 130-row table's second dump a 100-row chunk where the
            // reference's was the 30 appended rows, so the chunks stopped
            // tiling the segment.
            //
            let from = if tail {
                // A **dump** writes only what the segment's memory index holds.
                // With nothing buffered it contributes nothing: `DumpMemIndex`
                // returns "empty mem index" before a chunk is allocated, and
                // leaves no record either.
                let Some(prefix) = prefixes.get(&segment).copied().unwrap_or(Some(0)) else {
                    continue;
                };
                if prefix >= rows || !self.ivf_has_pending_rows(&table, index_id as u64, segment) {
                    continue;
                }
                prefix as u32
            } else {
                // `CREATE INDEX` / compaction / import: `PopulateIvfIndexInner`
                // is handed a `SegmentMeta` and builds the segment's whole set.
                0
            };
            let (count, chunk) = self
                .ivf_chunk_from(
                    &table,
                    &column,
                    &options,
                    Some(segment),
                    u64::from(from)..rows,
                )
                .await?;
            let base_offset = from;
            let dir = self.blocks_root().join(format!(
                "db_{db_id}/tbl_{}/idx_{index_id}/seg_{segment}",
                meta.id
            ));
            // `GetAndSetNextChunkID`: the counter, never a literal `chunk_0`.
            // **Allocated atomically** (`take_next_chunk_id` takes a lock and
            // bumps the tag in the same batch), so two seals of one segment
            // cannot be handed the same id and overwrite each other's file.
            // That is what let `dump_index_transaction` drop its global
            // `flush_lock` for this step
            // (`docs/MAP_MANAGER_PLAN.md` §13.3).
            let chunk_id = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id as u64,
                segment,
            )?;
            Self::publish_chunk_file(dir.join(format!("chunk_{chunk_id}.idx")), chunk).await?;
            // `AddNewChunkIndex1`: the reader enumerates this record, not the
            // directory.
            // `index_size` is 0 in the record: `PopulateIvfIndexInner` passes
            // `0 /*index_size*/` to `AddNewChunkIndex1`, and the reader treats
            // zero as "use the file's own size".
            // `base_row_id` is the chunk's **first row**, not the segment's
            // base: a segment dumped twice has two chunks and the second
            // starts where the first ended (`ChunkIndexMetaInfo::base_row_id_`
            // is the memory index's `begin_row_id_`).
            let record = catalog::layout::IndexChunk {
                chunk_id,
                base_name: String::new(),
                base_row_id: (u64::from(segment) << 32) | u64::from(base_offset),
                row_count: rows - u64::from(base_offset),
                term_count: 0,
                index_size: 0,
                commit_ts: crate::engine::chunk_commit_ts(self),
            };
            if tail {
                // A dump's chunk **extends** the segment's coverage, so it is
                // appended like any other (`AddNewChunkIndex1`); replacing the
                // list would drop the earlier chunk's rows.
                let layer = catalog::layout::IndexSegment {
                    index_id: index_id as u64,
                    segment_id: segment,
                    chunks: vec![record.clone()],
                };
                self.storage
                    .catalog
                    .append_index_chunk(&set, &layer, &record)?;
                let end = record.base_row_id + record.row_count;
                if let Some(pending) = self
                    .tables
                    .lock()
                    .unwrap()
                    .get_mut(&self.table_key(&table))
                    .and_then(|entry| entry.ivf_mem.get_mut(&(index_id as u64)))
                {
                    pending.retain(|(seq, _)| !(record.base_row_id..end).contains(seq));
                }
            } else {
                // `PopulateIvfIndexInner`: one record per segment
                // (`AddNewChunkIndex1` after `RemoveChunkIDs`). The chunk covers
                // the segment's whole vector set, so a second record would
                // describe the same rows twice.
                let _ = self.storage.catalog.replace_segment_chunks(
                    &set,
                    index_id as u64,
                    segment,
                    std::slice::from_ref(&record),
                );
            }
            written += count;
        }
        Ok(written)
    }

    fn ivf_has_pending_rows(&self, table: &str, index_id: u64, segment: u32) -> bool {
        self.tables
            .lock()
            .unwrap()
            .get(&self.table_key(table))
            .and_then(|entry| entry.ivf_mem.get(&index_id))
            .is_some_and(|rows| rows.iter().any(|(seq, _)| seq >> 32 == u64::from(segment)))
    }

    /// Reads back a mirror written by [`Self::write_ivf_index`], returning
    /// the IVF chunks so a query can probe them (plan #89).
    pub fn load_ivf_indexes(&self, table: &str, index_name: &str) -> Vec<index::ivf::IvfSegment> {
        let options = self.ivf_storage_option(table, index_name);
        let Ok(index_id) = self.index_position(table, index_name) else {
            return Vec::new();
        };
        let mut segments = Vec::new();
        for (_, _, path) in self.catalog_index_files(table, index_id as u64) {
            if let Some(segment) = Self::open_ivf_chunk(&path, &options) {
                segments.push(segment);
            }
            if materialization::check_active().is_err() {
                return Vec::new();
            }
        }
        segments
    }

    pub(crate) fn open_ivf_chunk(
        path: &std::path::Path,
        options: &IvfOptions,
    ) -> Option<index::ivf::IvfSegment> {
        if materialization::active() {
            return Self::open_budgeted_ivf_chunk(path, options);
        }
        if options.storage.eq_ignore_ascii_case("scalar_quantization") {
            return Self::decode_ivf_sq_chunk(
                &storage::chunk_store::read_file(path).ok()?,
                options.sq_bits,
            );
        }
        if options.storage.eq_ignore_ascii_case("product_quantization") {
            return Self::decode_ivf_pq_chunk(
                &storage::chunk_store::read_file(path).ok()?,
                options,
            );
        }
        Self::open_ivf_plain_chunk_mapped(path)
            .or_else(|| Self::decode_ivf_plain_chunk(&storage::chunk_store::read_file(path).ok()?))
    }

    fn open_budgeted_ivf_chunk(
        path: &std::path::Path,
        options: &IvfOptions,
    ) -> Option<index::ivf::IvfSegment> {
        use index::ivf::{IvfPart, IvfPqPartData, IvfSqPartData};

        // The direct file and a persisted object slice can both be mapped.
        // The stored bytes stay backed by that mapping while a decoder builds
        // owned centroid and posting arrays for quantized layouts.
        materialization::reserve_elements::<index::ivf::IvfSegment>(1).ok()?;
        let map = storage::chunk_store::chunk_store().open(path).ok()?;
        let backing: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(map);
        let bytes = backing.as_ref().as_ref();
        let centroids = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?) as usize;
        if options.storage.eq_ignore_ascii_case("scalar_quantization") {
            materialization::reserve_elements::<(IvfSqPartData, storage::knn_format::IvfSqPart)>(
                centroids,
            )
            .ok()?;
            materialization::reserve_elements::<u8>(bytes.len()).ok()?;
            return Self::decode_ivf_sq_chunk(bytes, options.sq_bits);
        }
        if options.storage.eq_ignore_ascii_case("product_quantization") {
            materialization::reserve_elements::<(IvfPqPartData, storage::knn_format::IvfPqPart)>(
                centroids,
            )
            .ok()?;
            materialization::reserve_elements::<u8>(bytes.len()).ok()?;
            return Self::decode_ivf_pq_chunk(bytes, options);
        }

        materialization::reserve_elements::<(IvfPart, [std::ops::Range<usize>; 2])>(centroids)
            .ok()?;
        if let Some(index) = Self::map_ivf_plain_chunk(Arc::clone(&backing)) {
            return Some(index);
        }
        // A plain chunk the mapping cannot represent is decoded into owned
        // parts. Count the vector descriptors in addition to their data.
        let dimensions = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
        let record_bytes = dimensions
            .saturating_add(1)
            .saturating_mul(size_of::<u32>());
        let rows = bytes.len() / record_bytes;
        materialization::reserve_elements::<(u32, Vec<f32>)>(rows).ok()?;
        materialization::reserve_elements::<u8>(bytes.len()).ok()?;
        Self::decode_ivf_plain_chunk(bytes)
    }

    /// Decodes a plain IVF chunk into the heap.
    ///
    /// The fallback for a chunk the mapping path cannot take (an unreadable
    /// file, or a layout the range check rejects). Copies every vector, so it is
    /// not the path a normal load takes.
    fn decode_ivf_plain_chunk(bytes: &[u8]) -> Option<index::ivf::IvfSegment> {
        use index::ivf::{IvfIndex, IvfSegment};
        let (header, flat, parts) = storage::knn_format::decode_ivf_plain_chunk(bytes, 4).ok()?;
        let dims = header.dimension as usize;
        if dims == 0 {
            return None;
        }
        let parts: Vec<Vec<(u32, Vec<f32>)>> = parts
            .into_iter()
            .map(|part| {
                part.segment_offsets
                    .into_iter()
                    .enumerate()
                    .map(|(i, offset)| {
                        let at = i * dims * 4;
                        let vector = (0..dims)
                            .map(|d| {
                                f32::from_le_bytes(
                                    part.vectors[at + d * 4..at + d * 4 + 4].try_into().unwrap(),
                                )
                            })
                            .collect();
                        (offset, vector)
                    })
                    .collect()
            })
            .collect();
        Some(IvfSegment::Plain(IvfIndex::from_owned(
            dims,
            header.centroid_count as usize,
            flat,
            parts,
        )))
    }

    /// Maps a plain IVF chunk and points its parts at the mapping.
    ///
    /// The vectors and offsets stay in the page cache; the only allocation is
    /// the `Vec` of parts itself (one per centroid), not one per vector.
    fn open_ivf_plain_chunk_mapped(path: &std::path::Path) -> Option<index::ivf::IvfSegment> {
        let map = storage::mapped::MappedFile::open(path).ok()?;
        Self::map_ivf_plain_chunk(Arc::new(map))
    }

    fn map_ivf_plain_chunk(
        backing: Arc<dyn AsRef<[u8]> + Send + Sync>,
    ) -> Option<index::ivf::IvfSegment> {
        use index::ivf::{IvfIndex, IvfPart, IvfSegment, MappedWindow, PassThrough};
        let bytes = backing.as_ref().as_ref();
        // `element_size` is 4: a plain chunk stores `f32`.
        let ranges = storage::knn_format::ivf_plain_chunk_ranges(bytes, 4).ok()?;
        let dims = ranges.header.dimension as usize;
        if dims == 0 {
            return None;
        }
        let centroids = PassThrough::Mapped(MappedWindow::<f32>::new(
            std::sync::Arc::clone(&backing),
            ranges.centroids,
        )?);
        let mut parts = Vec::with_capacity(ranges.parts.len());
        for part in ranges.parts {
            parts.push(IvfPart::mapped(
                PassThrough::Mapped(MappedWindow::<u32>::new(
                    std::sync::Arc::clone(&backing),
                    part.offsets,
                )?),
                PassThrough::Mapped(MappedWindow::<f32>::new(
                    std::sync::Arc::clone(&backing),
                    part.vectors,
                )?),
                dims,
            ));
        }
        Some(IvfSegment::Plain(IvfIndex::new(
            dims,
            ranges.header.centroid_count as usize,
            centroids,
            parts,
        )))
    }

    /// The index's IVF options (`IndexIVFStorageOption` + the centroid option),
    /// defaulting exactly like the reference: plain storage and
    /// `centroids_num_ratio = 1.0` / `min_points_per_centroid = 32`.
    pub(crate) fn ivf_storage_option(&self, table: &str, index_name: &str) -> IvfOptions {
        let table = self.qualified_table(table);
        let options = self
            .storage
            .catalog
            .index_by_name(&table, index_name)
            .ok()
            .flatten()
            .map(|im| im.options)
            .unwrap_or_default();
        let find = |key: &str| {
            options
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.trim().trim_matches(|c| c == '\'' || c == '"').to_string())
        };
        IvfOptions {
            storage: find("STORAGE_TYPE").unwrap_or_else(|| "plain".to_string()),
            sq_bits: find("SCALAR_QUANTIZATION_BITS")
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|b| *b == 4 || *b == 8)
                .unwrap_or(8),
            pq_subspace_num: find("PRODUCT_QUANTIZATION_SUBSPACE_NUM")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(1),
            pq_bits: find("PRODUCT_QUANTIZATION_SUBSPACE_BITS")
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|b| [4u8, 8, 12, 16].contains(b))
                .unwrap_or(8),
            ratio: find("CENTROIDS_NUM_RATIO")
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(1.0),
            min_points: find("MIN_POINTS_PER_CENTROID")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(32),
        }
    }

    /// Decodes one scalar-quantized chunk into a searchable segment.
    pub(crate) fn decode_ivf_sq_chunk(bytes: &[u8], sq_bits: u8) -> Option<index::ivf::IvfSegment> {
        let chunk = knn_format::decode_ivf_sq_chunk(bytes, sq_bits).ok()?;
        let dims = chunk.header.dimension as usize;
        if dims == 0 {
            return None;
        }
        let parts = chunk
            .parts
            .into_iter()
            .map(|part| index::ivf::IvfSqPartData {
                offsets: part.segment_offsets,
                codes: part.codes,
                dot_v_e: part.dot_v_e,
            })
            .collect();
        Some(index::ivf::IvfSegment::Scalar(index::ivf::IvfSqIndex {
            dims,
            centroids: chunk.centroids,
            centroid_count: chunk.header.centroid_count as usize,
            a: chunk.common_vec_a,
            b: chunk.common_vec_b,
            sq_bits,
            parts,
        }))
    }

    /// Reads back a mirror written by [`Self::write_ivf_index`], returning
    /// the centroids and `(row id, vector)` pairs.
    pub fn read_ivf_index(&self, table: &str, index_name: &str) -> Result<(Vec<f32>, VectorRows)> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_id = self.index_position(&table, index_name)?;
        // The catalog's chunk list, not a literal `chunk_0.idx`: the id comes
        // from `GetAndSetNextChunkID`, so the file is named after it.
        let dir = self.blocks_root().join(format!(
            "db_{}/tbl_{}/idx_{index_id}/seg_0",
            self.database_id_of(&table),
            meta.id
        ));
        let path = self
            .live_chunk_files(&table, index_name, 0, &dir)
            .into_iter()
            .map(|(_, path)| path)
            .next()
            .ok_or_else(|| {
                Error::NotFound(format!("no IVF mirror for '{index_name}' on '{table}'"))
            })?;
        let bytes = storage::chunk_store::read_file(&path)
            .map_err(|_| Error::NotFound(format!("no IVF mirror at {}", path.display())))?;
        let (header, centroids, parts) = knn_format::decode_ivf_plain_chunk(&bytes, 4)
            .map_err(|e| Error::Invalid(format!("bad IVF chunk: {e}")))?;
        let dim = header.dimension as usize;
        let mut out = Vec::new();
        for part in parts {
            for (i, label) in part.segment_offsets.iter().enumerate() {
                let at = i * dim * 4;
                let v = part.vectors[at..at + dim * 4]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect();
                out.push((*label, v));
            }
        }
        Ok((centroids, out))
    }

    /// PLAID index options of `index_name` (`nbits`, `n_centroids`,
    /// `colbertsar`), from `CREATE INDEX … USING PLAID WITH (…)`.
    pub(crate) fn plaid_options(&self, table: &str, index_name: &str) -> PlaidOptions {
        let Some(im) = self
            .storage
            .catalog
            .index_by_name(table, index_name)
            .ok()
            .flatten()
        else {
            return PlaidOptions::default();
        };
        let mut options = PlaidOptions::default();
        for (key, value) in &im.options {
            let value = value.trim();
            if key.eq_ignore_ascii_case("nbits") {
                if let Ok(v) = value.parse() {
                    options.nbits = v;
                }
            } else if key.eq_ignore_ascii_case("n_centroids")
                || key.eq_ignore_ascii_case("centroids")
            {
                // `centroids` is the SQL spelling (`CREATE INDEX … WITH
                // (centroids = 4096)`); `n_centroids` is the catalog field the
                // record carries. Both name the same option.
                if let Ok(v) = value.parse() {
                    options.n_centroids = v;
                }
            } else if key.eq_ignore_ascii_case("colbertsar_mode") {
                options.colbertsar = value.eq_ignore_ascii_case("true") || value == "1";
            }
        }
        options
    }

    /// The row ids of the tensor documents of `table.column`, ascending - the
    /// rows a PLAID chunk's document offsets were dumped from.
    ///
    /// This is the row-id half of [`Self::for_each_tensor_doc`] and nothing
    /// more: a caller that only needs to know **which** rows a chunk set covers
    /// (a reopened engine lining its chunks up with the table) must not parse
    /// the tensors, and must not even render them. A cell is rendered by
    /// `decode_tensor_value`, which formats every float the row holds; on a
    /// 62 k-row MULTIVECTOR table that is ~1.4 GB of text, 66 s of a cold first
    /// query, spent to answer "does this row hold a document at all".
    ///
    /// A tensor cell exists exactly when its slot is not NULL - a slot that
    /// exists always renders as `[...]` - so the column's null bitmap answers
    /// the question and the outline is never touched.
    ///
    /// `None` when the column is not a tensor column: "looks like a tensor" is
    /// then a property of the cell's *text*, which the caller has to read.
    pub(crate) fn tensor_row_ids(&self, table: &str, col: usize) -> Option<Vec<u64>> {
        self.tensor_row_scan(table, col, false)
    }

    /// How many rows hold a non-empty tensor, without rendering one of them.
    ///
    /// The chunk writer counts a document per parsed tensor (`for_each_tensor_doc`
    /// drops an empty `[]`), so this is the count a chunk's `doc_num` has to be
    /// compared with. It reads the slot word's count half and the null bitmap -
    /// the same verdict, no formatting, no outline access.
    pub(crate) fn tensor_doc_count(&self, table: &str, col: usize) -> u64 {
        self.tensor_row_scan(table, col, true)
            .map(|ids| ids.len() as u64)
            .unwrap_or(0)
    }

    fn tensor_row_scan(&self, table: &str, col: usize, non_empty_only: bool) -> Option<Vec<u64>> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let type_text = meta.types.get(col)?;
        if tensor_shape(type_text).is_none() && tensorarray_shape(type_text).is_none() {
            return None;
        }
        let column_type = column_type_of(type_text)?;
        let layout = layout_of(type_text, column_type)?;
        let column_id = meta.ids.get(col).copied().unwrap_or(col as u64);
        let root = self.blocks_root();
        let read_ts = crate::read_ts();
        // One `Arc` lookup for the whole walk: `deleted_set` takes the table lock
        // and loads the journal on a miss, which the row loop must not do.
        let dead = self.deleted_set(&table);
        let mut out = Vec::new();
        for id in self.visible_block_ids(&table) {
            let Ok(block) = self.block_map(&table, &root, id) else {
                continue;
            };
            let Some((body, _outline)) = block.column(column_id) else {
                continue;
            };
            // The null bitmap is the tail of the column body, after the data
            // region: splitting is arithmetic, so no column byte is read.
            let (data, null) = split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
            let version = block.version();
            let created_at = Self::created_at(version, read_ts);
            for slot in 0..created_at {
                // Same verdict a scan takes: a slot created after the read ts
                // does not exist yet, one deleted after it is still there.
                if !Self::slot_visible(version, slot, created_at, read_ts) {
                    continue;
                }
                if !null
                    .get(slot / 8)
                    .is_some_and(|byte| byte & (1 << (slot % 8)) != 0)
                {
                    continue;
                }
                if non_empty_only {
                    // The count is the low half of the slot word.
                    let Some(word) = data.get(slot * 8..slot * 8 + 8) else {
                        continue;
                    };
                    let Ok(word) = <[u8; 8]>::try_from(word) else {
                        continue;
                    };
                    if u64::from_le_bytes(word) & 0xffff == 0 {
                        continue;
                    }
                }
                // A slot that is present counts, even when its tensor is empty:
                // the list is the document *sequence* a chunk's `base_row_id`
                // indexes into, so it has to keep the same positions the writer
                // saw. Empty documents are dropped when the chunk is built, not
                // here - a shorter list would make `docs < seqs.len()` fail and
                // turn every open into a rebuild.
                let seq = ((id.segment_id as usize) << 32)
                    | (id.block_id as usize * DEFAULT_BLOCK_CAPACITY + slot);
                if !dead.contains(seq as u64) {
                    out.push(seq as u64);
                }
            }
        }
        // The rows above the last checkpoint are the append buffer's, exactly as
        // they are for a scan. They are already `Value`s, so the shape test they
        // get is the text one.
        for (seq, values) in self.pending_rows_of(&table) {
            if dead.contains(seq as u64) {
                continue;
            }
            let Some(Value::Str(text)) = values.get(col) else {
                continue;
            };
            let text = text.trim();
            // `[]` is an empty tensor: it keeps its position in the document
            // sequence, but it is not a document the chunk writer counted.
            let shaped = text.starts_with('[') && text.ends_with(']');
            if shaped && (!non_empty_only || text.len() > 2) {
                out.push(seq as u64);
            }
        }
        // Blocks come in scan order and the buffer's rows are above them, but the
        // caller treats the list as the document order of the table.
        out.sort_unstable();
        Some(out)
    }

    /// Hands every tensor document of `table.column` to `each`, in row order,
    /// walking the block mirror one block at a time.
    ///
    /// `skip` documents are counted and dropped first: the dump's watermark is
    /// a **document offset** (`base_row_id + row_count` of the chunks already
    /// mirrored), not a row id, so resuming has to count documents the same way
    /// the first dump did. Tombstoned slots are skipped, exactly as
    /// `fetch_rows_with_ids` skips them.
    ///
    /// The walk is what keeps an index build bounded. The path this replaced
    /// built **every** row of the table as `Value`s, cloned each cell's text,
    /// parsed it into `Vec<Vec<f32>>` (one allocation per token) and then
    /// flattened a second full copy - four whole-table images live at once,
    /// which is where the GBs came from on a tensor table. Here one block is
    /// mapped, its documents are handed over as slices of the outline, and both
    /// are dropped before the next one.
    ///
    /// A document is handed over as the **column's own `f32`**, borrowed from
    /// `col_{id}_out`: a `MULTIVECTOR` block stores one `{count, offset}` slot
    /// per row and the token vectors back to back, so there is nothing to
    /// render. The textual path it replaced rendered every float of every row
    /// (`decode_tensor_value`) and parsed the result back into `Vec<Vec<f32>>`:
    /// roughly 1.4 GB of text per pass on rgrep's 62 k-row table, and a PLAID
    /// build makes two passes.
    ///
    /// A non-`f32` element type (`BIT` tensors) still renders: its rows are
    /// bit-packed per token, and no index holds that shape anyway.
    ///
    /// Walks the tensor documents of `table.col`, handing each to `each`.
    ///
    /// **The block fetch is awaited, the decode is not.** That split is the
    /// point of this function being async: `block_map` opens and mmaps a block
    /// file, which is real blocking I/O, while the decode and the callback are
    /// pure CPU over bytes already in memory. Fetching every block the walk
    /// needs up front costs the peak of "one block per table" in mappings and
    /// defeats the per-batch ceiling the caller keeps; awaiting each fetch in
    /// place keeps one block resident and moves the wait off the worker.
    ///
    /// `each` stays a synchronous callback. It is handed a slice borrowed from
    /// the block this iteration fetched, so it cannot await without extending
    /// that borrow across a suspension point - and it represents CPU work that
    /// belongs on this thread anyway.
    fn for_each_tensor_doc<'a>(
        &'a self,
        table: &'a str,
        col: usize,
        dims: usize,
        skip: usize,
        resume: Option<WalkCursor>,
        each: &'a mut (dyn FnMut(u64, &[&[f32]]) -> DocStep + Send),
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WalkEnd>> + Send + 'a>> {
        Box::pin(async move {
            let table = self.qualified_table(table);
            let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
                return Ok(WalkEnd::Finished);
            };
            let Some(types) = meta
                .types
                .iter()
                .map(|t| column_type_of(t))
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(WalkEnd::Finished);
            };
            // One `Arc` lookup for the whole walk: `is_deleted` loads the set per
            // call, which would put a lock and a journal scan in the row loop.
            let dead = self.deleted_set(&table);
            let root = self.blocks_root();
            let wanted = [col];
            // A `MULTIVECTOR` column (any storage codec) and a raw `FLOAT`
            // tensor borrow or decode their tokens straight out of the outline.
            // Anything else (a `BIT`/integer tensor) still renders to text.
            let column_type_text = meta.types.get(col).map(String::as_str).unwrap_or("");
            let tensor_info = tensor_shape(column_type_text);
            let elem = tensor_info.map(|(_, _, elem)| elem);
            let direct_rows =
                tensor_info.is_some_and(|(column_type, _, _)| column_type == 14) || elem == Some(6);
            let db_id = self.database_id_of(&table);
            let codebook = {
                let engine = self.clone_owned();
                let meta_owned = meta.clone();
                let type_text = column_type_text.to_string();
                crate::scheduler::scheduler()
                    .spawn_blocking(move || {
                        engine.column_codebook(&meta_owned, db_id, col, &type_text)
                    })
                    .await?
            };
            // Only a non-empty PQ/IVFPQ row needs the codebook; a NULL cell and
            // an empty tensor stay readable without one.
            let pq_codec = storage::definition::multivector::codec_of_type_text(column_type_text)
                .ok()
                .filter(|c| c.is_pq());
            // Rows per block, read once from the block metas. The watermark is a
            // **document** offset, so a block that ends before it contributes nothing
            // and must not be decoded: parsing every mirrored row on every dump is
            // what made an incremental write cost O(table) - the very thing a delta
            // exists to avoid.
            let block_ids = self.visible_block_ids(&table);
            let rows_of_block: std::collections::HashMap<(u32, u16), usize> = self
                .block_index_for(&table)
                .map(|index| {
                    let index = index.lock().unwrap();
                    block_ids
                        .iter()
                        .filter_map(|id| {
                            index
                                .get_block_meta(id.segment_id, id.block_id)
                                .map(|meta| ((id.segment_id, id.block_id), meta.row_count))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut seen = 0usize;
            // Resumable: `Pause` leaves the block index and document offset here,
            // and a later call restarts from them rather than re-walking.
            let (start_block, resume_within) = resume.map_or((0, 0), |c| (c.block, c.within));
            if let Some(cursor) = resume {
                seen = cursor.seen;
            }
            let mut pending_from = 0usize;
            for (block_at, id) in block_ids.iter().enumerate().skip(start_block) {
                let id = *id;
                // Only the block the walk resumes into starts part-way; every
                // later one begins at its first document.
                let skip_within = if block_at == start_block {
                    resume_within
                } else {
                    0
                };
                // Conservative: `row_count` is the physical row count, which is at
                // least the documents the block contributes, so a block that passes
                // this test really does end before the watermark.
                if seen < skip {
                    if let Some(rows) = rows_of_block.get(&(id.segment_id, id.block_id)) {
                        if seen + rows <= skip {
                            seen += rows;
                            continue;
                        }
                    }
                }
                if direct_rows {
                    // The one blocking call in the walk: opening and mapping a
                    // block file. Awaited here, before anything borrows the bytes,
                    // so the wait does not hold the worker.
                    let Ok(block) = self.block_map_async(table.clone(), root.clone(), id).await
                    else {
                        continue;
                    };
                    let version = block.version();
                    let Some((slots, outline, live)) = self.block_tensor_body(
                        &meta.ids,
                        TensorColumn {
                            declared: &meta.types,
                            storage: &types,
                            col,
                        },
                        version,
                        block.as_ref(),
                    ) else {
                        continue;
                    };
                    let base = ((id.segment_id as u64) << 32)
                        | (id.block_id as u64 * crate::blocks::DEFAULT_BLOCK_CAPACITY as u64);
                    for (slot_at, slot) in live.into_iter().enumerate() {
                        if slot_at < skip_within {
                            continue;
                        }
                        let seq = base + slot as u64;
                        if dead.contains(seq) {
                            continue;
                        }
                        if seen < skip {
                            seen += 1;
                            continue;
                        }
                        let Some(word) = slots.get(slot * 8..slot * 8 + 8) else {
                            continue;
                        };
                        let Ok(word) = <[u8; 8]>::try_from(word) else {
                            continue;
                        };
                        let word = u64::from_le_bytes(word);
                        let count = (word & 0xffff) as usize;
                        let offset = (word >> 16) as usize;
                        check_multivector_codebook(
                            column_type_text,
                            pq_codec,
                            count,
                            codebook.as_deref(),
                        )?;
                        let Some(decoded) = tensor_doc_rows(
                            column_type_text,
                            outline,
                            offset,
                            count,
                            dims,
                            codebook.as_deref(),
                        ) else {
                            continue;
                        };
                        let rows: Vec<&[f32]> = match &decoded {
                            TensorDocRows::Borrowed(rows) => rows.clone(),
                            TensorDocRows::Flat(flat) => flat.chunks_exact(dims).collect(),
                        };
                        seen += 1;
                        match each(seq, &rows) {
                            DocStep::Continue => {}
                            DocStep::Pause => {
                                return Ok(WalkEnd::Paused(WalkCursor {
                                    block: block_at,
                                    within: slot_at,
                                    seen,
                                }))
                            }
                        }
                    }
                    continue;
                }
                let cells = match self
                    .decode_block_cells_async(&table, &root, &meta, &types, id, Some(&wanted))
                    .await
                {
                    Ok(Some(cells)) => cells,
                    Ok(None) => continue,
                    Err(error) => return Err(error),
                };
                for (cell_at, (seq, cell)) in cells.into_iter().enumerate() {
                    if cell_at < skip_within {
                        continue;
                    }
                    if dead.contains(seq as u64) {
                        continue;
                    }
                    let text = cell.get(col).map(String::as_str).unwrap_or("");
                    if seen < skip {
                        // Counting only: a skipped row costs a string peek, not a
                        // tensor parse.
                        if !text.trim().is_empty() {
                            seen += 1;
                        }
                        continue;
                    }
                    if let Some(doc) = crate::parse_multivector_doc(text, dims) {
                        seen += 1;
                        let rows: Vec<&[f32]> = doc.iter().map(Vec::as_slice).collect();
                        match each(seq as u64, &rows) {
                            DocStep::Continue => {}
                            DocStep::Pause => {
                                return Ok(WalkEnd::Paused(WalkCursor {
                                    block: block_at,
                                    within: cell_at,
                                    seen,
                                }))
                            }
                        }
                    }
                }
            }
            // The pending-row buffer is reached after every block, and a cursor
            // naming `block == block_ids.len()` means the walk had got here. It
            // is not block-indexed, so `within` counts buffer entries.
            if start_block >= block_ids.len() {
                pending_from = resume_within;
            }
            for (row_at, (seq, values)) in self.pending_rows_of(&table).into_iter().enumerate() {
                if row_at < pending_from {
                    continue;
                }
                if dead.contains(seq as u64) {
                    continue;
                }
                let text = match values.get(col) {
                    Some(Value::Str(s)) => s.clone(),
                    Some(other) => other.to_slt_string(),
                    None => continue,
                };
                if seen < skip {
                    if !text.trim().is_empty() {
                        seen += 1;
                    }
                    continue;
                }
                if let Some(doc) = crate::parse_multivector_doc(&text, dims) {
                    seen += 1;
                    let rows: Vec<&[f32]> = doc.iter().map(Vec::as_slice).collect();
                    // The pending buffer is not block-indexed, so a pause here
                    // has no cursor to resume from; the walk ends instead.
                    match each(seq as u64, &rows) {
                        DocStep::Continue => {}
                        DocStep::Pause => {
                            return Ok(WalkEnd::Paused(WalkCursor {
                                block: block_ids.len(),
                                within: row_at,
                                seen,
                            }))
                        }
                    }
                }
            }
            Ok(WalkEnd::Finished)
        })
    }

    /// Encodes one batch into `index` on the blocking pool, and hands the index
    /// back.
    ///
    /// The index is moved in and out because `PlaidIndex` has no `Clone` and the
    /// insert needs `&mut self`: the caller passes ownership, the job returns it
    /// with the batch encoded. Measured at ~149 ms per 32 MiB batch on a 1024-dim
    /// column, which is far past the point where parked worker matters - a
    /// worker is one of the pool's cores, and a blocked one blocks every task
    /// behind it.
    ///
    /// Returns the index and how many documents the batch held, so the caller's
    /// running count stays on its own side of the boundary.
    async fn insert_plaid_batch(
        &self,
        mut index: PlaidIndex,
        flat: Vec<f32>,
        lens: Vec<u32>,
    ) -> Result<(PlaidIndex, u32)> {
        let count = lens.len() as u32;
        // The handle is only a probe: what this needs is "is there a pool to
        // hand the job to", not the engine itself. An engine built without an
        // `Arc` (a unit test) has neither a pool nor a worker to protect.
        if self.engine_handle().is_none() {
            index.add_multiple_docs_embeddings(&flat, &lens)?;
            return Ok((index, count));
        }
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                index.add_multiple_docs_embeddings(&flat, &lens)?;
                Ok::<_, ::common::Error>((index, count))
            })
            .await
    }

    /// Builds one PLAID index over the tensor documents of `table.column` from
    /// row `first` on, streaming the column in bounded batches.
    ///
    /// `reuse` supplies an earlier chunk's centroids and quantizer
    /// (`PlaidIndex::ShareGlobalCentroids`), which skips training - and the
    /// extra pass that feeds it. Returns [`PlaidChunkBuild`], or `None` when those
    /// rows carry no tensor at all.
    ///
    /// Two passes over the column are the price of bounded memory: `k` (and so
    /// the training sample) depends on the corpus size, which the first pass is
    /// what measures. Both passes keep a fixed ceiling -
    /// [`PLAID_BUILD_BATCH_BYTES`] for the add and [`PLAID_TRAIN_SAMPLE_BYTES`]
    /// for training - so the build costs `index + one batch` instead of four
    /// copies of the table.
    #[allow(clippy::too_many_arguments)]
    /// Async because the document walk awaits its block fetches: a PLAID build
    /// reads every block of the column, and each map is a file open. The CPU
    /// half - decoding, encoding, the index add - stays on this thread, which
    /// is what the caller wants: one worker doing steady compute, with only the
    /// I/O waits given back.
    // The `tail` parameter is the shape the index itself keeps
    // (`row id -> token vectors`); a type alias for it would name the same type
    // without saying anything more.
    #[allow(clippy::type_complexity)]
    async fn build_plaid_chunk(
        &self,
        table: &str,
        col: usize,
        dims: usize,
        options: &PlaidOptions,
        skip: usize,
        reuse: Option<&PlaidIndex>,
        dir: Option<&std::path::Path>,
        tail: Option<&[(u64, Vec<Vec<f32>>)]>,
    ) -> Result<Option<PlaidChunkBuild>> {
        let mut total = 0usize;
        let mut sample: Vec<f32> = Vec::new();
        let mut sampled = 0usize;
        let sample_limit = (PLAID_TRAIN_SAMPLE_BYTES / (dims * 4)).max(1);
        if reuse.is_none() {
            sample.reserve(sample_limit * dims);
            let mut rng = 0x9E37_79B9_7F4A_7C15u64;
            // The **tail** is the chunk's corpus when the caller has one: these
            // are exactly the rows this dump is about to write, so walking the
            // column again (`for_each_tensor_doc`) would decode every one of
            // them a second time. R1 of `docs/checkpoint.md` is that rule: a
            // dump serialises what memory already holds.
            if let Some(docs) = tail {
                for (_, tokens) in docs {
                    for token in tokens {
                        total += 1;
                        if token.len() != dims {
                            continue;
                        }
                        if sampled < sample_limit {
                            sample.extend_from_slice(token);
                            sampled += 1;
                        } else {
                            rng ^= rng << 13;
                            rng ^= rng >> 7;
                            rng ^= rng << 17;
                            let at = (rng % total as u64) as usize;
                            if at < sample_limit {
                                sample[at * dims..(at + 1) * dims].copy_from_slice(token);
                            }
                        }
                    }
                }
            } else {
                self.for_each_tensor_doc(table, col, dims, skip, None, &mut |_seq, doc| {
                    for token in doc {
                        total += 1;
                        if token.len() != dims {
                            continue;
                        }
                        if sampled < sample_limit {
                            sample.extend_from_slice(token);
                            sampled += 1;
                        } else {
                            // Reservoir sampling: a corpus larger than the cap
                            // trains on a uniform sample of the whole stream, not
                            // on its first `cap` tokens (a clustered tail would
                            // then own every centroid).
                            rng ^= rng << 13;
                            rng ^= rng >> 7;
                            rng ^= rng << 17;
                            let at = (rng % total as u64) as usize;
                            if at < sample_limit {
                                sample[at * dims..(at + 1) * dims].copy_from_slice(token);
                            }
                        }
                    }
                    DocStep::Continue
                })
                .await?;
            }
        }
        let mut index = match reuse {
            Some(first_chunk) => {
                let mut index = PlaidIndex::new(
                    0,
                    dims as u32,
                    first_chunk.nbits,
                    first_chunk.n_centroids(),
                    first_chunk.is_colbertsar_mode(),
                )?;
                index.copy_centroids_from(
                    first_chunk.centroids_data(),
                    first_chunk.centroid_norms_neg_half(),
                    first_chunk.n_centroids(),
                    first_chunk.quantizer(),
                    false,
                )?;
                index
            }
            None => {
                if total == 0 || sampled == 0 {
                    return Ok(None);
                }
                let mut k = if options.n_centroids == 0 {
                    PlaidIndex::compute_auto_n_centroids(total as u64)
                } else {
                    options.n_centroids
                };
                // Mirror `PlaidIndexInMem::BuildIndexFromScratch`: downgrade
                // below the k-means data bound, keep the multiple-of-8 alignment.
                while k > 8 && total < 32 * k as usize {
                    k >>= 1;
                }
                k = k.div_ceil(8) * 8;
                if (k as usize) > total {
                    return Err(Error::Invalid(format!(
                        "not enough tensors for a PLAID index on '{table}' column #{col}: {total} < {k}"
                    )));
                }
                let mut index =
                    PlaidIndex::new(0, dims as u32, options.nbits, k, options.colbertsar)?;
                index.train(k, &sample, sampled, 4)?;
                index
            }
        };
        // The sample was the largest transient of pass 1; training is done.
        drop(sample);
        let batch_bytes = {
            #[cfg(test)]
            {
                let over =
                    PLAID_BUILD_BATCH_BYTES_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
                if over == 0 {
                    PLAID_BUILD_BATCH_BYTES
                } else {
                    over
                }
            }
            #[cfg(not(test))]
            {
                PLAID_BUILD_BATCH_BYTES
            }
        };
        let batch_limit = (batch_bytes / (dims * 4)).max(1);
        let mut flat: Vec<f32> = Vec::with_capacity(batch_limit * dims);
        let mut lens: Vec<u32> = Vec::new();
        let mut batch_tokens = 0usize;
        let mut docs = 0u32;
        // `PlaidIndexInMem::Update`'s outlier buffer: a document that sits
        // farther from the codec than the codec's own scale is buffered, and the
        // centroid set is expanded only when `PLAID_OUTLIER_BUFFER` of them have
        // accumulated. Expanding re-encodes nothing - the new ids are appended -
        // where retraining the codec would invalidate every chunk already
        // written.
        let mut outliers: Vec<f32> = match (dir, reuse) {
            (Some(dir), Some(_)) => Self::load_plaid_outliers(dir, dims),
            _ => Vec::new(),
        };
        let threshold_sq = reuse.map_or(0.0, |codec| {
            crate::blocks::index_chunk::plaid_outlier_threshold_sq(codec, dims)
        });
        // One sample per build, not per batch: the probe is brute force over the
        // codec (a nearest-centroid scan), and the buffer only needs a hundred
        // documents to be representative. A per-batch probe would cost more than
        // the encoding it guards.
        let mut probed = false;
        // The row id each document came from, in document order: a chunk file
        // carries vectors and nothing else, so this list is the only exact
        // statement of which rows its documents are. `write_plaid_index` saves
        // it beside the chunk (`rows_{id}.bin`) and a reload uses it instead of
        // re-deriving the rows from a document count.
        let mut rows: Vec<u64> = Vec::new();
        // One batch at a time, so the insert can be handed to the blocking pool
        // between batches. The callback's job is only to fill the buffers and
        // answer `Pause` when one is full: the insert itself is a ~149 ms CPU
        // job (measured, 1024-dim, 8192 tokens) and must not run on a worker -
        // the pool is sized to the cores, so a parked worker parks a task.
        match tail {
            // The tail already holds every document this chunk will carry, so
            // there is nothing to walk: fill the same batches out of it.
            Some(tail_docs) => {
                for (seq, tokens) in tail_docs {
                    if tokens.is_empty() {
                        continue;
                    }
                    if batch_tokens > 0 && batch_tokens + tokens.len() > batch_limit {
                        if !probed && reuse.is_some() {
                            probed = true;
                            Self::absorb_plaid_outliers(
                                &mut index,
                                &mut outliers,
                                &flat,
                                dims,
                                threshold_sq,
                            );
                        }
                        let (batch_flat, batch_lens) =
                            (std::mem::take(&mut flat), std::mem::take(&mut lens));
                        match self.insert_plaid_batch(index, batch_flat, batch_lens).await {
                            Ok((back, count)) => {
                                index = back;
                                docs += count;
                            }
                            Err(error) => return Err(error),
                        }
                        batch_tokens = 0;
                    }
                    rows.push(*seq);
                    for token in tokens {
                        flat.extend_from_slice(token);
                    }
                    lens.push(tokens.len() as u32);
                    batch_tokens += tokens.len();
                }
            }
            None => {
                let mut resume: Option<WalkCursor> = None;
                loop {
                    let ended = self
                        .for_each_tensor_doc(table, col, dims, skip, resume, &mut |seq, doc| {
                            if doc.is_empty() {
                                return DocStep::Continue;
                            }
                            // The fullness test comes before the bookkeeping, so a
                            // document that does not fit leaves no trace: the walk
                            // resumes at it and delivers it into the next batch. Doing
                            // the push first duplicated it on every resume.
                            if batch_tokens > 0 && batch_tokens + doc.len() > batch_limit {
                                return DocStep::Pause;
                            }
                            rows.push(seq);
                            for token in doc {
                                flat.extend_from_slice(token);
                            }
                            lens.push(doc.len() as u32);
                            batch_tokens += doc.len();
                            DocStep::Continue
                        })
                        .await?;
                    // Insert what the walk accumulated, whether it paused or finished.
                    if !lens.is_empty() {
                        if !probed && reuse.is_some() {
                            probed = true;
                            Self::absorb_plaid_outliers(
                                &mut index,
                                &mut outliers,
                                &flat,
                                dims,
                                threshold_sq,
                            );
                        }
                        let (batch_flat, batch_lens) =
                            (std::mem::take(&mut flat), std::mem::take(&mut lens));
                        match self.insert_plaid_batch(index, batch_flat, batch_lens).await {
                            Ok((back, count)) => {
                                index = back;
                                docs += count;
                            }
                            Err(error) => return Err(error),
                        }
                        batch_tokens = 0;
                    }
                    match ended {
                        WalkEnd::Paused(cursor) => {
                            resume = Some(cursor);
                        }
                        WalkEnd::Finished => break,
                    }
                }
            }
        }
        if !lens.is_empty() {
            if !probed && reuse.is_some() {
                Self::absorb_plaid_outliers(&mut index, &mut outliers, &flat, dims, threshold_sq);
            }
            index.add_multiple_docs_embeddings(&flat, &lens)?;
            docs += lens.len() as u32;
        }
        if docs == 0 {
            return Ok(None);
        }
        // Whatever did not fill the buffer waits for the next dump.
        if let Some(dir) = dir {
            let dir = dir.to_owned();
            crate::scheduler::scheduler()
                .spawn_blocking(move || Self::save_plaid_outliers(&dir, &outliers))
                .await?;
        }
        Ok(Some((
            docs,
            index.total_embedding_num() as usize,
            index,
            rows,
        )))
    }

    /// Where a chunk's document-to-row list lives, beside the chunk file.
    fn plaid_chunk_rows_path(dir: &std::path::Path, chunk_id: u64) -> std::path::PathBuf {
        dir.join(format!("rows_{chunk_id}.bin"))
    }

    /// Saves the row ids of a chunk's documents (`u64` little endian, document
    /// order).
    ///
    /// The chunk format is the reference's and carries vectors only, while a
    /// reader has to name the rows those vectors came from. The record's
    /// `base_row_id`/`row_count` state it as a *document* offset, which is only
    /// true while no row is deleted: a delete after the dump shifts every later
    /// document, and the mirror could then never be loaded again - each cold
    /// start retrained the whole index (measured: minutes on rgrep's 62 k rows,
    /// every launch). This list is unaffected by later writes.
    fn write_plaid_chunk_rows(dir: &std::path::Path, chunk_id: u64, rows: &[u64]) -> Result<()> {
        let path = Self::plaid_chunk_rows_path(dir, chunk_id);
        let mut bytes = Vec::with_capacity(rows.len() * 8);
        for row in rows {
            bytes.extend_from_slice(&row.to_le_bytes());
        }
        storage::definition::format::write_synced(&path, &bytes)
            .map_err(|e| Error::Io { path, source: e })
    }

    /// [`Self::write_plaid_chunk_rows`] read back; `None` for a chunk written
    /// before the list existed or one whose file is short.
    fn read_plaid_chunk_rows(dir: &std::path::Path, chunk_id: u64) -> Option<Vec<u64>> {
        let bytes =
            storage::chunk_store::read_file(Self::plaid_chunk_rows_path(dir, chunk_id)).ok()?;
        if bytes.is_empty() || bytes.len() % 8 != 0 {
            return None;
        }
        let (words, _) = bytes.as_chunks::<8>();
        Some(
            words
                .iter()
                .map(|b| u64::from_le_bytes(*b))
                .collect::<Vec<u64>>(),
        )
    }

    /// The outlier buffer of a mirror, as raw embeddings (`dims` floats each).
    fn load_plaid_outliers(dir: &std::path::Path, dims: usize) -> Vec<f32> {
        let Ok(bytes) = storage::chunk_store::read_file(dir.join("plaid_outliers.bin")) else {
            return Vec::new();
        };
        if dims == 0 || bytes.len() % (dims * 4) != 0 {
            return Vec::new();
        }
        let (words, _) = bytes.as_chunks::<4>();
        words.iter().map(|b| f32::from_le_bytes(*b)).collect()
    }

    fn save_plaid_outliers(dir: &std::path::Path, data: &[f32]) -> Result<()> {
        let path = dir.join("plaid_outliers.bin");
        if data.is_empty() {
            // Nothing buffered: the file would only be read back as an empty
            // buffer.
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(data.len() * 4);
        for value in data {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        storage::definition::format::write_synced(&path, &bytes)
            .map_err(|e| Error::Io { path, source: e })
    }

    /// Buffers the outliers of `embeddings` and, once the buffer holds
    /// `PLAID_OUTLIER_BUFFER` of them, appends new centroids for them.
    fn absorb_plaid_outliers(
        index: &mut PlaidIndex,
        buffer: &mut Vec<f32>,
        embeddings: &[f32],
        dims: usize,
        threshold_sq: f32,
    ) {
        if dims == 0 || index.n_centroids() == 0 || threshold_sq <= 0.0 {
            return;
        }
        let tokens = embeddings.len() / dims;
        // At most 128 tokens, evenly spaced: the distance scan is O(tokens x
        // centroids x dims), and a hundred buffered documents is all the
        // expansion needs to be representative.
        let stride = (tokens / 128).max(1);
        let mut sampled = Vec::with_capacity(dims * 128);
        for at in (0..tokens).step_by(stride).take(128) {
            sampled.extend_from_slice(&embeddings[at * dims..(at + 1) * dims]);
        }
        for at in index.find_outliers(&sampled, threshold_sq) {
            let start = at as usize * dims;
            buffer.extend_from_slice(&sampled[start..start + dims]);
        }
        if buffer.len() / dims < crate::blocks::index_chunk::PLAID_OUTLIER_BUFFER {
            return;
        }
        // `PlaidIndex::ExpandCentroids`: k-means over the buffered outliers
        // (`k_update` aligned to 8, at most a quarter of the buffer), appended to
        // the codec. Everything already encoded stays valid because existing
        // centroid ids do not move.
        if index
            .expand_centroids(buffer, crate::blocks::index_chunk::PLAID_OUTLIER_THRESHOLD)
            .is_ok()
        {
            buffer.clear();
        }
    }

    /// Writes `index` into `path` as a PLAID chunk, streaming the image.
    ///
    /// `write_to` appends the index's own buffers, so the chunk never exists as
    /// a second full-size `Vec` beside the index; the durability rule is
    /// `write_synced`'s (temp file, `fsync`, rename, directory `fsync`).
    fn write_plaid_chunk_file(path: &std::path::Path, index: &PlaidIndex) -> Result<u64> {
        storage::definition::format::write_synced_stream(path, &mut |out| index.write_to(out))
            .map_err(|e| Error::Io {
                path: path.to_path_buf(),
                source: e,
            })
    }

    /// Where a table's PLAID mirror lives and what it indexes.
    pub(crate) fn plaid_mirror(&self, table: &str, index_name: &str) -> Result<PlaidMirror> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let index_id = self.index_position(&table, index_name)?;
        let column = self
            .storage
            .catalog
            .index_by_name(&table, index_name)?
            .map(|im| im.column)
            .ok_or_else(|| Error::NotFound(format!("index '{index_name}'")))?;
        let ci = meta
            .columns
            .iter()
            .position(|c| c == &column)
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        let type_text = meta
            .types
            .get(ci)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        let (_, dims, elem) = tensor_shape(&type_text)
            .ok_or_else(|| Error::Invalid(format!("not a tensor column: '{type_text}'")))?;
        let db_id = self.database_id_of(&table);
        Ok(PlaidMirror {
            dir: self
                .blocks_root()
                .join(format!("db_{db_id}/tbl_{}/idx_{index_id}/seg_0", meta.id)),
            column,
            dims: dims as u32,
            elem,
        })
    }

    /// Every `chunk_{id}.idx` of `table`'s PLAID mirror, decoded in chunk order.
    pub(crate) fn read_plaid_chunks(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Vec<PlaidChunkFile>> {
        self.read_plaid_chunks_selected(table, index_name, None)
    }

    /// The rows each chunk of the mirror names, when **every** live chunk
    /// carries the list [`Self::write_plaid_chunk_rows`] saved.
    ///
    /// A loader wants exactly this and nothing else: the chunk files hold
    /// vectors, and the record's document offsets only describe the table as it
    /// was at dump time. `None` means at least one chunk predates the list, and
    /// the caller falls back to reconstructing the rows.
    pub(crate) fn plaid_chunk_rows(
        &self,
        table: &str,
        index_name: &str,
    ) -> Option<std::collections::HashMap<u64, Vec<u64>>> {
        let mirror = self.plaid_mirror(table, index_name).ok()?;
        let bases: std::collections::HashMap<u64, u64> = self
            .plaid_chunk_records(table, index_name)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, base, _)| (id, base))
            .collect();
        // Document order, the same order `read_plaid_chunks` returns.
        let mut live: Vec<(u64, u64, u32)> = Vec::new();
        for (id, path) in self.live_chunk_files(table, index_name, 0, &mirror.dir) {
            if !path.exists() {
                continue;
            }
            let docs = crate::blocks::index_chunk::plaid_chunk_doc_num(&path)?;
            if docs == 0 {
                continue;
            }
            live.push((id, bases.get(&id).copied().unwrap_or(0), docs));
        }
        if live.is_empty() {
            return None;
        }
        live.sort_by_key(|(id, base, _)| (*base, *id));
        let mut listed: Vec<(u64, u64, u32, Vec<u64>)> = Vec::new();
        let mut unlisted: Vec<(u64, u64, u32)> = Vec::new();
        for (id, base, docs) in live {
            match Self::read_plaid_chunk_rows(&mirror.dir, id) {
                Some(rows) if rows.len() == docs as usize => listed.push((id, base, docs, rows)),
                _ => unlisted.push((id, base, docs)),
            }
        }
        if listed.is_empty() {
            return None;
        }
        // A rewrite (or a fold whose deprecation did not land) leaves chunks
        // without a list beside the ones that have it. Such a chunk is only
        // skippable when it cannot hold a row the listed chunks do not: either
        // the listed span covers it, or it starts past that span - its documents
        // are all deletions by then, which is exactly what a whole rewrite of a
        // table with tombstones produces.
        let span_min = listed.iter().map(|(_, base, _, _)| *base).min()?;
        let span_max = listed
            .iter()
            .map(|(_, base, docs, _)| base + u64::from(*docs))
            .max()?;
        // A list that starts at document 0 is a whole rewrite: it holds every
        // live row of the column, so a chunk without a list beside it can only
        // name rows that are gone (the rewrite dropped them) - the loader's
        // tail pass covers anything this misses.
        let full_end = listed
            .iter()
            .filter(|(_, base, _, _)| *base == 0)
            .max_by_key(|(id, ..)| *id)
            .map(|(_, _, docs, _)| u64::from(*docs));
        for (_, base, docs) in &unlisted {
            if full_end.is_some() {
                continue;
            }
            let end = base + u64::from(*docs);
            if *base >= span_max || (*base >= span_min && end <= span_max) {
                continue;
            }
            return None;
        }
        // Of the listed chunks, one whose span another chunk covers is not live
        // (the newer copy of the same documents).
        let spans: Vec<(u64, u64)> = listed
            .iter()
            .map(|(_, base, docs, _)| (*base, u64::from(*docs)))
            .collect();
        let mut out = std::collections::HashMap::new();
        for (at, (id, _, _, rows)) in listed.into_iter().enumerate() {
            let covered = spans.iter().enumerate().any(|(other, (base_o, docs_o))| {
                other > at && *base_o <= spans[at].0 && base_o + docs_o >= spans[at].0 + spans[at].1
            });
            if covered {
                continue;
            }
            out.insert(id, rows);
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// [`Self::read_plaid_chunks`] decoded for `only` (every chunk when `None`):
    /// a fold of two chunks must not decode the rest of a large mirror.
    pub(crate) fn read_plaid_chunks_selected(
        &self,
        table: &str,
        index_name: &str,
        only: Option<&[u64]>,
    ) -> Result<Vec<PlaidChunkFile>> {
        let mirror = self.plaid_mirror(table, index_name)?;
        let nbits = self
            .plaid_options(&self.qualified_table(table), index_name)
            .nbits;
        let mut chunks = Vec::new();
        for (id, path) in self.live_chunk_files(table, index_name, 0, &mirror.dir) {
            if only.is_some_and(|ids| !ids.contains(&id)) {
                continue;
            }
            // A record whose bytes are gone must not make the whole mirror
            // unreadable: `Cleanup` can run between the record and the file, and
            // a directory written by an earlier build can carry a record for a
            // chunk it no longer has. Skipping it costs the rows it covered -
            // which the reader detects as a count mismatch and rebuilds - where
            // failing here sent every query back to the rebuild path with no
            // hint of why.
            if !path.exists() {
                continue;
            }
            // A chunk with no documents adds nothing and would only make the
            // merged count look complete; the header carries the number, so the
            // decision costs 24 bytes.
            if crate::blocks::index_chunk::plaid_chunk_doc_num(&path) == Some(0) {
                continue;
            }
            // Map the chunk and keep its packed residual codes file-backed (the
            // reference's buffer-manager chunk): reading them into a `Vec` doubled
            // the resident size of a large index. A zero-length or unopenable file
            // falls back to a plain read.
            let bad = |e: &dyn std::fmt::Display| {
                Error::Invalid(format!("bad PLAID chunk '{}': {e}", path.display()))
            };
            let index = match storage::buffer::mapped::MappedFile::open(&path) {
                Ok(mapped) if !mapped.is_empty() => {
                    let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> =
                        std::sync::Arc::new(mapped);
                    PlaidIndex::from_shared(backing, mirror.dims, nbits).map_err(|e| bad(&e))?
                }
                _ => {
                    let bytes = storage::chunk_store::read_file(&path).map_err(|e| Error::Io {
                        path: path.clone(),
                        source: e,
                    })?;
                    PlaidIndex::from_bytes(0, mirror.dims, nbits, &bytes)
                        .map_err(|e| bad(&e))?
                        .0
                }
            };
            chunks.push(PlaidChunkFile {
                id,
                base_row_id: 0,
                index,
            });
        }
        // **Row order, not chunk-id order.** A merge of a subset (the small-chunk
        // fold) writes a chunk with a *newer* id that covers an *earlier* row
        // range, and the reader addresses documents by their position in the
        // concatenation - so ordering by id would shift every document after the
        // fold and match row ids to the wrong vectors.
        let bases: std::collections::HashMap<u64, u64> = self
            .plaid_chunk_records(table, index_name)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, base, _)| (id, base))
            .collect();
        for chunk in chunks.iter_mut() {
            chunk.base_row_id = bases.get(&chunk.id).copied().unwrap_or(0);
        }
        chunks.sort_by_key(|chunk| (chunk.base_row_id, chunk.id));
        Ok(chunks)
    }

    /// `(chunk_id, base_row_id, row_count)` of every chunk record the catalog
    /// holds for `table`'s PLAID mirror.
    ///
    /// Read for the row offset a chunk starts at, which the file itself does not
    /// carry: a chunk is addressed by the rows it covers, and only the record
    /// says which ones those are.
    pub(crate) fn plaid_chunk_records(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Vec<(u64, u64, u64)>> {
        let table = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table)? else {
            return Ok(Vec::new());
        };
        let Ok(index_id) = self.index_position(&table, index_name) else {
            return Ok(Vec::new());
        };
        let levels = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &self.database_id_of(&table).to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
        )
        .unwrap_or_default();
        let mut out = Vec::new();
        for (_, entries) in levels {
            for (id, info) in entries {
                out.push((id, info.base_row_id, info.row_count));
            }
        }
        out.sort_by_key(|(id, _, _)| *id);
        Ok(out)
    }

    /// Reads every chunk of `table`'s PLAID mirror individually.
    pub fn read_plaid_index_chunks(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Vec<PlaidIndex>> {
        Ok(self
            .read_plaid_chunks(table, index_name)?
            .into_iter()
            .map(|chunk| chunk.index)
            .collect())
    }

    /// `PlaidIndex::InitializeMerge` → `MergeOneChunk` with a cumulative
    /// `doc_offset` → `FinalizeMerge` → `CopyCentroidsFrom`, driven the way
    /// `NewTxn::OptimizePlaidIndex` (`new_txn_index_impl.cpp:2348-2424`) drives
    /// it.
    pub(crate) fn merge_plaid_chunk_indexes(chunks: &[&PlaidIndex]) -> Result<PlaidIndex> {
        if chunks.is_empty() {
            return Err(Error::Invalid("no PLAID chunk to merge".into()));
        }
        // The codec is **append-only**: `PlaidIndex::expand_centroids` appends
        // centroids and never rewrites the ones already trained, so every chunk's
        // centroid table is a prefix of the widest one. Merging into anything
        // narrower would drop the IVF entries of the rows that use the newer
        // centroids - `merge_one_chunk` skips `cid >= n_centroids`, which reads
        // as a document that vanished from the index.
        let codec = chunks
            .iter()
            .max_by_key(|chunk| chunk.n_centroids())
            .copied()
            .ok_or_else(|| Error::Invalid("no PLAID chunk to merge".into()))?;
        for chunk in chunks {
            let shared = chunk.n_centroids().min(codec.n_centroids()) as usize;
            let span = shared * chunk.embedding_dimension() as usize;
            if chunk.centroids_data().get(..span) != codec.centroids_data().get(..span) {
                return Err(Error::Invalid(
                    "PLAID chunks were trained on different centroid sets; the mirror has to be rebuilt"
                        .into(),
                ));
            }
        }
        let mut merged = PlaidIndex::new(
            0,
            codec.embedding_dimension(),
            codec.nbits,
            codec.n_centroids(),
            codec.is_colbertsar_mode(),
        )?;
        merged.initialize_merge(codec.n_centroids());
        let mut doc_offset = 0u32;
        for chunk in chunks {
            if chunk.doc_num() == 0 {
                continue;
            }
            merged.merge_one_chunk(chunk, doc_offset)?;
            doc_offset += chunk.doc_num();
        }
        merged.finalize_merge();
        // `preserve_ivf_lists = true`: `MergeOneChunk` already rebuilt them for
        // the merged document ids.
        merged.copy_centroids_from(
            codec.centroids_data(),
            codec.centroid_norms_neg_half(),
            codec.n_centroids(),
            codec.quantizer(),
            true,
        )?;
        Ok(merged)
    }

    /// The chunks an optimize pass would fold, and the ones it must leave alone
    /// because a previous merge already folded them.
    ///
    /// Cheap by construction: the header of each live chunk and the last merge's
    /// manifest, no chunk decoded. That is what the periodic trigger is allowed
    /// to run - the pass that rewrites the mirror only starts when this returns
    /// a non-empty plan.
    pub(crate) fn plaid_fold_candidates(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<PlaidFoldCandidates> {
        let mirror = self.plaid_mirror(table, index_name)?;
        let mut live: Vec<(u64, u32)> = Vec::new();
        for (id, path) in self.live_chunk_files(table, index_name, 0, &mirror.dir) {
            let Some(docs) = crate::blocks::index_chunk::plaid_chunk_doc_num(&path) else {
                continue;
            };
            if docs == 0 {
                continue;
            }
            live.push((id, docs));
        }
        let mut folded: Vec<u64> = Vec::new();
        if let Some(manifest) = PlaidMergeManifest::read(&mirror.dir) {
            // A merge whose deprecation failed leaves its sources listed beside
            // the chunk that already holds them. Counting them again would
            // duplicate rows, so a source the manifest covers with the same
            // bytes is not a candidate - it is already inside `merged`.
            let stamps: Vec<(u64, u64)> = manifest
                .sources
                .iter()
                .map(|id| file_stamp(&mirror.dir.join(format!("chunk_{id}.idx"))))
                .collect();
            let merged_exists = mirror
                .dir
                .join(format!("chunk_{}.idx", manifest.merged))
                .exists();
            if merged_exists && manifest.covers(&manifest.sources, &stamps) {
                folded = manifest.sources.clone();
                live.retain(|(id, _)| !folded.contains(id));
            }
        }
        let doc_nums: Vec<u32> = live.iter().map(|(_, docs)| *docs).collect();
        let plan = crate::blocks::index_chunk::plaid_fold_plan(
            &doc_nums,
            self.max_open_chunks_per_index(),
        )
        .map(|positions| {
            positions
                .into_iter()
                .filter_map(|at| live.get(at).map(|(id, _)| *id))
                .collect::<Vec<u64>>()
        })
        .unwrap_or_default();
        Ok(PlaidFoldCandidates { plan, folded })
    }

    /// The optimize merge (`NewTxn::OptimizePlaidIndex`): folds the chunks the
    /// fold plan names into one and appends it as the newest `chunk_{n}.idx`.
    /// The chunks it folded in are dropped (the reference deprecates them in the
    /// chunk meta; the mirror has no meta, so the files themselves are the
    /// record) — [`Self::cleanup_index_chunks`] keeps the same rule as a safety
    /// net for a removal that failed.
    ///
    /// `only` restricts the fold to those chunk ids (the small-chunk rule); with
    /// `None` the plan from [`Self::plaid_fold_candidates`] decides. Returns the
    /// chunk it folded into, or `None` when there was nothing to merge - the
    /// entry an optimize transaction records.
    pub(crate) fn merge_plaid_index(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Option<ChunkRewrite>> {
        let candidates = self.plaid_fold_candidates(table, index_name)?;
        if candidates.folded.is_empty() && candidates.plan.is_empty() {
            return Ok(None);
        }
        let selected = candidates.plan.clone();
        if selected.is_empty() {
            return Ok(None);
        }
        self.merge_plaid_index_selected(table, index_name, &selected)
    }

    /// [`Self::merge_plaid_index`] for an explicit subset of chunks.
    /// `OptimizeIndex` for BMP chunks: folds every segment's live chunks into
    /// one new chunk and returns the rewrites the optimize transaction
    /// records/deprecates. The merged image carries the union of the decoded
    /// sparse documents, sorted by row offset.
    /// Reloads one segment's in-memory BMP sealed readers after optimize
    /// merged its chunks, releasing the superseded mapped readers.
    fn refresh_sparse_chunks_after_optimize(&self, table: &str, index_name: &str, segment: u32) {
        let table_name = self.qualified_table(table);
        let Ok(Some(im)) = self.storage.catalog.index_by_name(&table_name, index_name) else {
            return;
        };
        if !im.index_type.eq_ignore_ascii_case("BMP") {
            return;
        }
        let Ok(index_id) = self.index_position(&table_name, index_name) else {
            return;
        };
        let key = self.table_key(&table_name);
        let Some(shared) = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.sparse.get(&(index_id as u64)))
            .cloned()
        else {
            return;
        };
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table_name) else {
            return;
        };
        let db_id = self.database_id_of(&table_name);
        let records = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
        )
        .unwrap_or_default();
        let Some((_, chunks)) = records.into_iter().find(|(seg, _)| *seg == segment) else {
            return;
        };
        if chunks.is_empty() {
            return;
        }
        let dir = self.blocks_root().join(format!(
            "db_{db_id}/tbl_{}/idx_{index_id}/seg_{segment}",
            meta.id
        ));
        let width = {
            let guard = shared.read().unwrap_or_else(|p| p.into_inner());
            guard.width
        };
        let mut fresh = Vec::with_capacity(chunks.len());
        let mut fresh_bounds = Vec::with_capacity(chunks.len());
        for (chunk_id, _) in &chunks {
            let path = dir.join(format!("chunk_{chunk_id}.idx"));
            let Ok(reader) = storage::bmp::BmpReader::open(&path, width) else {
                // Keep the complete previous reader set; a partial replacement
                // must not silently drop a still-live source chunk.
                return;
            };
            if let Some(bounds) = reader.doc_id_bounds() {
                fresh_bounds.push(bounds);
            }
            fresh.push(reader);
        }
        let segment_key = u64::from(segment);
        let mut guard = shared.write().unwrap_or_else(|p| p.into_inner());
        guard.sealed.retain(|(seg, existing)| {
            if *seg != segment_key {
                return true;
            }
            // Flat readers are pending/unpublished snapshots; keep them
            // searchable until their own publication retries.
            if !existing.is_mapped() {
                return true;
            }
            // Drop a mapped reader only when the fresh committed snapshot
            // covers its whole document range. An in-memory reader for an
            // image that is not in the catalog (after a failed publication
            // handoff) must stay searchable; keeping it also preserves the
            // meaning of the completeness marker.
            existing.doc_id_bounds().is_none_or(|(first, last)| {
                !fresh_bounds
                    .iter()
                    .any(|(lo, hi)| *lo <= first && last <= *hi)
            })
        });
        guard.sealed.extend(
            fresh
                .into_iter()
                .map(|reader| (segment_key, Arc::new(reader))),
        );
    }

    pub(crate) fn merge_bmp_index(
        &self,
        table: &str,
        index_name: &str,
    ) -> Result<Vec<ChunkRewrite>> {
        let table_name = self.qualified_table(table);
        let Some(meta) = self.storage.catalog.get_table_by_name(&table_name)? else {
            return Ok(Vec::new());
        };
        let Some(index_meta) = self
            .storage
            .catalog
            .index_by_name(&table_name, index_name)?
        else {
            return Ok(Vec::new());
        };
        let index_id = self.index_position(&table_name, index_name)?;
        let db_id = self.database_id_of(&table_name);
        let records = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
        )
        .unwrap_or_default();
        let declared = self
            .table_schema(&table_name)
            .ok()
            .and_then(|schema| {
                let ci = schema.iter().position(|c| c == &index_meta.column)?;
                self.column_types(&table_name).ok()?.get(ci).cloned()
            })
            .unwrap_or_default();
        let width = crate::sparse_idx_width(&declared);
        let block_size = crate::index_block_size(&index_meta);
        let root = self
            .blocks_root()
            .join(format!("db_{db_id}/tbl_{}/idx_{index_id}", meta.id));
        let set = self.index_segment_set(&table_name);
        let mut rewrites = Vec::new();
        for (segment, chunks) in records {
            if chunks.len() < 2 {
                continue;
            }
            let seg_dir = root.join(format!("seg_{segment}"));
            // Measure every source through the chunk store when a record has
            // no size; if any size cannot be established skip the merge.
            let mut chunk_bytes = 0usize;
            let mut size_ok = true;
            for (chunk_id, info) in &chunks {
                let size = if info.index_size > 0 {
                    info.index_size as usize
                } else {
                    let path = seg_dir.join(format!("chunk_{chunk_id}.idx"));
                    match storage::chunk_store::chunk_store().open(&path) {
                        Ok(map) => map.len(),
                        Err(_) => {
                            size_ok = false;
                            break;
                        }
                    }
                };
                chunk_bytes = chunk_bytes.saturating_add(size);
            }
            if !size_ok || chunk_bytes == 0 {
                continue;
            }
            // The merge decodes every chunk's sparse documents and then builds
            // the new image; a very large segment can transiently need several
            // times the chunk bytes. Refuse to start when that peak would push
            // the process past the configured/cgroup ceiling instead of
            // OOM-killing a production process; the next optimize retries.
            let configured = self
                .context
                .memory_limit
                .load(std::sync::atomic::Ordering::Relaxed);
            let cgroup = crate::memory::cgroup_memory_limit_bytes().unwrap_or(0);
            let limit = match (configured, cgroup) {
                (0, 0) => 0,
                (0, c) => c,
                (s, 0) => s,
                (s, c) => s.min(c),
            };
            if limit > 0 {
                let needed = chunk_bytes.saturating_mul(6).saturating_add(8 << 20);
                let rss = crate::engine::state::process_rss_bytes();
                if rss.saturating_add(needed as u64) > limit.saturating_mul(85) / 100 {
                    common::log_warn!(
                        "BMP optimize: skipping merge of {table}.{index_name} segment {segment}: estimated peak {} MiB would exceed memory ceiling (rss {} MiB, limit {} MiB)",
                        needed / (1 << 20),
                        rss / (1 << 20),
                        limit / (1 << 20)
                    );
                    continue;
                }
            }
            let dead = self.deleted_set(&table_name);
            let seg_shift = u64::from(segment) << 32;
            let mut bytes: Option<Vec<u8>> = None;
            let mut base_row_id = 0u64;
            let mut row_count = 0u32;
            let mut source_failed = false;
            let mut verified_ids: Vec<u32> = Vec::new();
            // Fast path: no tombstones and chunks' actual document-id bounds
            // are disjoint and increasing. Stream rows from each mapped chunk
            // directly into a lossless encoder without retaining the segment.
            if chunks.len() >= 2 {
                let mut sorted: Vec<(u64, &catalog::layout::ChunkInfo)> =
                    chunks.iter().map(|(id, info)| (*id, info)).collect();
                sorted.sort_by_key(|(id, info)| (info.base_row_id, *id));
                let mut readers = Vec::with_capacity(sorted.len());
                verified_ids.reserve(sorted.len());
                for (chunk_id, _) in &sorted {
                    let path = seg_dir.join(format!("chunk_{chunk_id}.idx"));
                    match storage::bmp::BmpReader::open(&path, width) {
                        Ok(reader) => {
                            readers.push(reader);
                            verified_ids.push(*chunk_id as u32);
                        }
                        Err(_) => {
                            source_failed = true;
                            break;
                        }
                    }
                }
                if !source_failed && readers.len() == chunks.len() {
                    let mut bounds = Vec::with_capacity(readers.len());
                    for reader in &readers {
                        match reader.doc_id_bounds() {
                            Some(bound) => bounds.push(bound),
                            None => {
                                source_failed = true;
                                break;
                            }
                        }
                    }
                    let disjoint = !source_failed && bounds.windows(2).all(|w| w[0].1 < w[1].0);
                    if disjoint {
                        let term_num = readers
                            .iter()
                            .map(storage::bmp::BmpReader::term_space)
                            .max()
                            .unwrap_or(1)
                            .max(1);
                        let mut encoder =
                            storage::bmp::BmpStreamEncoder::new_lossless(block_size, term_num);
                        let mut first_row = None;
                        let mut count = 0u32;
                        let mut visited_total = 0u64;
                        let mut expected_total = 0u64;
                        for reader in &readers {
                            let before = visited_total;
                            expected_total =
                                expected_total.saturating_add(reader.doc_count() as u64);
                            reader.for_each_sparse_doc(|row, entries| {
                                visited_total = visited_total.saturating_add(1);
                                if dead.contains(seg_shift | (row & 0xffff_ffff)) {
                                    return;
                                }
                                if first_row.is_none() {
                                    first_row = Some(row);
                                }
                                encoder.push_doc(row, entries);
                                count = count.saturating_add(1);
                            });
                            if (visited_total - before) != reader.doc_count() as u64 {
                                source_failed = true;
                                break;
                            }
                        }
                        if !source_failed
                            && count > 0
                            && visited_total == expected_total
                            && verified_ids.len() == chunks.len()
                        {
                            bytes = Some(encoder.finish());
                            base_row_id = seg_shift | (first_row.unwrap_or(0) & 0xffff_ffff);
                            row_count = count;
                        } else if !source_failed {
                            source_failed = true;
                        }
                    }
                }
            }
            if source_failed {
                continue;
            }
            if bytes.is_none() {
                let mut docs: Vec<storage::bmp::SparseDoc> = Vec::new();
                let mut readable = 0usize;
                verified_ids.clear();
                for (chunk_id, _) in &chunks {
                    let path = seg_dir.join(format!("chunk_{chunk_id}.idx"));
                    let Ok(reader) = storage::bmp::BmpReader::open(&path, width) else {
                        source_failed = true;
                        break;
                    };
                    let decoded = reader.decode_sparse_docs();
                    if decoded.len() != reader.doc_count() {
                        source_failed = true;
                        break;
                    }
                    readable += 1;
                    verified_ids.push(*chunk_id as u32);
                    docs.extend(decoded);
                }
                if source_failed || readable != chunks.len() || verified_ids.len() != chunks.len() {
                    continue;
                }
                docs.sort_by_key(|(row_id, _)| *row_id);
                let mut deduped: Vec<storage::bmp::SparseDoc> = Vec::with_capacity(docs.len());
                for doc in docs {
                    match deduped.last_mut() {
                        Some(last) if last.0 == doc.0 => *last = doc,
                        _ => deduped.push(doc),
                    }
                }
                let docs: Vec<storage::bmp::SparseDoc> = deduped
                    .into_iter()
                    .filter(|(row_id, _)| !dead.contains(seg_shift | (*row_id & 0xffff_ffff)))
                    .collect();
                if docs.is_empty() {
                    continue;
                }
                let max_term = docs
                    .iter()
                    .flat_map(|(_, entries)| entries.iter().map(|(t, _)| *t + 1))
                    .max()
                    .unwrap_or(0)
                    .max(1) as usize;
                bytes = Some(storage::bmp::encode_bmp_lossless(
                    block_size, width, &docs, max_term,
                ));
                base_row_id = seg_shift | (docs[0].0 & 0xffff_ffff);
                row_count = docs.len() as u32;
            }
            let Some(bytes) = bytes else {
                continue;
            };
            let next_id = self.storage.catalog.take_next_chunk_id(
                &set.db_id,
                &set.table_id,
                index_id as u64,
                segment,
            )?;
            storage::format::create_dir_all_synced(&seg_dir).map_err(|e| Error::io(&seg_dir, e))?;
            let path = seg_dir.join(format!("chunk_{next_id}.idx"));
            storage::format::write_synced(&path, &bytes).map_err(|e| Error::io(&path, e))?;
            self.record_chunk(
                &set,
                crate::engine::RecordedChunk {
                    index_id: index_id as u64,
                    chunk_id: next_id,
                    segment,
                    base_row_id,
                    row_count: u64::from(row_count),
                    index_size: bytes.len() as u64,
                },
            )?;
            if verified_ids.len() != chunks.len() {
                continue;
            }
            let deprecate_ids = verified_ids;
            rewrites.push(ChunkRewrite {
                segment,
                chunk_id: next_id,
                base_row_id,
                row_count,
                deprecate_ids,
            });
        }
        Ok(rewrites)
    }

    pub(crate) fn merge_plaid_index_selected(
        &self,
        table: &str,
        index_name: &str,
        ids: &[u64],
    ) -> Result<Option<ChunkRewrite>> {
        if ids.len() < 2 {
            return Ok(None);
        }
        let mirror = self.plaid_mirror(table, index_name)?;
        let chunks = self.read_plaid_chunks_selected(table, index_name, Some(ids))?;
        if chunks.len() < 2 {
            return Ok(None);
        }
        let records: std::collections::HashMap<u64, (u64, u64)> = self
            .plaid_chunk_records(table, index_name)?
            .into_iter()
            .map(|(id, base, rows)| (id, (base, rows)))
            .collect();
        let base_row_id = chunks
            .iter()
            .filter_map(|chunk| records.get(&chunk.id).map(|(base, _)| *base))
            .min()
            .or_else(|| chunks.first().map(|chunk| chunk.base_row_id))
            .unwrap_or(0);
        let row_count: u64 = chunks
            .iter()
            .map(|chunk| {
                records
                    .get(&chunk.id)
                    .map(|(_, rows)| *rows)
                    .unwrap_or_else(|| u64::from(chunk.index.doc_num()))
            })
            .sum();
        // `GetAndSetNextChunkID`: merged chunks take the catalog's next id, so
        // they never land on a source's file or a retired id.
        let set = self.index_segment_set(table);
        let index_id = self.index_position(table, index_name)? as u64;
        let next =
            self.storage
                .catalog
                .take_next_chunk_id(&set.db_id, &set.table_id, index_id, 0)?;
        let deprecate_ids: Vec<u32> = chunks.iter().map(|c| c.id as u32).collect();
        let indexes: Vec<&PlaidIndex> = chunks.iter().map(|c| &c.index).collect();
        let merged = Self::merge_plaid_chunk_indexes(&indexes)?;
        let path = mirror.dir.join(format!("chunk_{next}.idx"));
        // Streamed, not `to_bytes`: the merged index is the largest single
        // allocation of an optimize pass, and serializing it into a `Vec` put a
        // second copy of the whole mirror beside it.
        let written = Self::write_plaid_chunk_file(&path, &merged)?;
        // The merged chunk's document order is the concatenation of its
        // sources', so its row list is theirs, joined. A source without a list
        // (written before the sidecar existed) leaves the merged chunk without
        // one, and a loader falls back to the record's document offsets.
        let mut merged_rows: Option<Vec<u64>> = Some(Vec::new());
        for chunk in &chunks {
            match Self::read_plaid_chunk_rows(&mirror.dir, chunk.id) {
                Some(rows) if rows.len() == chunk.index.doc_num() as usize => {
                    if let Some(acc) = merged_rows.as_mut() {
                        acc.extend_from_slice(&rows);
                    }
                }
                _ => merged_rows = None,
            }
        }
        if let Some(rows) = merged_rows {
            Self::write_plaid_chunk_rows(&mirror.dir, u64::from(next), &rows)?;
        }
        // What this merge folded, recorded **before** the transaction commits:
        // if the deprecation of the sources does not land, the next pass reads
        // this and treats them as already folded instead of counting their rows
        // twice.
        let manifest = PlaidMergeManifest {
            sources: chunks.iter().map(|chunk| chunk.id).collect(),
            stamps: chunks
                .iter()
                .map(|chunk| file_stamp(&mirror.dir.join(format!("chunk_{}.idx", chunk.id))))
                .collect(),
            merged: u64::from(next),
        };
        let _ = manifest.write(&mirror.dir);
        // The merged chunk is recorded here **and** rides in the transaction's
        // `WalCmdDumpIndexV2` (`optimize_index_commands`): the command is what
        // gives it its commit ts, and this write is what makes it visible to a
        // reader that lands before the commit. A rolled-back pass leaves it in
        // the list beside its sources, which the superseded ids below retire on
        // the next successful optimize.
        self.record_chunk(
            &set,
            crate::engine::RecordedChunk {
                index_id,
                chunk_id: next,
                segment: 0,
                base_row_id,
                row_count,
                index_size: written,
            },
        )?;
        Ok(Some(ChunkRewrite {
            segment: 0,
            chunk_id: next,
            base_row_id,
            row_count: merged.doc_num(),
            deprecate_ids,
        }))
    }

    /// The tail's documents when they are exactly the rows a dump is about to
    /// write; `None` when the build has to read the column instead.
    ///
    /// A dump serialises memory (R1 of `docs/checkpoint.md`); reading the rows
    /// back out of the column decodes every one of them twice. The two sets are
    /// compared rather than assumed: a restart fills gaps from the column and a
    /// delete drops a document, and in either case the walk is the correct
    /// answer - only an exact match may use the tail.
    pub(crate) fn plaid_tail_rows(
        &self,
        table: &str,
        index_id: u64,
        watermark: usize,
        col: usize,
    ) -> Option<Vec<(u64, Vec<Vec<f32>>)>> {
        let expected: std::collections::HashSet<u64> = self
            .tensor_row_ids(table, col)?
            .into_iter()
            .skip(watermark)
            .collect();
        if expected.is_empty() {
            return None;
        }
        let key = self.table_key(table);
        let tail: Vec<(u64, Vec<Vec<f32>>)> = {
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&key)?;
            let index = entry.mv.get(&index_id)?.clone();
            let guard = index.read().ok()?;
            guard
                .tail
                .iter()
                .filter(|(row, _)| expected.contains(row))
                .map(|(row, tokens)| (*row, tokens.clone()))
                .collect()
        };
        (tail.len() == expected.len()).then_some(tail)
    }

    fn derived_dump_gate(&self, table_id: u64, index_id: u64) -> Arc<tokio::sync::Mutex<()>> {
        self.storage
            .derived_dump_locks
            .lock()
            .unwrap()
            .entry((table_id, index_id))
            .or_default()
            .clone()
    }

    /// Writes `table`'s PLAID index as `idx_{id}/seg_0/chunk_{n}.idx`, appending
    /// one chunk per dump the way the reference's memory-index dump does: the
    /// rows past the ones already mirrored become the new chunk, sharing the
    /// first chunk's global centroids instead of retraining.
    pub async fn write_plaid_index(&self, table: &str, index_name: &str) -> Result<usize> {
        let table = self.qualified_table(table);
        // One dump of this index at a time, for the same reason HNSW takes it:
        // what this function writes is derived from what is already published.
        // It reads the chunk list, takes the highest `base_row_id + row_count`
        // as a document watermark, and writes the rows past it - none of which
        // is atomic. `flush_lock` cannot exclude the second dump because every
        // dump holds its read half, so two dumps that both see the same list
        // write the same rows into two chunks (measured: 260 rows became 320
        // documents across three chunks).
        let index_id = self.index_position(&table, index_name)? as u64;
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let publication = Arc::new(self.derived_dump_gate(meta.id, index_id).lock_owned().await);
        let mirror = self.plaid_mirror(table.as_str(), index_name)?;
        if mirror.elem != 6 {
            return Err(Error::Invalid(
                "PLAID only indexes TENSOR(FLOAT, dim) columns".into(),
            ));
        }
        let options = self.plaid_options(&table, index_name);
        let dir = mirror.dir.clone();
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                storage::format::create_dir_all_synced(&dir).map_err(|e| Error::io(dir, e))
            })
            .await?;
        let chunks = self.read_plaid_chunks(&table, index_name)?;
        if chunks.is_empty() {
            let col = self
                .table_schema(&table)?
                .iter()
                .position(|c| c == &mirror.column)
                .ok_or_else(|| Error::NotFound(format!("column '{}'", mirror.column)))?;
            let Some((docs_len, count, index, rows)) = self
                .build_plaid_chunk(
                    &table,
                    col,
                    mirror.dims as usize,
                    &options,
                    0,
                    None,
                    Some(&mirror.dir),
                    // A first chunk covers the whole column; the tail holds only
                    // what was written since the table was created, so there is
                    // nothing to serialise in its place.
                    None,
                )
                .await?
            else {
                return Err(Error::Invalid(format!(
                    "no tensors to index in '{table}.{}'",
                    mirror.column
                )));
            };
            // `GetAndSetNextChunkID`, never a literal `chunk_0`: the counter
            // only moves forward, so an id a merge or `Cleanup` retired never
            // comes back and two dumps never share a file.
            let set = self.index_segment_set(&table);
            let index_id = self.index_position(&table, index_name)? as u64;
            // **Atomic**: `take_next_chunk_id` bumps the counter under a lock
            // in the same batch it reads it. A read-then-write derivation handed
            // two dumps the same id, and the second overwrote the first's
            // `chunk_{id}.idx` **and** its `rows_{id}.bin`. The first dump's
            // rows then had no file and no record left; a reload could not name
            // them, and a self-query for one was answered short - the lane's
            // `ix_26` miss.
            let chunk_id =
                self.storage
                    .catalog
                    .take_next_chunk_id(&set.db_id, &set.table_id, index_id, 0)?;
            let dir = mirror.dir;
            let writing = Arc::clone(&publication);
            let written = crate::scheduler::scheduler()
                .spawn_blocking(move || {
                    let _writing = writing;
                    let path = dir.join(format!("chunk_{chunk_id}.idx"));
                    let written = Self::write_plaid_chunk_file(&path, &index)?;
                    Self::write_plaid_chunk_rows(&dir, u64::from(chunk_id), &rows)?;
                    // The reference reader opens this sidecar alongside the chunk.
                    let path = dir.join("plaid_centroids.bin");
                    storage::format::write_synced(&path, &index.save_plaid_centroids())
                        .map_err(|e| Error::io(path, e))?;
                    Ok::<_, Error>(written)
                })
                .await?;
            // `row_cnt_` is the **document** count (`ChunkIndexMetaInfo`), which
            // is what the chunk covers; `count` here is the token total.
            self.record_chunk(
                &set,
                crate::engine::RecordedChunk {
                    index_id,
                    chunk_id,
                    segment: 0,
                    base_row_id: 0,
                    row_count: docs_len as u64,
                    index_size: written,
                },
            )?;
            return Ok(count);
        }
        // The mirrored rows are the concatenation of the chunks, so a new dump
        // only carries the rows past that watermark.
        //
        // The watermark is read off the chunks' **records** (`base_row_id +
        // row_count`), not deduced from their document counts. Counts alone
        // cannot tell an incremental chain from an optimize merge -
        // `plaid_merged_tail` has to guess - and a wrong guess re-copies rows a
        // chunk already holds: three dumps of one 1645-row table left chunks of
        // 706 + 939 + 706 documents, so the mirror held 2351 documents for 1645
        // rows and no reader could ever call it complete, which sent every query
        // back to rebuilding from the rows.
        let sizes: Vec<(u32, u32)> = chunks
            .iter()
            .map(|c| (c.index.doc_num(), c.index.total_embedding_num()))
            .collect();
        let (counted, indexed) = plaid_coverage(&sizes);
        let mut watermark = 0u64;
        if let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) {
            let index_id = self.index_position(&table, index_name)? as u64;
            if let Ok(levels) = catalog::layout::read_index_chunks(
                self.storage.catalog.store().as_ref(),
                &self.database_id_of(&table).to_string(),
                &meta.id.to_string(),
                &index_id.to_string(),
            ) {
                for (_, entries) in levels {
                    for (_, info) in entries {
                        watermark = watermark.max(info.base_row_id + info.row_count);
                    }
                }
            }
        }
        if watermark == 0 {
            // Records written before the base was tracked carry `base_row_id: 0`
            // on every chunk, so the count-based figure is the only one left.
            watermark = u64::from(counted);
        }
        let watermark = watermark as usize;
        let col = self
            .table_schema(&table)?
            .iter()
            .position(|c| c == &mirror.column)
            .ok_or_else(|| Error::NotFound(format!("column '{}'", mirror.column)))?;
        // `PlaidIndex::ShareGlobalCentroids`: a later chunk reuses the trained
        // centroids and quantizer of the newest one. `watermark` is a document
        // offset, so the walk skips exactly the documents the chunks already
        // hold - and builds only the new ones, in bounded batches.
        //
        // The **widest** codec, not the first chunk's: `expand_centroids`
        // appends to the centroid set, so a chunk written after an expansion
        // holds a superset of the older ones. Encoding against an older set would
        // still work, but it would throw the expansion away.
        let codec = chunks
            .iter()
            .max_by_key(|chunk| chunk.index.n_centroids())
            .map(|chunk| &chunk.index)
            .ok_or_else(|| Error::NotFound(format!("no PLAID chunk for '{index_name}'")))?;
        let codec_centroids = codec.n_centroids();
        // A mirror whose chunks predate the row list cannot be reloaded once a
        // row is deleted: the record's document offsets stop describing the
        // table, the loader's count never matches, and every cold start retrains
        // the index (minutes per launch). Rewrite it once as a whole - sharing
        // the trained centroids, so nothing is thrown away - and the next open
        // has a list to read.
        let rewrite = self.plaid_chunk_rows(&table, index_name).is_none();
        let skip = if rewrite { 0 } else { watermark };
        // A watermark past the column's live row count names more documents than
        // the table has rows - a folded chunk's offsets run past it once rows are
        // deleted, and a chunk written before the row lists existed is counted
        // from a document order the table no longer has. Nothing above it can be
        // a document, and `build_plaid_chunk` would discover that by walking the
        // column and decoding every tensor (measured: 30 s per checkpoint, on
        // every checkpoint, once the tail stopped being empty). The ids answer it
        // in milliseconds.
        if skip > 0 {
            if let Some(live) = self.tensor_row_ids(&table, col) {
                if skip >= live.len() {
                    return Ok(indexed as usize);
                }
            }
        }
        // The rows this dump writes, straight out of the tail: the write path
        // put every appended document there, so when the two sets agree the
        // build reads memory instead of walking the column (R1). A `rewrite`
        // starts at 0 and covers the whole table, which the tail never does.
        let tail_docs = if rewrite {
            None
        } else {
            let index_id = self.index_position(&table, index_name)? as u64;
            self.plaid_tail_rows(&table, index_id, skip, col)
        };
        let Some((docs, total, index, rows)) = self
            .build_plaid_chunk(
                &table,
                col,
                mirror.dims as usize,
                &options,
                skip,
                Some(codec),
                Some(&mirror.dir),
                tail_docs.as_deref(),
            )
            .await?
        else {
            return Ok(indexed as usize);
        };
        // An expansion during this build has to outlive it: the sidecar is what
        // the next dump encodes against, and what a reference reader opens the
        // segment with.
        let update_centroids = index.n_centroids() > codec_centroids;
        // `GetAndSetNextChunkID`: the counter, not "one past the newest file".
        let set = self.index_segment_set(&table);
        let index_id = self.index_position(&table, index_name)? as u64;
        // A dump writes a **new** chunk (`PlaidIndexInMem::Dump` +
        // `GetAndSetNextChunkID`); it does not extend the newest one. Folding
        // chunks is `OptimizePlaidIndex`'s job, on the optimize transaction -
        // extending here made a checkpoint rewrite the newest chunk (an O(tail)
        // copy per dump) and hid the growth from the loader, which then had to
        // merge the whole chain on every open.
        let next =
            self.storage
                .catalog
                .take_next_chunk_id(&set.db_id, &set.table_id, index_id, 0)?;
        let dir = mirror.dir;
        // A cancelled caller can drop its guard while the blocking writer
        // still owns the chunk. Cleanup must wait for the writer too.
        let writing = Arc::clone(&publication);
        let written = crate::scheduler::scheduler()
            .spawn_blocking(move || {
                let _writing = writing;
                if update_centroids {
                    let path = dir.join("plaid_centroids.bin");
                    storage::format::write_synced(&path, &index.save_plaid_centroids())
                        .map_err(|e| Error::io(path, e))?;
                }
                let path = dir.join(format!("chunk_{next}.idx"));
                let written = Self::write_plaid_chunk_file(&path, &index)?;
                Self::write_plaid_chunk_rows(&dir, u64::from(next), &rows)?;
                Ok::<_, Error>(written)
            })
            .await?;
        // The record's `row_cnt_` is the document count, not the token total,
        // and `base_row_id` is the document offset this chunk starts at - what
        // the next dump reads back as its watermark. A rewrite starts at 0.
        self.record_chunk(
            &set,
            crate::engine::RecordedChunk {
                index_id,
                chunk_id: next,
                segment: 0,
                base_row_id: skip as u64,
                row_count: docs as u64,
                index_size: written,
            },
        )?;
        if rewrite {
            // This chunk holds every live row, so the chunks it replaced are
            // strictly subsumed: retiring their records keeps the next reader on
            // one file instead of eleven, and lets `Cleanup` drop their bytes.
            // The files stay until then - a reader must never see a record
            // whose bytes are gone.
            let old: Vec<u32> = chunks.iter().map(|chunk| chunk.id as u32).collect();
            let _ = self.deprecate_chunks(
                &table,
                index_name,
                0,
                &old,
                crate::engine::chunk_commit_ts(self),
            );
        }
        Ok(indexed as usize + total)
    }

    /// Reads back a mirror written by [`Self::write_plaid_index`]. A merged
    /// newest chunk is read alone; otherwise the chunks are merged the same way
    /// [`Self::merge_plaid_index`] merges them.
    pub fn read_plaid_index(&self, table: &str, index_name: &str) -> Result<PlaidIndex> {
        let chunks = self.read_plaid_chunks(table, index_name)?;
        // Every chunk the catalog still lists is live: an optimize merge takes
        // the chunks it folded in out of that list (`RemoveChunkIDs`), so the
        // files it supersedes never reach this reader. Guessing "the newest
        // chunk is a merge whenever it is larger than the sum of the older ones"
        // therefore threw live chunks away - a plain incremental chain of
        // 706 + 939 documents for one 1645-row table was read as a single
        // 939-document merge, the count never matched the rows, and every query
        // fell back to rebuilding the index from the table.
        let mut indexes: Vec<PlaidIndex> = chunks.into_iter().map(|c| c.index).collect();
        match indexes.len() {
            0 => Err(Error::NotFound(format!(
                "no PLAID mirror for '{index_name}'"
            ))),
            1 => Ok(indexes.remove(0)),
            _ => {
                let refs: Vec<&PlaidIndex> = indexes.iter().collect();
                Self::merge_plaid_chunk_indexes(&refs)
            }
        }
    }
}

/// Casts a row's values to their columns' types, the way the reference's
/// DataBlock::AppendValue does on append: an integer column truncates a float
/// and wraps a value that does not fit its width.
/// Rounds every element of an embedding text ("[1.1,2.2]") to the half it can
/// represent, in place.
fn round_half_elements(text: &str, bf16: bool) -> String {
    let t = text.trim();
    let inner = t
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("");
    if inner.trim().is_empty() {
        return text.to_string();
    }
    let parts: Vec<String> = inner
        .split(',')
        .map(|p| {
            let v: f32 = p.trim().parse().unwrap_or(0.0);
            let r = if bf16 {
                f32::from_bits((v.to_bits() >> 16) << 16)
            } else {
                ::common::fp16::f16_bits_to_f32(::common::fp16::f32_to_f16_bits(v))
            };
            format!("{r}")
        })
        .collect();
    format!("[{}]", parts.join(","))
}

/// What `coerce_row` does to one column, decided once per column.
///
/// The type text is only read to find the column's head (`INT8`, `BIGINT`, …)
/// and whether it is a 16-bit float. Deriving that per cell upper-cased the
/// whole declared type twice per value - 16.7 M `String`s on an 8 M-row,
/// two-column `COPY`.
#[derive(Clone, Copy)]
pub(crate) enum Coercion {
    None,
    Narrow(fn(i64) -> i64),
    /// A `FLOAT` column stores an IEEE-754 binary32; round through `f32` so
    /// the append buffer, the patch journal and WAL replay all carry the exact
    /// value the block file will hold.
    Float32,
    RoundHalf {
        bf16: bool,
    },
}

pub(crate) fn coercion_of(ty: &str) -> Coercion {
    let upper = ty.trim().to_ascii_uppercase();
    let head = upper
        .split('(')
        .next()
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim();
    // A 16-bit float column rounds every element to the half it can represent;
    // the block writer does that on encode, so the append buffer has to as well
    // or a read before the next checkpoint shows more precision than the
    // column can hold.
    if head == "EMBEDDING" && (upper.contains("FLOAT16") || upper.contains("BFLOAT16")) {
        return Coercion::RoundHalf {
            bf16: upper.contains("BFLOAT16"),
        };
    }
    match head {
        "TINYINT" | "INT8" => Coercion::Narrow(|n| (n as i8) as i64),
        "SMALLINT" | "INT16" => Coercion::Narrow(|n| (n as i16) as i64),
        "INT" | "INTEGER" | "INT32" => Coercion::Narrow(|n| (n as i32) as i64),
        _ => Coercion::None,
    }
}

/// Column coercion for an in-place patch assignment. A `FLOAT` assignment is
/// rounded to binary32 before it enters the journal and WAL literal, matching
/// the value the block file stores; ordinary inserts keep the engine's
/// established append-buffer representation (only the patch path needs this).
pub(crate) fn patch_coercion_of(ty: &str) -> Coercion {
    let upper = ty.trim().to_ascii_uppercase();
    let head = upper
        .split('(')
        .next()
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim();
    if matches!(head, "FLOAT" | "REAL" | "FLOAT32") {
        Coercion::Float32
    } else {
        coercion_of(ty)
    }
}

pub(crate) fn coerce_cell(mut v: Value, coercion: Coercion) -> Value {
    match coercion {
        Coercion::None => {}
        Coercion::Float32 => {
            let rounded = match &v {
                Value::Float(f) => Some((*f as f32) as f64),
                Value::Int(i) => Some((*i as f32) as f64),
                _ => None,
            };
            if let Some(f) = rounded {
                v = Value::Float(f);
            }
        }
        Coercion::RoundHalf { bf16 } => {
            if let Value::Str(text) = &v {
                v = Value::Str(round_half_elements(text, bf16));
            }
        }
        Coercion::Narrow(narrow) => {
            let widened = match &v {
                Value::Int(n) => Some(*n),
                Value::Float(f) => Some(*f as i64),
                Value::Str(s) => s.trim().parse::<f64>().ok().map(|f| f as i64),
                _ => None,
            };
            if let Some(n) = widened {
                v = Value::Int(narrow(n));
            }
        }
    }
    v
}

pub(crate) fn coerce_row(row: &[Value], coercions: &[Coercion]) -> Vec<Value> {
    // A row whose columns all pass through is handed over as it is: this runs
    // for every row of every `COPY`, and the clone is the only cost.
    if coercions.iter().all(|c| matches!(c, Coercion::None)) {
        return row.to_vec();
    }
    let mut out = row.to_vec();
    for (i, v) in out.iter_mut().enumerate() {
        let Some(coercion) = coercions.get(i) else {
            continue;
        };
        *v = coerce_cell(std::mem::replace(v, Value::Null), *coercion);
    }
    out
}
/// Tables a checkpoint mirrors at a time.
///
/// Independent of `INFINITY_FLUSH_DUMP_CONCURRENCY` (that one splits a bulk
/// dump across **indexes**): a checkpoint's unit is one table, so it defaults
/// to the core count and is clamped so a stray value cannot start hundreds of
/// threads.
fn checkpoint_workers() -> usize {
    std::env::var("INFINITY_CHECKPOINT_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
        .clamp(1, 64)
}
