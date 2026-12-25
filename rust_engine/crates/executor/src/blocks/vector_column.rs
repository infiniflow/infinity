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

//! A table's embedding column, read where it already is.
//!
//! `EMBEDDING(FLOAT, dim)` is `ColumnLayout::Fixed(dim * 4)` of inline `f32` per
//! row (`storage::definition::fixed_f32`), so row `slot` of a block's column
//! body already is the array a builder wants: borrowing it costs an add and a
//! bounds check. The first version of this path wrote a **second copy of the
//! column on disk** (12.3 GB at 2M x 1536d) plus the page cache that copy
//! occupied, for data that is read once and then dropped.
//!
//! Nothing here belongs to one index type: a builder asks for "this column's
//! vectors, in row order, by row id" and gets them. What a caller chooses is
//! *which rows* ([`Rows`]); the elements it does not have to choose, because a
//! body that is not an `f32` array (`FLOAT16`/`BFLOAT16`/`DOUBLE`/`BIT`, or a
//! `f32` body that starts off-alignment) is widened one **row** at a time
//! instead of borrowed, and handed back as an owned
//! [`Cow`](std::borrow::Cow). That is the case the scratch file existed for, and
//! it is bounded: one vector, not the column - nor one block per block, which is
//! what keeping a materialized `Vec<f32>` per [`SourceBlock`] amounted to.

use super::*;

/// Which rows a [`VectorColumn`] answers for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rows {
    /// Visible rows of sealed blocks only. `None` when the table still has rows
    /// in the append buffer: those have no block body, and a caller that must
    /// cover every row has to ask for them.
    ///
    /// No production caller asks for this today - a rebuild needs [`Self::Chunk`]
    /// - but it is the other half of the slot filter, and the tests pin it.
    #[allow(dead_code)]
    Sealed,
    /// Every **slot** of the segment - tombstones and buffered rows included.
    ///
    /// This is what a rebuild must cover: the chunk it writes is compared with
    /// the segment's row count, and that count is the column's slots, not the
    /// live ones. A tree built from live rows alone is one member short for
    /// every tombstone, which reads as a gap and rebuilds again next checkpoint.
    Chunk,
}

/// The vectors of one column, one block at a time, in row order.
pub(crate) struct VectorColumn {
    ids: Vec<u64>,
    dim: usize,
    /// Rows of `ids` before this came from sealed blocks; the rest are the
    /// append buffer's, in [`Self::buffered`].
    sealed: usize,
    /// One vector per row of `ids[sealed..]`. Only [`Rows::SealedAndBuffer`]
    /// fills this, and the buffer is bounded by the pending-row budget.
    buffered: Vec<Vec<f32>>,
    blocks: Vec<SourceBlock>,
}

struct SourceBlock {
    mapped: std::sync::Arc<MappedBlock>,
    column_id: u64,
    layout: storage::definition::format::ColumnLayout,
    /// Index of this block's first row in [`VectorColumn::ids`].
    first: usize,
    /// Row id of slot 0, so a slot is `row id - base`.
    base: u64,
    /// The element type and the bytes of one slot, kept so a cell that cannot be
    /// borrowed (not `f32`, or off-alignment) can be widened for the one call
    /// that asked: no block-wide copy is retained.
    element: i32,
    row_bytes: usize,
}

impl index::source::VectorSource for VectorColumn {
    fn len(&self) -> usize {
        self.ids.len()
    }

    fn id(&self, index: usize) -> u64 {
        self.ids[index]
    }

    fn vector(&self, index: usize) -> std::borrow::Cow<'_, [f32]> {
        // The buffer's rows are the tail of `ids`: no block lookup, no body.
        if index >= self.sealed {
            return std::borrow::Cow::Borrowed(&self.buffered[index - self.sealed]);
        }
        let at = match self
            .blocks
            .binary_search_by(|block| block.first.cmp(&index))
        {
            Ok(at) => at,
            // Before the first block's first row cannot happen: every sealed row
            // of `ids` belongs to a block that is in the list.
            Err(0) => 0,
            Err(at) => at - 1,
        };
        let block = &self.blocks[at];
        let (body, _outline) = block
            .mapped
            .as_ref()
            .column(block.column_id)
            .expect("the column body was checked when the source was built");
        let (data, _nulls) = storage::definition::format::split_body_refs(
            body,
            DEFAULT_BLOCK_CAPACITY,
            block.layout,
        );
        let slot = (self.ids[index] - block.base) as usize;
        if block.element == 6 {
            if let Some(v) = storage::definition::fixed_f32::fixed_f32_slot(data, slot, self.dim) {
                return std::borrow::Cow::Borrowed(v);
            }
            // A body that starts off-alignment cannot be borrowed as an array of
            // `f32`: copied for this row, not for the block.
            return std::borrow::Cow::Owned(
                storage::definition::fixed_f32::copy_f32_slot(data, slot, self.dim)
                    .expect("the body length was checked when the source was built")
                    .to_vec(),
            );
        }
        std::borrow::Cow::Owned(
            Self::widen_row(data, block.element, self.dim, block.row_bytes, slot)
                .expect("the body length was checked when the source was built"),
        )
    }
}

