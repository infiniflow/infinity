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

//! Sparse BMP index in the reference's byte layout.
//!
//! Mirrors `BMPAlg::SaveToPtr` / `LoadFromPtr` (`bmp_alg.cppm:362,380`):
//!
//! ```text
//! ivt:  u64 term_num                       (aligned 8)
//!       i32 kth[term_num]                  (aligned 4)
//!       f32 kth_score[term_num]            (aligned 4)
//!       u64 block_prefix[term_num + 1]     (aligned 8)
//!       i32 block_id[sum]                  (aligned 4)
//!       f32 max_score[sum]                 (aligned 4)
//! fwd:  u64 block_size                     (aligned 8)
//!       u64 block_num                      (aligned 8)
//!       u64 block_offsets[block_num + 1]   (aligned 8, relative to the data start)
//!       per block: u64 term_num            (aligned 8)
//!                  u64 term_prefix[term_num + 1] (aligned 8)
//!                  I term_ids[term_num]    (aligned to sizeof(I))
//!                  u8 offsets[sum]         (aligned 1)
//!                  f32 values[sum]         (aligned 4)
//! docs: u64 doc_num                        (aligned 8)
//!       u32 doc_ids[doc_num]               (aligned 4)
//! ```
//!
//! Alignment is computed from the absolute buffer address exactly as
//! `GetSizeInBytesVecAligned` does (`serialize.h:143`); a heap buffer is
//! 16-byte aligned, so padding is `align_to(offset, align)`.

use std::collections::{BinaryHeap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use crate::mapped::MappedFile;

use index::sparse::{BmpSearchOptions, ThresholdBuilder, THRESHOLD_HEAP_BUDGET_SLOTS};

use crate::format::FormatError;

/// Width of the sparse index element type (`EmbeddingDataType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdxWidth {
    I8,
    I16,
    I32,
}

impl IdxWidth {
    fn size(self) -> usize {
        match self {
            IdxWidth::I8 => 1,
            IdxWidth::I16 => 2,
            IdxWidth::I32 => 4,
        }
    }
}

struct AlignedWriter {
    buf: Vec<u8>,
    /// Absolute offset of `buf[0]` in the file: the reference aligns to the
    /// address of the output buffer, not to the offset inside a sub-region.
    base: usize,
}

