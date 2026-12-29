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

//! Sparse BMP images: the reference's on-disk layout and an in-process
//! quantized/compressed image (`RBMPQ\0\0\1`).
//!
//! Chunk files written to `idx_{id}/seg_{s}/chunk_{n}.idx` use the reference's
//! `BMPAlg::SaveToPtr` layout (`bmp_reference.rs`), so the reference reads them
//! byte for byte. `encode_bmp` produces the quantized `RBMPQ` image for
//! temporary indexes; `BmpReader` accepts both layouts.
//!
//! Header: magic, block size / term space / block count / doc count / posting
//! count, width flags (u8/u16/f32 scores, u16/u32 term/block ids, post prefix
//! width, signed flag), then 13 u64 section offsets: block term starts, term
//! ids, block-local term post starts, per-block quantization params (base,
//! step, scale, abs max), posting offsets, quantized posting scores, inverted
//! term starts, inverted block ids, normalized block maxima (u8 ceil-safe),
//! document ids, compressed threshold sidecar (delta-varint terms), per-block
//! global posting starts, and an optional fst::Map string term dictionary.
//! Scores use an exact integer grid after a fitting block plan (u8 or u16
//! fixed point); arbitrary floating-point data falls back to lossy u16 unless
//! `INFINITY_BMP_FORCE_U8` explicitly trades precision for memory.

use std::collections::{BinaryHeap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use crate::mapped::MappedFile;

use index::sparse::{
    decode_quant, encode_quant, order_blocks_by_bound, plan_quant, select_query_cut,
    BmpSearchOptions, ThresholdBuilder, THRESHOLD_HEAP_BUDGET_SLOTS,
};

use crate::format::FormatError;

use super::bmp_reference;

/// Width of the sparse index element type (`EmbeddingDataType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdxWidth {
    I8,
    I16,
    I32,
}

/// One document: `(row id, [(term, value)])`, terms sorted ascending.
pub type SparseDoc = (u64, Vec<(i32, f32)>);

/// Upper bound for buffers owned while building a temporary BMP with
/// [`encode_bmp`] and opening it with [`BmpReader::from_bytes`].
pub fn temporary_index_bytes(block_size: usize, docs: &[SparseDoc], term_count: usize) -> usize {
    let blocks = docs.len().div_ceil(block_size.max(1));
    let nonzeros = docs.iter().map(|(_, entries)| entries.len()).sum::<usize>();
    term_count
        .saturating_mul(32)
        .saturating_add(nonzeros.saturating_mul(64))
        .saturating_add(blocks.saturating_mul(128))
        .saturating_add(docs.len().saturating_mul(8))
        .saturating_add(1024)
}

/// Magic + sole format version of the quantized/compressed BMP image.
/// Only version 1 has ever been released; intermediate PR revisions were
/// collapsed before any user-visible BMP chunks existed.
fn threshold_for(th: Option<&[f32; 4]>, topk: usize) -> f32 {
    let Some(th) = th else {
        return 0.0;
    };
    match topk {
        0 => 0.0,
        1 => th[0],
        2..=10 => th[1],
        11..=100 => th[2],
        101..=1000 => th[3],
        _ => 0.0,
    }
}

fn bmp_id_bits(count: usize) -> u8 {
    if count <= usize::from(u16::MAX) + 1 {
        16
    } else {
        32
    }
}

pub const BMP_MAGIC: &[u8; 8] = b"RBMPQ\x00\x00\x01";

/// Number of fixed header bytes before the section table (8 magic + 5 u32 +
/// 4 flag bytes) and the section table itself (13 u64 offsets).
const BMP_HEADER_BYTES: usize = 32 + 13 * 8;

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_aligned(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(8) {
        out.push(0);
    }
}

/// Writes the quantized, compressed BMP image for `docs` (already in row
/// order). Scores are quantized per block to u8 or u16, term/block ids are
/// narrowed to u16 when they fit, and inverted block maxima are stored as
/// normalized u16 fractions of per-block absolute maxima.
pub trait SparseDocAccess {
    fn row_id(&self) -> u64;
    fn entry_len(&self) -> usize;
    fn entry_at(&self, index: usize) -> (i32, f32);
}

impl SparseDocAccess for (u64, Vec<(i32, f32)>) {
    fn row_id(&self) -> u64 {
        self.0
    }
    fn entry_len(&self) -> usize {
        self.1.len()
    }
    fn entry_at(&self, index: usize) -> (i32, f32) {
        self.1[index]
    }
}

impl SparseDocAccess for (u32, Vec<(u32, f32)>) {
    fn row_id(&self) -> u64 {
        u64::from(self.0)
    }
    fn entry_len(&self) -> usize {
        self.1.len()
    }
    fn entry_at(&self, index: usize) -> (i32, f32) {
        let (term, value) = self.1[index];
        (term as i32, value)
    }
}

/// Incremental builder for the reference BMP layout. It consumes documents in
/// row order and flushes one block at a time; merge/optimize can feed chunk rows
/// without first retaining every decoded document.
pub struct BmpStreamEncoder {
    inner: bmp_reference::ReferenceEncoder,
    width: IdxWidth,
}

impl BmpStreamEncoder {
    pub fn new(block_size: usize, term_num: usize, width: IdxWidth) -> Self {
        Self {
            inner: bmp_reference::ReferenceEncoder::new(block_size, term_num),
            width,
        }
    }

    pub fn new_lossless(block_size: usize, term_num: usize, width: IdxWidth) -> Self {
        Self::new(block_size, term_num, width)
    }

    pub fn push_doc<I>(&mut self, row_id: u64, entries: I)
    where
        I: IntoIterator<Item = (i32, f32)>,
    {
        self.inner.push_doc(row_id, entries);
    }

    pub fn finish(self) -> Vec<u8> {
        self.inner.finish(self.width)
    }
}

fn bmp_u32_section(values: &[u32]) -> Vec<u8> {
    let mut sec = Vec::with_capacity(values.len() * 4);
    for v in values {
        push_u32(&mut sec, *v);
    }
    sec
}

fn bmp_wide_id_section(ids: &[u32], bits: u8) -> Vec<u8> {
    let mut sec = Vec::new();
    for &id in ids {
        if bits == 16 {
            sec.extend_from_slice(&(id as u16).to_le_bytes());
        } else {
            push_u32(&mut sec, id);
        }
    }
    sec
}

fn bmp_post_start_section(values: &[u32], post_bits: u8) -> Vec<u8> {
    let mut sec = Vec::with_capacity(values.len() * usize::from(post_bits / 8));
    for &v in values {
        if post_bits == 16 {
            sec.extend_from_slice(&(v as u16).to_le_bytes());
        } else {
            push_u32(&mut sec, v);
        }
    }
    sec
}

fn bmp_quant_section(block_quants: &[[f32; 4]]) -> Vec<u8> {
    let mut sec = Vec::with_capacity(block_quants.len() * 16);
    for q in block_quants {
        for v in q {
            sec.extend_from_slice(&v.to_le_bytes());
        }
    }
    sec
}

fn bmp_score_section(scores: &[u16], score_bits: u8, post_count: usize) -> Vec<u8> {
    let mut sec = Vec::with_capacity(post_count * usize::from(score_bits / 8));
    for &q in scores {
        if score_bits == 8 {
            sec.push(q as u8);
        } else {
            sec.extend_from_slice(&q.to_le_bytes());
        }
    }
    sec
}

