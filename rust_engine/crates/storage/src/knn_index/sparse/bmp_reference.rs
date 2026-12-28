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

//! The reference's BMP image layout (`BMPAlg::SaveToPtr` / `LoadFromPtr`).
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
//!       u64 block_offsets[block_num + 1]   (aligned 8, relative to data start)
//!       per block: u64 term_num            (aligned 8)
//!                  u64 term_prefix[term_num + 1] (aligned 8)
//!                  I term_ids[term_num]    (aligned to sizeof(I))
//!                  u8 offsets[sum]         (aligned 1)
//!                  f32 values[sum]         (aligned 4)
//! docs: u64 doc_num                        (aligned 8)
//!       u32 doc_ids[doc_num]               (aligned 4)
//! ```
//!
//! Alignment is relative to the start of the image (the reference's heap buffer
//! is 16-byte aligned, so its pointer alignment equals the offset alignment).
//! Writers of chunk files use this layout so the reference can read them; the
//! quantized `bmp` image remains for in-process temporary indexes.

use super::bmp::{IdxWidth, SparseDocAccess};
use crate::format::FormatError;

fn width_bytes(width: IdxWidth) -> usize {
    match width {
        IdxWidth::I8 => 1,
        IdxWidth::I16 => 2,
        IdxWidth::I32 => 4,
    }
}

struct AlignedWriter {
    buf: Vec<u8>,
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
        self.pad(width_bytes(width));
        for v in vs {
            match width {
                IdxWidth::I8 => self.buf.push(*v as i8 as u8),
                IdxWidth::I16 => self.buf.extend_from_slice(&(*v as i16).to_le_bytes()),
                IdxWidth::I32 => self.buf.extend_from_slice(&v.to_le_bytes()),
            }
        }
    }
}

type BlockTerms = Vec<(i32, Vec<(u8, f32)>)>;

/// Incremental builder for the reference BMP layout. Documents are consumed in
/// row order and one block is finalized at a time, so merge/optimize can feed
/// decoded chunks without retaining them as `Vec<Vec<...>>`.
pub(super) struct ReferenceEncoder {
    block_size: usize,
    term_num: usize,
    pending_docs: usize,
    pending: Vec<(i32, u8, f32)>,
    doc_ids: Vec<u32>,
    blocks: Vec<BlockTerms>,
    term_blocks: Vec<Vec<(i32, f32)>>,
}

impl ReferenceEncoder {
    pub(super) fn new(block_size: usize, term_num: usize) -> Self {
        Self {
            block_size: block_size.max(1),
            term_num,
            pending_docs: 0,
            pending: Vec::new(),
            doc_ids: Vec::new(),
            blocks: Vec::new(),
            term_blocks: vec![Vec::new(); term_num],
        }
    }

    pub(super) fn push_doc<I>(&mut self, row_id: u64, entries: I)
    where
        I: IntoIterator<Item = (i32, f32)>,
    {
        let offset = self.pending_docs as u8;
        for (term, value) in entries {
            if term < 0 || term as usize >= self.term_num {
                continue;
            }
            self.pending.push((term, offset, value));
        }
        self.doc_ids.push(row_id as u32);
        self.pending_docs += 1;
        if self.pending_docs == self.block_size {
            self.flush_block();
        }
    }

    fn flush_block(&mut self) {
        let block = self.blocks.len();
        let mut triples = std::mem::take(&mut self.pending);
        self.pending_docs = 0;
        // The reference's `TailFwd::ToBlockFwd`: stable sort on the term id, so
        // a term's rows stay in document order.
        triples.sort_unstable_by_key(|(term, offset, _)| (*term, *offset));
        let mut terms: BlockTerms = Vec::new();
        for (term, offset, value) in triples {
            match terms.last_mut() {
                Some((last, rows)) if *last == term => rows.push((offset, value)),
                _ => terms.push((term, vec![(offset, value)])),
            }
        }
        for (term, rows) in &terms {
            let max = rows
                .iter()
                .map(|(_, value)| *value)
                .fold(f32::NEG_INFINITY, f32::max);
            self.term_blocks[*term as usize].push((block as i32, max));
        }
        self.blocks.push(terms);
    }

    pub(super) fn finish(mut self, width: IdxWidth) -> Vec<u8> {
        if self.pending_docs > 0 {
            self.flush_block();
        }
        encode_blocks(
            self.block_size,
            self.term_num,
            width,
            &self.blocks,
            &self.term_blocks,
            &self.doc_ids,
        )
    }
}