impl AlignedWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            base: 0,
        }
    }

    fn new_at(base: usize) -> Self {
        Self {
            buf: Vec::new(),
            base,
        }
    }

    fn pad(&mut self, align: usize) {
        while !(self.base + self.buf.len()).is_multiple_of(align) {
            self.buf.push(0);
        }
    }

    fn u64(&mut self, v: u64) {
        self.pad(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[allow(dead_code)]
    fn i32(&mut self, v: i32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[allow(dead_code)]
    fn f32(&mut self, v: f32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64s(&mut self, vs: &[u64]) {
        self.pad(8);
        for v in vs {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn i32s(&mut self, vs: &[i32]) {
        self.pad(4);
        for v in vs {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn f32s(&mut self, vs: &[f32]) {
        self.pad(4);
        for v in vs {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn bytes(&mut self, vs: &[u8]) {
        self.buf.extend_from_slice(vs);
    }

    fn terms(&mut self, width: IdxWidth, vs: &[i32]) {
        self.pad(width.size());
        for v in vs {
            match width {
                IdxWidth::I8 => self.buf.push(*v as i8 as u8),
                IdxWidth::I16 => self.buf.extend_from_slice(&(*v as i16).to_le_bytes()),
                IdxWidth::I32 => self.buf.extend_from_slice(&v.to_le_bytes()),
            }
        }
    }
}

/// A block's term list: `(term, [(offset in block, value)])`.
type BlockTerms = Vec<(i32, Vec<(u8, f32)>)>;

/// One document: `(row id, [(term, value)])`, terms sorted ascending.
pub type SparseDoc = (u64, Vec<(i32, f32)>);

/// Upper bound for buffers owned while building a temporary BMP with
/// [`encode_bmp`] and opening it with [`BmpReader::from_bytes`]. Each term has
/// an inverted-list header even if it has no postings. Every nonzero can add
/// a forward term group and a block maximum, plus copies in the byte image.
pub fn temporary_index_bytes(block_size: usize, docs: &[SparseDoc], term_count: usize) -> usize {
    let blocks = docs.len().div_ceil(block_size.max(1));
    let nonzeros = docs.iter().map(|(_, entries)| entries.len()).sum::<usize>();
    term_count
        .saturating_mul(128)
        .saturating_add(nonzeros.saturating_mul(512))
        .saturating_add(blocks.saturating_mul(256))
        .saturating_add(docs.len().saturating_mul(16))
        .saturating_add(256)
}

/// Writes the BMP index for `docs` (already in row order) and returns the bytes.
pub fn encode_bmp(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Vec<u8> {
    let block_size = block_size.max(1);
    let block_num = docs.len().div_ceil(block_size);
    // Per term: block maxima and k-th score.
    let mut term_blocks: Vec<Vec<(i32, f32)>> = vec![Vec::new(); term_num];
    // Per block: term -> [(offset in block, value)].
    let mut blocks: Vec<BlockTerms> = Vec::with_capacity(block_num);
    for b in 0..block_num {
        let start = b * block_size;
        let end = (start + block_size).min(docs.len());
        // The reference's `TailFwd::ToBlockFwd` (`bmp_fwd.cppm:298`): the
        // block's `(term, offset, value)` triples in document order, then a
        // `std::stable_sort` on the term id, so the rows of one term stay in
        // document order. Sorting on `(term, offset)` gives exactly that.
        let mut triples: Vec<(i32, u8, f32)> = Vec::new();
        for (i, (_, entries)) in docs[start..end].iter().enumerate() {
            for (term, value) in entries {
                let t = *term;
                if t < 0 || t as usize >= term_num {
                    continue;
                }
                triples.push((t, i as u8, *value));
            }
        }
        triples.sort_unstable_by_key(|(t, offset, _)| (*t, *offset));
        // Group consecutive equal term ids.
        let mut terms: Vec<(i32, Vec<(u8, f32)>)> = Vec::new();
        for (t, offset, value) in triples {
            match terms.last_mut() {
                Some((last, rows)) if *last == t => rows.push((offset, value)),
                _ => terms.push((t, vec![(offset, value)])),
            }
        }
        for (t, list) in &terms {
            // Store max(|value|): an upper bound for signed sparse scores and
            // negative query weights as well. For the usual non-negative data
            // this is byte-identical to the reference's `max`.
            let max = list.iter().map(|(_, v)| v.abs()).fold(0.0f32, f32::max);
            let entry = &mut term_blocks[*t as usize];
            // `AddBlock` pushes one entry per block, in block order.
            if entry.last().map(|(id, _)| *id) != Some(b as i32) {
                entry.push((b as i32, max));
            }
        }
        blocks.push(terms);
    }

    let mut w = AlignedWriter::new();
    // ---- ivt ----
    w.u64(term_num as u64);
    let kths: Vec<i32> = vec![-1; term_num];
    let kth_scores: Vec<f32> = vec![0.0; term_num];
    w.i32s(&kths);
    w.f32s(&kth_scores);
    let mut prefix: Vec<u64> = Vec::with_capacity(term_num + 1);
    prefix.push(0);
    let mut block_ids: Vec<i32> = Vec::new();
    let mut max_scores: Vec<f32> = Vec::new();
    for entry in &term_blocks {
        for (id, score) in entry {
            block_ids.push(*id);
            max_scores.push(*score);
        }
        prefix.push(block_ids.len() as u64);
    }
    w.u64s(&prefix);
    w.i32s(&block_ids);
    w.f32s(&max_scores);

    // ---- fwd ----
    // The offsets array sits after block_size/block_num; each block's bytes are
    // aligned to their absolute position, so the sizes are computed against the
    // final layout.
    let block_bytes = |terms: &BlockTerms, base: usize| -> Vec<u8> {
        let mut bw = AlignedWriter::new_at(base);
        let mut prefix: Vec<u64> = Vec::with_capacity(terms.len() + 1);
        prefix.push(0);
        let mut ids: Vec<i32> = Vec::with_capacity(terms.len());
        let mut offs: Vec<u8> = Vec::new();
        let mut vals: Vec<f32> = Vec::new();
        for (t, list) in terms {
            ids.push(*t);
            for (o, v) in list {
                offs.push(*o);
                vals.push(*v);
            }
            prefix.push(offs.len() as u64);
        }
        bw.u64(terms.len() as u64);
        bw.u64s(&prefix);
        bw.terms(width, &ids);
        bw.bytes(&offs);
        bw.f32s(&vals);
        bw.buf
    };

    // `fwd_start` is 8-aligned (every preceding write padded), so
    // block_size, block_num and the offsets array are contiguous.
    let fwd_start = {
        let mut at = w.buf.len();
        while !at.is_multiple_of(8) {
            at += 1;
        }
        at
    };
    let data_start = fwd_start + 16 + 8 * (block_num + 1);
    let mut offsets: Vec<u64> = Vec::with_capacity(block_num + 1);
    let mut rendered: Vec<Vec<u8>> = Vec::with_capacity(block_num);
    for terms in &blocks {
        let at = data_start + offsets.last().copied().unwrap_or(0) as usize;
        let bytes = block_bytes(terms, at);
        offsets.push(offsets.last().copied().unwrap_or(0) + bytes.len() as u64);
        rendered.push(bytes);
    }
    // The first offset is 0 (pushed implicitly).
    let mut all_offsets: Vec<u64> = Vec::with_capacity(block_num + 1);
    all_offsets.push(0);
    all_offsets.extend_from_slice(&offsets);
    w.u64(block_size as u64);
    w.u64(block_num as u64);
    w.u64s(&all_offsets);
    for bytes in &rendered {
        w.buf.extend_from_slice(bytes);
    }
    // ---- doc ids ----
    w.u64(docs.len() as u64);
    let ids: Vec<u32> = docs.iter().map(|(row, _)| *row as u32).collect();
    w.pad(4);
    for id in &ids {
        w.buf.extend_from_slice(&id.to_le_bytes());
    }
    w.buf
}

/// Writes the encoded index to `path`.
pub fn write_bmp_file(
    path: &Path,
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Result<(), FormatError> {
    let bytes = encode_bmp(block_size, width, docs, term_num);
    if let Some(parent) = path.parent() {
        crate::format::create_dir_all_synced(parent)
            .map_err(|e| FormatError::Io(format!("{}: {e}", parent.display())))?;
    }
    crate::format::write_synced(path, &bytes)
        .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))
}

/// BMP chunk reader.
///
/// Two backing modes:
/// - `mapped` (the default `open` path): the chunk is memory-mapped and blocks
///   are parsed on access. Heap memory is the small metadata + `doc_ids`;
///   posting pages are OS page cache that the memory governor can release.
/// - flat (`from_bytes`, used under a bounded materialization budget, by
///   temporary in-process indexes and by tests): the image is parsed into flat
///   arrays whose size is roughly the file size (about 1x, not the old 8x
///   `Vec<Vec<...>>` layout).
pub struct BmpReader {
    block_size: usize,
    /// `term_block_starts[t]..term_block_starts[t + 1]` indexes the IVT arrays.
    term_block_starts: Vec<u32>,
    ivt_block_ids: Vec<i32>,
    /// `max(|value|)` per (term, block); valid upper bound for signed data.
    ivt_max_scores: Vec<f32>,
    /// Term space size (the file's `term_num`); bounds sparse threshold lookups.
    term_num: usize,
    /// `[max, 10th, 100th]` posting score per term (zero if unavailable).
    term_thresholds: TermThresholds,
    /// `block_term_starts[b]..block_term_starts[b + 1]` indexes `term_ids`.
    block_term_starts: Vec<u32>,
    term_ids: Vec<i32>,
    /// `term_post_starts[e]..term_post_starts[e + 1]` indexes the posting
    /// arrays for term entry `e` in `term_ids`.
    term_post_starts: Vec<u32>,
    post_offsets: Vec<u8>,
    post_values: Vec<f32>,
    /// Fallback block upper bound for files that may contain negative values
    /// whose on-disk maximum (written by C++ as `max`, not `max(|v|)`) is not
    /// a safe absolute bound.
    block_abs_max: Vec<f32>,
    doc_ids: Vec<u32>,
    has_negative: bool,
    /// Mapped backing; when set, the flat tables above are empty.
    mapped: Option<MappedReader>,
}

/// Term threshold table. A chunk's `term_num` is the column's declared sparse
/// bound (e.g. 30000) while a chunk may contain only a few distinct terms:
/// storing one `[f32; 3]` per **declared** term wasted 12 bytes per empty
/// term per chunk. Sparse mode keeps 16 bytes per present term and binary
/// searches it; dense mode (most of term space present) keeps direct indexing.
pub enum TermThresholds {
    Dense(Vec<[f32; 3]>),
    Sparse(Vec<(u32, [f32; 3])>),
}

impl Default for TermThresholds {
    fn default() -> Self {
        Self::Dense(Vec::new())
    }
}

impl TermThresholds {
    fn from_map(mut map: HashMap<u32, [f32; 3]>, term_num: usize) -> Self {
        if map.len().saturating_mul(size_of::<(u32, [f32; 3])>())
            < term_num.saturating_mul(size_of::<[f32; 3]>())
        {
            let mut sparse: Vec<(u32, [f32; 3])> = map.drain().collect();
            sparse.sort_unstable_by_key(|(term, _)| *term);
            Self::Sparse(sparse)
        } else {
            let mut dense = vec![[0.0f32; 3]; term_num];
            for (term, threshold) in map.drain() {
                if let Some(slot) = dense.get_mut(term as usize) {
                    *slot = threshold;
                }
            }
            Self::Dense(dense)
        }
    }

    fn get(&self, term: usize) -> Option<[f32; 3]> {
        match self {
            Self::Dense(dense) => dense.get(term).copied(),
            Self::Sparse(sparse) => sparse
                .binary_search_by_key(&(term as u32), |(t, _)| *t)
                .ok()
                .map(|index| sparse[index].1),
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Dense(dense) => dense.capacity() * size_of::<[f32; 3]>(),
            Self::Sparse(sparse) => sparse.capacity() * size_of::<(u32, [f32; 3])>(),
        }
    }
}

/// Lazily computed search metadata for a mapped BMP image.
pub struct MappedMeta {
    term_thresholds: TermThresholds,
    has_negative: bool,
    /// Populated only when a negative value was seen.
    block_abs_max: Vec<f32>,
}

/// Memory-mapped BMP image: section offsets + lazy metadata, no heap copy of
/// the posting tables.
pub struct MappedReader {
    map: MappedFile,
    width: IdxWidth,
    term_num: usize,
    ivt_prefix_at: usize,
    ivt_block_ids_at: usize,
    ivt_max_at: usize,
    ivt_len: usize,
    block_num: usize,
    offsets_at: usize,
    data_start: usize,
    doc_ids_at: usize,
    doc_num: usize,
    meta: OnceLock<MappedMeta>,
}

struct BlockLayout {
    terms: usize,
    prefix_at: usize,
    ids_at: usize,
    offs_at: usize,
    vals_at: usize,
    total: usize,
    term_size: usize,
}

#[inline]
fn read_u64_le(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at.checked_add(8)?)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

#[inline]
fn read_i32_le(bytes: &[u8], at: usize) -> Option<i32> {
    bytes
        .get(at..at.checked_add(4)?)
        .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
}

#[inline]
fn read_f32_le(bytes: &[u8], at: usize) -> Option<f32> {
    bytes
        .get(at..at.checked_add(4)?)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
}

#[inline]
fn read_term_le(bytes: &[u8], at: usize, term_size: usize) -> Option<i32> {
    match term_size {
        1 => bytes.get(at).map(|v| *v as i8 as i32),
        2 => bytes
            .get(at..at + 2)
            .map(|b| i16::from_le_bytes(b.try_into().unwrap()) as i32),
        4 => read_i32_le(bytes, at),
        _ => None,
    }
}

impl MappedReader {
    #[inline]
    fn bytes(&self) -> &[u8] {
        &self.map
    }

    #[inline]
    fn doc_id(&self, index: usize) -> Option<u32> {
        if index >= self.doc_num {
            return None;
        }
        let at = self.doc_ids_at.checked_add(index.checked_mul(4)?)?;
        self.bytes()
            .get(at..at.checked_add(4)?)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn block_layout(&self, block: usize) -> Option<BlockLayout> {
        let bytes = self.bytes();
        let rel = read_u64_le(bytes, self.offsets_at.checked_add(block.checked_mul(8)?)?)? as usize;
        let start = self.data_start.checked_add(rel)?;
        let mut cur = Cursor {
            buf: bytes,
            at: start,
        };
        let terms = usize::try_from(cur.u64_aligned().ok()?).ok()?;
        cur.align(8);
        let prefix_at = cur.at;
        let prefix_bytes = terms.checked_add(1)?.checked_mul(8)?;
        cur.take(prefix_bytes).ok()?;
        let total = usize::try_from(read_u64_le(
            bytes,
            prefix_at.checked_add(terms.checked_mul(8)?)?,
        )?)
        .ok()?;
        let term_size = self.width.size();
        cur.align(term_size);
        let ids_at = cur.at;
        cur.take(terms.checked_mul(term_size)?).ok()?;
        let offs_at = cur.at;
        cur.take(total).ok()?;
        cur.align(4);
        let vals_at = cur.at;
        let end = vals_at.checked_add(total.checked_mul(4)?)?;
        if end > bytes.len()
            || prefix_at.checked_add(prefix_bytes)? > bytes.len()
            || ids_at.checked_add(terms.checked_mul(term_size)?)? > bytes.len()
        {
            return None;
        }
        Some(BlockLayout {
            terms,
            prefix_at,
            ids_at,
            offs_at,
            vals_at,
            total,
            term_size,
        })
    }

    fn compute_meta(&self) -> MappedMeta {
        let bytes = self.bytes();
        let mut builder = ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS);
        let mut has_negative = false;
        let mut block_abs_max = Vec::with_capacity(self.block_num);
        let mut tmp_values: Vec<f32> = Vec::new();
        for block in 0..self.block_num {
            let Some(layout) = self.block_layout(block) else {
                block_abs_max.push(0.0);
                continue;
            };
            let mut bmax = 0.0f32;
            for t in 0..layout.terms {
                let term = read_term_le(
                    bytes,
                    layout.ids_at + t * layout.term_size,
                    layout.term_size,
                )
                .unwrap_or(-1);
                let Some(lo) = read_u64_le(bytes, layout.prefix_at + t * 8) else {
                    continue;
                };
                let Some(hi) = read_u64_le(bytes, layout.prefix_at + (t + 1) * 8) else {
                    continue;
                };
                let lo = lo as usize;
                let hi = (hi as usize).min(layout.total);
                if lo >= hi {
                    continue;
                }
                tmp_values.clear();
                tmp_values.reserve(hi - lo);
                for j in lo..hi {
                    let Some(v) = read_f32_le(bytes, layout.vals_at + j * 4) else {
                        continue;
                    };
                    if v < 0.0 {
                        has_negative = true;
                    }
                    bmax = bmax.max(v.abs());
                    tmp_values.push(v);
                }
                if term >= 0 {
                    builder.observe_slice(term as u32, &tmp_values);
                }
            }
            block_abs_max.push(bmax);
        }
        let term_thresholds = TermThresholds::from_map(builder.finish(), self.term_num);
        MappedMeta {
            term_thresholds,
            has_negative,
            block_abs_max: if has_negative {
                block_abs_max
            } else {
                Vec::new()
            },
        }
    }

    fn metadata(&self) -> &MappedMeta {
        self.meta.get_or_init(|| self.compute_meta())
    }

    fn kth(&self, topk: usize, term: usize) -> f32 {
        let Some(th) = self.metadata().term_thresholds.get(term) else {
            return 0.0;
        };
        match topk {
            0 => 0.0,
            1 => th[0],
            2..=10 => th[1],
            11..=100 => th[2],
            _ => 0.0,
        }
    }

    fn heap_bytes(&self) -> usize {
        let meta = self
            .meta
            .get()
            .map(|m| {
                std::mem::size_of::<MappedMeta>()
                    + m.term_thresholds.heap_bytes()
                    + m.block_abs_max.capacity() * 4
            })
            .unwrap_or(0);
        std::mem::size_of::<Self>() + meta
    }
}

impl BmpReader {
    pub fn open(path: &Path, width: IdxWidth) -> Result<Self, FormatError> {
        // The chunk store owns the bytes: a persistence profile may hold this
        // file only as an object part. The mapping is kept: posting pages stay
        // in the OS page cache instead of being copied to the Rust heap.
        let map = crate::chunk_store::chunk_store()
            .open(path)
            .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))?;
        Self::open_mapped_at(map, 0, width)
    }

    /// Opens a BMP image embedded at `offset` inside a larger mapped file (a
    /// SMVE chunk carries a header and projection matrix before its BMP body).
    pub fn open_mapped_at(
        map: MappedFile,
        offset: usize,
        width: IdxWidth,
    ) -> Result<Self, FormatError> {
        let bytes: &[u8] = &map;
        let len = bytes.len();
        let mut cur = Cursor {
            buf: bytes,
            at: offset,
        };
        let term_num = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("term_num too large".into()))?;
        let term_bytes = term_num
            .checked_mul(4)
            .ok_or_else(|| FormatError::Invalid("term_num overflow".into()))?;
        cur.skip_aligned(4, term_bytes)?;
        cur.skip_aligned(4, term_bytes)?;
        cur.align(8);
        let ivt_prefix_at = cur.at;
        let prefix_bytes = term_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| FormatError::Invalid("IVT prefix overflow".into()))?;
        cur.take(prefix_bytes)?;
        let ivt_len = usize::try_from(read_u64_le(bytes, ivt_prefix_at + term_num * 8).ok_or(
            FormatError::Truncated {
                need: len + 1,
                got: len,
            },
        )?)
        .map_err(|_| FormatError::Invalid("IVT length too large".into()))?;
        let ivt_bytes = ivt_len
            .checked_mul(4)
            .ok_or_else(|| FormatError::Invalid("IVT length overflow".into()))?;
        cur.align(4);
        let ivt_block_ids_at = cur.at;
        cur.take(ivt_bytes)?;
        cur.align(4);
        let ivt_max_at = cur.at;
        cur.take(ivt_bytes)?;
        let block_size = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("block_size too large".into()))?;
        let block_num = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("block_num too large".into()))?;
        cur.align(8);
        let offsets_at = cur.at;
        let offsets_bytes = block_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| FormatError::Invalid("block offsets overflow".into()))?;
        cur.take(offsets_bytes)?;
        let data_start = cur.at;
        let mut last = 0usize;
        for b in 0..=block_num {
            let rel = read_u64_le(bytes, offsets_at + b * 8).ok_or(FormatError::Truncated {
                need: len + 1,
                got: len,
            })?;
            let rel = usize::try_from(rel)
                .map_err(|_| FormatError::Invalid("block offset too large".into()))?;
            let abs = data_start
                .checked_add(rel)
                .ok_or_else(|| FormatError::Invalid("block offset overflow".into()))?;
            if abs > len {
                return Err(FormatError::Truncated {
                    need: abs,
                    got: len,
                });
            }
            last = rel;
        }
        let doc_at = data_start
            .checked_add(last)
            .ok_or_else(|| FormatError::Invalid("doc region offset overflow".into()))?;
        let mut end = Cursor {
            buf: bytes,
            at: doc_at,
        };
        let doc_num = usize::try_from(end.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("doc_num too large".into()))?;
        end.align(4);
        let doc_ids_at = end.at;
        let doc_bytes = doc_num
            .checked_mul(4)
            .ok_or_else(|| FormatError::Invalid("doc_num overflow".into()))?;
        end.take(doc_bytes)?;

        Ok(Self {
            block_size,
            term_block_starts: Vec::new(),
            ivt_block_ids: Vec::new(),
            ivt_max_scores: Vec::new(),
            term_num,
            term_thresholds: TermThresholds::Dense(Vec::new()),
            block_term_starts: Vec::new(),
            term_ids: Vec::new(),
            term_post_starts: Vec::new(),
            post_offsets: Vec::new(),
            post_values: Vec::new(),
            block_abs_max: Vec::new(),
            doc_ids: Vec::new(),
            has_negative: false,
            mapped: Some(MappedReader {
                map,
                width,
                term_num,
                ivt_prefix_at,
                ivt_block_ids_at,
                ivt_max_at,
                ivt_len,
                block_num,
                offsets_at,
                data_start,
                doc_ids_at,
                doc_num,
                meta: OnceLock::new(),
            }),
        })
    }

    /// The same parse, over bytes the caller already holds.
    ///
    /// The parse produces owned flat tables, so the returned reader does not
    /// borrow `bytes`: a caller may drop them.
    pub fn from_bytes(bytes: &[u8], width: IdxWidth) -> Result<Self, FormatError> {
        let map = bytes;
        let mut cur = Cursor { buf: map, at: 0 };
        let term_num_u64 = cur.u64_aligned()?;
        let term_num = usize::try_from(term_num_u64)
            .map_err(|_| FormatError::Invalid(format!("term_num too large: {term_num_u64}")))?;
        // Reserve space in the file for the reference's kth arrays; our
        // thresholds are recomputed from the postings on load.
        cur.skip_aligned(
            4,
            term_num
                .checked_mul(4)
                .ok_or_else(|| FormatError::Invalid(format!("term_num overflow: {term_num}")))?,
        )?;
        cur.skip_aligned(
            4,
            term_num
                .checked_mul(4)
                .ok_or_else(|| FormatError::Invalid(format!("term_num overflow: {term_num}")))?,
        )?;
        let mut term_block_starts = Vec::with_capacity(term_num + 1);
        for _ in 0..=term_num {
            let v = cur.u64_aligned()?;
            let v = u32::try_from(v)
                .map_err(|_| FormatError::Invalid(format!("IVT prefix too large: {v}")))?;
            term_block_starts.push(v);
        }
        let sum = *term_block_starts.last().unwrap_or(&0) as usize;
        let ivt_block_ids = cur.i32s_aligned(sum)?;
        let ivt_max_scores = cur.f32s_aligned(sum)?;
        let block_size = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("block_size too large".into()))?;
        let block_num = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("block_num too large".into()))?;
        let offsets = cur.u64s_aligned(block_num + 1)?;
        let data_start = cur.at;

        let mut block_term_starts = Vec::with_capacity(block_num + 1);
        block_term_starts.push(0u32);
        let mut term_ids: Vec<i32> = Vec::new();
        let mut term_post_starts: Vec<u32> = Vec::new();
        let mut post_offsets: Vec<u8> = Vec::new();
        let mut post_values: Vec<f32> = Vec::new();
        let mut block_abs_max = Vec::with_capacity(block_num);
        let mut has_negative = false;
        let mut thresholds = ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS);

        for &offset in offsets.iter().take(block_num) {
            let mut bc = Cursor {
                buf: map,
                at: data_start + offset as usize,
            };
            let terms = usize::try_from(bc.u64_aligned()?)
                .map_err(|_| FormatError::Invalid("block term count too large".into()))?;
            let term_prefix = bc.u64s_aligned(terms + 1)?;
            let ids = bc.terms_aligned(width, terms)?;
            let total = *term_prefix.last().unwrap_or(&0) as usize;
            let offs = bc.bytes(total)?;
            let vals = bc.f32s_aligned(total)?;
            let mut block_max_abs = 0.0f32;
            for t in 0..terms {
                let term = ids[t];
                let lo = term_prefix[t] as usize;
                let hi = term_prefix[t + 1] as usize;
                term_ids.push(term);
                term_post_starts.push(post_offsets.len() as u32);
                for j in lo..hi {
                    let v = vals[j];
                    if v < 0.0 {
                        has_negative = true;
                    }
                    block_max_abs = block_max_abs.max(v.abs());
                    post_offsets.push(offs[j]);
                    post_values.push(v);
                }
                if term >= 0 {
                    thresholds.observe_slice(term as u32, &vals[lo..hi]);
                }
            }
            block_abs_max.push(block_max_abs);
            block_term_starts.push(term_ids.len() as u32);
        }
        term_post_starts.push(post_offsets.len() as u32);

        cur.at = data_start + offsets[block_num] as usize;
        let doc_num = usize::try_from(cur.u64_aligned()?)
            .map_err(|_| FormatError::Invalid("doc_num too large".into()))?;
        let doc_ids = cur.u32s_aligned(doc_num)?;

        let term_thresholds = TermThresholds::from_map(thresholds.finish(), term_num);

        Ok(Self {
            block_size,
            term_block_starts,
            ivt_block_ids,
            ivt_max_scores,
            term_num,
            term_thresholds,
            block_term_starts,
            term_ids,
            term_post_starts,
            post_offsets,
            post_values,
            block_abs_max: if has_negative {
                block_abs_max
            } else {
                Vec::new()
            },
            doc_ids,
            has_negative,
            mapped: None,
        })
    }

    /// Resident heap size estimate (bytes), used by the materialization
    /// budget. For mapped readers the posting pages are page cache, not heap;
    /// only the metadata and `doc_ids` are counted.
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.term_block_starts.capacity() * 4
            + self.ivt_block_ids.capacity() * 4
            + self.ivt_max_scores.capacity() * 4
            + self.term_thresholds.heap_bytes()
            + self.block_term_starts.capacity() * 4
            + self.term_ids.capacity() * 4
            + self.term_post_starts.capacity() * 4
            + self.post_offsets.capacity()
            + self.post_values.capacity() * 4
            + self.block_abs_max.capacity() * 4
            + self.doc_ids.capacity() * 4
            + self.mapped.as_ref().map_or(0, MappedReader::heap_bytes)
    }

    /// Safe k-th lower bound for a term at this `topk`. Zero when no bound is
    /// available (e.g. `topk > 100`).
    fn kth(&self, topk: usize, term: usize) -> f32 {
        let Some(th) = self.term_thresholds.get(term) else {
            return 0.0;
        };
        match topk {
            0 => 0.0,
            1 => th[0],
            2..=10 => th[1],
            11..=100 => th[2],
            _ => 0.0,
        }
    }

    pub fn doc_count(&self) -> usize {
        match &self.mapped {
            Some(mapped) => mapped.doc_num,
            None => self.doc_ids.len(),
        }
    }

    /// Reconstructs the per-document sparse entries from the forward blocks
    /// (row ids are the image's `doc_ids`). Used by the SMVE cold-start loader
    /// so a persisted SMVE chunk restores its in-memory index without re-reading
    /// or re-projecting the tensor column.
    pub fn decode_sparse_docs(&self) -> Vec<SparseDoc> {
        let count = self.doc_count();
        let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); count];
        if let Some(mapped) = &self.mapped {
            let bytes = mapped.bytes();
            for block in 0..mapped.block_num {
                let Some(layout) = mapped.block_layout(block) else {
                    continue;
                };
                let base = block * self.block_size;
                for t in 0..layout.terms {
                    let Some(term) = read_term_le(
                        bytes,
                        layout.ids_at + t * layout.term_size,
                        layout.term_size,
                    ) else {
                        break;
                    };
                    let lo = read_u64_le(bytes, layout.prefix_at + t * 8).unwrap_or(0) as usize;
                    let hi =
                        read_u64_le(bytes, layout.prefix_at + (t + 1) * 8).unwrap_or(0) as usize;
                    let hi = hi.min(layout.total);
                    for j in lo.min(hi)..hi {
                        let Some(offset) = bytes.get(layout.offs_at + j).map(|v| *v as usize)
                        else {
                            break;
                        };
                        let Some(value) = read_f32_le(bytes, layout.vals_at + j * 4) else {
                            break;
                        };
                        let doc = base + offset;
                        if let Some(slot) = entries.get_mut(doc) {
                            slot.push((term, value));
                        }
                    }
                }
            }
        } else {
            let block_num = self.block_term_starts.len().saturating_sub(1);
            for block in 0..block_num {
                let term_start = self.block_term_starts[block] as usize;
                let term_end = self.block_term_starts[block + 1] as usize;
                let base = block * self.block_size;
                for ti in term_start..term_end {
                    let term = self.term_ids[ti];
                    let ps = self.term_post_starts[ti] as usize;
                    let pe = self.term_post_starts[ti + 1] as usize;
                    for p in ps..pe {
                        let doc = base + usize::from(self.post_offsets[p]);
                        if let Some(slot) = entries.get_mut(doc) {
                            slot.push((term, self.post_values[p]));
                        }
                    }
                }
            }
        }
        entries
            .into_iter()
            .enumerate()
            .map(|(index, values)| {
                (
                    u64::from(self.doc_id_at(index).unwrap_or(index as u32)),
                    values,
                )
            })
            .collect()
    }

    /// True when this reader is backed by the mapped file rather than the
    /// transient flat tables built from an in-memory image.
    pub fn is_mapped(&self) -> bool {
        self.mapped.is_some()
    }

    pub fn search_workspace_bytes(&self, query_terms: usize, topk: usize) -> usize {
        index::sparse::search_workspace_bytes(query_terms, topk, self.doc_count(), self.block_size)
    }

    /// The **first** document id the chunk holds.
    ///
    /// `ChunkIndexMetaInfo::base_row_id_` is this value, not the segment's base:
    /// a segment dumped twice has two chunks and the second starts where the
    /// first ended (`BMPIndexInMem::GetChunkIndexMetaInfo`).
    pub fn first_doc(&self) -> u32 {
        match &self.mapped {
            Some(mapped) => mapped.doc_id(0).unwrap_or(0),
            None => self.doc_ids.first().copied().unwrap_or(0),
        }
    }

    /// Document id at plain index `index` within the chunk.
    pub fn doc_id_at(&self, index: usize) -> Option<u32> {
        match &self.mapped {
            Some(mapped) => mapped.doc_id(index),
            None => self.doc_ids.get(index).copied(),
        }
    }

    /// Visits every document id the chunk holds, ascending.
    ///
    /// A BMP image stores one entry per row that **has postings**, so its
    /// document ids are not a contiguous span: a `NULL` sparse cell between two
    /// stored rows leaves a hole (`first_doc`/`doc_count` would claim the span
    /// covers it). Coverage has to be judged on these ids, not on
    /// `[first_doc, first_doc + doc_count)`. On a mapped reader the ids stay in
    /// the page cache instead of a heap `Vec`.
    pub fn for_each_doc_id(&self, mut visit: impl FnMut(u32)) {
        match &self.mapped {
            Some(mapped) => {
                for i in 0..mapped.doc_num {
                    if let Some(id) = mapped.doc_id(i) {
                        visit(id);
                    }
                }
            }
            None => {
                for &id in &self.doc_ids {
                    visit(id);
                }
            }
        }
    }

    /// `BMPAlgBase::SearchKnn`: `beta` term selection, threshold from the k-th
    /// posting score, block bounds, exact block scoring, and `alpha` early stop.
    pub fn search(
        &self,
        query: &[(i32, f32)],
        topk: usize,
        options: BmpSearchOptions,
    ) -> Vec<(usize, f32)> {
        self.search_impl(query, topk, options, |_| true, false)
    }

    /// [`Self::search`] with a per-document filter (`BMPAlgBase::SearchKnn`
    /// with `Filter`): only document ids where `allow(doc_id)` is true are
    /// scored into the result heap.
    pub fn search_filtered<F>(
        &self,
        query: &[(i32, f32)],
        topk: usize,
        options: BmpSearchOptions,
        mut allow: F,
    ) -> Vec<(usize, f32)>
    where
        F: FnMut(usize) -> bool,
    {
        // The k-th threshold is computed over all documents, so a filter that
        // drops the documents attaining it must not prune blocks. Filtered
        // searches run without an initial threshold and get their pruning from
        // the filter-aware heap minimum once top-k is full.
        self.search_impl(query, topk, options, &mut allow, true)
    }

    fn search_impl<F>(
        &self,
        query: &[(i32, f32)],
        topk: usize,
        options: BmpSearchOptions,
        mut allow: F,
        filtered: bool,
    ) -> Vec<(usize, f32)>
    where
        F: FnMut(usize) -> bool,
    {
        if let Some(mapped) = &self.mapped {
            return search_mapped(
                mapped,
                self.block_size,
                query,
                topk,
                options,
                &mut allow,
                filtered,
            );
        }
        if topk == 0 || self.doc_ids.is_empty() {
            return Vec::new();
        }
        let topk = topk.min(self.doc_ids.len());
        let block_num = self.block_term_starts.len().saturating_sub(1);
        if block_num == 0 {
            return Vec::new();
        }

        // `beta < 1` keeps only the strongest `ceil(nnz * beta)` query terms,
        // then restores index order (`bmp_alg.cppm:67-80`).
        let mut q: Vec<(i32, f32)> = query.to_vec();
        if options.beta < 1.0 {
            let keep = ((query.len() as f32) * options.beta).ceil() as usize;
            q.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            q.truncate(keep.max(1));
        }
        q.sort_by_key(|(term, _)| *term);
        // Merge duplicate query terms so scoring (one weight per block term)
        // accumulates their sum.
        let mut merged: Vec<(i32, f32)> = Vec::with_capacity(q.len());
        for (term, value) in q {
            match merged.last_mut() {
                Some(last) if last.0 == term => last.1 += value,
                _ => merged.push((term, value)),
            }
        }
        let q = merged;

        let mut bounds = vec![0.0f32; block_num];
        let mut threshold = 0.0f32;
        let threshold_allowed =
            !self.has_negative && !filtered && q.iter().all(|(_, q_score)| *q_score >= 0.0);
        if self.has_negative {
            // On-disk block maxima written by the reference are `max`, not
            // `max(|v|)`, which is not a safe bound when values can be
            // negative. Use the fresh per-block absolute maximum instead.
            let q_abs: f32 = q.iter().map(|(_, q_score)| q_score.abs()).sum();
            if q_abs > 0.0 {
                for (b, bound) in bounds.iter_mut().enumerate() {
                    *bound = q_abs * self.block_abs_max.get(b).copied().unwrap_or(0.0);
                }
            }
        } else {
            let term_num = self.term_num;
            for &(term, q_score) in &q {
                if term < 0 {
                    continue;
                }
                let term = term as usize;
                if term >= term_num {
                    continue;
                }
                let start = self.term_block_starts[term] as usize;
                let end = self.term_block_starts[term + 1] as usize;
                if threshold_allowed {
                    threshold = threshold.max(q_score * self.kth(topk, term));
                }
                let abs_q = q_score.abs();
                for i in start..end {
                    let block = self.ivt_block_ids[i];
                    if block >= 0 && (block as usize) < block_num {
                        bounds[block as usize] += abs_q * self.ivt_max_scores[i];
                    }
                }
            }
        }

        let cutoff = if threshold > 0.0 {
            threshold * (1.0 - 1e-6)
        } else {
            0.0
        };
        let blocks: Vec<BlockOrder> = bounds
            .iter()
            .enumerate()
            .filter(|(_, b)| **b > 0.0 && **b >= cutoff)
            .map(|(i, b)| BlockOrder(*b, i))
            .collect();
        let mut order: BinaryHeap<BlockOrder> = BinaryHeap::from(blocks);

        let mut best: BinaryHeap<std::cmp::Reverse<HeapOrd>> = BinaryHeap::new();
        let mut scores = vec![0.0f32; self.block_size];
        while let Some(BlockOrder(ub, block)) = order.pop() {
            scores.fill(0.0);
            let term_start = self.block_term_starts[block] as usize;
            let term_end = self.block_term_starts[block + 1] as usize;
            let u = term_end - term_start;
            if q.len().saturating_mul(8) < u {
                let block_terms = &self.term_ids[term_start..term_end];
                for &(term, q_score) in &q {
                    let Ok(off) = block_terms.binary_search(&term) else {
                        continue;
                    };
                    let ti = term_start + off;
                    let ps = self.term_post_starts[ti] as usize;
                    let pe = self.term_post_starts[ti + 1] as usize;
                    for p in ps..pe {
                        let off = self.post_offsets[p] as usize;
                        if let Some(slot) = scores.get_mut(off) {
                            *slot += q_score * self.post_values[p];
                        }
                    }
                }
            } else {
                let mut qi = 0usize;
                for ti in term_start..term_end {
                    let term = self.term_ids[ti];
                    while qi < q.len() && q[qi].0 < term {
                        qi += 1;
                    }
                    if qi == q.len() {
                        break;
                    }
                    if q[qi].0 == term {
                        let q_score = q[qi].1;
                        let ps = self.term_post_starts[ti] as usize;
                        let pe = self.term_post_starts[ti + 1] as usize;
                        for p in ps..pe {
                            let off = self.post_offsets[p] as usize;
                            if let Some(slot) = scores.get_mut(off) {
                                *slot += q_score * self.post_values[p];
                            }
                        }
                    }
                }
            }
            let base = block * self.block_size;
            for (off, &score) in scores.iter().enumerate() {
                let doc = base + off;
                if doc < self.doc_ids.len() {
                    let doc_id = self.doc_ids[doc] as usize;
                    if allow(doc_id) {
                        push_topk(&mut best, score, doc_id, topk);
                    }
                }
            }
            if best.len() == topk {
                let min = best.peek().map(|x| (x.0).0).unwrap_or(0.0);
                if ub * options.alpha < min * (1.0 - 1e-6) {
                    break;
                }
            }
        }

        // Zero-bound blocks were skipped above; if the heap is still short,
        // fill with their zero-score rows in document order.
        if best.len() < topk {
            let mut full = false;
            for (block, &bound) in bounds.iter().enumerate() {
                if bound > 0.0 {
                    continue;
                }
                let base = block * self.block_size;
                for off in 0..self.block_size {
                    let doc = base + off;
                    if doc >= self.doc_ids.len() {
                        break;
                    }
                    let doc_id = self.doc_ids[doc] as usize;
                    if allow(doc_id) {
                        push_topk(&mut best, 0.0, doc_id, topk);
                        if best.len() == topk {
                            full = true;
                            break;
                        }
                    }
                }
                if full {
                    break;
                }
            }
        }

        // `use_tail` scores the not-yet-finalized tail (`GetScoresTail`). A
        // built index has already turned its tail into the last block (the
        // writer pads it to `block_size`), so there is nothing left to score.
        let _ = options.use_tail;

        let mut out: Vec<(usize, f32)> = best.into_iter().map(|r| ((r.0).1, (r.0).0)).collect();
        // Keep `Reverse` wrapper around the comparator used by BmpAlg/HeapOrd
        // so ties prefer the lower document id.
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }
}