impl VectorColumn {
    /// The number of physical slots this snapshot covers from segment offset 0.
    ///
    /// A chunk's catalog record claims a **contiguous row interval**
    /// `[segment_base, segment_base + row_count)`. Concurrent writers reserve
    /// row ids before their commit becomes visible, so the allocator's segment
    /// extent can be ahead of the rows this column snapshot actually holds:
    /// recording the allocator extent would mark those in-flight rows covered
    /// while the tree never read them. The source rows are unique and (for the
    /// rebuild path) all from `segment`, so `count == max_offset + 1` is exactly
    /// a full prefix `0..count`; any gap means the snapshot cannot be published
    /// as a prefix (the caller skips the publish and lets the next snapshot
    /// include the committed rows).
    pub(crate) fn contiguous_prefix(&self, segment: u32) -> Option<u64> {
        let segment = u64::from(segment);
        let mut count = 0u64;
        let mut max_offset = 0u64;
        for id in &self.ids {
            if *id >> 32 != segment {
                return None;
            }
            max_offset = max_offset.max(*id & 0xffff_ffff);
            count += 1;
        }
        (count > 0 && max_offset.saturating_add(1) == count).then_some(count)
    }

    /// The vector of `row_id`, or `None` when this column does not hold it.
    ///
    /// Random access, which is what a fixup (split a leaf, re-encode a moved
    /// row) needs: the sealed rows are searched by id - `ids` is built in
    /// `(segment, block, slot)` order, so it is ascending - and the buffer's
    /// rows, which are its tail, by scan (they are bounded by the pending-row
    /// budget).
    ///
    /// A fixup that knows only the id (split a leaf, re-encode a moved row) is
    /// the caller this is for; until that reader lands, only the tests ask.
    #[allow(dead_code)]
    pub(crate) fn at(&self, row_id: u64) -> Option<std::borrow::Cow<'_, [f32]>> {
        if let Ok(index) = self.ids[..self.sealed].binary_search(&row_id) {
            return Some(<Self as index::source::VectorSource>::vector(self, index));
        }
        self.ids[self.sealed..]
            .iter()
            .position(|id| *id == row_id)
            .map(|at| std::borrow::Cow::Borrowed(self.buffered[at].as_slice()))
    }

    /// One row of an element type that is not `f32`, widened for this call. A
    /// `BIT` body packs `dim` bits per row (`embedding_size`, LSB-first) and
    /// cannot go through [`storage::definition::format::read_embedding_element`],
    /// which reads element `0` as a byte.
    fn widen_row(
        data: &[u8],
        element: i32,
        dim: usize,
        row_bytes: usize,
        slot: usize,
    ) -> Option<Vec<f32>> {
        if row_bytes == 0 || dim == 0 {
            return None;
        }
        let from = slot.checked_mul(row_bytes)?;
        let row = data.get(from..from + row_bytes)?;
        let mut out = Vec::with_capacity(dim);
        if element == 0 {
            for j in 0..dim {
                let bit = (row[j / 8] >> (j % 8)) & 1;
                out.push(if bit == 1 { 1.0 } else { 0.0 });
            }
        } else {
            let width = storage::definition::format::element_width(element);
            for j in 0..dim {
                let at = j * width;
                // Exactly one element's bytes: the reader narrows the slice to
                // the element's width and refuses anything longer.
                let value = storage::definition::format::read_embedding_element(
                    &row[at..at + width],
                    element,
                )?;
                out.push(value as f32);
            }
        }
        Some(out)
    }
}