pub(super) fn encode_reference<T: SparseDocAccess>(
    block_size: usize,
    width: IdxWidth,
    docs: &[T],
    term_num: usize,
) -> Vec<u8> {
    let mut encoder = ReferenceEncoder::new(block_size, term_num);
    for doc in docs {
        encoder.push_doc(doc.row_id(), (0..doc.entry_len()).map(|i| doc.entry_at(i)));
    }
    encoder.finish(width)
}

/// Encodes `docs` into the reference layout in the document order given by
/// `order` (a permutation of `0..docs.len()`). `doc_ids` is permuted together
/// with the forward vectors, so every internal position still maps to its
/// original row id. Used by opt-in document reordering (`bp_reorder`).
pub(super) fn encode_reference_order<T: SparseDocAccess>(
    block_size: usize,
    width: IdxWidth,
    docs: &[T],
    order: &[usize],
    term_num: usize,
) -> Vec<u8> {
    let mut encoder = ReferenceEncoder::new(block_size, term_num);
    for &i in order {
        let doc = &docs[i];
        encoder.push_doc(doc.row_id(), (0..doc.entry_len()).map(|k| doc.entry_at(k)));
    }
    encoder.finish(width)
}

fn encode_blocks(
    block_size: usize,
    term_num: usize,
    width: IdxWidth,
    blocks: &[BlockTerms],
    term_blocks: &[Vec<(i32, f32)>],
    doc_ids: &[u32],
) -> Vec<u8> {
    let block_num = blocks.len();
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
    for entry in term_blocks {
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
    let block_bytes = |terms: &BlockTerms, base: usize| -> Vec<u8> {
        let mut bw = AlignedWriter::new_at(base);
        let mut prefix: Vec<u64> = Vec::with_capacity(terms.len() + 1);
        prefix.push(0);
        let mut ids: Vec<i32> = Vec::with_capacity(terms.len());
        let mut offs: Vec<u8> = Vec::new();
        let mut vals: Vec<f32> = Vec::new();
        for (term, rows) in terms {
            ids.push(*term);
            for (offset, value) in rows {
                offs.push(*offset);
                vals.push(*value);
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
    for terms in blocks {
        let at = data_start + offsets.last().copied().unwrap_or(0) as usize;
        let bytes = block_bytes(terms, at);
        offsets.push(offsets.last().copied().unwrap_or(0) + bytes.len() as u64);
        rendered.push(bytes);
    }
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
    w.u64(doc_ids.len() as u64);
    w.pad(4);
    for id in doc_ids {
        w.buf.extend_from_slice(&id.to_le_bytes());
    }
    w.buf
}

/// The flat tables a reference image decodes into.
pub(super) struct ReferenceTables {
    pub block_size: usize,
    pub term_num: usize,
    pub kths: Vec<i32>,
    pub kth_scores: Vec<f32>,
    pub term_block_starts: Vec<u32>,
    pub ivt_block_ids: Vec<i32>,
    pub ivt_max_scores: Vec<f32>,
    pub block_term_starts: Vec<u32>,
    pub term_ids: Vec<i32>,
    pub term_post_starts: Vec<u32>,
    pub block_post_starts: Vec<u32>,
    pub post_offsets: Vec<u8>,
    pub post_values: Vec<f32>,
    pub block_abs_max: Vec<f32>,
    pub doc_ids: Vec<u32>,
    pub has_negative: bool,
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

    fn u64(&mut self) -> Result<u64, FormatError> {
        self.align(8);
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn u64s(&mut self, n: usize) -> Result<Vec<u64>, FormatError> {
        self.align(8);
        let mut out = Vec::with_capacity(n.min(self.buf.len()));
        for _ in 0..n {
            out.push(u64::from_le_bytes(self.take(8)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn i32s(&mut self, n: usize) -> Result<Vec<i32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n.min(self.buf.len()));
        for _ in 0..n {
            out.push(i32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn f32s(&mut self, n: usize) -> Result<Vec<f32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n.min(self.buf.len()));
        for _ in 0..n {
            out.push(f32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn u32s(&mut self, n: usize) -> Result<Vec<u32>, FormatError> {
        self.align(4);
        let mut out = Vec::with_capacity(n.min(self.buf.len()));
        for _ in 0..n {
            out.push(u32::from_le_bytes(self.take(4)?.try_into().unwrap()));
        }
        Ok(out)
    }

    fn terms(&mut self, width: IdxWidth, n: usize) -> Result<Vec<i32>, FormatError> {
        self.align(width_bytes(width));
        let mut out = Vec::with_capacity(n.min(self.buf.len()));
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

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        self.take(n)
    }
}

fn checked_len(value: u64, bytes: &[u8]) -> Result<usize, FormatError> {
    let n = usize::try_from(value)
        .map_err(|_| FormatError::Invalid("BMP length overflows usize".into()))?;
    if n > bytes.len() {
        return Err(FormatError::Truncated {
            need: n,
            got: bytes.len(),
        });
    }
    Ok(n)
}

pub(super) fn parse_reference(
    bytes: &[u8],
    width: IdxWidth,
) -> Result<ReferenceTables, FormatError> {
    let mut cur = Cursor { buf: bytes, at: 0 };
    let term_num = checked_len(cur.u64()?, bytes)?;
    let kths = cur.i32s(term_num)?;
    let kth_scores = cur.f32s(term_num)?;
    let prefix = cur.u64s(term_num + 1)?;
    let sum = *prefix.last().unwrap_or(&0) as usize;
    if sum > bytes.len() {
        return Err(FormatError::Truncated {
            need: sum,
            got: bytes.len(),
        });
    }
    let block_ids = cur.i32s(sum)?;
    let max_scores = cur.f32s(sum)?;
    let term_block_starts: Vec<u32> = prefix
        .iter()
        .map(|v| {
            u32::try_from(*v).map_err(|_| FormatError::Invalid("BMP ivt prefix overflow".into()))
        })
        .collect::<Result<_, _>>()?;
    if term_block_starts.windows(2).any(|w| w[0] > w[1]) || block_ids.len() < sum {
        return Err(FormatError::Invalid("BMP ivt prefix order".into()));
    }
    let block_size = checked_len(cur.u64()?, bytes)?;
    let block_num = checked_len(cur.u64()?, bytes)?;
    let offsets = cur.u64s(block_num + 1)?;
    let data_start = cur.at;
    let mut block_term_starts = Vec::with_capacity(block_num + 1);
    let mut term_ids = Vec::new();
    let mut term_post_starts = Vec::new();
    let mut block_post_starts = Vec::with_capacity(block_num + 1);
    let mut post_offsets = Vec::new();
    let mut post_values = Vec::new();
    let mut block_abs_max = Vec::with_capacity(block_num);
    let mut has_negative = false;
    block_term_starts.push(0);
    block_post_starts.push(0);
    for &offset in offsets.iter().take(block_num) {
        let offset = usize::try_from(offset)
            .map_err(|_| FormatError::Invalid("BMP block offset overflow".into()))?;
        let mut bc = Cursor {
            buf: bytes,
            at: data_start
                .checked_add(offset)
                .ok_or_else(|| FormatError::Invalid("BMP block offset overflow".into()))?,
        };
        let terms = checked_len(bc.u64()?, bytes)?;
        let term_prefix = bc.u64s(terms + 1)?;
        let ids = bc.terms(width, terms)?;
        let total = *term_prefix.last().unwrap_or(&0) as usize;
        if total > bytes.len() {
            return Err(FormatError::Truncated {
                need: total,
                got: bytes.len(),
            });
        }
        let offs = bc.bytes(total)?;
        let vals = bc.f32s(total)?;
        let block_post_start = post_offsets.len();
        let mut abs_max = 0.0f32;
        for t in 0..terms {
            let lo = term_prefix[t] as usize;
            let hi = term_prefix[t + 1] as usize;
            if lo > hi || hi > total {
                return Err(FormatError::Invalid("BMP term prefix order".into()));
            }
            term_ids.push(ids[t]);
            term_post_starts.push((post_offsets.len() - block_post_start) as u32);
            for j in lo..hi {
                let value = vals[j];
                if value < 0.0 {
                    has_negative = true;
                }
                abs_max = abs_max.max(value.abs());
                post_offsets.push(offs[j]);
                post_values.push(value);
            }
        }
        block_term_starts.push(term_ids.len() as u32);
        block_post_starts.push(post_offsets.len() as u32);
        block_abs_max.push(abs_max);
    }
    let end = usize::try_from(offsets[block_num])
        .map_err(|_| FormatError::Invalid("BMP block end overflow".into()))?;
    cur.at = data_start
        .checked_add(end)
        .ok_or_else(|| FormatError::Invalid("BMP block end overflow".into()))?;
    let doc_num = checked_len(cur.u64()?, bytes)?;
    let doc_ids = cur.u32s(doc_num)?;
    Ok(ReferenceTables {
        block_size,
        term_num,
        kths,
        kth_scores,
        term_block_starts,
        ivt_block_ids: block_ids,
        ivt_max_scores: max_scores,
        block_term_starts,
        term_ids,
        term_post_starts,
        block_post_starts,
        post_offsets,
        post_values,
        block_abs_max,
        doc_ids,
        has_negative,
    })
}

/// Byte positions of a reference image's sections, all relative to the start
/// of the BMP image. No posting table is decoded; slices stay in the mmap.
pub(super) struct RefMappedHeader {
    pub block_size: usize,
    pub term_num: usize,
    pub block_num: usize,
    pub doc_num: usize,
    pub term_width: usize,
    pub kth_at: usize,
    pub kth_score_at: usize,
    pub ivt_prefix_at: usize,
    pub ivt_block_ids_at: usize,
    pub ivt_max_scores_at: usize,
    pub ivt_len: usize,
    pub block_offsets_at: usize,
    pub data_start: usize,
    pub doc_ids_at: usize,
}

/// Pre-sliced byte views of one reference block. Built in O(1) after
/// [`map_reference`] validated every block's prefix and extents at open.
pub(super) struct RefBlockSlices<'a> {
    pub term_count: usize,
    /// `u64` prefix entries (little-endian, `term_count + 1` entries).
    pub prefix: &'a [u8],
    pub term_ids: &'a [u8],
    pub offsets: &'a [u8],
    pub values: &'a [u8],
}

#[inline]
fn align_up(mut at: usize, align: usize) -> usize {
    while !at.is_multiple_of(align) {
        at += 1;
    }
    at
}

fn trunc(len: usize, need: usize) -> FormatError {
    FormatError::Truncated { need, got: len }
}

/// Validates a reference image in place and records its section offsets.
/// Touches only headers and the IVT prefix/ids, not posting values, so pages
/// holding forward payloads fault in lazily on query access.
pub(super) fn map_reference(bytes: &[u8], width: IdxWidth) -> Result<RefMappedHeader, FormatError> {
    let len = bytes.len();
    let term_width = width_bytes(width);
    let mut cur = Cursor { buf: bytes, at: 0 };

    let term_num = checked_len(cur.u64()?, bytes)?;
    cur.align(4);
    let kth_at = cur.at;
    cur.take(
        term_num
            .checked_mul(4)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;
    let kth_score_at = cur.at;
    cur.take(
        term_num
            .checked_mul(4)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;

    cur.align(8);
    let ivt_prefix_at = cur.at;
    let prefix_bytes = cur.take(
        (term_num + 1)
            .checked_mul(8)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;
    let mut prev_prefix = 0u64;
    for (i, b) in prefix_bytes.as_chunks::<8>().0.iter().enumerate() {
        let v = u64::from_le_bytes(*b);
        if (i == 0 && v != 0) || (i > 0 && v < prev_prefix) {
            return Err(FormatError::Invalid("BMP ivt prefix order".into()));
        }
        prev_prefix = v;
    }
    let ivt_len = usize::try_from(prev_prefix)
        .map_err(|_| FormatError::Invalid("BMP ivt prefix overflow".into()))?;
    if ivt_len > len {
        return Err(FormatError::Truncated {
            need: ivt_len,
            got: len,
        });
    }
    let ivt_block_ids_at = cur.at;
    cur.take(
        ivt_len
            .checked_mul(4)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;
    let ivt_max_scores_at = cur.at;
    cur.take(
        ivt_len
            .checked_mul(4)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;

    let block_size = checked_len(cur.u64()?, bytes)?;
    if block_size == 0 {
        return Err(FormatError::Invalid("BMP block_size is zero".into()));
    }
    let block_num = checked_len(cur.u64()?, bytes)?;
    let block_offsets_at = cur.at;
    let offsets_bytes = cur.take(
        (block_num + 1)
            .checked_mul(8)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;
    let mut prev_off = 0u64;
    for (i, b) in offsets_bytes.as_chunks::<8>().0.iter().enumerate() {
        let v = u64::from_le_bytes(*b);
        if (i == 0 && v != 0) || (i > 0 && v < prev_off) {
            return Err(FormatError::Invalid("BMP block offset order".into()));
        }
        prev_off = v;
    }
    let data_start = cur.at;
    let last_block_rel = usize::try_from(prev_off)
        .map_err(|_| FormatError::Invalid("BMP block end overflow".into()))?;
    let data_end = data_start
        .checked_add(last_block_rel)
        .ok_or_else(|| trunc(len, usize::MAX))?;
    if data_end > len {
        return Err(trunc(len, data_end));
    }

    for block in 0..block_num {
        let rel_lo =
            u64::from_le_bytes(offsets_bytes[block * 8..block * 8 + 8].try_into().unwrap());
        let rel_hi = u64::from_le_bytes(
            offsets_bytes[(block + 1) * 8..(block + 1) * 8 + 8]
                .try_into()
                .unwrap(),
        );
        let blo = data_start + rel_lo as usize;
        let bhi = data_start + rel_hi as usize;
        // Validate within the full-image coordinates so alignment matches
        // `ReferenceEncoder` / `parse_reference` (image-relative).
        let mut bc = Cursor {
            buf: bytes,
            at: blo,
        };
        let terms_u64 = bc.u64()?;
        if bc.at > bhi {
            return Err(trunc(len, bc.at));
        }
        let terms = checked_len(terms_u64, bytes)?;
        if terms > (bhi - blo) / 8 {
            return Err(trunc(len, blo));
        }
        let tp = bc.u64s(terms + 1)?;
        if bc.at > bhi {
            return Err(trunc(len, bc.at));
        }
        let mut pprev = 0u64;
        for &p in &tp {
            if p < pprev {
                return Err(FormatError::Invalid("BMP term prefix order".into()));
            }
            pprev = p;
        }
        let total = usize::try_from(*tp.last().unwrap_or(&0))
            .map_err(|_| FormatError::Invalid("BMP block postings overflow".into()))?;
        bc.align(term_width);
        bc.take(
            terms
                .checked_mul(term_width)
                .ok_or_else(|| trunc(len, usize::MAX))?,
        )?;
        if bc.at > bhi {
            return Err(trunc(len, bc.at));
        }
        bc.bytes(total)?;
        bc.f32s(total)?;
        if bc.at > bhi {
            return Err(trunc(len, bc.at));
        }
    }

    let doc_cur_pos = data_end;
    let mut dc = Cursor {
        buf: bytes,
        at: doc_cur_pos,
    };
    let doc_num = checked_len(dc.u64()?, bytes)?;
    dc.align(4);
    let doc_ids_at = dc.at;
    dc.take(
        doc_num
            .checked_mul(4)
            .ok_or_else(|| trunc(len, usize::MAX))?,
    )?;

    // Validate IVT block ids now so query bound loops index `bounds` safely.
    let ivt_ids_bytes = &bytes[ivt_block_ids_at..ivt_block_ids_at + ivt_len * 4];
    for b in ivt_ids_bytes.as_chunks::<4>().0 {
        let id = i32::from_le_bytes(*b);
        if id < 0 || id as usize >= block_num {
            return Err(FormatError::Invalid("BMP ivt block id out of range".into()));
        }
    }

    Ok(RefMappedHeader {
        block_size,
        term_num,
        block_num,
        doc_num,
        term_width,
        kth_at,
        kth_score_at,
        ivt_prefix_at,
        ivt_block_ids_at,
        ivt_max_scores_at,
        ivt_len,
        block_offsets_at,
        data_start,
        doc_ids_at,
    })
}

/// Extracts the pre-sliced byte views of `block` (inbounds guaranteed by
/// `map_reference`, with defensive slice checks returning None on corruption).
pub(super) fn ref_block_slices<'a>(
    bytes: &'a [u8],
    header: &RefMappedHeader,
    block: usize,
) -> Option<RefBlockSlices<'a>> {
    if block >= header.block_num {
        return None;
    }
    let rel_lo = read_u64_le_ref(bytes, header.block_offsets_at + block * 8)? as usize;
    let blo = header.data_start.checked_add(rel_lo)?;
    let term_count_pos = align_up(blo, 8);
    let terms = read_u64_le_ref(bytes, term_count_pos)? as usize;
    let prefix_start = term_count_pos + 8;
    let prefix_end = prefix_start.checked_add((terms + 1) * 8)?;
    let prefix = bytes.get(prefix_start..prefix_end)?;
    let total = read_u64_le_ref(bytes, prefix_end - 8)? as usize;
    let terms_at = align_up(prefix_end, header.term_width);
    let terms_end = terms_at.checked_add(terms.checked_mul(header.term_width)?)?;
    let offs_end = terms_end.checked_add(total)?;
    let vals_end = align_up(offs_end, 4).checked_add(total.checked_mul(4)?)?;
    if vals_end > bytes.len() {
        return None;
    }
    Some(RefBlockSlices {
        term_count: terms,
        prefix,
        term_ids: bytes.get(terms_at..terms_end)?,
        offsets: bytes.get(terms_end..offs_end)?,
        values: bytes.get(align_up(offs_end, 4)..vals_end)?,
    })
}

#[inline]
fn read_u64_le_ref(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at.checked_add(8)?)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}