fn finalize_bmp_image(fields: &BmpHeaderFields, sections: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0u8; BMP_HEADER_BYTES];
    let mut section_offsets: [u64; 13] = [0; 13];
    for (i, sec) in sections.iter().enumerate() {
        push_aligned(&mut out);
        section_offsets[i] = out.len() as u64;
        out.extend_from_slice(sec);
    }
    out[0..8].copy_from_slice(BMP_MAGIC);
    out[8..12].copy_from_slice(&(fields.block_size as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(fields.term_num as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(fields.block_num as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(fields.doc_num as u32).to_le_bytes());
    out[24..28].copy_from_slice(&(fields.post_count as u32).to_le_bytes());
    out[28] = fields.score_bits;
    out[29] = fields.term_bits;
    out[30] = fields.block_bits;
    out[31] = u8::from(fields.has_negative)
        | (u8::from(fields.post_bits == 32) << 1)
        | (u8::from(fields.per_block_scores) << 2);
    for (i, off) in section_offsets.iter().enumerate() {
        out[32 + i * 8..40 + i * 8].copy_from_slice(&off.to_le_bytes());
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_bmp_image(
    block_size: usize,
    term_num: usize,
    block_num: usize,
    doc_ids: &[u32],
    score_bits: u8,
    term_bits: u8,
    block_bits: u8,
    post_bits: u8,
    has_negative: bool,
    per_block_scores: bool,
    block_term_starts: &[u32],
    term_ids: &[u32],
    term_post_starts: &[u32],
    quant_section: Vec<u8>,
    offsets: Vec<u8>,
    values_section: Vec<u8>,
    post_count: usize,
    ivt_term_starts: &[u32],
    ivt_block_ids: &[u32],
    ivt_max_q: &[u16],
    threshold_entries: &[(u32, [f32; 4])],
    block_post_starts: &[u32],
) -> Vec<u8> {
    let mut ivt_max_section = Vec::with_capacity(ivt_max_q.len());
    for &q in ivt_max_q {
        ivt_max_section.push(pack_ivt_max_q(q));
    }
    let sections = vec![
        bmp_u32_section(block_term_starts),
        bmp_wide_id_section(term_ids, term_bits),
        bmp_post_start_section(term_post_starts, post_bits),
        quant_section,
        offsets,
        values_section,
        bmp_u32_section(ivt_term_starts),
        bmp_wide_id_section(ivt_block_ids, block_bits),
        ivt_max_section,
        bmp_u32_section(doc_ids),
        encode_threshold_section(threshold_entries),
        bmp_u32_section(block_post_starts),
        vec![0u8; 4],
    ];
    let fields = BmpHeaderFields {
        block_size,
        term_num,
        block_num,
        doc_num: doc_ids.len(),
        post_count,
        score_bits,
        term_bits,
        block_bits,
        post_bits,
        has_negative,
        per_block_scores,
    };
    finalize_bmp_image(&fields, &sections)
}

pub fn encode_bmp_lossless(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Vec<u8> {
    bmp_reference::encode_reference(block_size, width, docs, term_num)
}

/// Encodes pre-projected SMVE documents into the reference BMP layout without
/// copying them into `Vec<(u64, Vec<(i32, f32)>)>`.
pub fn encode_bmp_encoded(
    block_size: usize,
    width: IdxWidth,
    docs: &[(u32, Vec<(u32, f32)>)],
    term_num: usize,
) -> Vec<u8> {
    bmp_reference::encode_reference(block_size, width, docs, term_num)
}

/// Encodes `docs` in the reference's `BMPAlg::SaveToPtr` layout.
pub fn encode_bmp_reference(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Vec<u8> {
    bmp_reference::encode_reference(block_size, width, docs, term_num)
}

/// Reference-layout image with documents fed in `order` (a permutation of
/// `0..docs.len()`). Used for opt-in `bp_reorder` index builds so similar
/// documents land in the same 16-doc block while their `row_id`s travel with
/// their vectors in `doc_ids`. Not byte-identical to the reference's default
/// row-order image and must only be used when `bp_reorder` is enabled.
pub fn encode_bmp_reference_order(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    order: &[usize],
    term_num: usize,
) -> Vec<u8> {
    bmp_reference::encode_reference_order(block_size, width, docs, order, term_num)
}

pub fn encode_bmp(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Vec<u8> {
    encode_bmp_generic(block_size, width, docs, term_num)
}

struct EncodedBlock {
    term_ids: Vec<u32>,
    term_post_starts: Vec<u32>,
    offsets: Vec<u8>,
    q_values: Vec<u16>,
    quant: [f32; 4],
    term_blocks: Vec<(u32, u16)>,
    term_values: Vec<(u32, Vec<f32>)>,
    any_u16: bool,
    has_negative: bool,
}

fn encode_bmp_block<T: SparseDocAccess>(
    docs: &[T],
    block_size: usize,
    block: usize,
    term_num: usize,
) -> EncodedBlock {
    let start = block * block_size;
    let end = (start + block_size).min(docs.len());
    let mut triples: Vec<(u32, u16, f32)> = Vec::new();
    let mut has_negative = false;
    for (offset, doc) in docs[start..end].iter().enumerate() {
        for ei in 0..doc.entry_len() {
            let (term, value) = doc.entry_at(ei);
            if term < 0 || term as usize >= term_num {
                continue;
            }
            if value < 0.0 {
                has_negative = true;
            }
            triples.push((term as u32, offset as u16, value));
        }
    }
    triples.sort_unstable_by_key(|(term, offset, _)| (*term, *offset));
    let (base, step, bits, scale) = plan_quant(&triples);
    let mut out = EncodedBlock {
        term_ids: Vec::new(),
        term_post_starts: Vec::new(),
        offsets: Vec::with_capacity(triples.len()),
        q_values: Vec::with_capacity(triples.len()),
        quant: [base, step, scale, 0.0],
        term_blocks: Vec::new(),
        term_values: Vec::new(),
        any_u16: bits > 8,
        has_negative,
    };
    let mut offset_pos = 0usize;
    while offset_pos < triples.len() {
        let term = triples[offset_pos].0;
        out.term_ids.push(term);
        out.term_post_starts.push(out.q_values.len() as u32);
        let mut values = Vec::new();
        let mut term_max_abs = 0.0f32;
        while offset_pos < triples.len() && triples[offset_pos].0 == term {
            let value = triples[offset_pos].2;
            let q = encode_quant(value, base, step, scale);
            out.offsets.push(triples[offset_pos].1 as u8);
            out.q_values.push(q);
            let decoded = decode_quant(q, base, step, scale);
            out.quant[3] = out.quant[3].max(decoded.abs());
            term_max_abs = term_max_abs.max(decoded.abs());
            values.push(decoded);
            offset_pos += 1;
        }
        out.term_values.push((term, values));
        let qmax = if out.quant[3] <= 0.0 {
            0
        } else {
            ((term_max_abs / out.quant[3]) * 65535.0)
                .ceil()
                .clamp(0.0, 65535.0) as u16
        };
        out.term_blocks.push((term, qmax));
    }
    out
}

/// Encodes each block's quantized codes into the `values` section. Uniform
/// blocks keep the single-width layout; mixed u8/u16 block sets pack each
/// block with its own width and append per-block byte starts and score widths
/// to section 3 (flag bit 2 in byte 31).
struct RbmpValuesSection {
    quant_section: Vec<u8>,
    values_section: Vec<u8>,
    score_bits: u8,
    per_block_scores: bool,
}

fn build_rbmp_value_sections(
    block_quants: &[[f32; 4]],
    block_q_values: &[Vec<u16>],
    block_is_u16: &[bool],
) -> RbmpValuesSection {
    let has_u16 = block_is_u16.iter().any(|&x| x);
    let has_u8 = block_is_u16.iter().any(|&x| !x);
    if !has_u16 || !has_u8 {
        let score_bits = if has_u16 { 16 } else { 8 };
        let mut scores: Vec<u16> = Vec::new();
        for qs in block_q_values {
            scores.extend_from_slice(qs);
        }
        let values_section = bmp_score_section(&scores, score_bits, scores.len());
        return RbmpValuesSection {
            quant_section: bmp_quant_section(block_quants),
            values_section,
            score_bits,
            per_block_scores: false,
        };
    }
    let block_num = block_quants.len();
    let mut values_section = Vec::new();
    let mut value_starts: Vec<u32> = Vec::with_capacity(block_num + 1);
    let mut block_bits: Vec<u8> = Vec::with_capacity(block_num);
    value_starts.push(0);
    for (qs, &is_u16) in block_q_values.iter().zip(block_is_u16) {
        if is_u16 {
            for &q in qs {
                values_section.extend_from_slice(&q.to_le_bytes());
            }
            block_bits.push(16);
        } else {
            values_section.extend(qs.iter().map(|&q| q.min(255) as u8));
            block_bits.push(8);
        }
        value_starts.push(values_section.len() as u32);
    }
    let mut quant_section = bmp_quant_section(block_quants);
    for start in &value_starts {
        quant_section.extend_from_slice(&start.to_le_bytes());
    }
    quant_section.extend_from_slice(&block_bits);
    RbmpValuesSection {
        quant_section,
        values_section,
        score_bits: 8,
        per_block_scores: true,
    }
}

fn build_bmp_ivt_tables(
    term_blocks: &[Vec<(u32, u16)>],
    term_num: usize,
) -> (Vec<u32>, Vec<u32>, Vec<u16>) {
    let mut ivt_term_starts: Vec<u32> = Vec::with_capacity(term_num + 1);
    ivt_term_starts.push(0);
    let mut ivt_block_ids: Vec<u32> = Vec::new();
    let mut ivt_max_q: Vec<u16> = Vec::new();
    for entries in term_blocks {
        for &(block, qmax) in entries {
            ivt_block_ids.push(block);
            ivt_max_q.push(qmax);
        }
        ivt_term_starts.push(ivt_block_ids.len() as u32);
    }
    (ivt_term_starts, ivt_block_ids, ivt_max_q)
}

fn encode_bmp_generic<T: SparseDocAccess + Sync>(
    block_size: usize,
    _width: IdxWidth,
    docs: &[T],
    term_num: usize,
) -> Vec<u8> {
    let block_size = block_size.clamp(1, 256);
    let block_num = docs.len().div_ceil(block_size);
    let mut block_term_starts: Vec<u32> = vec![0];
    let mut term_ids: Vec<u32> = Vec::new();
    let mut term_post_starts: Vec<u32> = Vec::new();
    let mut block_post_starts: Vec<u32> = vec![0];
    let mut any_post_u32 = false;
    let mut offsets: Vec<u8> = Vec::new();
    let mut block_q_values: Vec<Vec<u16>> = Vec::with_capacity(block_num);
    let mut block_is_u16: Vec<bool> = Vec::with_capacity(block_num);
    let mut block_quants: Vec<[f32; 4]> = Vec::with_capacity(block_num);
    let mut term_blocks: Vec<Vec<(u32, u16)>> = vec![Vec::new(); term_num];
    let mut threshold_builder = ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS);
    let mut has_negative = false;

    // Encode blocks in bounded batches on the calling thread (callers that
    // encode in the background already run on a blocking job). Per-block
    // score widths mean one u16 block no longer widens u8 blocks.
    const ENCODE_BATCH_BLOCKS: usize = 64;
    let mut batch_start = 0usize;
    while batch_start < block_num {
        let batch_end = (batch_start + ENCODE_BATCH_BLOCKS).min(block_num);
        let encoded: Vec<EncodedBlock> = (batch_start..batch_end)
            .map(|block| encode_bmp_block(docs, block_size, block, term_num))
            .collect();
        for (rel, block_out) in encoded.into_iter().enumerate() {
            let block = batch_start + rel;
            has_negative |= block_out.has_negative;
            for &local in &block_out.term_post_starts {
                any_post_u32 |= local > u32::from(u16::MAX);
                term_post_starts.push(local);
            }
            for (term, values) in &block_out.term_values {
                threshold_builder.observe_slice(*term, values);
            }
            term_ids.extend(block_out.term_ids);
            offsets.extend(block_out.offsets);
            block_post_starts.push(
                block_post_starts.last().copied().unwrap_or(0) + block_out.q_values.len() as u32,
            );
            block_is_u16.push(block_out.any_u16);
            block_q_values.push(block_out.q_values);
            let abs_max = block_out.quant[3];
            block_quants.push([
                block_out.quant[0],
                block_out.quant[1],
                block_out.quant[2],
                abs_max,
            ]);
            for (term, qmax) in block_out.term_blocks {
                term_blocks[term as usize].push((block as u32, qmax));
            }
            block_term_starts.push(term_ids.len() as u32);
        }
        batch_start = batch_end;
    }

    let term_bits = bmp_id_bits(term_num);
    let block_bits = bmp_id_bits(block_num);
    let post_bits: u8 = if any_post_u32 { 32 } else { 16 };
    let sections = build_rbmp_value_sections(&block_quants, &block_q_values, &block_is_u16);
    let score_bits = sections.score_bits;
    let per_block_scores = sections.per_block_scores;
    let (ivt_term_starts, ivt_block_ids, ivt_max_q) = build_bmp_ivt_tables(&term_blocks, term_num);

    let mut threshold_entries: Vec<(u32, [f32; 4])> =
        threshold_builder.finish().into_iter().collect();
    threshold_entries.sort_unstable_by_key(|(term, _)| *term);

    let doc_ids: Vec<u32> = docs.iter().map(|doc| doc.row_id() as u32).collect();
    build_bmp_image(
        block_size,
        term_num,
        block_num,
        &doc_ids,
        score_bits,
        term_bits,
        block_bits,
        post_bits,
        has_negative,
        per_block_scores,
        &block_term_starts,
        &term_ids,
        &term_post_starts,
        sections.quant_section,
        offsets,
        sections.values_section,
        block_post_starts.last().copied().unwrap_or(0) as usize,
        &ivt_term_starts,
        &ivt_block_ids,
        &ivt_max_q,
        &threshold_entries,
        &block_post_starts,
    )
}

/// Attaches an optional string-term dictionary (`fst::Map`: term string ->
/// numeric term id) to an encoded BMP image. `vocab[term_id]` is the string
/// for that numeric id; empty strings are ignored. Standalone BMP images only
/// (the BMP must occupy the tail of `image`).
pub fn attach_term_dictionary(
    mut image: Vec<u8>,
    vocab: &[String],
) -> Result<Vec<u8>, FormatError> {
    let header = parse_bmp_header(&image, 0)?;
    let sec12 = header.sections[12];
    if sec12.checked_add(4) != Some(image.len()) {
        return Err(FormatError::Invalid(
            "BMP term dictionary requires an empty trailing section".into(),
        ));
    }
    if read_u32_le(&image, sec12).unwrap_or(1) != 0 {
        return Err(FormatError::Invalid(
            "BMP term dictionary already populated".into(),
        ));
    }
    if vocab.len() > header.term_num {
        return Err(FormatError::Invalid(
            "BMP vocabulary exceeds declared term space".into(),
        ));
    }
    let mut pairs: Vec<(&[u8], u64)> = vocab
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty())
        .map(|(id, name)| (name.as_bytes(), id as u64))
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
    if pairs.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(FormatError::Invalid("duplicate BMP vocabulary term".into()));
    }
    if pairs.is_empty() {
        return Ok(image);
    }
    let mut builder = fst::MapBuilder::memory();
    for (key, value) in pairs {
        builder
            .insert(key, value)
            .map_err(|e| FormatError::Invalid(format!("BMP FST dictionary: {e}")))?;
    }
    let fst_bytes = builder
        .into_inner()
        .map_err(|e| FormatError::Invalid(format!("BMP FST dictionary: {e}")))?;
    let dict_len = u32::try_from(fst_bytes.len())
        .map_err(|_| FormatError::Invalid("BMP FST dictionary too large".into()))?;
    image.truncate(sec12);
    image.extend_from_slice(&dict_len.to_le_bytes());
    image.extend_from_slice(&fst_bytes);
    Ok(image)
}

/// Encodes a BMP image with an attached `fst::Map` string term dictionary.
pub fn encode_bmp_with_vocab(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
    vocab: &[String],
) -> Result<Vec<u8>, FormatError> {
    attach_term_dictionary(encode_bmp(block_size, width, docs, term_num), vocab)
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
    crate::format::write_format_file(path, &bytes, false)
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
    block_post_starts: Vec<u32>,
    post_offsets: Vec<u8>,
    post_values: Vec<f32>,
    /// Fallback block upper bound for files that may contain negative values
    /// whose on-disk maximum (written by C++ as `max`, not `max(|v|)`) is not
    /// a safe absolute bound.
    block_abs_max: Vec<f32>,
    doc_ids: Vec<u32>,
    has_negative: bool,
    /// Optional fst::Map term dictionary copied for flat readers; mapped
    /// readers keep an offset into the map instead.
    term_dictionary: Vec<u8>,
    /// Mapped backing (quantized RBMPQ or reference layout); when set, the
    /// flat tables above are empty and postings stay in the OS page cache.
    mapped: Option<MappedReader>,
    ref_mapped: Option<ReferenceMappedReader>,
    is_reference: bool,
    /// File-level `kth` / `kth_score` arrays from a reference image (empty for
    /// RBMPQ and when the reference image was never `Optimize(topk)`-ed).
    ref_kths: Vec<i32>,
    ref_kth_scores: Vec<f32>,
}

/// Zero-copy reader state for a reference-layout BMP image in a `MappedFile`.
/// Only the `OnceLock` metadata (per-block absolute maxima for the signed
/// fallback, ~4 bytes per block) lives on the heap once materialized.
pub struct ReferenceMappedReader {
    map: MappedFile,
    offset: usize,
    header: bmp_reference::RefMappedHeader,
    meta: OnceLock<RefMappedMeta>,
}

pub struct RefMappedMeta {
    has_negative: bool,
    block_abs_max: Vec<f32>,
}

impl ReferenceMappedReader {
    #[inline]
    fn bytes(&self) -> &[u8] {
        &self.map[self.offset..]
    }

    fn doc_id(&self, index: usize) -> Option<u32> {
        if index >= self.header.doc_num {
            return None;
        }
        read_u32_le(self.bytes(), self.header.doc_ids_at + index * 4)
    }

    fn doc_ids_bytes(&self) -> &[u8] {
        let b = self.bytes();
        let start = self.header.doc_ids_at;
        &b[start..start + self.header.doc_num * 4]
    }

    fn metadata(&self) -> &RefMappedMeta {
        self.meta.get_or_init(|| {
            let bytes = self.bytes();
            let mut has_negative = false;
            let mut block_abs_max = Vec::with_capacity(self.header.block_num);
            for block in 0..self.header.block_num {
                let mut abs_max = 0.0f32;
                if let Some(sl) = bmp_reference::ref_block_slices(bytes, &self.header, block) {
                    for chunk in sl.values.as_chunks::<4>().0 {
                        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                        if v < 0.0 {
                            has_negative = true;
                        }
                        abs_max = abs_max.max(v.abs());
                    }
                }
                block_abs_max.push(abs_max);
            }
            RefMappedMeta {
                has_negative,
                block_abs_max,
            }
        })
    }

    fn ivt_range(&self, term: usize) -> (usize, usize) {
        let bytes = self.bytes();
        let at = self.header.ivt_prefix_at + term * 8;
        let lo = read_u64_le(bytes, at).unwrap_or(0) as usize;
        let hi = read_u64_le(bytes, at + 8).unwrap_or(lo as u64) as usize;
        (lo.min(self.header.ivt_len), hi.min(self.header.ivt_len))
    }

    /// File-stored k-th posting lower bound (`Optimize(topk)`): valid for any
    /// query `topk <= k` because `k` distinct documents have term score at
    /// least `kth_score` and all contributions are non-negative.
    fn file_kth(&self, term: usize, topk: usize) -> f32 {
        if term >= self.header.term_num || topk == 0 {
            return 0.0;
        }
        let bytes = self.bytes();
        let k = read_i32_le(bytes, self.header.kth_at + term * 4).unwrap_or(-1);
        if k < 0 || (k as usize) < topk {
            return 0.0;
        }
        let s = read_f32_le(bytes, self.header.kth_score_at + term * 4).unwrap_or(0.0);
        if s.is_finite() && s > 0.0 {
            s
        } else {
            0.0
        }
    }

    fn heap_bytes(&self) -> usize {
        let meta = self
            .meta
            .get()
            .map(|m| m.block_abs_max.capacity() * 4)
            .unwrap_or(0);
        std::mem::size_of::<Self>() + meta
    }

    fn term_id_at(sl: &bmp_reference::RefBlockSlices<'_>, tw: usize, ti: usize) -> i32 {
        let at = ti * tw;
        match tw {
            1 => sl.term_ids[at] as i8 as i32,
            2 => i16::from_le_bytes([sl.term_ids[at], sl.term_ids[at + 1]]) as i32,
            _ => i32::from_le_bytes([
                sl.term_ids[at],
                sl.term_ids[at + 1],
                sl.term_ids[at + 2],
                sl.term_ids[at + 3],
            ]),
        }
    }

    fn prefix_at(sl: &bmp_reference::RefBlockSlices<'_>, ti: usize) -> usize {
        let at = ti * 8;
        u64::from_le_bytes([
            sl.prefix[at],
            sl.prefix[at + 1],
            sl.prefix[at + 2],
            sl.prefix[at + 3],
            sl.prefix[at + 4],
            sl.prefix[at + 5],
            sl.prefix[at + 6],
            sl.prefix[at + 7],
        ]) as usize
    }
}

/// Term threshold table. A chunk's `term_num` is the column's declared sparse
/// bound (e.g. 30000) while a chunk may contain only a few distinct terms:
/// storing one `[f32; 4]` per **declared** term wasted 12 bytes per empty
/// term per chunk. Sparse mode keeps 16 bytes per present term and binary
/// searches it; dense mode (most of term space present) keeps direct indexing.
pub enum TermThresholds {
    Dense(Vec<[f32; 4]>),
    Sparse(Vec<(u32, [f32; 4])>),
}

impl Default for TermThresholds {
    fn default() -> Self {
        Self::Dense(Vec::new())
    }
}

impl TermThresholds {
    fn from_map(mut map: HashMap<u32, [f32; 4]>, term_num: usize) -> Self {
        if map.len().saturating_mul(size_of::<(u32, [f32; 4])>())
            < term_num.saturating_mul(size_of::<[f32; 4]>())
        {
            let mut sparse: Vec<(u32, [f32; 4])> = map.drain().collect();
            sparse.sort_unstable_by_key(|(term, _)| *term);
            Self::Sparse(sparse)
        } else {
            let mut dense = vec![[0.0f32; 4]; term_num];
            for (term, threshold) in map.drain() {
                if let Some(slot) = dense.get_mut(term as usize) {
                    *slot = threshold;
                }
            }
            Self::Dense(dense)
        }
    }

    fn get(&self, term: usize) -> Option<[f32; 4]> {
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
            Self::Dense(dense) => dense.capacity() * size_of::<[f32; 4]>(),
            Self::Sparse(sparse) => sparse.capacity() * size_of::<(u32, [f32; 4])>(),
        }
    }
}

/// Lazily computed search metadata for a mapped BMP image.
pub struct MappedMeta {
    term_thresholds: TermThresholds,
    has_negative: bool,
    /// `abs_max / 65535 * safety` per block: term-block upper bounds multiply
    /// their u16 max_q by this without touching the quant header per entry.
    block_bound_scale: Vec<f32>,
}

/// Memory-mapped BMP image in the quantized compressed format: section
/// offsets + lazy metadata, no heap copy of the posting tables.
pub struct MappedReader {
    map: MappedFile,
    block_size: usize,
    term_num: usize,
    block_num: usize,
    doc_num: usize,
    ivt_len: usize,
    post_count: usize,
    score_bits: u8,
    per_block_scores: bool,
    block_value_starts_at: usize,
    block_score_bits_at: usize,
    term_bits: u8,
    block_bits: u8,
    has_negative: bool,
    term_block_starts_at: usize,
    term_ids_at: usize,
    term_post_starts_at: usize,
    post_bits: u8,
    block_post_starts_at: usize,
    quant_at: usize,
    offsets_at: usize,
    values_at: usize,
    ivt_term_starts_at: usize,
    ivt_block_ids_at: usize,
    ivt_max_q_at: usize,
    doc_ids_at: usize,
    thresholds_at: usize,
    term_dict_at: usize,
    term_dict_len: usize,
    meta: OnceLock<MappedMeta>,
}

#[derive(Clone, Copy)]
struct BlockQuantView {
    base: f32,
    step: f32,
    scale: f32,
    abs_max: f32,
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline]
fn prefetch_read(ptr: *const u8) {
    // SAFETY: `_mm_prefetch` only reads a cache hint from a valid address; the
    // caller checks the offset lies inside the mapped byte slice.
    unsafe {
        std::arch::x86_64::_mm_prefetch(ptr as *const i8, std::arch::x86_64::_MM_HINT_T0);
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[inline]
fn prefetch_read(ptr: *const u8) {
    // SAFETY: `prfm` is a cache hint and does not fault on a readable address;
    // the caller checks the offset lies inside the mapped byte slice.
    unsafe {
        std::arch::asm!(
            "prfm pldl1keep, [{ptr}]",
            ptr = in(reg) ptr,
            options(readonly, nostack, preserves_flags),
        );
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn prefetch_read(_ptr: *const u8) {}

#[allow(unsafe_code)]
#[inline]
fn prefetch_bytes(bytes: &[u8], offset: usize) {
    if offset < bytes.len() {
        // SAFETY: offset is in bounds, so the pointer is valid for the hint.
        prefetch_read(unsafe { bytes.as_ptr().add(offset) });
    }
}

fn prefetch_mapped_block(mapped: &MappedReader, block: usize) {
    if block >= mapped.block_num {
        return;
    }
    let bytes = mapped.bytes();
    prefetch_bytes(bytes, mapped.quant_at + block * 16);
    if let Some((lo, hi)) = mapped.term_range(block) {
        let width = usize::from(mapped.term_bits / 8);
        if let Some(at) = mapped.term_ids_at.checked_add(lo.saturating_mul(width)) {
            prefetch_bytes(bytes, at);
        }
        if let Some((ps, _)) = mapped.post_range(block, lo, hi) {
            prefetch_bytes(bytes, mapped.offsets_at.saturating_add(ps));
            prefetch_bytes(
                bytes,
                mapped
                    .values_at
                    .saturating_add(mapped.block_value_byte_base(block)),
            );
        }
    }
}

#[inline]
fn read_u64_le(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at.checked_add(8)?)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

#[inline]
fn read_u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at.checked_add(2)?)
        .map(|b| u16::from_le_bytes(b.try_into().unwrap()))
}

#[inline]
fn read_u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at.checked_add(4)?)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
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
        read_u32_le(self.bytes(), at)
    }

    fn term_id_at(&self, index: usize) -> Option<u32> {
        let width = usize::from(self.term_bits / 8);
        let at = self.term_ids_at.checked_add(index.checked_mul(width)?)?;
        if self.term_bits == 16 {
            read_u16_le(self.bytes(), at).map(u32::from)
        } else {
            read_u32_le(self.bytes(), at)
        }
    }

    fn packed_range(&self, starts_at: usize, index: usize, limit: usize) -> Option<(usize, usize)> {
        if index >= limit {
            return Some((0, 0));
        }
        let at = starts_at.checked_add(index.checked_mul(4)?)?;
        let lo = read_u32_le(self.bytes(), at)? as usize;
        let hi = read_u32_le(self.bytes(), at + 4)? as usize;
        if lo > hi {
            return None;
        }
        Some((lo, hi))
    }

    fn term_range(&self, block: usize) -> Option<(usize, usize)> {
        self.packed_range(self.term_block_starts_at, block, self.block_num)
    }

    fn local_post_start(&self, term_index: usize) -> Option<usize> {
        let width = usize::from(self.post_bits / 8);
        let at = self
            .term_post_starts_at
            .checked_add(term_index.checked_mul(width)?)?;
        if self.post_bits == 16 {
            read_u16_le(self.bytes(), at).map(usize::from)
        } else {
            read_u32_le(self.bytes(), at).map(|v| v as usize)
        }
    }

    fn post_range(
        &self,
        block: usize,
        term_index: usize,
        term_end: usize,
    ) -> Option<(usize, usize)> {
        let block_at = self
            .block_post_starts_at
            .checked_add(block.checked_mul(4)?)?;
        let base = read_u32_le(self.bytes(), block_at)? as usize;
        let lo = base.checked_add(self.local_post_start(term_index)?)?;
        let hi = if term_index + 1 < term_end {
            base.checked_add(self.local_post_start(term_index + 1)?)?
        } else {
            read_u32_le(self.bytes(), block_at + 4)? as usize
        };
        if lo > hi || hi > self.post_count {
            return None;
        }
        Some((lo, hi))
    }

    fn quant_at(&self, block: usize) -> BlockQuantView {
        let at = self.quant_at + block * 16;
        let b = self.bytes();
        BlockQuantView {
            base: read_f32_le(b, at).unwrap_or(0.0),
            step: read_f32_le(b, at + 4).unwrap_or(1.0),
            scale: read_f32_le(b, at + 8).unwrap_or(0.0),
            abs_max: read_f32_le(b, at + 12).unwrap_or(0.0),
        }
    }

    /// Score width (`8`, `16` or `32`) for `block`.
    #[inline]
    fn block_score_bits(&self, block: usize) -> u8 {
        if self.per_block_scores {
            self.bytes()
                .get(self.block_score_bits_at + block)
                .copied()
                .unwrap_or(self.score_bits)
        } else {
            self.score_bits
        }
    }

    /// Byte offset in `values` where `block`'s quantized codes begin.
    fn block_value_byte_base(&self, block: usize) -> usize {
        if self.per_block_scores {
            read_u32_le(
                self.bytes(),
                self.block_value_starts_at + block.saturating_mul(4),
            )
            .unwrap_or(0) as usize
        } else {
            let base_post = read_u32_le(
                self.bytes(),
                self.block_post_starts_at + block.saturating_mul(4),
            )
            .unwrap_or(0) as usize;
            base_post * usize::from(self.score_bits / 8)
        }
    }

    fn value_with(&self, block: usize, p: usize, quant: BlockQuantView) -> Option<f32> {
        let bits = self.block_score_bits(block);
        let byte_base = self.block_value_byte_base(block);
        let block_post_base = read_u32_le(
            self.bytes(),
            self.block_post_starts_at + block.saturating_mul(4),
        )? as usize;
        let local = p.checked_sub(block_post_base)?;
        let at = self
            .values_at
            .checked_add(byte_base)?
            .checked_add(local.checked_mul(usize::from(bits / 8))?)?;
        if bits == 32 {
            read_f32_le(self.bytes(), at)
        } else {
            let raw = if bits == 8 {
                u16::from(*self.bytes().get(at)?)
            } else {
                read_u16_le(self.bytes(), at)?
            };
            Some(decode_quant(raw, quant.base, quant.step, quant.scale))
        }
    }

    fn ivt_range(&self, term: usize) -> Option<(usize, usize)> {
        self.packed_range(self.ivt_term_starts_at, term, self.term_num)
    }

    fn compute_meta(&self) -> MappedMeta {
        let mut block_bound_scale = Vec::with_capacity(self.block_num);
        for block in 0..self.block_num {
            let abs_max = read_f32_le(self.bytes(), self.quant_at + block * 16 + 12).unwrap_or(0.0);
            block_bound_scale.push(abs_max / 255.0 * (1.0 + 1e-6));
        }
        MappedMeta {
            term_thresholds: read_thresholds(self.bytes(), self.thresholds_at, self.term_num)
                .unwrap_or_default(),
            has_negative: self.has_negative,
            block_bound_scale,
        }
    }

    fn metadata(&self) -> &MappedMeta {
        self.meta.get_or_init(|| self.compute_meta())
    }

    fn kth(&self, topk: usize, term: usize) -> f32 {
        threshold_for(self.metadata().term_thresholds.get(term).as_ref(), topk)
    }

    fn heap_bytes(&self) -> usize {
        let meta = self
            .meta
            .get()
            .map(|m| {
                std::mem::size_of::<MappedMeta>()
                    + m.term_thresholds.heap_bytes()
                    + m.block_bound_scale.capacity() * 4
            })
            .unwrap_or(0);
        std::mem::size_of::<Self>() + meta
    }
}

struct BmpHeader {
    block_size: usize,
    term_num: usize,
    block_num: usize,
    doc_num: usize,
    post_count: usize,
    term_count: usize,
    ivt_len: usize,
    score_bits: u8,
    term_bits: u8,
    block_bits: u8,
    post_bits: u8,
    has_negative: bool,
    per_block_scores: bool,
    sections: [usize; 13],
}

fn check_section(len: usize, start: usize, extra: usize) -> Result<(), FormatError> {
    let end = start
        .checked_add(extra)
        .ok_or_else(|| FormatError::Invalid("BMP section overflow".into()))?;
    if end > len {
        return Err(FormatError::Truncated {
            need: end,
            got: len,
        });
    }
    Ok(())
}

fn read_bmp_starts(
    bytes: &[u8],
    base: usize,
    count: usize,
    bound: usize,
) -> Result<Vec<usize>, FormatError> {
    let bad = || FormatError::Invalid("invalid BMP prefix ordering".into());
    let mut starts = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let at = i
            .checked_mul(4)
            .and_then(|o| base.checked_add(o))
            .ok_or_else(bad)?;
        starts.push(read_u32_le(bytes, at).ok_or_else(bad)? as usize);
    }
    if starts.first() != Some(&0)
        || starts.last() != Some(&bound)
        || starts.windows(2).any(|w| w[0] > w[1] || w[1] > bound)
    {
        return Err(bad());
    }
    Ok(starts)
}

fn validate_bmp_prefixes(
    bytes: &[u8],
    sec: &[usize; 13],
    fields: &BmpHeaderFields,
    term_count: usize,
    ivt_len: usize,
) -> Result<(), FormatError> {
    let block_num = fields.block_num;
    let _ = read_bmp_starts(bytes, sec[6], fields.term_num, ivt_len)?;
    let term_starts = read_bmp_starts(bytes, sec[0], block_num, term_count)?;
    let post_starts = read_bmp_starts(bytes, sec[11], block_num, fields.post_count)?;
    let post_bits = fields.post_bits;
    let width = usize::from(post_bits / 8);
    for block in 0..block_num {
        let (lo, hi) = (term_starts[block], term_starts[block + 1]);
        let span = post_starts[block + 1].saturating_sub(post_starts[block]);
        if lo > hi {
            return Err(FormatError::Invalid("invalid BMP prefix ordering".into()));
        }
        validate_bmp_local_prefixes(bytes, sec[2], lo, hi, span, post_bits, width)?;
    }
    Ok(())
}

fn validate_bmp_local_prefixes(
    bytes: &[u8],
    base: usize,
    lo: usize,
    hi: usize,
    span: usize,
    post_bits: u8,
    width: usize,
) -> Result<(), FormatError> {
    let bad = || FormatError::Invalid("invalid BMP prefix ordering".into());
    let mut prev = 0usize;
    for ti in lo..hi {
        let at = ti
            .checked_mul(width)
            .and_then(|o| base.checked_add(o))
            .ok_or_else(bad)?;
        let local = if post_bits == 16 {
            read_u16_le(bytes, at).ok_or_else(bad)? as usize
        } else {
            read_u32_le(bytes, at).ok_or_else(bad)? as usize
        };
        if local < prev || local > span {
            return Err(bad());
        }
        prev = local;
    }
    Ok(())
}

struct BmpHeaderFields {
    block_size: usize,
    term_num: usize,
    block_num: usize,
    doc_num: usize,
    post_count: usize,
    score_bits: u8,
    term_bits: u8,
    block_bits: u8,
    post_bits: u8,
    has_negative: bool,
    per_block_scores: bool,
}

fn parse_bmp_header_fields(bytes: &[u8], base: usize) -> Result<BmpHeaderFields, FormatError> {
    let rd = |at: usize| -> Result<u32, FormatError> {
        read_u32_le(bytes, base + at)
            .ok_or_else(|| FormatError::Invalid("truncated BMP header".into()))
    };
    let block_size = rd(8)? as usize;
    let term_num = rd(12)? as usize;
    let block_num = rd(16)? as usize;
    let doc_num = rd(20)? as usize;
    let post_count = rd(24)? as usize;
    let score_bits = bytes[base + 28];
    let term_bits = bytes[base + 29];
    let block_bits = bytes[base + 30];
    let has_negative = bytes[base + 31] & 1 != 0;
    let post_bits = if bytes[base + 31] & 2 != 0 { 32 } else { 16 };
    let per_block_scores = bytes[base + 31] & 4 != 0;
    if !matches!(score_bits, 8 | 16 | 32)
        || !matches!(term_bits, 16 | 32)
        || !matches!(block_bits, 16 | 32)
    {
        return Err(FormatError::Invalid("unsupported BMP width flags".into()));
    }
    Ok(BmpHeaderFields {
        block_size,
        term_num,
        block_num,
        doc_num,
        post_count,
        score_bits,
        term_bits,
        block_bits,
        post_bits,
        has_negative,
        per_block_scores,
    })
}

fn read_bmp_section_table(
    bytes: &[u8],
    base: usize,
    len: usize,
) -> Result<[usize; 13], FormatError> {
    let mut sections = [0usize; 13];
    for (i, slot) in sections.iter_mut().enumerate() {
        let rel = read_u64_le(bytes, base + 32 + i * 8)
            .ok_or_else(|| FormatError::Invalid("truncated BMP section table".into()))?
            as usize;
        *slot = base
            .checked_add(rel)
            .ok_or_else(|| FormatError::Invalid("BMP section offset overflow".into()))?;
        if *slot > len {
            return Err(FormatError::Truncated {
                need: *slot,
                got: len,
            });
        }
    }
    Ok(sections)
}

fn validate_bmp_sections(
    bytes: &[u8],
    sections: &[usize; 13],
    len: usize,
    fields: &BmpHeaderFields,
) -> Result<(usize, usize), FormatError> {
    let term_count = validate_bmp_term_sections(bytes, sections, len, fields)?;
    let ivt_len = validate_bmp_ivt_sections(bytes, sections, len, fields)?;
    validate_bmp_ivt_payload(len, sections, fields, ivt_len)?;
    Ok((term_count, ivt_len))
}

fn validate_bmp_term_sections(
    bytes: &[u8],
    sections: &[usize; 13],
    len: usize,
    fields: &BmpHeaderFields,
) -> Result<usize, FormatError> {
    check_section(
        len,
        sections[0],
        fields
            .block_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP block term starts overflow".into()))?,
    )?;
    let term_count = read_u32_le(bytes, sections[0] + fields.block_num * 4)
        .ok_or_else(|| FormatError::Invalid("truncated BMP term starts".into()))?
        as usize;
    let term_bytes = usize::from(fields.term_bits / 8);
    check_section(
        len,
        sections[1],
        term_count
            .checked_mul(term_bytes)
            .ok_or_else(|| FormatError::Invalid("BMP term ids overflow".into()))?,
    )?;
    check_section(
        len,
        sections[2],
        term_count
            .checked_mul(usize::from(fields.post_bits / 8))
            .ok_or_else(|| FormatError::Invalid("BMP posting starts overflow".into()))?,
    )?;
    validate_bmp_posting_sections(len, sections, fields)?;
    Ok(term_count)
}

fn validate_bmp_posting_sections(
    len: usize,
    sections: &[usize; 13],
    fields: &BmpHeaderFields,
) -> Result<(), FormatError> {
    check_section(
        len,
        sections[11],
        fields
            .block_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP block post starts overflow".into()))?,
    )?;
    check_section(
        len,
        sections[3],
        fields
            .block_num
            .checked_mul(16)
            .ok_or_else(|| FormatError::Invalid("BMP quant table overflow".into()))?,
    )?;
    check_section(len, sections[4], fields.post_count)?;
    if fields.per_block_scores {
        // Section 3 carries the quant headers plus a per-block byte-start
        // table (`block_num + 1` u32) and `block_num` width bytes.
        let extra = fields
            .block_num
            .checked_mul(5)
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| FormatError::Invalid("BMP per-block widths overflow".into()))?;
        let base_need = fields
            .block_num
            .checked_mul(16)
            .and_then(|v| v.checked_add(extra))
            .ok_or_else(|| FormatError::Invalid("BMP per-block widths overflow".into()))?;
        check_section(len, sections[3], base_need)?;
        if sections[4] < sections[3] || sections[4] - sections[3] < base_need {
            return Err(FormatError::Invalid(
                "BMP per-block widths exceed section 3".into(),
            ));
        }
    } else {
        check_section(
            len,
            sections[5],
            fields
                .post_count
                .checked_mul(usize::from(fields.score_bits / 8))
                .ok_or_else(|| FormatError::Invalid("BMP values overflow".into()))?,
        )?;
    }
    Ok(())
}

