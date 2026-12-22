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

//! Quantized, compressed sparse BMP chunk format (own layout).
//!
//! Single on-disk version: 8-byte magic `RBMPQ\0\0\1`. No earlier BMP chunk
//! format was ever shipped, so the parser accepts only this layout rather than
//! carrying compatibility branches for intermediate development versions.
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
use rayon::prelude::*;

use index::sparse::{
    decode_quant, encode_quant, order_blocks_by_bound, plan_quant, BmpSearchOptions,
    ThresholdBuilder, THRESHOLD_HEAP_BUDGET_SLOTS,
};

use crate::format::FormatError;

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

/// Incremental builder for the quantized BMP image. It consumes documents in
/// row order, flushes one block at a time, and assembles the section bytes in
/// `finish`; merge/optimize can feed chunk rows without first retaining every
/// decoded document.
pub struct BmpStreamEncoder {
    block_size: usize,
    term_num: usize,
    doc_count: u64,
    block_term_starts: Vec<u32>,
    term_ids: Vec<u32>,
    term_post_starts: Vec<u32>,
    block_post_starts: Vec<u32>,
    offsets: Vec<u8>,
    q_values: Vec<u16>,
    values_f32: Vec<f32>,
    lossless: bool,
    block_quants: Vec<[f32; 4]>,
    term_blocks: Vec<Vec<(u32, u16)>>,
    threshold_builder: ThresholdBuilder,
    term_values: Vec<f32>,
    any_u16: bool,
    any_post_u32: bool,
    has_negative: bool,
    pending_docs: u16,
    pending: Vec<(u32, u16, f32)>,
    doc_ids: Vec<u32>,
}

impl BmpStreamEncoder {
    pub fn new(block_size: usize, term_num: usize) -> Self {
        Self::new_mode(block_size, term_num, false)
    }

    pub fn new_lossless(block_size: usize, term_num: usize) -> Self {
        Self::new_mode(block_size, term_num, true)
    }