/// Search a memory-mapped BMP image without materializing its posting tables.
/// Semantics match the flat reader: `beta` term selection, safe k-th threshold
/// (non-negative data/query and unfiltered only), `|q| * max_abs` block bounds,
/// alpha early stop, zero-bound fill.
#[allow(clippy::too_many_arguments)]
fn search_mapped<F>(
    mapped: &MappedReader,
    block_size: usize,
    query: &[(i32, f32)],
    topk: usize,
    options: BmpSearchOptions,
    allow: &mut F,
    filtered: bool,
) -> Vec<(usize, f32)>
where
    F: FnMut(usize) -> bool,
{
    if topk == 0 || mapped.doc_num == 0 || mapped.block_num == 0 || block_size == 0 {
        return Vec::new();
    }
    let topk = topk.min(mapped.doc_num);
    let bytes = mapped.bytes();
    let block_num = mapped.block_num;
    let meta = mapped.metadata();

    let mut q: Vec<(i32, f32)> = query.to_vec();
    if options.beta < 1.0 {
        let keep = ((query.len() as f32) * options.beta).ceil() as usize;
        q.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        q.truncate(keep.max(1));
    }
    q.sort_by_key(|(term, _)| *term);
    let mut merged: Vec<(i32, f32)> = Vec::with_capacity(q.len());
    for (term, value) in q {
        match merged.last_mut() {
            Some(last) if last.0 == term => last.1 += value,
            _ => merged.push((term, value)),
        }
    }
    let q = merged;

    let mut bounds = vec![0.0f32; block_num];
    let mut threshold = 0.0f32;
    let threshold_allowed =
        !meta.has_negative && !filtered && q.iter().all(|(_, q_score)| *q_score >= 0.0);
    if meta.has_negative {
        let q_abs: f32 = q.iter().map(|(_, q_score)| q_score.abs()).sum();
        if q_abs > 0.0 {
            for (b, bound) in bounds.iter_mut().enumerate() {
                *bound = q_abs * meta.block_abs_max.get(b).copied().unwrap_or(0.0);
            }
        }
    } else {
        for &(term, q_score) in &q {
            if term < 0 {
                continue;
            }
            let term = term as usize;
            if term >= mapped.term_num {
                continue;
            }
            let start = read_u64_le(bytes, mapped.ivt_prefix_at + term * 8)
                .map(|v| v as usize)
                .unwrap_or(0);
            let end = read_u64_le(bytes, mapped.ivt_prefix_at + (term + 1) * 8)
                .map(|v| v as usize)
                .unwrap_or(0)
                .min(mapped.ivt_len);
            if start >= end || start >= mapped.ivt_len {
                continue;
            }
            if threshold_allowed {
                threshold = threshold.max(q_score * mapped.kth(topk, term));
            }
            let abs_q = q_score.abs();
            for i in start..end {
                let Some(block) = read_i32_le(bytes, mapped.ivt_block_ids_at + i * 4) else {
                    break;
                };
                let max = read_f32_le(bytes, mapped.ivt_max_at + i * 4).unwrap_or(0.0);
                if block >= 0 && (block as usize) < block_num {
                    bounds[block as usize] += abs_q * max;
                }
            }
        }
    }

    let cutoff = if threshold > 0.0 {
        threshold * (1.0 - 1e-6)
    } else {
        0.0
    };
    let blocks: Vec<BlockOrder> = bounds
        .iter()
        .enumerate()
        .filter(|(_, b)| **b > 0.0 && **b >= cutoff)
        .map(|(i, b)| BlockOrder(*b, i))
        .collect();
    let mut order: BinaryHeap<BlockOrder> = BinaryHeap::from(blocks);

    let mut best: BinaryHeap<std::cmp::Reverse<HeapOrd>> = BinaryHeap::new();
    let mut scores = vec![0.0f32; block_size];
    while let Some(BlockOrder(ub, block)) = order.pop() {
        scores.fill(0.0);
        if let Some(layout) = mapped.block_layout(block) {
            let term_at = |t: usize| {
                read_term_le(
                    bytes,
                    layout.ids_at + t * layout.term_size,
                    layout.term_size,
                )
            };
            if q.len().saturating_mul(8) < layout.terms {
                for &(term, q_score) in &q {
                    let (mut lo, mut hi) = (0usize, layout.terms);
                    let mut found = None;
                    while lo < hi {
                        let mid = (lo + hi) / 2;
                        let Some(mid_term) = term_at(mid) else {
                            break;
                        };
                        match mid_term.cmp(&term) {
                            std::cmp::Ordering::Less => lo = mid + 1,
                            std::cmp::Ordering::Greater => hi = mid,
                            std::cmp::Ordering::Equal => {
                                found = Some(mid);
                                break;
                            }
                        }
                    }
                    let Some(t) = found else {
                        continue;
                    };
                    let ps = read_u64_le(bytes, layout.prefix_at + t * 8).unwrap_or(0) as usize;
                    let pe =
                        read_u64_le(bytes, layout.prefix_at + (t + 1) * 8).unwrap_or(0) as usize;
                    let pe = pe.min(layout.total);
                    for j in ps.min(pe)..pe {
                        let Some(off) = bytes.get(layout.offs_at + j).map(|v| *v as usize) else {
                            break;
                        };
                        let Some(value) = read_f32_le(bytes, layout.vals_at + j * 4) else {
                            break;
                        };
                        if let Some(slot) = scores.get_mut(off) {
                            *slot += q_score * value;
                        }
                    }
                }
            } else {
                let mut qi = 0usize;
                for t in 0..layout.terms {
                    let Some(term) = term_at(t) else {
                        break;
                    };
                    while qi < q.len() && q[qi].0 < term {
                        qi += 1;
                    }
                    if qi == q.len() {
                        break;
                    }
                    if q[qi].0 == term {
                        let q_score = q[qi].1;
                        let lo = read_u64_le(bytes, layout.prefix_at + t * 8).unwrap_or(0) as usize;
                        let hi = read_u64_le(bytes, layout.prefix_at + (t + 1) * 8).unwrap_or(0)
                            as usize;
                        let hi = hi.min(layout.total);
                        for j in lo.min(hi)..hi {
                            let Some(off) = bytes.get(layout.offs_at + j).map(|v| *v as usize)
                            else {
                                break;
                            };
                            let Some(value) = read_f32_le(bytes, layout.vals_at + j * 4) else {
                                break;
                            };
                            if let Some(slot) = scores.get_mut(off) {
                                *slot += q_score * value;
                            }
                        }
                    }
                }
            }
            let base = block * block_size;
            for (off, &score) in scores.iter().enumerate() {
                let doc = base + off;
                let Some(doc_id) = mapped.doc_id(doc) else {
                    break;
                };
                if allow(doc_id as usize) {
                    push_topk(&mut best, score, doc_id as usize, topk);
                }
            }
        }
        if best.len() == topk {
            let min = best.peek().map(|x| (x.0).0).unwrap_or(0.0);
            if ub * options.alpha < min * (1.0 - 1e-6) {
                break;
            }
        }
    }

    if best.len() < topk {
        let mut full = false;
        for (block, &bound) in bounds.iter().enumerate() {
            if bound > 0.0 {
                continue;
            }
            let base = block * block_size;
            for off in 0..block_size {
                let doc = base + off;
                let Some(doc_id) = mapped.doc_id(doc) else {
                    break;
                };
                if allow(doc_id as usize) {
                    push_topk(&mut best, 0.0, doc_id as usize, topk);
                    if best.len() == topk {
                        full = true;
                        break;
                    }
                }
            }
            if full {
                break;
            }
        }
    }

    let mut out: Vec<(usize, f32)> = best.into_iter().map(|r| ((r.0).1, (r.0).0)).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// Max-heap order for candidate blocks: largest upper bound first.
#[derive(Clone, Copy, Debug)]
struct BlockOrder(f32, usize);

impl PartialEq for BlockOrder {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == std::cmp::Ordering::Equal && self.1 == other.1
    }
}
impl Eq for BlockOrder {}
impl PartialOrd for BlockOrder {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for BlockOrder {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Equal bounds keep the lower block id first (the stable sort order
        // of the original `bounds` scan), so alpha pruning is deterministic.
        self.0.total_cmp(&other.0).then(other.1.cmp(&self.1))
    }
}

/// `HeapResultHandler::CompareMin`: larger score is better; on a tie the
/// lower document id is better. Wrapped in `Reverse` the heap keeps the worst
/// kept entry on top.
#[derive(Clone, Copy, Debug)]
struct HeapOrd(f32, usize);

impl PartialEq for HeapOrd {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == std::cmp::Ordering::Equal && self.1 == other.1
    }
}
impl Eq for HeapOrd {}
impl PartialOrd for HeapOrd {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapOrd {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0).then(other.1.cmp(&self.1))
    }
}