fn validate_per_block_scores(
    bytes: &[u8],
    sections: &[usize; 13],
    fields: &BmpHeaderFields,
    block_post_starts: &[u32],
) -> Result<(), FormatError> {
    let starts_at = sections[3] + fields.block_num * 16;
    let bits_at = starts_at + (fields.block_num + 1) * 4;
    let mut prev_bytes = 0u32;
    for b in 0..fields.block_num {
        let start = read_u32_le(bytes, starts_at + b * 4)
            .ok_or_else(|| FormatError::Invalid("truncated BMP value byte starts".into()))?;
        let next = read_u32_le(bytes, starts_at + (b + 1) * 4)
            .ok_or_else(|| FormatError::Invalid("truncated BMP value byte starts".into()))?;
        let bits = *bytes
            .get(bits_at + b)
            .ok_or_else(|| FormatError::Invalid("truncated BMP block score widths".into()))?;
        if start < prev_bytes || !matches!(bits, 8 | 16) {
            return Err(FormatError::Invalid(
                "invalid BMP block score widths".into(),
            ));
        }
        let posts = block_post_starts[b + 1]
            .checked_sub(block_post_starts[b])
            .ok_or_else(|| FormatError::Invalid("BMP block post order".into()))?;
        let expect_bytes = u64::from(posts) * u64::from(bits / 8);
        if u64::from(next - start) != expect_bytes {
            return Err(FormatError::Invalid(
                "BMP block value byte span mismatch".into(),
            ));
        }
        prev_bytes = next;
    }
    let total_bytes = usize::try_from(prev_bytes)
        .map_err(|_| FormatError::Invalid("BMP values byte total overflow".into()))?;
    check_section(bytes.len(), sections[5], total_bytes)?;
    if sections[6].saturating_sub(sections[5]) < total_bytes {
        return Err(FormatError::Invalid(
            "BMP values bytes overlap next section".into(),
        ));
    }
    Ok(())
}