impl Engine {
    /// A [`VectorColumn`] over `column`'s rows in `segments` (every visible
    /// segment when `None`), or `None` when the column is not an embedding, or
    /// when [`Rows::Sealed`] was asked for and rows are still in the append
    /// buffer, or when a row it must cover has no readable vector.
    ///
    /// The segment set is the same one [`Self::for_each_block_cell`] takes:
    /// compaction rebuilds from the merged segment only, because the source
    /// segments are dropped at the compaction's ts and the bottom half is still
    /// below it.
    pub(crate) fn vector_column(
        &self,
        table: &str,
        column: usize,
        segments: Option<&std::collections::HashSet<u32>>,
        rows: Rows,
    ) -> Option<VectorColumn> {
        let table = self.qualified_table(table);
        // Rows in the append buffer have no block yet, and a chunk has to cover
        // them: a build that silently skipped them would publish a chunk whose
        // row count disagrees with the segment.
        let buffered_rows = self.buffered_row_count(&table);
        if rows == Rows::Sealed && buffered_rows > 0 {
            return None;
        }
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)
            .ok()
            .flatten()?;
        let type_text = meta.types.get(column)?;
        let (dim, element) = embedding_shape(type_text)?;
        let layout = layout_of(type_text, column_type_of(type_text)?)?;
        let row_bytes = match layout {
            storage::definition::format::ColumnLayout::Fixed(width) => width,
            _ => return None,
        };
        let column_id = *meta.ids.get(column)?;
        let read_ts = crate::read_ts();
        let root = self.blocks_root();
        let mut ids: Vec<u64> = Vec::new();
        let mut blocks: Vec<SourceBlock> = Vec::new();
        // A row can be in a block *and* in the append buffer: a commit publishes
        // the block, the in-memory copy is cleared by the next checkpoint.
        // Compaction's bottom half hits exactly that window, and a duplicate
        // would put the same row id in two leaves. The block copy wins - it is
        // already on disk.
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for id in self.visible_block_ids(&table) {
            if segments.is_some_and(|set| !set.contains(&id.segment_id)) {
                continue;
            }
            let Ok(mapped) = self.block_map(&table, &root, id) else {
                continue;
            };
            let version = mapped.version();
            let created_at = Self::created_at(version, read_ts);
            let base = ((id.segment_id as u64) << 32)
                | (id.block_id as u64 * DEFAULT_BLOCK_CAPACITY as u64);
            let first = ids.len();
            for slot in 0..created_at {
                // `Chunk` takes the whole slot range: a tombstone still occupies
                // a slot of the segment, and the chain's coverage is compared
                // with that count.
                if rows != Rows::Chunk && !Self::slot_visible(version, slot, created_at, read_ts) {
                    continue;
                }
                let seq = base + slot as u64;
                if !seen.insert(seq) {
                    continue;
                }
                ids.push(seq);
            }
            if ids.len() == first {
                continue;
            }
            let (body, _outline) = mapped.as_ref().column(column_id)?;
            let (data, _nulls) =
                storage::definition::format::split_body_refs(body, DEFAULT_BLOCK_CAPACITY, layout);
            // A cell is widened on demand now, so this is where a body that does
            // not hold every slot it contributes is refused: the block-wide copy
            // used to catch it row by row, at the price of holding the whole
            // block's vectors for the rest of the build.
            let last = (ids[ids.len() - 1] - base) as usize;
            if row_bytes == 0 || data.len() < (last + 1).saturating_mul(row_bytes) {
                return None;
            }
            blocks.push(SourceBlock {
                mapped,
                column_id,
                layout,
                first,
                base,
                element,
                row_bytes,
            });
        }
        let sealed = ids.len();
        let mut buffered: Vec<Vec<f32>> = Vec::new();
        if rows != Rows::Sealed && buffered_rows > 0 {
            use crate::blocks::engine::BufferedVectorCell;
            for (seq, cell) in self.pending_vector_cells(&table, column, None).ok()? {
                let seq = seq as u64;
                if segments.is_some_and(|set| !set.contains(&((seq >> 32) as u32))) {
                    continue;
                }
                if seen.contains(&seq) {
                    continue;
                }
                // A NULL cell is a zero vector everywhere else in this path (the
                // block body of a NULL slot is zeroed), so it is one here too -
                // a row that dropped out of the build would leave the chunk's
                // row count short and rebuild forever.
                let vector = match cell {
                    BufferedVectorCell::Typed(vector) => vector,
                    BufferedVectorCell::Stored(Value::Null) => vec![0.0; dim],
                    BufferedVectorCell::Stored(value @ Value::Embedding { .. }) => {
                        crate::blocks::embedding_value_f32(&value)?
                    }
                    BufferedVectorCell::Stored(_) => return None,
                };
                if vector.len() != dim {
                    return None;
                }
                seen.insert(seq);
                ids.push(seq);
                buffered.push(vector);
            }
        }
        if ids.is_empty() {
            return None;
        }
        Some(VectorColumn {
            ids,
            dim,
            sealed,
            buffered,
            blocks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index::source::VectorSource;

    /// A sealed `FLOAT` column: the source borrows each vector out of the block
    /// that holds it, which is what makes the scratch file unnecessary.
    #[tokio::test]
    async fn a_sealed_column_is_read_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
            .await
            .unwrap();
        for row in 0..8 {
            engine
                .execute(&format!(
                    "INSERT INTO t VALUES ({row}, [{row}, {}, {}, {}]);",
                    row + 1,
                    row + 2,
                    row + 3
                ))
                .await
                .unwrap();
        }
        // The checkpoint writes the append buffer out as a block; a source that
        // still saw buffered rows would stand down (they have no block body).
        engine.flush().await.unwrap();
        let source = engine
            .vector_column("t", 1, None, Rows::Sealed)
            .expect("a sealed FLOAT column borrows");
        assert_eq!(source.len(), 8);
        for row in 0..8usize {
            assert_eq!(
                source.vector(row).as_ref(),
                &[
                    row as f32,
                    (row + 1) as f32,
                    (row + 2) as f32,
                    (row + 3) as f32
                ],
                "row {row}"
            );
            if row > 0 {
                assert_eq!(source.id(row), source.id(row - 1) + 1, "row ids ascend");
            }
        }
    }

    /// A table with rows still in the append buffer answers `None` when only
    /// sealed rows were asked for: those rows have no block body, and a caller
    /// that must cover every row has to ask for them.
    #[tokio::test]
    async fn buffered_rows_stand_the_source_down() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO t VALUES (1, [1, 2, 3, 4]);")
            .await
            .unwrap();
        assert!(engine.vector_column("t", 1, None, Rows::Sealed).is_none());
    }