fn push_topk(
    best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
    score: f32,
    doc: usize,
    topk: usize,
) {
    best.push(std::cmp::Reverse(HeapOrd(score, doc)));
    if best.len() > topk {
        best.pop();
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn align(&mut self, align: usize) {
        while !self.at.is_multiple_of(align) {
            self.at += 1;
        }
    }

    fn u64_aligned(&mut self) -> Result<u64, FormatError> {
        self.align(8);
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn u64s_aligned(&mut self, n: usize) -> Result<Vec<u64>, FormatError> {
        self.align(8);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(u64::from_le_bytes(self.take(8)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn i32s_aligned(&mut self, n: usize) -> Result<Vec<i32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(i32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn f32s_aligned(&mut self, n: usize) -> Result<Vec<f32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(f32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn u32s_aligned(&mut self, n: usize) -> Result<Vec<u32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(u32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn terms_aligned(&mut self, width: IdxWidth, n: usize) -> Result<Vec<i32>, FormatError> {
        self.align(width.size());
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let v = match width {
                IdxWidth::I8 => self.take(1)?[0] as i8 as i32,
                IdxWidth::I16 => i16::from_le_bytes(self.take(2)?.try_into().unwrap()) as i32,
                IdxWidth::I32 => i32::from_le_bytes(self.take(4)?.try_into().unwrap()),
            };
            out.push(v);
        }
        Ok(out)
    }

    fn skip_aligned(&mut self, align: usize, bytes: usize) -> Result<(), FormatError> {
        self.align(align);
        self.take(bytes).map(|_| ())
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        self.take(n)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        let end = self.at.checked_add(n).ok_or(FormatError::Truncated {
            need: usize::MAX,
            got: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(FormatError::Truncated {
                need: end,
                got: self.buf.len(),
            });
        }
        let out = &self.buf[self.at..end];
        self.at = end;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_matches_the_in_memory_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_0.bmp");
        // 40 docs, block size 16 (the reference's BMP_BLOCK_SIZE).
        let docs: Vec<SparseDoc> = (0..40u64)
            .map(|i| {
                let entries = vec![
                    ((i % 5) as i32, 1.0 + (i % 3) as f32),
                    (7, 0.5),
                    (9, (i % 4) as f32),
                ];
                (i, entries)
            })
            .collect();
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 10).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        assert_eq!(reader.doc_count(), 40);
        assert_eq!(reader.block_size, 16);
        let q = vec![(0i32, 1.0f32), (7, 1.0)];
        let hits = reader.search(&q, 5, BmpSearchOptions::default());
        assert!(!hits.is_empty());
        // Every hit must agree with a brute-force dot product.
        for (row, score) in &hits {
            let doc = &docs[*row];
            let exact: f32 = q
                .iter()
                .map(|(t, qv)| {
                    doc.1
                        .iter()
                        .find(|(dt, _)| dt == t)
                        .map(|(_, v)| qv * v)
                        .unwrap_or(0.0)
                })
                .sum();
            assert!(
                (exact - score).abs() < 1e-5,
                "row {row}: {exact} vs {score}"
            );
        }
    }

    #[test]
    fn term_ids_respect_the_declared_width() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_i8.bmp");
        let docs: Vec<SparseDoc> = vec![(0, vec![(3, 1.0)]), (1, vec![(3, 2.0)])];
        write_bmp_file(&path, 16, IdxWidth::I8, &docs, 8).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I8).unwrap();
        let hits = reader.search(&[(3, 1.0)], 2, BmpSearchOptions::default());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 1);
    }

    /// `beta` keeps only `ceil(nnz * beta)` of the strongest query terms, so a
    /// weak term stops contributing (`bmp_alg.cppm:67-80`).
    #[test]
    fn beta_keeps_the_strongest_query_terms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_beta.bmp");
        // Doc 0 matches the strong term, doc 1 the weak one.
        let docs: Vec<SparseDoc> = vec![(0, vec![(1, 1.0)]), (1, vec![(2, 1.0)])];
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let query = vec![(1i32, 10.0f32), (2, 1.0)];
        let all = reader.search(&query, 2, BmpSearchOptions::default());
        assert_eq!(all.iter().map(|(r, _)| *r).collect::<Vec<_>>(), vec![0, 1]);
        assert!((all[0].1 - 10.0).abs() < 1e-6);
        assert!((all[1].1 - 1.0).abs() < 1e-6);

        let strong_only = BmpSearchOptions {
            beta: 0.5,
            ..BmpSearchOptions::default()
        };
        let hits = reader.search(&query, 2, strong_only);
        assert_eq!(hits.len(), 2);
        assert!((hits[0].1 - 10.0).abs() < 1e-6);
        // The weak term no longer scores: doc 1 falls back to 0.
        assert!((hits[1].1 - 0.0).abs() < 1e-6);
    }

    /// The block threshold is the posting's stored k-th score, which is 0 for
    /// an index that was never optimized. A block whose bound is lower than
    /// another block's single-term maximum must still be scored, or its rows
    /// drop out of the top-k.
    #[test]
    fn the_kth_threshold_keeps_every_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_threshold.bmp");
        // Block 0: doc 0 has term 1 -> 10.0. Block 1 starts at doc 16 and has
        // term 2 -> 100.0 on doc 16.
        let mut docs: Vec<SparseDoc> = (0..16).map(|i| (i, vec![(1, 10.0)])).collect();
        docs.push((16, vec![(2, 100.0)]));
        docs.extend((17..32).map(|i| (i, vec![(1, 1.0)])));
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let hits = reader.search(&[(1, 1.0), (2, 1.0)], 2, BmpSearchOptions::default());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 16);
        assert!((hits[0].1 - 100.0).abs() < 1e-6);
        // The runner-up lives in the block whose bound (10.0) is below the
        // other block's term maximum (100.0).
        assert_eq!(hits[1].0, 0);
        assert!((hits[1].1 - 10.0).abs() < 1e-6);
    }

    #[test]
    fn search_filtered_excludes_disallowed_docs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_filtered.bmp");
        // Doc 0 has the highest score (100.0), doc 1 has 50.0, doc 2 has 10.0.
        let docs: Vec<SparseDoc> = vec![
            (0, vec![(1, 100.0)]),
            (1, vec![(1, 50.0)]),
            (2, vec![(1, 10.0)]),
        ];
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();

        // Excluding doc 0 should still return top-2 from the remaining allowed docs.
        let hits =
            reader.search_filtered(&[(1, 1.0)], 2, BmpSearchOptions::default(), |doc| doc != 0);
        assert_eq!(hits.iter().map(|(r, _)| *r).collect::<Vec<_>>(), vec![1, 2]);
        assert!((hits[0].1 - 50.0).abs() < 1e-6);
        assert!((hits[1].1 - 10.0).abs() < 1e-6);
    }

    #[test]
    fn signed_scores_match_brute_force() {
        // Negative document values and negative query weights are not valid
        // assumptions of the classic BMP max bound; parsing must fall back to
        // an absolute bound and score the signed dot products exactly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_signed.bmp");
        let docs: Vec<SparseDoc> = vec![
            (0, vec![(0, -10.0), (1, 2.0)]),
            (1, vec![(0, 5.0), (1, -3.0)]),
            (2, vec![(0, -2.0), (1, 4.0)]),
            (3, vec![(0, 1.0), (1, 1.0)]),
            (4, vec![(0, 8.0)]),
            (5, vec![(1, -8.0)]),
        ];
        write_bmp_file(&path, 2, IdxWidth::I32, &docs, 4).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let queries = [
            vec![(0i32, 1.0f32), (1, 1.0)],
            vec![(0, -1.0), (1, -1.0)],
            vec![(0, 2.0), (1, -0.5)],
            vec![(1, 1.0)],
        ];
        for query in &queries {
            let got = reader.search(query, 4, BmpSearchOptions::default());
            let mut exact: Vec<(usize, f32)> = docs
                .iter()
                .map(|(row, entries)| {
                    let score: f32 = query
                        .iter()
                        .map(|&(t, q)| {
                            entries
                                .iter()
                                .find(|(dt, _)| *dt == t)
                                .map(|(_, v)| q * v)
                                .unwrap_or(0.0)
                        })
                        .sum();
                    (*row as usize, score)
                })
                .collect();
            exact.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            exact.truncate(4);
            assert_eq!(got.len(), exact.len(), "query {query:?}: {got:?}");
            for (g, e) in got.iter().zip(&exact) {
                assert!(
                    (g.1 - e.1).abs() < 1e-5,
                    "query {query:?}: {got:?} vs {exact:?}"
                );
                assert_eq!(g.0, e.0, "query {query:?}: {got:?} vs {exact:?}");
            }
        }
    }

    #[test]
    fn filtered_search_keeps_rows_below_the_unfiltered_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_filtered_threshold.bmp");
        let mut docs: Vec<SparseDoc> = (0..16).map(|i| (i, vec![(1, 10.0)])).collect();
        docs.extend((16..32).map(|i| (i, vec![(1, 1.0)])));
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let hits =
            reader.search_filtered(&[(1, 1.0)], 1, BmpSearchOptions::default(), |doc| doc == 16);
        assert_eq!(hits, vec![(16, 1.0)]);
    }

    #[test]
    fn parsed_reader_heap_is_close_to_the_encoded_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_heap.bmp");
        let docs: Vec<SparseDoc> = (0..64u64)
            .map(|i| (i, vec![((i % 8) as i32, 1.0), (8 + (i % 3) as i32, 2.0)]))
            .collect();
        let bytes = encode_bmp(16, IdxWidth::I32, &docs, 16);
        let reader = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
        assert!(
            reader.heap_bytes() <= bytes.len() + 2048,
            "heap {} vs image {}",
            reader.heap_bytes(),
            bytes.len()
        );
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 16).unwrap();
        let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let _ = mapped.search(&[(0, 1.0)], 5, BmpSearchOptions::default());
        assert!(
            mapped.heap_bytes() <= bytes.len() / 2 + 4096,
            "mapped heap {} vs image {}",
            mapped.heap_bytes(),
            bytes.len()
        );
    }

    #[test]
    fn sparse_threshold_table_does_not_pay_for_the_declared_bound() {
        // A chunk declares the column's sparse bound (e.g. 10,000) but uses
        // only a handful of terms: thresholds must not allocate 12 bytes for
        // every empty term.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_sparse_thresholds.bmp");
        let docs: Vec<SparseDoc> = (0..32u64)
            .map(|i| (i, vec![((i % 4) as i32, 1.0 + (i % 5) as f32)]))
            .collect();
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 10_000).unwrap();
        let flat = BmpReader::from_bytes(&std::fs::read(&path).unwrap(), IdxWidth::I32).unwrap();
        assert!(
            matches!(flat.term_thresholds, TermThresholds::Sparse(_)),
            "few present terms must use the sparse threshold table"
        );
        assert!(
            flat.term_thresholds.heap_bytes() <= 64 * size_of::<(u32, [f32; 3])>(),
            "thresholds {} bytes",
            flat.term_thresholds.heap_bytes()
        );
        let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let _ = mapped.search(&[(0, 1.0)], 4, BmpSearchOptions::default());
        assert!(matches!(
            mapped.mapped.as_ref().unwrap().metadata().term_thresholds,
            TermThresholds::Sparse(_)
        ));
        assert_eq!(
            flat.search(&[(0, 1.0)], 4, BmpSearchOptions::default()),
            mapped.search(&[(0, 1.0)], 4, BmpSearchOptions::default())
        );
    }

    #[test]
    fn mapped_reader_matches_the_flat_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_mapped_eq.bmp");
        let docs: Vec<SparseDoc> = (0..120u64)
            .map(|i| {
                (
                    i,
                    vec![
                        ((i % 11) as i32, ((i % 7) as f32) - 2.0),
                        (11 + (i % 5) as i32, ((i % 4) as f32) * 0.5),
                    ],
                )
            })
            .collect();
        write_bmp_file(&path, 16, IdxWidth::I32, &docs, 16).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let flat = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
        let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let queries = [
            vec![(0, 1.0), (1, 0.5)],
            vec![(3, -1.0), (4, 2.0)],
            vec![(11, 0.25)],
            vec![],
        ];
        for query in &queries {
            for topk in [1, 5, 20] {
                let a = flat.search(query, topk, BmpSearchOptions::default());
                let b = mapped.search(query, topk, BmpSearchOptions::default());
                assert_eq!(a, b, "query {query:?} topk {topk}");
                let a =
                    flat.search_filtered(query, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
                let b = mapped
                    .search_filtered(query, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
                assert_eq!(a, b, "filtered query {query:?} topk {topk}");
            }
        }
    }
}