fn validate_bmp_ivt_sections(
    bytes: &[u8],
    sections: &[usize; 13],
    len: usize,
    fields: &BmpHeaderFields,
) -> Result<usize, FormatError> {
    check_section(
        len,
        sections[6],
        fields
            .term_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP ivt prefix overflow".into()))?,
    )?;
    let ivt_len = read_u32_le(bytes, sections[6] + fields.term_num * 4)
        .ok_or_else(|| FormatError::Invalid("truncated BMP ivt prefix".into()))?
        as usize;
    Ok(ivt_len)
}

fn validate_bmp_ivt_payload(
    len: usize,
    sections: &[usize; 13],
    fields: &BmpHeaderFields,
    ivt_len: usize,
) -> Result<(), FormatError> {
    let block_bytes = usize::from(fields.block_bits / 8);
    check_section(
        len,
        sections[7],
        ivt_len
            .checked_mul(block_bytes)
            .ok_or_else(|| FormatError::Invalid("BMP ivt ids overflow".into()))?,
    )?;
    check_section(len, sections[8], ivt_len)?;
    check_section(
        len,
        sections[9],
        fields
            .doc_num
            .checked_mul(4)
            .ok_or_else(|| FormatError::Invalid("BMP doc ids overflow".into()))?,
    )?;
    check_section(len, sections[10], 4)?;
    Ok(())
}

fn validate_bmp_thresholds(
    bytes: &[u8],
    sections: &[usize; 13],
    len: usize,
    term_num: usize,
    base: usize,
) -> Result<(), FormatError> {
    let threshold_count = read_u32_le(bytes, sections[10])
        .ok_or_else(|| FormatError::Invalid("truncated BMP thresholds".into()))?
        as usize;
    let rel_sec10 = sections[10]
        .checked_sub(base)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset underflow".into()))?;
    let threshold_cursor =
        scan_bmp_threshold_entries(bytes, sections[10], threshold_count, len, term_num)?;
    let threshold_size = threshold_cursor
        .checked_sub(sections[10])
        .ok_or_else(|| FormatError::Invalid("BMP threshold size overflow".into()))?;
    check_section(len, sections[10], threshold_size)?;
    let aligned_next = aligned_bmp_threshold_end(base, rel_sec10, threshold_size)?;
    if sections[11] != aligned_next {
        return Err(FormatError::Invalid(
            "BMP threshold section extent mismatch".into(),
        ));
    }
    Ok(())
}

fn scan_bmp_threshold_entries(
    bytes: &[u8],
    at: usize,
    threshold_count: usize,
    len: usize,
    term_num: usize,
) -> Result<usize, FormatError> {
    let mut threshold_cursor = at
        .checked_add(4)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset overflow".into()))?;
    let mut prev_term = 0u32;
    for _ in 0..threshold_count {
        prev_term = read_bmp_threshold_term(bytes, &mut threshold_cursor, term_num, prev_term)?;
        threshold_cursor = threshold_cursor
            .checked_add(10)
            .filter(|end| *end <= len)
            .ok_or_else(|| FormatError::Invalid("truncated BMP threshold entry".into()))?;
    }
    Ok(threshold_cursor)
}

fn read_bmp_threshold_term(
    bytes: &[u8],
    threshold_cursor: &mut usize,
    term_num: usize,
    prev_term: u32,
) -> Result<u32, FormatError> {
    read_threshold_term_at(bytes, threshold_cursor, term_num, prev_term)
}

fn read_threshold_term_at(
    bytes: &[u8],
    cursor: &mut usize,
    term_num: usize,
    prev_term: u32,
) -> Result<u32, FormatError> {
    let delta = read_varint_u32(bytes, cursor)
        .ok_or_else(|| FormatError::Invalid("truncated BMP threshold term".into()))?;
    let term = prev_term
        .checked_add(delta)
        .ok_or_else(|| FormatError::Invalid("BMP threshold term overflow".into()))?;
    if term as usize >= term_num {
        return Err(FormatError::Invalid(
            "BMP threshold term out of range".into(),
        ));
    }
    Ok(term)
}

fn aligned_bmp_threshold_end(
    base: usize,
    rel_sec10: usize,
    threshold_size: usize,
) -> Result<usize, FormatError> {
    let threshold_end_rel = rel_sec10
        .checked_add(threshold_size)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset overflow".into()))?;
    let aligned_next_rel = threshold_end_rel
        .checked_add((8 - threshold_end_rel % 8) % 8)
        .ok_or_else(|| FormatError::Invalid("BMP section alignment overflow".into()))?;
    base.checked_add(aligned_next_rel)
        .ok_or_else(|| FormatError::Invalid("BMP section alignment overflow".into()))
}

fn validate_bmp_dictionary(
    bytes: &[u8],
    sections: &[usize; 13],
    len: usize,
) -> Result<(), FormatError> {
    let _ = len;
    let (dict_at, dict_len) = read_bmp_dict_extent(bytes, sections[12])?;
    let dict_end = dict_at + dict_len;
    if dict_len > 0 && fst::Map::new(&bytes[dict_at..dict_end]).is_err() {
        return Err(FormatError::Invalid("invalid BMP term dictionary".into()));
    }
    Ok(())
}

fn parse_bmp_header(bytes: &[u8], base: usize) -> Result<BmpHeader, FormatError> {
    let len = bytes.len();
    let head_end = base
        .checked_add(BMP_HEADER_BYTES)
        .ok_or_else(|| FormatError::Invalid("BMP header offset overflow".into()))?;
    if head_end > len {
        return Err(FormatError::Truncated {
            need: head_end,
            got: len,
        });
    }
    if &bytes[base..base + 8] != BMP_MAGIC {
        return Err(FormatError::Invalid("bad BMP image magic".into()));
    }
    let fields = parse_bmp_header_fields(bytes, base)?;
    let sections = read_bmp_section_table(bytes, base, len)?;
    let (term_count, ivt_len) = validate_bmp_sections(bytes, &sections, len, &fields)?;
    validate_bmp_thresholds(bytes, &sections, len, fields.term_num, base)?;
    validate_bmp_dictionary(bytes, &sections, len)?;
    validate_bmp_prefixes(bytes, &sections, &fields, term_count, ivt_len)?;
    if fields.per_block_scores {
        let block_posts = read_u32_sequence(
            bytes,
            sections[11],
            fields.block_num + 1,
            "truncated BMP block post starts",
        )?;
        validate_per_block_scores(bytes, &sections, &fields, &block_posts)?;
    }
    Ok(BmpHeader {
        block_size: fields.block_size,
        term_num: fields.term_num,
        block_num: fields.block_num,
        doc_num: fields.doc_num,
        post_count: fields.post_count,
        term_count,
        ivt_len,
        score_bits: fields.score_bits,
        term_bits: fields.term_bits,
        block_bits: fields.block_bits,
        post_bits: fields.post_bits,
        has_negative: fields.has_negative,
        per_block_scores: fields.per_block_scores,
        sections,
    })
}

fn read_u32_sequence(
    map: &[u8],
    at: usize,
    count: usize,
    error: &str,
) -> Result<Vec<u32>, FormatError> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push(read_u32_le(map, at + i * 4).ok_or_else(|| FormatError::Invalid(error.into()))?);
    }
    Ok(out)
}

fn read_block_term_starts(
    map: &[u8],
    at: usize,
    block_num: usize,
) -> Result<Vec<u32>, FormatError> {
    let mut out = Vec::with_capacity(block_num + 1);
    for i in 0..=block_num {
        out.push(
            read_u32_le(
                map,
                at.checked_add(i * 4)
                    .ok_or_else(|| FormatError::Invalid("block term start overflow".into()))?,
            )
            .ok_or_else(|| FormatError::Invalid("truncated block term starts".into()))?,
        );
    }
    Ok(out)
}

fn read_packed_i32(
    map: &[u8],
    at: usize,
    count: usize,
    bits: u8,
    truncated: &'static str,
) -> Result<Vec<i32>, FormatError> {
    let width = usize::from(bits / 8);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let pos = at + i * width;
        let value = if bits == 16 {
            i32::from(read_u16_le(map, pos).ok_or_else(|| FormatError::Invalid(truncated.into()))?)
        } else {
            read_i32_le(map, pos).ok_or_else(|| FormatError::Invalid(truncated.into()))?
        };
        out.push(value);
    }
    Ok(out)
}

fn read_term_post_starts(
    map: &[u8],
    at: usize,
    header: &BmpHeader,
) -> Result<Vec<u32>, FormatError> {
    let post_bytes = usize::from(header.post_bits / 8);
    let mut out = Vec::with_capacity(header.term_count);
    for i in 0..header.term_count {
        let pos = at + i * post_bytes;
        let value = if header.post_bits == 16 {
            u32::from(
                read_u16_le(map, pos)
                    .ok_or_else(|| FormatError::Invalid("truncated term post starts".into()))?,
            )
        } else {
            read_u32_le(map, pos)
                .ok_or_else(|| FormatError::Invalid("truncated term post starts".into()))?
        };
        out.push(value);
    }
    Ok(out)
}

fn read_block_quants(
    map: &[u8],
    at: usize,
    block_num: usize,
) -> Result<(Vec<BlockQuantView>, Vec<f32>), FormatError> {
    let mut quants = Vec::with_capacity(block_num);
    let mut block_abs_max = Vec::with_capacity(block_num);
    for b in 0..block_num {
        let pos = at + b * 16;
        let quant = BlockQuantView {
            base: read_f32_le(map, pos)
                .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
            step: read_f32_le(map, pos + 4)
                .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
            scale: read_f32_le(map, pos + 8)
                .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
            abs_max: read_f32_le(map, pos + 12)
                .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
        };
        quants.push(quant);
        block_abs_max.push(quant.abs_max);
    }
    Ok((quants, block_abs_max))
}

#[allow(clippy::too_many_arguments)]
fn decode_post_values(
    map: &[u8],
    values_at: usize,
    header: &BmpHeader,
    block_term_starts: &[u32],
    term_post_starts: &[u32],
    block_post_starts: &[u32],
    quants: &[BlockQuantView],
) -> Result<Vec<f32>, FormatError> {
    let mut post_values = vec![0.0f32; header.post_count];
    let bad = || FormatError::Invalid("truncated values".into());
    for b in 0..header.block_num {
        let (lo, hi) = (
            block_term_starts[b] as usize,
            block_term_starts[b + 1] as usize,
        );
        let q = quants[b];
        let base = block_post_starts[b] as usize;
        let block_end = block_post_starts[b + 1] as usize;
        let bits = if header.per_block_scores {
            let bits_at = header.sections[3] + header.block_num * 16 + (header.block_num + 1) * 4;
            *map.get(bits_at + b).ok_or_else(bad)?
        } else {
            header.score_bits
        };
        let byte_base = if header.per_block_scores {
            let starts_at = header.sections[3] + header.block_num * 16;
            read_u32_le(map, starts_at + b * 4)
                .map(|v| v as usize)
                .ok_or_else(bad)?
        } else {
            base * usize::from(bits / 8)
        };
        let bpp = usize::from(bits / 8);
        for ti in lo..hi {
            let ps = base + term_post_starts[ti] as usize;
            let pe = if ti + 1 < hi {
                base + term_post_starts[ti + 1] as usize
            } else {
                block_end
            };
            for (p, out_slot) in (ps..pe).zip(post_values[ps..pe].iter_mut()) {
                let pos = values_at + byte_base + (p - base) * bpp;
                *out_slot = if bits == 32 {
                    read_f32_le(map, pos).ok_or_else(bad)?
                } else {
                    let qv = if bits == 8 {
                        u16::from(*map.get(pos).ok_or_else(bad)?)
                    } else {
                        read_u16_le(map, pos).ok_or_else(bad)?
                    };
                    decode_quant(qv, q.base, q.step, q.scale)
                };
            }
        }
    }
    Ok(post_values)
}