    /// ... and the same rows are served when the buffer is part of the row set:
    /// that is the case the scratch file existed for, and it needs no file.
    #[tokio::test]
    async fn buffered_rows_are_served_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
            .await
            .unwrap();
        for row in 0..5 {
            engine
                .execute(&format!("INSERT INTO t VALUES ({row}, [{row}, 0, 0, 0]);"))
                .await
                .unwrap();
        }
        let source = engine
            .vector_column("t", 1, None, Rows::Chunk)
            .expect("the buffer is served");
        assert_eq!(source.len(), 5);
        for row in 0..5usize {
            assert_eq!(
                source.vector(row).as_ref(),
                &[row as f32, 0.0, 0.0, 0.0],
                "buffered row {row}"
            );
            // Random access answers for the same rows, which is what a fixup
            // that only knows the id asks for.
            let id = source.id(row);
            assert_eq!(
                source.at(id).as_deref(),
                Some(&[row as f32, 0.0, 0.0, 0.0][..])
            );
        }
        assert!(source.at(4_000).is_none(), "a row the column does not hold");
    }

    /// A `FLOAT16` body is widened one block at a time rather than copied to a
    /// scratch file; the values are the ones the writer encoded.
    #[tokio::test]
    async fn a_widened_element_is_read_without_a_scratch_file() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT16,4));")
            .await
            .unwrap();
        for row in 0..6 {
            engine
                .execute(&format!(
                    "INSERT INTO t VALUES ({row}, [{row}.5, 0, 0, 0]);"
                ))
                .await
                .unwrap();
        }
        engine.flush().await.unwrap();
        let source = engine
            .vector_column("t", 1, None, Rows::Sealed)
            .expect("a FLOAT16 column is widened");
        assert_eq!(source.len(), 6);
        for row in 0..6usize {
            assert_eq!(
                source.vector(row).as_ref(),
                &[row as f32 + 0.5, 0.0, 0.0, 0.0],
                "row {row}"
            );
        }
    }

    #[test]
    fn contiguous_prefix_requires_every_slot_from_zero() {
        let column = |ids: Vec<u64>| VectorColumn {
            sealed: ids.len(),
            ids,
            dim: 4,
            buffered: Vec::new(),
            blocks: Vec::new(),
        };
        let base = 1u64 << 32;
        // A full committed prefix: rows 0..3.
        assert_eq!(
            column(vec![base, base | 1, base | 2]).contiguous_prefix(1),
            Some(3)
        );
        // A hole in the middle cannot be recorded as one prefix interval.
        assert_eq!(column(vec![base, base | 2]).contiguous_prefix(1), None);
        // Another segment's row cannot be part of this prefix.
        assert_eq!(column(vec![base, 2u64 << 32]).contiguous_prefix(1), None);
        assert_eq!(column(Vec::new()).contiguous_prefix(1), None);
    }
}