    fn new_mode(block_size: usize, term_num: usize, lossless: bool) -> Self {
        Self {
            block_size: block_size.clamp(1, 256),
            term_num,
            doc_count: 0,
            block_term_starts: vec![0],
            term_ids: Vec::new(),
            term_post_starts: Vec::new(),
            block_post_starts: vec![0],
            offsets: Vec::new(),
            q_values: Vec::new(),
            values_f32: Vec::new(),
            lossless,
            block_quants: Vec::new(),
            term_blocks: vec![Vec::new(); term_num],
            threshold_builder: ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS),
            term_values: Vec::new(),
            any_u16: false,
            any_post_u32: false,
            has_negative: false,
            pending_docs: 0,
            pending: Vec::new(),
            doc_ids: Vec::new(),
        }
    }

    pub fn push_doc<I>(&mut self, row_id: u64, entries: I)
    where
        I: IntoIterator<Item = (i32, f32)>,
    {
        let offset = self.pending_docs;
        for (term, value) in entries {
            if term < 0 || term as usize >= self.term_num {
                continue;
            }
            if value < 0.0 {
                self.has_negative = true;
            }
            self.pending.push((term as u32, offset, value));
        }
        self.doc_ids.push(row_id as u32);
        self.doc_count += 1;
        self.pending_docs += 1;
        if self.pending_docs as usize == self.block_size {
            self.flush_block();
        }
    }

    fn flush_block(&mut self) {
        let block = self.block_quants.len() as u32;
        let mut triples = std::mem::take(&mut self.pending);
        self.pending_docs = 0;
        triples.sort_unstable_by_key(|(term, offset, _)| (*term, *offset));
        let (mut base, mut step, mut bits, mut scale) = plan_quant(&triples);
        if self.lossless {
            base = 0.0;
            step = 0.0;
            bits = 32;
            scale = 0.0;
        }
        self.any_u16 |= bits > 8 && !self.lossless;
        let mut abs_max = 0.0f32;
        let mut i = 0usize;
        let block_post_base = if self.lossless {
            self.values_f32.len()
        } else {
            self.q_values.len()
        };
        while i < triples.len() {
            let term = triples[i].0;
            self.term_ids.push(term);
            let before = if self.lossless {
                self.values_f32.len()
            } else {
                self.q_values.len()
            };
            let local_start = (before - block_post_base) as u32;
            self.any_post_u32 |= local_start > u32::from(u16::MAX);
            self.term_post_starts.push(local_start);
            let mut term_max_abs = 0.0f32;
            self.term_values.clear();
            while i < triples.len() && triples[i].0 == term {
                let decoded = if self.lossless {
                    let value = triples[i].2;
                    self.values_f32.push(value);
                    value
                } else {
                    let q = encode_quant(triples[i].2, base, step, scale);
                    self.q_values.push(q);
                    decode_quant(q, base, step, scale)
                };
                self.offsets.push(triples[i].1 as u8);
                self.term_values.push(decoded);
                abs_max = abs_max.max(decoded.abs());
                term_max_abs = term_max_abs.max(decoded.abs());
                i += 1;
            }
            self.threshold_builder
                .observe_slice(term, &self.term_values);
            let qmax = if abs_max <= 0.0 {
                0
            } else {
                ((term_max_abs / abs_max) * 65535.0)
                    .ceil()
                    .clamp(0.0, 65535.0) as u16
            };
            self.term_blocks[term as usize].push((block, qmax));
        }
        self.block_term_starts.push(self.term_ids.len() as u32);
        self.block_post_starts.push(if self.lossless {
            self.values_f32.len() as u32
        } else {
            self.q_values.len() as u32
        });
        self.block_quants.push([base, step, scale, abs_max]);
    }

    pub fn finish(mut self) -> Vec<u8> {
        if self.pending_docs > 0 {
            self.flush_block();
        }
        let block_num = self.block_quants.len();
        let score_bits: u8 = if self.lossless {
            32
        } else if self.any_u16 {
            16
        } else {
            8
        };
        let post_bits: u8 = if self.any_post_u32 { 32 } else { 16 };
        let term_bits: u8 = if self.term_num <= usize::from(u16::MAX) + 1 {
            16
        } else {
            32
        };
        let block_bits: u8 = if block_num <= usize::from(u16::MAX) + 1 {
            16
        } else {
            32
        };
        let mut ivt_term_starts = Vec::with_capacity(self.term_num + 1);
        ivt_term_starts.push(0u32);
        let mut ivt_block_ids: Vec<u32> = Vec::new();
        let mut ivt_max_q: Vec<u16> = Vec::new();
        for entries in &self.term_blocks {
            for &(block, qmax) in entries {
                ivt_block_ids.push(block);
                ivt_max_q.push(qmax);
            }
            ivt_term_starts.push(ivt_block_ids.len() as u32);
        }
        let threshold_builder =
            std::mem::replace(&mut self.threshold_builder, ThresholdBuilder::new(0));
        let mut threshold_entries: Vec<(u32, [f32; 4])> =
            threshold_builder.finish().into_iter().collect();
        threshold_entries.sort_unstable_by_key(|(term, _)| *term);
        let mut sections: Vec<Vec<u8>> = Vec::with_capacity(13);
        let mut sec = Vec::with_capacity(self.block_term_starts.len() * 4);
        for v in &self.block_term_starts {
            push_u32(&mut sec, *v);
        }
        sections.push(sec);
        let mut sec = Vec::new();
        for id in &self.term_ids {
            if term_bits == 16 {
                sec.extend_from_slice(&(*id as u16).to_le_bytes());
            } else {
                push_u32(&mut sec, *id);
            }
        }
        sections.push(sec);
        let mut sec = Vec::with_capacity(self.term_post_starts.len() * usize::from(post_bits / 8));
        for &v in &self.term_post_starts {
            if post_bits == 16 {
                sec.extend_from_slice(&(v as u16).to_le_bytes());
            } else {
                push_u32(&mut sec, v);
            }
        }
        sections.push(sec);
        let mut sec = Vec::with_capacity(self.block_quants.len() * 16);
        for q in &self.block_quants {
            for v in q {
                sec.extend_from_slice(&v.to_le_bytes());
            }
        }
        sections.push(sec);
        sections.push(std::mem::take(&mut self.offsets));
        let post_count = if self.lossless {
            self.values_f32.len()
        } else {
            self.q_values.len()
        };
        let mut sec = Vec::with_capacity(post_count * usize::from(score_bits / 8));
        if self.lossless {
            for &v in &self.values_f32 {
                sec.extend_from_slice(&v.to_le_bytes());
            }
        } else {
            for &q in &self.q_values {
                if score_bits == 8 {
                    sec.push(q as u8);
                } else {
                    sec.extend_from_slice(&q.to_le_bytes());
                }
            }
        }
        sections.push(sec);
        let mut sec = Vec::with_capacity(ivt_term_starts.len() * 4);
        for v in &ivt_term_starts {
            push_u32(&mut sec, *v);
        }
        sections.push(sec);
        let mut sec = Vec::new();
        for &id in &ivt_block_ids {
            if block_bits == 16 {
                sec.extend_from_slice(&(id as u16).to_le_bytes());
            } else {
                push_u32(&mut sec, id);
            }
        }
        sections.push(sec);
        let mut sec = Vec::with_capacity(ivt_max_q.len());
        for &q in &ivt_max_q {
            sec.push(pack_ivt_max_q(q));
        }
        sections.push(sec);
        let mut sec = Vec::with_capacity(self.doc_ids.len() * 4);
        for &id in &self.doc_ids {
            push_u32(&mut sec, id);
        }
        sections.push(sec);
        let sec = encode_threshold_section(&threshold_entries);
        sections.push(sec);
        let mut sec = Vec::with_capacity(self.block_post_starts.len() * 4);
        for v in &self.block_post_starts {
            push_u32(&mut sec, *v);
        }
        sections.push(sec);
        // 12: optional fst::Map term dictionary ([u32 len][fst bytes]);
        // populated by `attach_term_dictionary`.
        sections.push(vec![0u8; 4]);

        let mut out = vec![0u8; BMP_HEADER_BYTES];
        let mut section_offsets: [u64; 13] = [0; 13];
        for (i, sec) in sections.iter().enumerate() {
            push_aligned(&mut out);
            section_offsets[i] = out.len() as u64;
            out.extend_from_slice(sec);
        }
        out[0..8].copy_from_slice(BMP_MAGIC);
        out[8..12].copy_from_slice(&(self.block_size as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(self.term_num as u32).to_le_bytes());
        out[16..20].copy_from_slice(&(block_num as u32).to_le_bytes());
        out[20..24].copy_from_slice(&(self.doc_ids.len() as u32).to_le_bytes());
        out[24..28].copy_from_slice(&(post_count as u32).to_le_bytes());
        out[28] = score_bits;
        out[29] = term_bits;
        out[30] = block_bits;
        out[31] = u8::from(self.has_negative) | (u8::from(post_bits == 32) << 1);
        for (i, off) in section_offsets.iter().enumerate() {
            out[32 + i * 8..40 + i * 8].copy_from_slice(&off.to_le_bytes());
        }
        out
    }
}

pub fn encode_bmp_lossless(
    block_size: usize,
    width: IdxWidth,
    docs: &[SparseDoc],
    term_num: usize,
) -> Vec<u8> {
    let block_size = block_size.clamp(1, 256);
    // Prefer the compact u8/u16 fixed-point representation when every block
    // round-trips every decoded value bit-for-bit. Only fall back to f32
    // (`score_bits = 32`) when regrouping cannot preserve exact scores.
    let mut all_exact = true;
    for block in docs.chunks(block_size) {
        let mut triples: Vec<(u32, u16, f32)> = Vec::new();
        for (offset, doc) in block.iter().enumerate() {
            for ei in 0..doc.entry_len() {
                let (term, value) = doc.entry_at(ei);
                if term < 0 || term as usize >= term_num {
                    continue;
                }
                triples.push((term as u32, offset as u16, value));
            }
        }
        let (base, step, _bits, scale) = plan_quant(&triples);
        for &(_, _, value) in &triples {
            let q = encode_quant(value, base, step, scale);
            if decode_quant(q, base, step, scale).to_bits() != value.to_bits() {
                all_exact = false;
                break;
            }
        }
        if !all_exact {
            break;
        }
    }
    if all_exact {
        return encode_bmp_generic(block_size, width, docs, term_num);
    }
    let mut encoder = BmpStreamEncoder::new_lossless(block_size, term_num);
    for doc in docs {
        encoder.push_doc(doc.row_id(), (0..doc.entry_len()).map(|i| doc.entry_at(i)));
    }
    encoder.finish()
}