fn compute_ivt_max_scores(
    map: &[u8],
    at: usize,
    ivt_block_ids: &[i32],
    quants: &[BlockQuantView],
    block_num: usize,
) -> Result<Vec<f32>, FormatError> {
    let mut scores = Vec::with_capacity(ivt_block_ids.len());
    for (i, &block) in ivt_block_ids.iter().enumerate() {
        let q = *map
            .get(at + i)
            .ok_or_else(|| FormatError::Invalid("truncated ivt maxima".into()))?;
        let abs_max = if block >= 0 && (block as usize) < block_num {
            quants[block as usize].abs_max
        } else {
            0.0
        };
        scores.push(if q == 0 {
            0.0
        } else {
            abs_max * (f32::from(q) / 255.0) * (1.0 + 1e-6)
        });
    }
    Ok(scores)
}

fn pack_ivt_max_q(q: u16) -> u8 {
    if q == 0 {
        0
    } else {
        ((f32::from(q) / 257.0).ceil().clamp(1.0, 255.0)) as u8
    }
}

#[inline]
fn push_varint_u32(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn read_varint_u32(bytes: &[u8], at: &mut usize) -> Option<u32> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        if shift > 28 {
            return None;
        }
        let byte = *bytes.get(*at)?;
        *at = at.checked_add(1)?;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            if value > u64::from(u32::MAX) {
                return None;
            }
            return Some(value as u32);
        }
        shift += 7;
    }
}

fn encode_threshold_section(entries: &[(u32, [f32; 4])]) -> Vec<u8> {
    let mut kept: Vec<(u32, f32, [u16; 3])> = Vec::with_capacity(entries.len());
    for &(term, th) in entries {
        let max = th[0];
        if !max.is_finite() || max <= 0.0 {
            continue;
        }
        let pack = |v: f32| -> u16 {
            if !v.is_finite() || v <= 0.0 {
                0
            } else {
                ((v / max) * 65535.0).floor().clamp(0.0, 65535.0) as u16
            }
        };
        kept.push((term, max, [pack(th[1]), pack(th[2]), pack(th[3])]));
    }
    kept.sort_unstable_by_key(|(term, _, _)| *term);
    let mut sec = Vec::with_capacity(4 + kept.len() * 11);
    push_u32(&mut sec, kept.len() as u32);
    let mut prev_term = 0u32;
    for (term, max, qs) in kept {
        push_varint_u32(&mut sec, term - prev_term);
        prev_term = term;
        sec.extend_from_slice(&max.to_le_bytes());
        for q in qs {
            sec.extend_from_slice(&q.to_le_bytes());
        }
    }
    sec
}

fn read_thresholds(
    bytes: &[u8],
    at: usize,
    term_num: usize,
) -> Result<TermThresholds, FormatError> {
    let count = read_u32_le(bytes, at)
        .ok_or_else(|| FormatError::Invalid("truncated BMP thresholds".into()))?
        as usize;
    let mut map = HashMap::with_capacity(count);
    let mut cursor = at
        .checked_add(4)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset overflow".into()))?;
    let mut prev_term = 0u32;
    for _ in 0..count {
        let (term, value, end) = read_threshold_entry(bytes, cursor, term_num, prev_term)?;
        prev_term = term;
        cursor = end;
        map.insert(term, value);
    }
    Ok(TermThresholds::from_map(map, term_num))
}

fn read_threshold_entry(
    bytes: &[u8],
    mut cursor: usize,
    term_num: usize,
    prev_term: u32,
) -> Result<(u32, [f32; 4], usize), FormatError> {
    let term = read_threshold_term_at(bytes, &mut cursor, term_num, prev_term)?;
    let end = cursor
        .checked_add(10)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| FormatError::Invalid("truncated BMP threshold entry".into()))?;
    let max = read_f32_le(bytes, cursor)
        .ok_or_else(|| FormatError::Invalid("truncated BMP threshold entry".into()))?;
    let mut qs = [0u16; 3];
    for (j, slot) in qs.iter_mut().enumerate() {
        *slot = read_u16_le(bytes, cursor + 4 + j * 2)
            .ok_or_else(|| FormatError::Invalid("truncated BMP threshold entry".into()))?;
    }
    let dec = |q: u16| -> f32 {
        if q == 0 {
            0.0
        } else {
            max * (f32::from(q) / 65535.0) * (1.0 - 1e-6)
        }
    };
    Ok((term, [max, dec(qs[0]), dec(qs[1]), dec(qs[2])], end))
}

fn read_bmp_dict_extent(map: &[u8], section12: usize) -> Result<(usize, usize), FormatError> {
    let dict_len = read_u32_le(map, section12)
        .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
        as usize;
    let dict_at = section12
        .checked_add(4)
        .ok_or_else(|| FormatError::Invalid("BMP term dictionary overflow".into()))?;
    let dict_end = dict_at
        .checked_add(dict_len)
        .ok_or_else(|| FormatError::Invalid("BMP term dictionary overflow".into()))?;
    if dict_end != map.len() {
        return Err(FormatError::Invalid(
            "BMP term dictionary extent mismatch".into(),
        ));
    }
    Ok((dict_at, dict_len))
}

fn validate_mapped_sections(
    map_len: usize,
    sec: &[usize; 13],
    header: &BmpHeader,
) -> Result<(), FormatError> {
    let term_bytes = usize::from(header.term_bits / 8);
    let block_bytes = usize::from(header.block_bits / 8);
    let score_bytes = usize::from(header.score_bits / 8);
    let post_bytes = usize::from(header.post_bits / 8);
    for (start, need) in [
        (sec[0], (header.block_num + 1) * 4),
        (sec[1], header.term_count * term_bytes),
        (sec[2], header.term_count * post_bytes),
        (sec[3], header.block_num * 16),
        (sec[4], header.post_count),
        (sec[5], header.post_count * score_bytes),
        (sec[6], (header.term_num + 1) * 4),
        (sec[7], header.ivt_len * block_bytes),
        (sec[8], header.ivt_len),
        (sec[9], header.doc_num * 4),
        (sec[11], (header.block_num + 1) * 4),
    ] {
        check_section(map_len, start, need)?;
    }
    Ok(())
}

struct BmpFlatTables {
    term_dictionary: Vec<u8>,
    block_term_starts: Vec<u32>,
    term_ids: Vec<i32>,
    term_post_starts: Vec<u32>,
    block_post_starts: Vec<u32>,
    post_offsets: Vec<u8>,
    quants: Vec<BlockQuantView>,
    block_abs_max: Vec<f32>,
    post_values: Vec<f32>,
}

fn read_bmp_flat_tables(
    map: &[u8],
    sec: &[usize; 13],
    header: &BmpHeader,
) -> Result<BmpFlatTables, FormatError> {
    let (dict_at, dict_len) = read_bmp_dict_extent(map, sec[12])?;
    let term_dictionary = map
        .get(dict_at..dict_at + dict_len)
        .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
        .to_vec();
    let block_term_starts = read_block_term_starts(map, sec[0], header.block_num)?;
    let term_ids = read_packed_i32(
        map,
        sec[1],
        header.term_count,
        header.term_bits,
        "truncated term ids",
    )?;
    let term_post_starts = read_term_post_starts(map, sec[2], header)?;
    let block_post_starts = read_u32_sequence(
        map,
        sec[11],
        header.block_num + 1,
        "truncated block post starts",
    )?;
    let post_offsets = map[sec[4]..sec[4] + header.post_count].to_vec();
    let (quants, block_abs_max) = read_block_quants(map, sec[3], header.block_num)?;
    let post_values = decode_post_values(
        map,
        sec[5],
        header,
        &block_term_starts,
        &term_post_starts,
        &block_post_starts,
        &quants,
    )?;
    Ok(BmpFlatTables {
        term_dictionary,
        block_term_starts,
        term_ids,
        term_post_starts,
        block_post_starts,
        post_offsets,
        quants,
        block_abs_max,
        post_values,
    })
}

struct BmpIvtTables {
    term_block_starts: Vec<u32>,
    ivt_block_ids: Vec<i32>,
    ivt_max_scores: Vec<f32>,
    doc_ids: Vec<u32>,
    term_thresholds: TermThresholds,
}

fn read_bmp_ivt_tables(
    map: &[u8],
    sec: &[usize; 13],
    header: &BmpHeader,
    quants: &[BlockQuantView],
) -> Result<BmpIvtTables, FormatError> {
    let term_block_starts =
        read_u32_sequence(map, sec[6], header.term_num + 1, "truncated ivt prefix")?;
    let ivt_block_ids = read_packed_i32(
        map,
        sec[7],
        header.ivt_len,
        header.block_bits,
        "truncated ivt block ids",
    )?;
    let ivt_max_scores =
        compute_ivt_max_scores(map, sec[8], &ivt_block_ids, quants, header.block_num)?;
    let doc_ids = read_u32_sequence(map, sec[9], header.doc_num, "truncated doc ids")?;
    let term_thresholds = read_thresholds(map, sec[10], header.term_num)?;
    Ok(BmpIvtTables {
        term_block_starts,
        ivt_block_ids,
        ivt_max_scores,
        doc_ids,
        term_thresholds,
    })
}

impl BmpReader {
    pub fn open(path: &Path, width: IdxWidth) -> Result<Self, FormatError> {
        // The chunk store owns the bytes: a persistence profile may hold this
        // file only as an object part. The mapping is kept: posting pages stay
        // in the OS page cache instead of being copied to the Rust heap.
        let map = crate::format::open_mapped_file(path)?;
        Self::open_mapped_at(map, 0, width)
    }

    /// Opens a BMP image embedded at `offset` inside a larger mapped file (a
    /// SMVE chunk carries a header and projection matrix before its BMP body).
    pub fn open_mapped_at(
        map: MappedFile,
        offset: usize,
        width: IdxWidth,
    ) -> Result<Self, FormatError> {
        {
            let bytes: &[u8] = &map;
            let magic_end = offset.checked_add(BMP_MAGIC.len());
            let is_quantized = magic_end
                .and_then(|end| bytes.get(offset..end))
                .is_some_and(|magic| magic == BMP_MAGIC);
            if !is_quantized {
                let tail = bytes.get(offset..).ok_or(FormatError::Truncated {
                    need: offset,
                    got: bytes.len(),
                })?;
                // Reference layout is fixed-width (u64 prefixes, I term ids,
                // u8 offsets, f32 values): validate header extents once and
                // read directly from the mapping instead of copying every
                // posting into heap `Vec`s.
                let header = bmp_reference::map_reference(tail, width)?;
                return Ok(Self {
                    block_size: header.block_size,
                    term_block_starts: Vec::new(),
                    ivt_block_ids: Vec::new(),
                    ivt_max_scores: Vec::new(),
                    term_num: header.term_num,
                    term_thresholds: TermThresholds::Dense(Vec::new()),
                    block_term_starts: Vec::new(),
                    term_ids: Vec::new(),
                    term_post_starts: Vec::new(),
                    block_post_starts: Vec::new(),
                    post_offsets: Vec::new(),
                    post_values: Vec::new(),
                    block_abs_max: Vec::new(),
                    doc_ids: Vec::new(),
                    term_dictionary: Vec::new(),
                    has_negative: false,
                    mapped: None,
                    ref_mapped: Some(ReferenceMappedReader {
                        map,
                        offset,
                        header,
                        meta: OnceLock::new(),
                    }),
                    is_reference: true,
                    ref_kths: Vec::new(),
                    ref_kth_scores: Vec::new(),
                });
            }
        }
        let header = parse_bmp_header(&map, offset)?;
        let sec = header.sections;
        let (dict_at, dict_len) = read_bmp_dict_extent(&map, sec[12])?;
        validate_mapped_sections(map.len(), &sec, &header)?;
        Ok(Self {
            block_size: header.block_size,
            term_block_starts: Vec::new(),
            ivt_block_ids: Vec::new(),
            ivt_max_scores: Vec::new(),
            term_num: header.term_num,
            term_thresholds: TermThresholds::Dense(Vec::new()),
            block_term_starts: Vec::new(),
            term_ids: Vec::new(),
            term_post_starts: Vec::new(),
            block_post_starts: Vec::new(),
            post_offsets: Vec::new(),
            post_values: Vec::new(),
            block_abs_max: Vec::new(),
            doc_ids: Vec::new(),
            term_dictionary: Vec::new(),
            has_negative: header.has_negative,
            mapped: Some(MappedReader {
                map,
                block_size: header.block_size,
                term_num: header.term_num,
                block_num: header.block_num,
                doc_num: header.doc_num,
                ivt_len: header.ivt_len,
                post_count: header.post_count,
                score_bits: header.score_bits,
                per_block_scores: header.per_block_scores,
                block_value_starts_at: sec[3] + header.block_num * 16,
                block_score_bits_at: sec[3] + header.block_num * 16 + (header.block_num + 1) * 4,
                term_bits: header.term_bits,
                block_bits: header.block_bits,
                has_negative: header.has_negative,
                term_block_starts_at: sec[0],
                term_ids_at: sec[1],
                term_post_starts_at: sec[2],
                post_bits: header.post_bits,
                block_post_starts_at: sec[11],
                quant_at: sec[3],
                offsets_at: sec[4],
                values_at: sec[5],
                ivt_term_starts_at: sec[6],
                ivt_block_ids_at: sec[7],
                ivt_max_q_at: sec[8],
                doc_ids_at: sec[9],
                thresholds_at: sec[10],
                term_dict_at: dict_at,
                term_dict_len: dict_len,
                meta: OnceLock::new(),
            }),
            ref_mapped: None,
            is_reference: false,
            ref_kths: Vec::new(),
            ref_kth_scores: Vec::new(),
        })
    }

    /// The same parse, over bytes the caller already holds.
    ///
    /// The parse produces owned flat tables, so the returned reader does not
    /// borrow `bytes`: a caller may drop them. The file image itself is the
    /// quantized/compressed format; this path decodes it into f32 arrays for
    /// the materialization-budgeted and temporary-index callers.
    pub fn from_bytes(bytes: &[u8], width: IdxWidth) -> Result<Self, FormatError> {
        if !bytes.starts_with(BMP_MAGIC) {
            let tables = bmp_reference::parse_reference(bytes, width)?;
            return Ok(Self::from_reference(tables));
        }
        let header = parse_bmp_header(bytes, 0)?;
        let sec = header.sections;
        let tables = read_bmp_flat_tables(bytes, &sec, &header)?;
        let ivt = read_bmp_ivt_tables(bytes, &sec, &header, &tables.quants)?;
        Ok(Self {
            block_size: header.block_size,
            term_block_starts: ivt.term_block_starts,
            ivt_block_ids: ivt.ivt_block_ids,
            ivt_max_scores: ivt.ivt_max_scores,
            term_num: header.term_num,
            term_thresholds: ivt.term_thresholds,
            block_term_starts: tables.block_term_starts,
            term_ids: tables.term_ids,
            term_post_starts: tables.term_post_starts,
            block_post_starts: tables.block_post_starts,
            post_offsets: tables.post_offsets,
            post_values: tables.post_values,
            block_abs_max: tables.block_abs_max,
            doc_ids: ivt.doc_ids,
            term_dictionary: tables.term_dictionary,
            has_negative: header.has_negative,
            mapped: None,
            ref_mapped: None,
            is_reference: false,
            ref_kths: Vec::new(),
            ref_kth_scores: Vec::new(),
        })
    }

    fn from_reference(tables: bmp_reference::ReferenceTables) -> Self {
        let has_kth = tables.kths.iter().any(|&k| k >= 1);
        Self {
            block_size: tables.block_size,
            term_block_starts: tables.term_block_starts,
            ivt_block_ids: tables.ivt_block_ids,
            ivt_max_scores: tables.ivt_max_scores,
            term_num: tables.term_num,
            term_thresholds: TermThresholds::Dense(Vec::new()),
            block_term_starts: tables.block_term_starts,
            term_ids: tables.term_ids,
            term_post_starts: tables.term_post_starts,
            block_post_starts: tables.block_post_starts,
            post_offsets: tables.post_offsets,
            post_values: tables.post_values,
            block_abs_max: tables.block_abs_max,
            doc_ids: tables.doc_ids,
            term_dictionary: Vec::new(),
            has_negative: tables.has_negative,
            mapped: None,
            ref_mapped: None,
            is_reference: true,
            ref_kths: if has_kth { tables.kths } else { Vec::new() },
            ref_kth_scores: if has_kth {
                tables.kth_scores
            } else {
                Vec::new()
            },
        }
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
            + self.block_post_starts.capacity() * 4
            + self.post_offsets.capacity()
            + self.post_values.capacity() * 4
            + self.block_abs_max.capacity() * 4
            + self.doc_ids.capacity() * 4
            + self.term_dictionary.capacity()
            + self.mapped.as_ref().map_or(0, MappedReader::heap_bytes)
            + self
                .ref_mapped
                .as_ref()
                .map_or(0, ReferenceMappedReader::heap_bytes)
            + self.ref_kths.capacity() * 4
            + self.ref_kth_scores.capacity() * 4
    }

    /// Safe k-th lower bound for a term at this `topk`. Zero when no bound is
    /// available (e.g. `topk > 100`).
    fn kth(&self, topk: usize, term: usize) -> f32 {
        threshold_for(self.term_thresholds.get(term).as_ref(), topk)
    }

    fn dictionary_bytes(&self) -> Option<&[u8]> {
        if let Some(mapped) = &self.mapped {
            if mapped.term_dict_len == 0 {
                return None;
            }
            mapped
                .bytes()
                .get(mapped.term_dict_at..mapped.term_dict_at + mapped.term_dict_len)
        } else if self.term_dictionary.is_empty() {
            None
        } else {
            Some(&self.term_dictionary)
        }
    }

    /// Resolves a string term through the optional FST dictionary to its
    /// numeric term id. `None` when the chunk has no dictionary or the term
    /// is absent.
    pub fn term_id(&self, term: &str) -> Option<u32> {
        let dict = self.dictionary_bytes()?;
        let map = fst::Map::new(dict).ok()?;
        let id = u32::try_from(map.get(term.as_bytes())?).ok()?;
        ((id as usize) < self.term_num).then_some(id)
    }

    /// Reverse lookup for diagnostics. FST is optimized for forward lookup,
    /// so this scans the dictionary and is not intended for query hot paths.
    pub fn term_name(&self, term_id: u32) -> Option<String> {
        use fst::Streamer;
        let dict = self.dictionary_bytes()?;
        let map = fst::Map::new(dict).ok()?;
        let mut stream = map.stream();
        while let Some((key, value)) = stream.next() {
            if value == u64::from(term_id) {
                return Some(String::from_utf8_lossy(key).into_owned());
            }
        }
        None
    }

    pub fn term_space(&self) -> usize {
        self.term_num
    }

    pub fn doc_count(&self) -> usize {
        if let Some(mapped) = &self.mapped {
            mapped.doc_num
        } else if let Some(mapped) = &self.ref_mapped {
            mapped.header.doc_num
        } else {
            self.doc_ids.len()
        }
    }

    /// Reconstructs the per-document sparse entries from the forward blocks
    /// (row ids are the image's `doc_ids`). Used by the SMVE cold-start loader
    /// so a persisted SMVE chunk restores its in-memory index without re-reading
    /// or re-projecting the tensor column.
    fn post_range(&self, block: usize, ti: usize, term_end: usize) -> std::ops::Range<usize> {
        let base = self.block_post_starts[block] as usize;
        let start = base + self.term_post_starts[ti] as usize;
        let end = if ti + 1 < term_end {
            base + self.term_post_starts[ti + 1] as usize
        } else {
            self.block_post_starts[block + 1] as usize
        };
        start..end
    }

    fn accumulate_mapped_block(
        mapped: &MappedReader,
        block: usize,
        base: usize,
        entries: &mut [Vec<(i32, f32)>],
    ) {
        let Some((term_lo, term_hi)) = mapped.term_range(block) else {
            return;
        };
        let quant = mapped.quant_at(block);
        for ti in term_lo..term_hi {
            let Some(term) = mapped.term_id_at(ti).map(|t| t as i32) else {
                break;
            };
            let Some((ps, pe)) = mapped.post_range(block, ti, term_hi) else {
                continue;
            };
            for p in ps..pe {
                let Some(offset) = mapped
                    .bytes()
                    .get(mapped.offsets_at + p)
                    .map(|v| *v as usize)
                else {
                    break;
                };
                let Some(value) = mapped.value_with(block, p, quant) else {
                    break;
                };
                if let Some(slot) = entries.get_mut(base + offset) {
                    slot.push((term, value));
                }
            }
        }
    }

    fn accumulate_flat_block(&self, block: usize, base: usize, entries: &mut [Vec<(i32, f32)>]) {
        let term_start = self.block_term_starts[block] as usize;
        let term_end = self.block_term_starts[block + 1] as usize;
        for ti in term_start..term_end {
            let term = self.term_ids[ti];
            for p in self.post_range(block, ti, term_end) {
                let offset = usize::from(self.post_offsets[p]);
                if let Some(slot) = entries.get_mut(base + offset) {
                    slot.push((term, self.post_values[p]));
                }
            }
        }
    }

    fn accumulate_ref_mapped_block(
        mapped: &ReferenceMappedReader,
        block: usize,
        entries: &mut [Vec<(i32, f32)>],
    ) {
        let bytes = mapped.bytes();
        let Some(sl) = bmp_reference::ref_block_slices(bytes, &mapped.header, block) else {
            return;
        };
        let tw = mapped.header.term_width;
        for ti in 0..sl.term_count {
            let term = ReferenceMappedReader::term_id_at(&sl, tw, ti);
            let ps = ReferenceMappedReader::prefix_at(&sl, ti);
            let pe = ReferenceMappedReader::prefix_at(&sl, ti + 1);
            for p in ps..pe {
                let offset = usize::from(sl.offsets[p]);
                let vb = &sl.values[p * 4..p * 4 + 4];
                let value = f32::from_le_bytes([vb[0], vb[1], vb[2], vb[3]]);
                if let Some(slot) = entries.get_mut(offset) {
                    slot.push((term, value));
                }
            }
        }
    }