/// Encodes pre-projected SMVE documents without copying them into
/// `Vec<(i64, Vec<(i32, f32)>)>`.
pub fn encode_bmp_encoded(
    block_size: usize,
    width: IdxWidth,
    docs: &[(u32, Vec<(u32, f32)>)],
    term_num: usize,
) -> Vec<u8> {
    encode_bmp_generic(block_size, width, docs, term_num)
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
    let mut q_values: Vec<u16> = Vec::new();
    let mut block_quants: Vec<[f32; 4]> = Vec::with_capacity(block_num);
    let mut term_blocks: Vec<Vec<(u32, u16)>> = vec![Vec::new(); term_num];
    let mut threshold_builder = ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS);
    let mut any_u16 = false;
    let mut has_negative = false;

    // Encode blocks in bounded parallel batches. Keeping the batch small
    // bounds the transient per-block triples/values while using all cores for
    // the CPU-heavy sort + quantization work.
    const ENCODE_BATCH_BLOCKS: usize = 64;
    let encode_block = |block: usize| -> EncodedBlock {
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
    };

    let mut batch_start = 0usize;
    while batch_start < block_num {
        let batch_end = (batch_start + ENCODE_BATCH_BLOCKS).min(block_num);
        let encoded: Vec<EncodedBlock> = (batch_start..batch_end)
            .into_par_iter()
            .map(encode_block)
            .collect();
        for (rel, block_out) in encoded.into_iter().enumerate() {
            let block = batch_start + rel;
            any_u16 |= block_out.any_u16;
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
            q_values.extend(block_out.q_values);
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
            block_post_starts.push(q_values.len() as u32);
        }
        batch_start = batch_end;
    }

    let score_bits: u8 = if any_u16 { 16 } else { 8 };
    let post_bits: u8 = if any_post_u32 { 32 } else { 16 };
    let term_bits: u8 = if term_num <= usize::from(u16::MAX) + 1 {
        16
    } else {
        32
    };
    let block_bits: u8 = if block_num <= usize::from(u16::MAX) + 1 {
        16
    } else {
        32
    };

    let mut ivt_term_starts: Vec<u32> = Vec::with_capacity(term_num + 1);
    ivt_term_starts.push(0);
    let mut ivt_block_ids: Vec<u32> = Vec::new();
    let mut ivt_max_q: Vec<u16> = Vec::new();
    for entries in &term_blocks {
        for &(block, qmax) in entries {
            ivt_block_ids.push(block);
            ivt_max_q.push(qmax);
        }
        ivt_term_starts.push(ivt_block_ids.len() as u32);
    }

    let mut threshold_entries: Vec<(u32, [f32; 4])> =
        threshold_builder.finish().into_iter().collect();
    threshold_entries.sort_unstable_by_key(|(term, _)| *term);

    let mut sections: Vec<Vec<u8>> = Vec::with_capacity(13);
    // 0: block term starts
    let mut sec = Vec::with_capacity(block_term_starts.len() * 4);
    for v in &block_term_starts {
        push_u32(&mut sec, *v);
    }
    sections.push(sec);
    // 1: term ids
    let mut sec = Vec::new();
    for id in &term_ids {
        if term_bits == 16 {
            sec.extend_from_slice(&(*id as u16).to_le_bytes());
        } else {
            push_u32(&mut sec, *id);
        }
    }
    sections.push(sec);
    // 2: block-local term posting starts
    let mut sec = Vec::with_capacity(term_post_starts.len() * usize::from(post_bits / 8));
    for &v in &term_post_starts {
        if post_bits == 16 {
            sec.extend_from_slice(&(v as u16).to_le_bytes());
        } else {
            push_u32(&mut sec, v);
        }
    }
    sections.push(sec);
    // 3: block quantization table (base, step, scale, abs_max)
    let mut sec = Vec::with_capacity(block_quants.len() * 16);
    for q in &block_quants {
        for v in q {
            sec.extend_from_slice(&v.to_le_bytes());
        }
    }
    sections.push(sec);
    // 4: posting offsets in block
    sections.push(offsets.clone());
    // 5: posting scores
    let mut sec = Vec::with_capacity(q_values.len() * usize::from(score_bits / 8));
    for &q in &q_values {
        if score_bits == 8 {
            sec.push(q as u8);
        } else {
            sec.extend_from_slice(&q.to_le_bytes());
        }
    }
    sections.push(sec);
    // 6: ivt term starts
    let mut sec = Vec::with_capacity(ivt_term_starts.len() * 4);
    for v in &ivt_term_starts {
        push_u32(&mut sec, *v);
    }
    sections.push(sec);
    // 7: ivt block ids
    let mut sec = Vec::new();
    for &id in &ivt_block_ids {
        if block_bits == 16 {
            sec.extend_from_slice(&(id as u16).to_le_bytes());
        } else {
            push_u32(&mut sec, id);
        }
    }
    sections.push(sec);
    // 8: ivt normalized block maxima
    let mut sec = Vec::with_capacity(ivt_max_q.len());
    for &q in &ivt_max_q {
        sec.push(pack_ivt_max_q(q));
    }
    sections.push(sec);
    // 9: doc ids
    let mut sec = Vec::with_capacity(docs.len() * 4);
    for doc in docs {
        push_u32(&mut sec, doc.row_id() as u32);
    }
    sections.push(sec);
    // 10: precomputed sparse k-th threshold entries
    let sec = encode_threshold_section(&threshold_entries);
    sections.push(sec);
    // 11: global posting start per block
    let mut sec = Vec::with_capacity(block_post_starts.len() * 4);
    for v in &block_post_starts {
        push_u32(&mut sec, *v);
    }
    sections.push(sec);

    // 12: optional fst::Map term dictionary ([u32 len][fst bytes]);
    // populated by `attach_term_dictionary`.
    sections.push(vec![0u8; 4]);

    let mut out = vec![0u8; BMP_HEADER_BYTES];
    let mut section_offsets: [u64; 13] = [0; 13];
    for (i, sec) in sections.iter().enumerate() {
        push_aligned(&mut out);
        section_offsets[i] = out.len() as u64;
        out.extend_from_slice(sec);
    }
    out[0..8].copy_from_slice(BMP_MAGIC);
    out[8..12].copy_from_slice(&(block_size as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(term_num as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(block_num as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(docs.len() as u32).to_le_bytes());
    out[24..28].copy_from_slice(&(q_values.len() as u32).to_le_bytes());
    out[28] = score_bits;
    out[29] = term_bits;
    out[30] = block_bits;
    out[31] = u8::from(has_negative) | (u8::from(post_bits == 32) << 1);
    for (i, off) in section_offsets.iter().enumerate() {
        out[32 + i * 8..40 + i * 8].copy_from_slice(&off.to_le_bytes());
    }
    out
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
    /// Mapped backing; when set, the flat tables above are empty.
    mapped: Option<MappedReader>,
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
    if let Some((lo, _)) = mapped.term_range(block) {
        let width = usize::from(mapped.term_bits / 8);
        if let Some(at) = mapped.term_ids_at.checked_add(lo.saturating_mul(width)) {
            prefetch_bytes(bytes, at);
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

    fn term_range(&self, block: usize) -> Option<(usize, usize)> {
        if block >= self.block_num {
            return Some((0, 0));
        }
        let at = self
            .term_block_starts_at
            .checked_add(block.checked_mul(4)?)?;
        let lo = read_u32_le(self.bytes(), at)? as usize;
        let hi = read_u32_le(self.bytes(), at + 4)? as usize;
        if lo > hi {
            return None;
        }
        Some((lo, hi))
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

    fn raw_q_at(&self, p: usize) -> Option<u16> {
        if self.score_bits == 8 {
            Some(u16::from(
                *self.bytes().get(self.values_at.checked_add(p)?)?,
            ))
        } else {
            read_u16_le(self.bytes(), self.values_at.checked_add(p.checked_mul(2)?)?)
        }
    }

    fn value_with(&self, p: usize, quant: BlockQuantView) -> Option<f32> {
        if self.score_bits == 32 {
            read_f32_le(self.bytes(), self.values_at.checked_add(p.checked_mul(4)?)?)
        } else {
            let raw = self.raw_q_at(p)?;
            Some(decode_quant(raw, quant.base, quant.step, quant.scale))
        }
    }

    fn ivt_range(&self, term: usize) -> Option<(usize, usize)> {
        if term >= self.term_num {
            return Some((0, 0));
        }
        let at = self.ivt_term_starts_at.checked_add(term.checked_mul(4)?)?;
        let lo = read_u32_le(self.bytes(), at)? as usize;
        let hi = read_u32_le(self.bytes(), at + 4)? as usize;
        if lo > hi {
            return None;
        }
        Some((lo, hi))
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
        let Some(th) = self.metadata().term_thresholds.get(term) else {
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

#[allow(clippy::too_many_arguments)]
fn validate_bmp_prefixes(
    bytes: &[u8],
    sec: &[usize; 13],
    block_num: usize,
    term_num: usize,
    term_count: usize,
    ivt_len: usize,
    post_count: usize,
    post_bits: u8,
) -> Result<(), FormatError> {
    let bad = || FormatError::Invalid("invalid BMP prefix ordering".into());
    let mut ivt_starts = Vec::with_capacity(term_num.saturating_add(1));
    for i in 0..=term_num {
        let at = i
            .checked_mul(4)
            .and_then(|o| sec[6].checked_add(o))
            .ok_or_else(bad)?;
        ivt_starts.push(read_u32_le(bytes, at).ok_or_else(bad)? as usize);
    }
    if ivt_starts.first() != Some(&0)
        || ivt_starts.last() != Some(&ivt_len)
        || ivt_starts.windows(2).any(|w| w[0] > w[1] || w[1] > ivt_len)
    {
        return Err(bad());
    }
    let mut term_starts = Vec::with_capacity(block_num + 1);
    for i in 0..=block_num {
        let at = i
            .checked_mul(4)
            .and_then(|o| sec[0].checked_add(o))
            .ok_or_else(bad)?;
        term_starts.push(read_u32_le(bytes, at).ok_or_else(bad)? as usize);
    }
    if term_starts.first() != Some(&0)
        || term_starts.last() != Some(&term_count)
        || term_starts
            .windows(2)
            .any(|w| w[0] > w[1] || w[1] > term_count)
    {
        return Err(bad());
    }
    let mut post_starts = Vec::with_capacity(block_num + 1);
    for i in 0..=block_num {
        let at = i
            .checked_mul(4)
            .and_then(|o| sec[11].checked_add(o))
            .ok_or_else(bad)?;
        post_starts.push(read_u32_le(bytes, at).ok_or_else(bad)? as usize);
    }
    if post_starts.first() != Some(&0)
        || post_starts.last() != Some(&post_count)
        || post_starts
            .windows(2)
            .any(|w| w[0] > w[1] || w[1] > post_count)
    {
        return Err(bad());
    }
    let width = usize::from(post_bits / 8);
    for block in 0..block_num {
        let (lo, hi) = (term_starts[block], term_starts[block + 1]);
        let span = post_starts[block + 1].saturating_sub(post_starts[block]);
        if lo > hi {
            return Err(bad());
        }
        let mut prev = 0usize;
        for ti in lo..hi {
            let at = ti
                .checked_mul(width)
                .and_then(|o| sec[2].checked_add(o))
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
    if !matches!(score_bits, 8 | 16 | 32)
        || !matches!(term_bits, 16 | 32)
        || !matches!(block_bits, 16 | 32)
    {
        return Err(FormatError::Invalid("unsupported BMP width flags".into()));
    }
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
    check_section(
        len,
        sections[0],
        block_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP block term starts overflow".into()))?,
    )?;
    let term_count = read_u32_le(bytes, sections[0] + block_num * 4)
        .ok_or_else(|| FormatError::Invalid("truncated BMP term starts".into()))?
        as usize;
    let term_bytes = usize::from(term_bits / 8);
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
            .checked_mul(usize::from(post_bits / 8))
            .ok_or_else(|| FormatError::Invalid("BMP posting starts overflow".into()))?,
    )?;
    check_section(
        len,
        sections[11],
        block_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP block post starts overflow".into()))?,
    )?;
    check_section(
        len,
        sections[3],
        block_num
            .checked_mul(16)
            .ok_or_else(|| FormatError::Invalid("BMP quant table overflow".into()))?,
    )?;
    check_section(len, sections[4], post_count)?;
    check_section(
        len,
        sections[5],
        post_count
            .checked_mul(usize::from(score_bits / 8))
            .ok_or_else(|| FormatError::Invalid("BMP values overflow".into()))?,
    )?;
    check_section(
        len,
        sections[6],
        term_num
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| FormatError::Invalid("BMP ivt prefix overflow".into()))?,
    )?;
    let ivt_len = read_u32_le(bytes, sections[6] + term_num * 4)
        .ok_or_else(|| FormatError::Invalid("truncated BMP ivt prefix".into()))?
        as usize;
    let block_bytes = usize::from(block_bits / 8);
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
        doc_num
            .checked_mul(4)
            .ok_or_else(|| FormatError::Invalid("BMP doc ids overflow".into()))?,
    )?;
    check_section(len, sections[10], 4)?;
    let threshold_count = read_u32_le(bytes, sections[10])
        .ok_or_else(|| FormatError::Invalid("truncated BMP thresholds".into()))?
        as usize;
    let rel_sec10 = sections[10]
        .checked_sub(base)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset underflow".into()))?;
    let mut threshold_cursor = sections[10]
        .checked_add(4)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset overflow".into()))?;
    let mut prev_term = 0u32;
    for _ in 0..threshold_count {
        let delta = read_varint_u32(bytes, &mut threshold_cursor)
            .ok_or_else(|| FormatError::Invalid("truncated BMP threshold term".into()))?;
        let term = prev_term
            .checked_add(delta)
            .ok_or_else(|| FormatError::Invalid("BMP threshold term overflow".into()))?;
        if term as usize >= term_num {
            return Err(FormatError::Invalid(
                "BMP threshold term out of range".into(),
            ));
        }
        prev_term = term;
        threshold_cursor = threshold_cursor
            .checked_add(10)
            .filter(|end| *end <= len)
            .ok_or_else(|| FormatError::Invalid("truncated BMP threshold entry".into()))?;
    }
    let threshold_size = threshold_cursor
        .checked_sub(sections[10])
        .ok_or_else(|| FormatError::Invalid("BMP threshold size overflow".into()))?;
    check_section(len, sections[10], threshold_size)?;
    let threshold_end_rel = rel_sec10
        .checked_add(threshold_size)
        .ok_or_else(|| FormatError::Invalid("BMP threshold offset overflow".into()))?;
    let aligned_next_rel = threshold_end_rel
        .checked_add((8 - threshold_end_rel % 8) % 8)
        .ok_or_else(|| FormatError::Invalid("BMP section alignment overflow".into()))?;
    let aligned_next = base
        .checked_add(aligned_next_rel)
        .ok_or_else(|| FormatError::Invalid("BMP section alignment overflow".into()))?;
    if sections[11] != aligned_next {
        return Err(FormatError::Invalid(
            "BMP threshold section extent mismatch".into(),
        ));
    }
    let dict_len = read_u32_le(bytes, sections[12])
        .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
        as usize;
    let dict_at = sections[12]
        .checked_add(4)
        .ok_or_else(|| FormatError::Invalid("BMP term dictionary overflow".into()))?;
    let dict_end = dict_at
        .checked_add(dict_len)
        .ok_or_else(|| FormatError::Invalid("BMP term dictionary overflow".into()))?;
    if dict_end != len {
        return Err(FormatError::Invalid(
            "BMP term dictionary extent mismatch".into(),
        ));
    }
    if dict_len > 0
        && fst::Map::new(&bytes[dict_at..dict_end])
            .map(|_| ())
            .is_err()
    {
        return Err(FormatError::Invalid("invalid BMP term dictionary".into()));
    }
    validate_bmp_prefixes(
        bytes, &sections, block_num, term_num, term_count, ivt_len, post_count, post_bits,
    )?;
    Ok(BmpHeader {
        block_size,
        term_num,
        block_num,
        doc_num,
        post_count,
        term_count,
        ivt_len,
        score_bits,
        term_bits,
        block_bits,
        post_bits,
        has_negative,
        sections,
    })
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
        let delta = read_varint_u32(bytes, &mut cursor)
            .ok_or_else(|| FormatError::Invalid("truncated BMP threshold term".into()))?;
        let term = prev_term
            .checked_add(delta)
            .ok_or_else(|| FormatError::Invalid("BMP threshold term overflow".into()))?;
        prev_term = term;
        if term as usize >= term_num {
            return Err(FormatError::Invalid(
                "BMP threshold term out of range".into(),
            ));
        }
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
        cursor = end;
        let dec = |q: u16| -> f32 {
            if q == 0 {
                0.0
            } else {
                max * (f32::from(q) / 65535.0) * (1.0 - 1e-6)
            }
        };
        map.insert(term, [max, dec(qs[0]), dec(qs[1]), dec(qs[2])]);
    }
    Ok(TermThresholds::from_map(map, term_num))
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
        _width: IdxWidth,
    ) -> Result<Self, FormatError> {
        let header = parse_bmp_header(&map, offset)?;
        let (block_size, term_num, block_num, doc_num, post_count, term_count, ivt_len) = (
            header.block_size,
            header.term_num,
            header.block_num,
            header.doc_num,
            header.post_count,
            header.term_count,
            header.ivt_len,
        );
        let term_bytes = usize::from(header.term_bits / 8);
        let block_bytes = usize::from(header.block_bits / 8);
        let score_bytes = usize::from(header.score_bits / 8);
        let post_bytes = usize::from(header.post_bits / 8);
        let sec = header.sections;
        let dict_len = read_u32_le(&map, sec[12])
            .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
            as usize;
        let dict_at = sec[12]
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
        check_section(map.len(), sec[0], (block_num + 1) * 4)?;
        check_section(map.len(), sec[1], term_count * term_bytes)?;
        check_section(map.len(), sec[2], term_count * post_bytes)?;
        check_section(map.len(), sec[3], block_num * 16)?;
        check_section(map.len(), sec[4], post_count)?;
        check_section(map.len(), sec[5], post_count * score_bytes)?;
        check_section(map.len(), sec[6], (term_num + 1) * 4)?;
        check_section(map.len(), sec[7], ivt_len * block_bytes)?;
        check_section(map.len(), sec[8], ivt_len)?;
        check_section(map.len(), sec[9], doc_num * 4)?;
        check_section(map.len(), sec[11], (block_num + 1) * 4)?;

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
            block_post_starts: Vec::new(),
            post_offsets: Vec::new(),
            post_values: Vec::new(),
            block_abs_max: Vec::new(),
            doc_ids: Vec::new(),
            term_dictionary: Vec::new(),
            has_negative: header.has_negative,
            mapped: Some(MappedReader {
                map,
                block_size,
                term_num,
                block_num,
                doc_num,
                ivt_len,
                post_count,
                score_bits: header.score_bits,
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
        })
    }

    /// The same parse, over bytes the caller already holds.
    ///
    /// The parse produces owned flat tables, so the returned reader does not
    /// borrow `bytes`: a caller may drop them. The file image itself is the
    /// quantized/compressed format; this path decodes it into f32 arrays for
    /// the materialization-budgeted and temporary-index callers.
    pub fn from_bytes(bytes: &[u8], _width: IdxWidth) -> Result<Self, FormatError> {
        let header = parse_bmp_header(bytes, 0)?;
        let map = bytes;
        let sec = header.sections;
        let dict_len = read_u32_le(map, sec[12])
            .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
            as usize;
        let dict_at = sec[12] + 4;
        let term_dictionary = map
            .get(dict_at..dict_at + dict_len)
            .ok_or_else(|| FormatError::Invalid("truncated BMP term dictionary".into()))?
            .to_vec();
        let block_num = header.block_num;
        let doc_num = header.doc_num;
        let term_num = header.term_num;
        let term_count = header.term_count;
        let post_count = header.post_count;
        let ivt_len = header.ivt_len;
        let term_bytes = usize::from(header.term_bits / 8);
        let block_bytes = usize::from(header.block_bits / 8);
        let score_bytes = usize::from(header.score_bits / 8);
        let post_bytes = usize::from(header.post_bits / 8);

        let mut block_term_starts = Vec::with_capacity(block_num + 1);
        for i in 0..=block_num {
            block_term_starts.push(
                read_u32_le(
                    map,
                    sec[0]
                        .checked_add(i * 4)
                        .ok_or_else(|| FormatError::Invalid("block term start overflow".into()))?,
                )
                .ok_or_else(|| FormatError::Invalid("truncated block term starts".into()))?,
            );
        }
        let mut term_ids = Vec::with_capacity(term_count);
        for i in 0..term_count {
            let at = sec[1] + i * term_bytes;
            let term = if header.term_bits == 16 {
                i32::from(
                    read_u16_le(map, at)
                        .ok_or_else(|| FormatError::Invalid("truncated term ids".into()))?,
                )
            } else {
                read_i32_le(map, at)
                    .ok_or_else(|| FormatError::Invalid("truncated term ids".into()))?
            };
            term_ids.push(term);
        }
        let mut term_post_starts = Vec::with_capacity(term_count);
        for i in 0..term_count {
            let at = sec[2] + i * post_bytes;
            let v = if header.post_bits == 16 {
                u32::from(
                    read_u16_le(map, at)
                        .ok_or_else(|| FormatError::Invalid("truncated term post starts".into()))?,
                )
            } else {
                read_u32_le(map, at)
                    .ok_or_else(|| FormatError::Invalid("truncated term post starts".into()))?
            };
            term_post_starts.push(v);
        }
        let mut block_post_starts = Vec::with_capacity(block_num + 1);
        for i in 0..=block_num {
            block_post_starts.push(
                read_u32_le(map, sec[11] + i * 4)
                    .ok_or_else(|| FormatError::Invalid("truncated block post starts".into()))?,
            );
        }
        let post_offsets = map[sec[4]..sec[4] + post_count].to_vec();
        let mut quants: Vec<BlockQuantView> = Vec::with_capacity(block_num);
        let mut block_abs_max = Vec::with_capacity(block_num);
        for b in 0..block_num {
            let at = sec[3] + b * 16;
            let q = BlockQuantView {
                base: read_f32_le(map, at)
                    .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
                step: read_f32_le(map, at + 4)
                    .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
                scale: read_f32_le(map, at + 8)
                    .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
                abs_max: read_f32_le(map, at + 12)
                    .ok_or_else(|| FormatError::Invalid("truncated quant".into()))?,
            };
            quants.push(q);
            block_abs_max.push(q.abs_max);
        }
        let mut raw_values = Vec::with_capacity(post_count);
        for p in 0..post_count {
            let at = sec[5] + p * score_bytes;
            let q = if header.score_bits == 8 {
                u16::from(
                    *map.get(at)
                        .ok_or_else(|| FormatError::Invalid("truncated values".into()))?,
                )
            } else {
                read_u16_le(map, at)
                    .ok_or_else(|| FormatError::Invalid("truncated values".into()))?
            };
            raw_values.push(q);
        }
        let mut post_values = vec![0.0f32; post_count];
        for b in 0..block_num {
            let (lo, hi) = (
                block_term_starts[b] as usize,
                block_term_starts[b + 1] as usize,
            );
            let q = quants[b];
            let base = block_post_starts[b] as usize;
            let block_end = block_post_starts[b + 1] as usize;
            for ti in lo..hi {
                let ps = base + term_post_starts[ti] as usize;
                let pe = if ti + 1 < hi {
                    base + term_post_starts[ti + 1] as usize
                } else {
                    block_end
                };
                for p in ps..pe {
                    post_values[p] = if header.score_bits == 32 {
                        read_f32_le(map, sec[5] + p * 4).ok_or_else(|| {
                            FormatError::Invalid("truncated lossless values".into())
                        })?
                    } else {
                        decode_quant(raw_values[p], q.base, q.step, q.scale)
                    };
                }
            }
        }
        let mut term_block_starts = Vec::with_capacity(term_num + 1);
        for i in 0..=term_num {
            term_block_starts.push(
                read_u32_le(map, sec[6] + i * 4)
                    .ok_or_else(|| FormatError::Invalid("truncated ivt prefix".into()))?,
            );
        }
        let mut ivt_block_ids = Vec::with_capacity(ivt_len);
        for i in 0..ivt_len {
            let at = sec[7] + i * block_bytes;
            let id = if header.block_bits == 16 {
                i32::from(
                    read_u16_le(map, at)
                        .ok_or_else(|| FormatError::Invalid("truncated ivt block ids".into()))?,
                )
            } else {
                read_i32_le(map, at)
                    .ok_or_else(|| FormatError::Invalid("truncated ivt block ids".into()))?
            };
            ivt_block_ids.push(id);
        }
        let mut ivt_max_scores = Vec::with_capacity(ivt_len);
        for (i, &block) in ivt_block_ids.iter().enumerate() {
            let q = *map
                .get(sec[8] + i)
                .ok_or_else(|| FormatError::Invalid("truncated ivt maxima".into()))?;
            let abs_max = if block >= 0 && (block as usize) < block_num {
                quants[block as usize].abs_max
            } else {
                0.0
            };
            ivt_max_scores.push(if q == 0 {
                0.0
            } else {
                abs_max * (f32::from(q) / 255.0) * (1.0 + 1e-6)
            });
        }
        let mut doc_ids = Vec::with_capacity(doc_num);
        for i in 0..doc_num {
            doc_ids.push(
                read_u32_le(map, sec[9] + i * 4)
                    .ok_or_else(|| FormatError::Invalid("truncated doc ids".into()))?,
            );
        }
        let term_thresholds = read_thresholds(map, sec[10], term_num)?;
        Ok(Self {
            block_size: header.block_size,
            term_block_starts,
            ivt_block_ids,
            ivt_max_scores,
            term_num,
            term_thresholds,
            block_term_starts,
            term_ids,
            term_post_starts,
            block_post_starts,
            post_offsets,
            post_values,
            block_abs_max,
            doc_ids,
            term_dictionary,
            has_negative: header.has_negative,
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
            + self.block_post_starts.capacity() * 4
            + self.post_offsets.capacity()
            + self.post_values.capacity() * 4
            + self.block_abs_max.capacity() * 4
            + self.doc_ids.capacity() * 4
            + self.term_dictionary.capacity()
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
            101..=1000 => th[3],
            _ => 0.0,
        }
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
        match &self.mapped {
            Some(mapped) => mapped.doc_num,
            None => self.doc_ids.len(),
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

    pub fn decode_sparse_docs(&self) -> Vec<SparseDoc> {
        let count = self.doc_count();
        let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); count];
        if let Some(mapped) = &self.mapped {
            for block in 0..mapped.block_num {
                let Some((term_lo, term_hi)) = mapped.term_range(block) else {
                    continue;
                };
                let quant = mapped.quant_at(block);
                let base = block * self.block_size;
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
                        let Some(value) = mapped.value_with(p, quant) else {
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
                    for p in self.post_range(block, ti, term_end) {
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

    /// Streams documents in row order with O(block_size) working memory. Used
    /// by optimize merge so a large segment does not retain every decoded doc.
    pub fn for_each_sparse_doc(&self, mut visit: impl FnMut(u64, Vec<(i32, f32)>)) {
        let count = self.doc_count();
        if let Some(mapped) = &self.mapped {
            for block in 0..mapped.block_num {
                let Some((term_lo, term_hi)) = mapped.term_range(block) else {
                    continue;
                };
                let quant = mapped.quant_at(block);
                let base = block * self.block_size;
                let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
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
                        let Some(value) = mapped.value_with(p, quant) else {
                            break;
                        };
                        if let Some(slot) = entries.get_mut(offset) {
                            slot.push((term, value));
                        }
                    }
                }
                for (offset, row) in entries.into_iter().enumerate() {
                    let index = base + offset;
                    if index >= count {
                        break;
                    }
                    visit(u64::from(mapped.doc_id(index).unwrap_or(index as u32)), row);
                }
            }
        } else {
            let block_num = self.block_term_starts.len().saturating_sub(1);
            for block in 0..block_num {
                let term_start = self.block_term_starts[block] as usize;
                let term_end = self.block_term_starts[block + 1] as usize;
                let base = block * self.block_size;
                let mut entries: Vec<Vec<(i32, f32)>> = vec![Vec::new(); self.block_size];
                for ti in term_start..term_end {
                    let term = self.term_ids[ti];
                    for p in self.post_range(block, ti, term_end) {
                        let offset = usize::from(self.post_offsets[p]);
                        if let Some(slot) = entries.get_mut(offset) {
                            slot.push((term, self.post_values[p]));
                        }
                    }
                }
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
    /// Actual first/last document ids when the chunk's id list is non-empty
    /// and sorted ascending. Merge uses these, not `row_count`, to prove
    /// source chunks do not overlap.
    pub fn doc_id_bounds(&self) -> Option<(u32, u32)> {
        let count = self.doc_count();
        if count == 0 {
            return None;
        }
        let first = self.doc_id_at(0)?;
        let mut prev = first;
        for index in 1..count {
            let id = self.doc_id_at(index)?;
            if id < prev {
                return None;
            }
            prev = id;
        }
        Some((first, prev))
    }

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
            return search_mapped(mapped, query, topk, options, &mut allow, filtered);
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
        let order = order_blocks_by_bound(&bounds, cutoff);

        let mut best: BinaryHeap<std::cmp::Reverse<HeapOrd>> = BinaryHeap::new();
        let mut scores = vec![0.0f32; self.block_size];
        for &(ub, block) in &order {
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
                    for p in self.post_range(block, ti, term_end) {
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
                        for p in self.post_range(block, ti, term_end) {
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

/// Search a memory-mapped quantized BMP image without materializing its
/// posting tables. Semantics match the flat reader.
#[allow(clippy::too_many_arguments)]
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
    let block_num = mapped.block_num;
    let block_size = mapped.block_size;
    let meta = mapped.metadata();

    let mut q: Vec<(i32, f32)> = query.to_vec();
    if options.beta < 1.0 {
        let keep = ((query.len() as f32) * options.beta).ceil() as usize;
        q.sort_by(|a, b| b.1.total_cmp(&a.1));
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
    let ivt_bytes = mapped.bytes();
    let ivt_block_width = usize::from(mapped.block_bits / 8);
    let ivt_blocks = &ivt_bytes
        [mapped.ivt_block_ids_at..mapped.ivt_block_ids_at + mapped.ivt_len * ivt_block_width];
    let ivt_max_q = &ivt_bytes[mapped.ivt_max_q_at..mapped.ivt_max_q_at + mapped.ivt_len];
    for &(term, q_score) in &q {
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
        for (offset, &max_q_byte) in ivt_max_q[start..end].iter().enumerate() {
            let i = start + offset;
            let off = i * ivt_block_width;
            let block = if ivt_block_width == 2 {
                u32::from(u16::from_le_bytes([ivt_blocks[off], ivt_blocks[off + 1]]))
            } else {
                u32::from_le_bytes([
                    ivt_blocks[off],
                    ivt_blocks[off + 1],
                    ivt_blocks[off + 2],
                    ivt_blocks[off + 3],
                ])
            };
            let block_id = block as usize;
            if block_id < block_num {
                let max_q = u16::from(max_q_byte);
                let scale = meta.block_bound_scale.get(block_id).copied().unwrap_or(0.0);
                bounds[block_id] += abs_q * scale * f32::from(max_q);
            }
        }
    }

    let cutoff = if threshold > 0.0 {
        threshold * (1.0 - 1e-6)
    } else {
        0.0
    };
    let order = order_blocks_by_bound(&bounds, cutoff);
    let mut best: BinaryHeap<std::cmp::Reverse<HeapOrd>> = BinaryHeap::new();
    let mut scores = vec![0.0f32; block_size];
    // The open path validated these sections; slicing once per query turns
    // the per-posting hot path into unchecked contiguous reads.
    let bytes = mapped.bytes();
    let offsets = &bytes[mapped.offsets_at..mapped.offsets_at + mapped.post_count];
    let values = &bytes[mapped.values_at
        ..mapped.values_at + mapped.post_count * usize::from(mapped.score_bits / 8)];
    let doc_ids = &bytes[mapped.doc_ids_at..mapped.doc_ids_at + mapped.doc_num * 4];
    let raw_q = |p: usize| -> u16 {
        if mapped.score_bits == 8 {
            u16::from(values[p])
        } else {
            u16::from_le_bytes([values[p * 2], values[p * 2 + 1]])
        }
    };
    let value32 = |p: usize| -> f32 {
        let at = p * 4;
        f32::from_le_bytes([values[at], values[at + 1], values[at + 2], values[at + 3]])
    };
    let doc_id_at = |doc: usize| -> Option<usize> {
        let at = doc.checked_mul(4)?;
        let b = doc_ids.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };

    for (order_index, &(ub, block)) in order.iter().enumerate() {
        if let Some(&(_, next_block)) = order.get(order_index + 1) {
            prefetch_mapped_block(mapped, next_block);
        }
        scores.fill(0.0);
        let Some((term_lo, term_hi)) = mapped.term_range(block) else {
            continue;
        };
        let quant = mapped.quant_at(block);
        let u = term_hi.saturating_sub(term_lo);
        let decode_q = |q: u16| quant.base + quant.step * f32::from(q);
        if u == 0 {
            continue;
        }
        if q.len().saturating_mul(8) < u {
            for &(term, q_score) in &q {
                if term < 0 {
                    continue;
                }
                let term = term as u32;
                let (mut lo, mut hi) = (term_lo, term_hi);
                let mut found = None;
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let Some(mid_term) = mapped.term_id_at(mid) else {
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
                let Some(ti) = found else {
                    continue;
                };
                let Some((ps, pe)) = mapped.post_range(block, ti, term_hi) else {
                    continue;
                };
                for (p, &off) in offsets.iter().enumerate().take(pe).skip(ps) {
                    let value = if mapped.score_bits == 32 {
                        value32(p)
                    } else {
                        decode_q(raw_q(p))
                    };
                    if let Some(slot) = scores.get_mut(usize::from(off)) {
                        *slot += q_score * value;
                    }
                }
            }
        } else {
            let mut qi = 0usize;
            for ti in term_lo..term_hi {
                let Some(term) = mapped.term_id_at(ti).map(|t| t as i32) else {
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
                    let Some((ps, pe)) = mapped.post_range(block, ti, term_hi) else {
                        continue;
                    };
                    for (p, &off) in offsets.iter().enumerate().take(pe).skip(ps) {
                        let value = if mapped.score_bits == 32 {
                            value32(p)
                        } else {
                            decode_q(raw_q(p))
                        };
                        if let Some(slot) = scores.get_mut(usize::from(off)) {
                            *slot += q_score * value;
                        }
                    }
                }
            }
        }
        let base = block * block_size;
        for (off, &score) in scores.iter().enumerate() {
            let Some(doc_id) = doc_id_at(base + off) else {
                break;
            };
            if allow(doc_id) {
                push_topk(&mut best, score, doc_id, topk);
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
                let Some(doc_id) = doc_id_at(base + off) else {
                    break;
                };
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

    let mut out: Vec<(usize, f32)> = best.into_iter().map(|r| ((r.0).1, (r.0).0)).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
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
    let entry = HeapOrd(score, doc);
    if best.len() < topk {
        best.push(std::cmp::Reverse(entry));
    } else if let Some(worst) = best.peek() {
        if entry > worst.0 {
            if let Some(mut top) = best.peek_mut() {
                *top = std::cmp::Reverse(entry);
            }
        }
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
            flat.term_thresholds.heap_bytes() <= 64 * size_of::<(u32, [f32; 4])>(),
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
    #[test]
    fn corrupt_threshold_extent_is_rejected() {
        let docs: Vec<SparseDoc> = (0..16u64).map(|i| (i, vec![(1, 1.0)])).collect();
        let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
        let sec10 =
            u64::from_le_bytes(bytes[32 + 10 * 8..40 + 10 * 8].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(bytes[sec10..sec10 + 4].try_into().unwrap());
        bytes[sec10..sec10 + 4].copy_from_slice(&(count + 1).to_le_bytes());
        assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
    }

    #[test]
    fn corrupt_prefix_returns_error_instead_of_panicking() {
        let docs: Vec<SparseDoc> = (0..16u64).map(|i| (i, vec![(1, 1.0)])).collect();
        let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
        // Corrupt the first block term-start prefix: make it non-monotone /
        // past the declared term count.
        let sec0 = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        let bad = 9999u32.to_le_bytes();
        bytes[sec0..sec0 + 4].copy_from_slice(&bad);
        assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
        let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
        let sec6 = u64::from_le_bytes(bytes[32 + 6 * 8..40 + 6 * 8].try_into().unwrap()) as usize;
        let bad = u32::MAX.to_le_bytes();
        bytes[sec6 + 4..sec6 + 8].copy_from_slice(&bad);
        assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
    }

    #[test]
    fn fst_term_dictionary_roundtrips_flat_and_mapped() {
        let docs: Vec<SparseDoc> = vec![(0, vec![(0, 1.0)]), (1, vec![(2, 2.0)])];
        let vocab = vec!["apple".to_string(), String::new(), "banana".to_string()];
        let image = encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 4, &vocab).unwrap();
        let flat = BmpReader::from_bytes(&image, IdxWidth::I32).unwrap();
        assert_eq!(flat.term_id("apple"), Some(0));
        assert_eq!(flat.term_id("banana"), Some(2));
        assert_eq!(flat.term_id("missing"), None);
        assert_eq!(flat.term_name(0).as_deref(), Some("apple"));
        assert_eq!(flat.term_name(2).as_deref(), Some("banana"));
        let path = std::env::temp_dir().join(format!(
            "bmp-fst-dict-{}-{}.idx",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &image).unwrap();
        let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(mapped.term_id("apple"), Some(0));
        assert_eq!(mapped.term_id("banana"), Some(2));
        assert_eq!(mapped.term_id("missing"), None);
    }

    #[test]
    fn fst_term_dictionary_rejects_duplicates_and_corruption() {
        let docs: Vec<SparseDoc> = vec![(0, vec![(0, 1.0)])];
        let dup = vec!["same".to_string(), "same".to_string()];
        assert!(encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 2, &dup).is_err());
        let vocab = vec!["apple".to_string()];
        let mut image = encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 2, &vocab).unwrap();
        let header = parse_bmp_header(&image, 0).unwrap();
        let at = header.sections[12] + 4;
        let end = at + 8.min(image.len() - at);
        for byte in &mut image[at..end] {
            *byte = 0xff;
        }
        assert!(BmpReader::from_bytes(&image, IdxWidth::I32).is_err());
    }
}