    pub fn decode_sparse_docs(&self) -> Vec<SparseDoc> {
        let count = self.doc_count();
        let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); count];
        if let Some(mapped) = &self.mapped {
            for block in 0..mapped.block_num {
                let base = block * self.block_size;
                Self::accumulate_mapped_block(mapped, block, base, &mut entries);
            }
        } else if let Some(mapped) = &self.ref_mapped {
            let mut local: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
            for block in 0..mapped.header.block_num {
                for row in &mut local {
                    row.clear();
                }
                Self::accumulate_ref_mapped_block(mapped, block, &mut local);
                let base = block * self.block_size;
                for (off, row) in local.iter().enumerate() {
                    let index = base + off;
                    if index < count {
                        entries[index] = row.clone();
                    }
                }
            }
        } else {
            let block_num = self.block_term_starts.len().saturating_sub(1);
            for block in 0..block_num {
                let base = block * self.block_size;
                self.accumulate_flat_block(block, base, &mut entries);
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

    /// Streams documents in row order with O(block_size) working memory. Used
    /// by optimize merge so a large segment does not retain every decoded doc.
    pub fn for_each_sparse_doc(&self, mut visit: impl FnMut(u64, Vec<(i32, f32)>)) {
        let count = self.doc_count();
        if let Some(mapped) = &self.mapped {
            for block in 0..mapped.block_num {
                let base = block * self.block_size;
                let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
                Self::accumulate_mapped_block(mapped, block, 0, &mut entries);
                for (offset, row) in entries.into_iter().enumerate() {
                    let index = base + offset;
                    if index >= count {
                        break;
                    }
                    visit(u64::from(mapped.doc_id(index).unwrap_or(index as u32)), row);
                }
            }
        } else if let Some(mapped) = &self.ref_mapped {
            let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
            for block in 0..mapped.header.block_num {
                let base = block * self.block_size;
                for row in &mut entries {
                    row.clear();
                }
                Self::accumulate_ref_mapped_block(mapped, block, &mut entries);
                for (offset, row) in entries.iter().enumerate() {
                    let index = base + offset;
                    if index >= count {
                        break;
                    }
                    visit(
                        u64::from(mapped.doc_id(index).unwrap_or(index as u32)),
                        row.clone(),
                    );
                }
            }
        } else {
            let block_num = self.block_term_starts.len().saturating_sub(1);
            for block in 0..block_num {
                let base = block * self.block_size;
                let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
                self.accumulate_flat_block(block, 0, &mut entries);
                for (offset, row) in entries.into_iter().enumerate() {
                    let index = base + offset;
                    if index >= count {
                        break;
                    }
                    visit(
                        u64::from(self.doc_ids.get(index).copied().unwrap_or(index as u32)),
                        row,
                    );
                }
            }
        }
    }

    /// True when this reader's posting tables stay in a memory-mapped file
    /// (page cache) rather than owned heap `Vec`s built from an image.
    pub fn is_mapped(&self) -> bool {
        self.mapped.is_some() || self.ref_mapped.is_some()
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
        match (&self.mapped, &self.ref_mapped) {
            (Some(mapped), _) => mapped.doc_id(0).unwrap_or(0),
            (_, Some(mapped)) => mapped.doc_id(0).unwrap_or(0),
            (None, None) => self.doc_ids.first().copied().unwrap_or(0),
        }
    }

    /// Bounding `(min, max)` document ids of the chunk, or `None` when empty.
    /// Equal to `(first, last)` for the default ascending `doc_ids`; when
    /// `bp_reorder` permutes internal document positions it still bounds every
    /// row id the chunk covers.
    pub fn doc_id_bounds(&self) -> Option<(u32, u32)> {
        if self.doc_count() == 0 {
            return None;
        }
        let mut lo = u32::MAX;
        let mut hi = 0u32;
        self.for_each_doc_id(|id| {
            lo = lo.min(id);
            hi = hi.max(id);
        });
        Some((lo, hi))
    }

    pub fn doc_id_at(&self, index: usize) -> Option<u32> {
        if let Some(mapped) = &self.mapped {
            mapped.doc_id(index)
        } else if let Some(mapped) = &self.ref_mapped {
            mapped.doc_id(index)
        } else {
            self.doc_ids.get(index).copied()
        }
    }

    /// Visits every document id the chunk holds (ascending unless the chunk
    /// was built with document reordering).
    ///
    /// A BMP image stores one entry per row that **has postings**, so its
    /// document ids are not a contiguous span: a `NULL` sparse cell between two
    /// stored rows leaves a hole (`first_doc`/`doc_count` would claim the span
    /// covers it). Coverage has to be judged on these ids, not on
    /// `[first_doc, first_doc + doc_count)`. On a mapped reader the ids stay in
    /// the page cache instead of a heap `Vec`.
    pub fn for_each_doc_id(&self, mut visit: impl FnMut(u32)) {
        if let Some(mapped) = &self.mapped {
            for i in 0..mapped.doc_num {
                if let Some(id) = mapped.doc_id(i) {
                    visit(id);
                }
            }
        } else if let Some(mapped) = &self.ref_mapped {
            for chunk in mapped.doc_ids_bytes().as_chunks::<4>().0 {
                visit(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        } else {
            for &id in &self.doc_ids {
                visit(id);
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
            return search_mapped(mapped, query, topk, options, &mut allow, filtered);
        }
        if let Some(mapped) = &self.ref_mapped {
            return search_ref_mapped(mapped, query, topk, options, &mut allow, filtered);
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
        let q = normalize_flat_query(query, options.beta);
        let q_bounds = select_query_cut(&q, options.query_cut, |e| e.1.abs(), |e| i64::from(e.0));
        let threshold_allowed =
            !self.has_negative && !filtered && q_bounds.iter().all(|(_, q_score)| *q_score >= 0.0);
        let (bounds, threshold) = self.flat_query_bounds(&q_bounds, threshold_allowed, topk);

        let (order, mut best, mut scores) =
            ordered_search_plan(&bounds, threshold, self.block_size);
        for &(ub, block) in &order {
            self.score_flat_block(block, &q, &mut scores);
            self.push_flat_block_scores(block, &scores, &mut best, topk, &mut allow);
            if bmp_should_prune(ub, &best, topk, options.alpha) {
                break;
            }
        }

        // Zero-bound blocks were skipped above; if the heap is still short,
        // fill with their zero-score rows in document order.
        if best.len() < topk {
            self.fill_flat_zero_bound_blocks(&bounds, &q, &mut scores, &mut best, topk, &mut allow);
        }

        // `use_tail` scores the not-yet-finalized tail (`GetScoresTail`). A
        // built index has already turned its tail into the last block (the
        // writer pads it to `block_size`), so there is nothing left to score.
        let _ = options.use_tail;

        sorted_bmp_result(best)
    }

    fn flat_query_bounds(
        &self,
        q: &[(i32, f32)],
        threshold_allowed: bool,
        topk: usize,
    ) -> (Vec<f32>, f32) {
        let block_num = self.block_term_starts.len().saturating_sub(1);
        let mut bounds = vec![0.0f32; block_num];
        let mut threshold = 0.0f32;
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
            threshold = self.accumulate_flat_term_bounds(q, threshold_allowed, topk, &mut bounds);
        }
        (bounds, threshold)
    }

    fn accumulate_flat_term_bounds(
        &self,
        q: &[(i32, f32)],
        threshold_allowed: bool,
        topk: usize,
        bounds: &mut [f32],
    ) -> f32 {
        let mut threshold = 0.0f32;
        let term_num = self.term_num;
        // Reference images that never ran `Optimize` store `kth = -1`; derive
        // the k-th largest block maximum of the term in the same pass as the
        // bound accumulation instead (still a safe lower bound on the topk-th
        // document score for non-negative data and query weights).
        let derive_kth =
            threshold_allowed && (self.is_reference || self.term_thresholds.heap_bytes() == 0);
        let mut kth_tracker = if derive_kth {
            BlockMaxKth::new(topk)
        } else {
            BlockMaxKth::new(0)
        };
        for &(term, q_score) in q {
            if term < 0 {
                continue;
            }
            let term = term as usize;
            if term >= term_num {
                continue;
            }
            let start = self.term_block_starts[term] as usize;
            let end = self.term_block_starts[term + 1] as usize;
            let abs_q = q_score.abs();
            if derive_kth {
                kth_tracker.reset();
            }
            if derive_kth {
                for i in start..end {
                    let block = self.ivt_block_ids[i];
                    if block >= 0 && (block as usize) < bounds.len() {
                        let m = self.ivt_max_scores[i];
                        bounds[block as usize] += abs_q * m;
                        kth_tracker.observe(m);
                    }
                }
                let file_kth = self.flat_file_kth(term, topk);
                let kth_val = if file_kth > 0.0 {
                    file_kth
                } else {
                    kth_tracker.kth()
                };
                threshold = threshold.max(q_score * kth_val);
            } else {
                if threshold_allowed {
                    threshold = threshold.max(q_score * self.kth(topk, term));
                }
                for i in start..end {
                    let block = self.ivt_block_ids[i];
                    if block >= 0 && (block as usize) < bounds.len() {
                        bounds[block as usize] += abs_q * self.ivt_max_scores[i];
                    }
                }
            }
        }
        threshold
    }

    fn flat_file_kth(&self, term: usize, topk: usize) -> f32 {
        if self.ref_kths.is_empty() || topk == 0 {
            return 0.0;
        }
        let k = self.ref_kths.get(term).copied().unwrap_or(-1);
        if k < 0 || (k as usize) < topk {
            return 0.0;
        }
        let s = self.ref_kth_scores.get(term).copied().unwrap_or(0.0);
        if s.is_finite() && s > 0.0 {
            s
        } else {
            0.0
        }
    }

    fn score_flat_block(&self, block: usize, q: &[(i32, f32)], scores: &mut [f32]) {
        scores.fill(0.0);
        let term_start = self.block_term_starts[block] as usize;
        let term_end = self.block_term_starts[block + 1] as usize;
        let u = term_end - term_start;
        if q.len().saturating_mul(8) < u {
            self.accumulate_flat_by_query(block, term_start, term_end, q, scores);
        } else {
            self.accumulate_flat_by_terms(block, term_start, term_end, q, scores);
        }
    }

    fn accumulate_flat_by_query(
        &self,
        block: usize,
        term_start: usize,
        term_end: usize,
        q: &[(i32, f32)],
        scores: &mut [f32],
    ) {
        let block_terms = &self.term_ids[term_start..term_end];
        for &(term, q_score) in q {
            let Ok(off) = block_terms.binary_search(&term) else {
                continue;
            };
            let ti = term_start + off;
            self.accumulate_flat_postings(block, ti, term_end, q_score, scores);
        }
    }

    fn accumulate_flat_postings(
        &self,
        block: usize,
        ti: usize,
        term_end: usize,
        q_score: f32,
        scores: &mut [f32],
    ) {
        for p in self.post_range(block, ti, term_end) {
            let off = self.post_offsets[p] as usize;
            if let Some(slot) = scores.get_mut(off) {
                *slot += q_score * self.post_values[p];
            }
        }
    }

    fn accumulate_flat_by_terms(
        &self,
        block: usize,
        term_start: usize,
        term_end: usize,
        q: &[(i32, f32)],
        scores: &mut [f32],
    ) {
        walk_sorted_terms(
            q,
            term_start,
            term_end,
            |ti| Some(self.term_ids[ti]),
            |ti, q_score| self.accumulate_flat_postings(block, ti, term_end, q_score, scores),
        );
    }

    fn push_flat_block_scores<F>(
        &self,
        block: usize,
        scores: &[f32],
        best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
        topk: usize,
        allow: &mut F,
    ) where
        F: FnMut(usize) -> bool,
    {
        let base = block * self.block_size;
        for (off, &score) in scores.iter().enumerate() {
            let doc = base + off;
            if doc < self.doc_ids.len() {
                let doc_id = self.doc_ids[doc] as usize;
                if allow(doc_id) {
                    push_topk(best, score, doc_id, topk);
                }
            }
        }
    }

    fn fill_flat_zero_bound_blocks<F>(
        &self,
        bounds: &[f32],
        q: &[(i32, f32)],
        scores: &mut [f32],
        best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
        topk: usize,
        allow: &mut F,
    ) where
        F: FnMut(usize) -> bool,
    {
        let mut full = false;
        for (block, &bound) in bounds.iter().enumerate() {
            if bound > 0.0 {
                continue;
            }
            // A zero bound only proves zero contribution from the terms that
            // entered `bounds` (all terms unless `query_cut` cut some). Score
            // the block with the full query so returned rows keep their real
            // full-query scores rather than a literal 0.0.
            self.score_flat_block(block, q, scores);
            let base = block * self.block_size;
            for (off, &score) in scores.iter().enumerate() {
                let doc = base + off;
                if doc >= self.doc_ids.len() {
                    break;
                }
                let doc_id = self.doc_ids[doc] as usize;
                if allow(doc_id) {
                    push_topk(best, score, doc_id, topk);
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
}

fn normalize_query(
    query: &[(i32, f32)],
    beta: f32,
    order: impl Fn(&(i32, f32), &(i32, f32)) -> std::cmp::Ordering,
) -> Vec<(i32, f32)> {
    let mut q: Vec<(i32, f32)> = query.to_vec();
    if beta < 1.0 {
        let keep = ((query.len() as f32) * beta).ceil() as usize;
        q.sort_by(|a, b| order(a, b));
        q.truncate(keep.max(1));
    }
    q.sort_by_key(|(term, _)| *term);
    // Merge duplicate query terms so scoring (one weight per block term)
    // accumulates their sum.
    common::utility::merge_adjacent_terms(&q)
}

fn normalize_flat_query(query: &[(i32, f32)], beta: f32) -> Vec<(i32, f32)> {
    normalize_query(query, beta, |a, b| {
        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
    })
}

fn sorted_bmp_result(best: BinaryHeap<std::cmp::Reverse<HeapOrd>>) -> Vec<(usize, f32)> {
    common::utility::sorted_ranked_heap(best)
}

/// Search a memory-mapped quantized BMP image without materializing its
/// posting tables. Semantics match the flat reader.
#[allow(clippy::too_many_arguments)]
type BmpBestHeap = BinaryHeap<std::cmp::Reverse<HeapOrd>>;

type OrderedSearchPlan = (Vec<(f32, usize)>, BmpBestHeap, Vec<f32>);

fn ordered_search_plan(bounds: &[f32], threshold: f32, block_size: usize) -> OrderedSearchPlan {
    let cutoff = if threshold > 0.0 {
        threshold * (1.0 - 1e-6)
    } else {
        0.0
    };
    (
        order_blocks_by_bound(bounds, cutoff),
        BinaryHeap::new(),
        vec![0.0f32; block_size],
    )
}

fn bmp_should_prune(
    ub: f32,
    best: &BinaryHeap<std::cmp::Reverse<HeapOrd>>,
    topk: usize,
    alpha: f32,
) -> bool {
    if best.len() != topk {
        return false;
    }
    let min = best.peek().map(|x| (x.0).0).unwrap_or(0.0);
    ub * alpha < min * (1.0 - 1e-6)
}

/// Tracks the k-th largest non-negative value seen so far (`k <= 1024`) with
/// a single small reusable buffer in L1. Used to derive a per-term k-th
/// threshold from IVT block maxima when the file stores no `Optimize` kth.
const MAX_DERIVED_KTH: usize = 1024;

struct BlockMaxKth {
    cap: usize,
    vals: Vec<f32>,
    min: f32,
}

impl BlockMaxKth {
    /// For requests above the supported rank (`> 1024`) derived threshold
    /// tracking is disabled (`cap == 0`, so `kth()` returns 0): the 1024-th
    /// block maximum is NOT a lower bound on the `topk`-th score when `topk`
    /// exceeds 1024. File-stored `kth` values (checked against `topk` by the
    /// callers) are unaffected.
    fn new(k: usize) -> Self {
        Self {
            cap: if k <= MAX_DERIVED_KTH { k } else { 0 },
            vals: Vec::new(),
            min: 0.0,
        }
    }

    fn reset(&mut self) {
        self.vals.clear();
        self.min = 0.0;
    }

    #[inline]
    fn observe(&mut self, v: f32) {
        if self.cap == 0 {
            return;
        }
        if self.vals.len() < self.cap {
            self.vals.push(v);
            if self.vals.len() == self.cap {
                self.min = self.vals.iter().copied().fold(f32::INFINITY, f32::min);
            }
        } else if v > self.min {
            if let Some(pos) = self.vals.iter().position(|&x| x == self.min) {
                self.vals[pos] = v;
                self.min = self.vals.iter().copied().fold(f32::INFINITY, f32::min);
            }
        }
    }

    fn kth(&self) -> f32 {
        if self.cap > 0 && self.vals.len() == self.cap {
            self.min
        } else {
            0.0
        }
    }
}

fn search_mapped<F>(
    mapped: &MappedReader,
    query: &[(i32, f32)],
    topk: usize,
    options: BmpSearchOptions,
    allow: &mut F,
    filtered: bool,
) -> Vec<(usize, f32)>
where
    F: FnMut(usize) -> bool,
{
    if topk == 0 || mapped.doc_num == 0 || mapped.block_num == 0 || mapped.block_size == 0 {
        return Vec::new();
    }
    let topk = topk.min(mapped.doc_num);
    let block_size = mapped.block_size;
    let meta = mapped.metadata();

    let q = normalize_mapped_query(query, options.beta);
    let q_bounds = select_query_cut(&q, options.query_cut, |e| e.1.abs(), |e| i64::from(e.0));
    let threshold_allowed =
        !meta.has_negative && !filtered && q_bounds.iter().all(|(_, q_score)| *q_score >= 0.0);
    let (bounds, threshold) = mapped_query_bounds(mapped, &q_bounds, threshold_allowed, topk);

    let (order, mut best, mut scores) = ordered_search_plan(&bounds, threshold, block_size);
    // The open path validated these sections; slicing once per query turns
    // the per-posting hot path into contiguous reads.
    let bytes = mapped.bytes();
    let offsets = &bytes[mapped.offsets_at..mapped.offsets_at + mapped.post_count];
    let values_end = if mapped.per_block_scores {
        mapped.values_at
            + read_u32_le(bytes, mapped.block_value_starts_at + mapped.block_num * 4).unwrap_or(0)
                as usize
    } else {
        mapped.values_at + mapped.post_count * usize::from(mapped.score_bits / 8)
    };
    let values = &bytes[mapped.values_at..values_end.min(bytes.len())];
    let term_width = usize::from(mapped.term_bits / 8);
    let term_count = mapped
        .term_range(mapped.block_num - 1)
        .map(|(_, hi)| hi)
        .unwrap_or(0);
    let tids_end = (mapped.term_ids_at + term_count * term_width).min(bytes.len());
    let tids = &bytes[mapped.term_ids_at..tids_end];
    let doc_ids = &bytes[mapped.doc_ids_at..mapped.doc_ids_at + mapped.doc_num * 4];

    for (order_index, &(ub, block)) in order.iter().enumerate() {
        if let Some(&(_, next_block)) = order.get(order_index + 1) {
            prefetch_mapped_block(mapped, next_block);
        }
        scores.fill(0.0);
        score_mapped_block(mapped, &q, block, tids, offsets, values, &mut scores);
        push_mapped_block_scores(&scores, doc_ids, block * block_size, &mut best, topk, allow);
        if bmp_should_prune(ub, &best, topk, options.alpha) {
            break;
        }
    }

    fill_zero_bound_blocks(
        &bounds,
        block_size,
        |b, s| score_mapped_block(mapped, &q, b, tids, offsets, values, s),
        |doc| mapped_doc_id_at(doc_ids, doc),
        allow,
        topk,
        &mut best,
    );

    sorted_bmp_result(best)
}

fn mapped_doc_id_at(doc_ids: &[u8], doc: usize) -> Option<usize> {
    let at = doc.checked_mul(4)?;
    let b = doc_ids.get(at..at + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

fn score_mapped_block(
    mapped: &MappedReader,
    q: &[(i32, f32)],
    block: usize,
    tids: &[u8],
    offsets: &[u8],
    values: &[u8],
    scores: &mut [f32],
) {
    let Some((term_lo, term_hi)) = mapped.term_range(block) else {
        return;
    };
    if term_hi <= term_lo {
        return;
    }
    let quant = mapped.quant_at(block);
    let bits = mapped.block_score_bits(block);
    let v_base = mapped.block_value_byte_base(block);
    let Some(block_vals) = values.get(v_base..) else {
        return;
    };
    let base_post =
        read_u32_le(mapped.bytes(), mapped.block_post_starts_at + block * 4).unwrap_or(0) as usize;
    let tw = usize::from(mapped.term_bits / 8);
    let u = term_hi - term_lo;
    if q.len().saturating_mul(8) < u {
        for &(term, q_score) in q {
            if term < 0 {
                continue;
            }
            let found = match tw {
                2 => mapped_find_term_index_const::<2>(tids, term as u32, term_lo, term_hi),
                _ => mapped_find_term_index_const::<4>(tids, term as u32, term_lo, term_hi),
            };
            if let Some(ti) = found {
                mapped_accumulate_postings(
                    mapped, q_score, bits, block, base_post, ti, term_hi, &quant, offsets,
                    block_vals, scores,
                );
            }
        }
    } else {
        walk_sorted_terms(
            q,
            term_lo,
            term_hi,
            |ti| mapped_block_term_at(tids, tw, ti),
            |ti, q_score| {
                mapped_accumulate_postings(
                    mapped, q_score, bits, block, base_post, ti, term_hi, &quant, offsets,
                    block_vals, scores,
                );
            },
        );
    }
}

#[inline]
fn mapped_block_term_at(tids: &[u8], tw: usize, ti: usize) -> Option<i32> {
    if tw == 2 {
        let at = ti * 2;
        Some(u16::from_le_bytes([*tids.get(at)?, *tids.get(at + 1)?]) as i32)
    } else {
        let at = ti * 4;
        let b = tids.get(at..at + 4)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

fn push_mapped_block_scores<F>(
    scores: &[f32],
    doc_ids: &[u8],
    base: usize,
    best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
    topk: usize,
    allow: &mut F,
) where
    F: FnMut(usize) -> bool,
{
    for (off, &score) in scores.iter().enumerate() {
        let Some(doc_id) = mapped_doc_id_at(doc_ids, base + off) else {
            break;
        };
        if allow(doc_id) {
            push_topk(best, score, doc_id, topk);
        }
    }
}

#[inline]
fn mapped_find_term_index_const<const TW: usize>(
    tids: &[u8],
    term: u32,
    term_lo: usize,
    term_hi: usize,
) -> Option<usize> {
    let (mut lo, mut hi) = (term_lo, term_hi);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = mid * TW;
        let mid_term = if TW == 2 {
            u32::from(u16::from_le_bytes([*tids.get(at)?, *tids.get(at + 1)?]))
        } else {
            let b = tids.get(at..at + 4)?;
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        };
        match mid_term.cmp(&term) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(mid),
        }
    }
    None
}

/// Accumulates one term's postings of a mapped block. `bits` and byte width
/// are matched once per term (outside the posting loop), and `block_vals` is
/// already positioned at this block's first code.
#[allow(clippy::too_many_arguments)]
fn mapped_accumulate_postings(
    mapped: &MappedReader,
    q_score: f32,
    bits: u8,
    block: usize,
    base_post: usize,
    ti: usize,
    term_hi: usize,
    quant: &BlockQuantView,
    offsets: &[u8],
    block_vals: &[u8],
    scores: &mut [f32],
) {
    let Some((ps, pe)) = mapped.post_range(block, ti, term_hi) else {
        return;
    };
    let Some(offs) = offsets.get(ps..pe) else {
        return;
    };
    let ls = ps - base_post;
    let le = pe - base_post;
    let (base, step) = (quant.base, quant.step);
    match bits {
        8 => {
            if let Some(vals) = block_vals.get(ls..le) {
                for (&off, &raw) in offs.iter().zip(vals) {
                    let value = base + step * f32::from(raw);
                    if let Some(slot) = scores.get_mut(usize::from(off)) {
                        *slot += q_score * value;
                    }
                }
            }
        }
        16 => {
            if let Some(vals) = block_vals.get(ls * 2..le * 2) {
                for (&off, vb) in offs.iter().zip(vals.as_chunks::<2>().0) {
                    let raw = u16::from_le_bytes([vb[0], vb[1]]);
                    let value = base + step * f32::from(raw);
                    if let Some(slot) = scores.get_mut(usize::from(off)) {
                        *slot += q_score * value;
                    }
                }
            }
        }
        _ => {
            if let Some(vals) = block_vals.get(ls * 4..le * 4) {
                for (&off, vb) in offs.iter().zip(vals.as_chunks::<4>().0) {
                    let value = f32::from_le_bytes([vb[0], vb[1], vb[2], vb[3]]);
                    if let Some(slot) = scores.get_mut(usize::from(off)) {
                        *slot += q_score * value;
                    }
                }
            }
        }
    }
}

fn walk_sorted_terms(
    q: &[(i32, f32)],
    term_lo: usize,
    term_hi: usize,
    mut term_at: impl FnMut(usize) -> Option<i32>,
    mut apply: impl FnMut(usize, f32),
) {
    let mut qi = 0usize;
    for ti in term_lo..term_hi {
        let Some(term) = term_at(ti) else {
            break;
        };
        while qi < q.len() && q[qi].0 < term {
            qi += 1;
        }
        if qi == q.len() {
            break;
        }
        if q[qi].0 == term {
            apply(ti, q[qi].1);
        }
    }
}

fn normalize_mapped_query(query: &[(i32, f32)], beta: f32) -> Vec<(i32, f32)> {
    normalize_query(query, beta, |a, b| b.1.total_cmp(&a.1))
}

fn mapped_query_bounds(
    mapped: &MappedReader,
    q: &[(i32, f32)],
    threshold_allowed: bool,
    topk: usize,
) -> (Vec<f32>, f32) {
    let block_num = mapped.block_num;
    let mut bounds = vec![0.0f32; block_num];
    let meta = mapped.metadata();
    let ivt_bytes = mapped.bytes();
    let ivt_block_width = usize::from(mapped.block_bits / 8);
    let ivt_blocks = &ivt_bytes
        [mapped.ivt_block_ids_at..mapped.ivt_block_ids_at + mapped.ivt_len * ivt_block_width];
    let ivt_max_q = &ivt_bytes[mapped.ivt_max_q_at..mapped.ivt_max_q_at + mapped.ivt_len];
    let threshold = if ivt_block_width == 2 {
        accumulate_mapped_ivt_terms::<2>(
            mapped,
            q,
            &mut bounds,
            threshold_allowed,
            topk,
            meta,
            ivt_blocks,
            ivt_max_q,
        )
    } else {
        accumulate_mapped_ivt_terms::<4>(
            mapped,
            q,
            &mut bounds,
            threshold_allowed,
            topk,
            meta,
            ivt_blocks,
            ivt_max_q,
        )
    };
    (bounds, threshold)
}

#[allow(clippy::too_many_arguments)]
fn accumulate_mapped_ivt_terms<const BW: usize>(
    mapped: &MappedReader,
    q: &[(i32, f32)],
    bounds: &mut [f32],
    threshold_allowed: bool,
    topk: usize,
    meta: &MappedMeta,
    ivt_blocks: &[u8],
    ivt_max_q: &[u8],
) -> f32 {
    let block_num = bounds.len();
    let mut threshold = 0.0f32;
    for &(term, q_score) in q {
        if term < 0 {
            continue;
        }
        let term = term as usize;
        if term >= mapped.term_num {
            continue;
        }
        let Some((start, end)) = mapped.ivt_range(term) else {
            continue;
        };
        if start >= end {
            continue;
        }
        if threshold_allowed {
            threshold = threshold.max(q_score * mapped.kth(topk, term));
        }
        let abs_q = q_score.abs();
        let id_slice = &ivt_blocks[start * BW..end * BW];
        for (&max_q_byte, idb) in ivt_max_q[start..end]
            .iter()
            .zip(id_slice.as_chunks::<BW>().0.iter())
        {
            let block = if BW == 2 {
                u32::from(u16::from_le_bytes([idb[0], idb[1]])) as usize
            } else {
                u32::from_le_bytes([idb[0], idb[1], idb[2], idb[3]]) as usize
            };
            if block < block_num {
                let scale = meta.block_bound_scale[block];
                bounds[block] += abs_q * scale * f32::from(max_q_byte);
            }
        }
    }
    threshold
}

fn prefetch_ref_mapped_block(mapped: &ReferenceMappedReader, block: usize) {
    if block >= mapped.header.block_num {
        return;
    }
    let bytes = mapped.bytes();
    let rel = read_u64_le(bytes, mapped.header.block_offsets_at + block * 8).unwrap_or(0) as usize;
    let blo = mapped.header.data_start + rel;
    // Prefetch the block header/prefix and the first cache lines of its term
    // ids and posting arrays (safe offset-based prefetch helper).
    prefetch_bytes(bytes, blo);
    prefetch_bytes(bytes, blo + 64);
    prefetch_bytes(bytes, blo + 256);
}

fn search_ref_mapped<F>(
    mapped: &ReferenceMappedReader,
    query: &[(i32, f32)],
    topk: usize,
    options: BmpSearchOptions,
    allow: &mut F,
    filtered: bool,
) -> Vec<(usize, f32)>
where
    F: FnMut(usize) -> bool,
{
    let header = &mapped.header;
    if topk == 0 || header.doc_num == 0 || header.block_num == 0 || header.block_size == 0 {
        return Vec::new();
    }
    let topk = topk.min(header.doc_num);
    let block_size = header.block_size;
    let block_num = header.block_num;
    let meta = mapped.metadata();

    let q = normalize_flat_query(query, options.beta);
    let q_bounds = select_query_cut(&q, options.query_cut, |e| e.1.abs(), |e| i64::from(e.0));
    let threshold_allowed =
        !meta.has_negative && !filtered && q_bounds.iter().all(|(_, q_score)| *q_score >= 0.0);

    let bytes = mapped.bytes();
    let mut bounds = vec![0.0f32; block_num];
    let mut threshold = 0.0f32;
    if meta.has_negative {
        let q_abs: f32 = q_bounds.iter().map(|(_, q_score)| q_score.abs()).sum();
        if q_abs > 0.0 {
            for (b, bound) in bounds.iter_mut().enumerate() {
                *bound = q_abs * meta.block_abs_max.get(b).copied().unwrap_or(0.0);
            }
        }
    } else {
        let ivt_blocks =
            &bytes[header.ivt_block_ids_at..header.ivt_block_ids_at + header.ivt_len * 4];
        let ivt_scores =
            &bytes[header.ivt_max_scores_at..header.ivt_max_scores_at + header.ivt_len * 4];
        let mut kth_tracker = if threshold_allowed {
            BlockMaxKth::new(topk)
        } else {
            BlockMaxKth::new(0)
        };
        for &(term, q_score) in q_bounds.iter() {
            if term < 0 || term as usize >= header.term_num {
                continue;
            }
            let term = term as usize;
            let (start, end) = mapped.ivt_range(term);
            if start >= end {
                continue;
            }
            if threshold_allowed {
                kth_tracker.reset();
            }
            let abs_q = q_score.abs();
            let id_slice = &ivt_blocks[start * 4..end * 4];
            let max_slice = &ivt_scores[start * 4..end * 4];
            for (idb, msb) in id_slice
                .as_chunks::<4>()
                .0
                .iter()
                .zip(max_slice.as_chunks::<4>().0)
            {
                let block = i32::from_le_bytes([idb[0], idb[1], idb[2], idb[3]]) as usize;
                let m = f32::from_le_bytes([msb[0], msb[1], msb[2], msb[3]]);
                if block < block_num {
                    bounds[block] += abs_q * m;
                    if threshold_allowed {
                        kth_tracker.observe(m);
                    }
                }
            }
            if threshold_allowed {
                let file_kth = mapped.file_kth(term, topk);
                let kth_val = if file_kth > 0.0 {
                    file_kth
                } else {
                    kth_tracker.kth()
                };
                threshold = threshold.max(q_score * kth_val);
            }
        }
    }

    let (order, mut best, mut scores) = ordered_search_plan(&bounds, threshold, block_size);
    for (order_index, &(ub, block)) in order.iter().enumerate() {
        if let Some(&(_, next_block)) = order.get(order_index + 1) {
            prefetch_ref_mapped_block(mapped, next_block);
        }
        scores.fill(0.0);
        score_ref_mapped_block(mapped, &q, block, &mut scores);
        push_ref_mapped_block_scores(mapped, &scores, block * block_size, &mut best, topk, allow);
        if bmp_should_prune(ub, &best, topk, options.alpha) {
            break;
        }
    }

    let doc_ids = mapped.doc_ids_bytes();
    fill_zero_bound_blocks(
        &bounds,
        block_size,
        |b, s| score_ref_mapped_block(mapped, &q, b, s),
        |doc| mapped_doc_id_at(doc_ids, doc),
        allow,
        topk,
        &mut best,
    );

    sorted_bmp_result(best)
}

fn score_ref_mapped_block(
    mapped: &ReferenceMappedReader,
    q: &[(i32, f32)],
    block: usize,
    scores: &mut [f32],
) {
    let Some(sl) = bmp_reference::ref_block_slices(mapped.bytes(), &mapped.header, block) else {
        return;
    };
    let u = sl.term_count;
    if u == 0 || q.is_empty() {
        return;
    }
    let tw = mapped.header.term_width;
    if q.len().saturating_mul(8) < u {
        match tw {
            1 => ref_accumulate_by_query::<1>(&sl, q, scores),
            2 => ref_accumulate_by_query::<2>(&sl, q, scores),
            _ => ref_accumulate_by_query::<4>(&sl, q, scores),
        }
    } else {
        walk_sorted_terms(
            q,
            0,
            u,
            |ti| Some(ReferenceMappedReader::term_id_at(&sl, tw, ti)),
            |ti, q_score| ref_accumulate_postings(&sl, ti, u, q_score, scores),
        );
    }
}

fn ref_accumulate_by_query<const TW: usize>(
    sl: &bmp_reference::RefBlockSlices<'_>,
    q: &[(i32, f32)],
    scores: &mut [f32],
) {
    let u = sl.term_count;
    let ids = &sl.term_ids[..u * TW];
    for &(term, q_score) in q {
        if let Ok(ti) = ref_binary_search::<TW>(ids, u, term) {
            ref_accumulate_postings(sl, ti, u, q_score, scores);
        }
    }
}

fn ref_binary_search<const TW: usize>(ids: &[u8], u: usize, term: i32) -> Result<usize, usize> {
    let (mut lo, mut hi) = (0usize, u);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = mid * TW;
        let mid_term = if TW == 1 {
            i32::from(ids[at] as i8)
        } else if TW == 2 {
            i32::from(i16::from_le_bytes([ids[at], ids[at + 1]]))
        } else {
            i32::from_le_bytes([ids[at], ids[at + 1], ids[at + 2], ids[at + 3]])
        };
        match mid_term.cmp(&term) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

fn ref_accumulate_postings(
    sl: &bmp_reference::RefBlockSlices<'_>,
    ti: usize,
    u: usize,
    q_score: f32,
    scores: &mut [f32],
) {
    let ps = ReferenceMappedReader::prefix_at(sl, ti);
    let pe = if ti + 1 < u {
        ReferenceMappedReader::prefix_at(sl, ti + 1)
    } else {
        ReferenceMappedReader::prefix_at(sl, u)
    };
    if ps > pe || pe > sl.offsets.len() {
        return;
    }
    let offs = &sl.offsets[ps..pe];
    let vals = &sl.values[ps * 4..pe * 4];
    for (&off, vb) in offs.iter().zip(vals.as_chunks::<4>().0) {
        let value = f32::from_le_bytes([vb[0], vb[1], vb[2], vb[3]]);
        if let Some(slot) = scores.get_mut(usize::from(off)) {
            *slot += q_score * value;
        }
    }
}

fn push_ref_mapped_block_scores<F>(
    mapped: &ReferenceMappedReader,
    scores: &[f32],
    base: usize,
    best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
    topk: usize,
    allow: &mut F,
) where
    F: FnMut(usize) -> bool,
{
    let doc_ids = mapped.doc_ids_bytes();
    let count = mapped.header.doc_num;
    for (off, &score) in scores.iter().enumerate() {
        let doc = base + off;
        if doc >= count {
            break;
        }
        let doc_id = mapped_doc_id_at(doc_ids, doc).unwrap_or(0);
        if allow(doc_id) {
            push_topk(best, score, doc_id, topk);
        }
    }
}

fn fill_zero_bound_blocks<F, S>(
    bounds: &[f32],
    block_size: usize,
    mut score_block: S,
    doc_id_at: impl Fn(usize) -> Option<usize>,
    allow: &mut F,
    topk: usize,
    best: &mut BinaryHeap<std::cmp::Reverse<HeapOrd>>,
) where
    F: FnMut(usize) -> bool,
    S: FnMut(usize, &mut [f32]),
{
    if best.len() >= topk {
        return;
    }
    // Score fallback blocks with the full query rather than pushing 0.0: when
    // `query_cut` bounded the IVT subset, a zero upper bound only means zero
    // contribution from that subset, not from the full query.
    let mut scores = vec![0.0f32; block_size];
    let mut full = false;
    for (block, &bound) in bounds.iter().enumerate() {
        if bound > 0.0 {
            continue;
        }
        scores.fill(0.0);
        score_block(block, &mut scores);
        let base = block * block_size;
        for (off, &score) in scores.iter().enumerate() {
            let Some(doc_id) = doc_id_at(base + off) else {
                break;
            };
            if allow(doc_id) {
                push_topk(best, score, doc_id, topk);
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

/// `HeapResultHandler::CompareMin`: larger score is better; on a tie the
/// lower document id is better. Wrapped in `Reverse` the heap keeps the worst
/// kept entry on top.
#[derive(Clone, Copy, Debug)]
struct HeapOrd(f32, usize);
impl common::utility::RankedScore for HeapOrd {
    fn into_ranked(self) -> (usize, f32) {
        (self.1, self.0)
    }
}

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
    common::utility::push_topk(best, HeapOrd(score, doc), topk);
}

#[cfg(test)]
#[path = "bmp_tests_ut.rs"]
mod tests;
