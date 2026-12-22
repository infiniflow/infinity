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

//! Block-max sparse retrieval, ported class by class from the reference
//! (`src/storage/knn_index/sparse/{bmp_fwd,bmp_ivt,bmp_alg}.cppm`).
//!
//! [`BlockFwd`] groups documents into blocks of [`BMP_BLOCK_SIZE`] and keeps,
//! per block, every term with its within-block offsets and scores.
//! [`BMPIvt`] is the inverted index over completed blocks: per term, the block
//! ids, the block maxima and the postings. [`BmpAlg`] (= C++ `BMPAlg`) wires
//! the two together and implements `SearchKnn`.
//!
//! The reference's mmap variants (`BMPOwnMem::kFalse`) are represented by
//! `infinity-storage::bmp`, which reads the same byte layout.
//!
//! A query:
//!
//!   1. derives `threshold = max(term_score * kth(topk))`,
//!   2. accumulates a per-block upper bound from the terms' block maxima
//!      (`Calculate2`),
//!   3. visits blocks with `upper_bound >= threshold`, highest bound first,
//!   4. scores the block from the forward index (`GetScores`) and stops once
//!      `upper_bound * alpha` is below the current k-th score,
//!   5. optionally scores the tail rows that do not fill a whole block.

use rayon::prelude::*;
use std::collections::{BinaryHeap, HashMap};
use std::sync::OnceLock;

/// `INFINITY_BMP_FORCE_U8=1` forces the lossy u8 score width even when a
/// decimal grid would fit u16; default keeps exact u16 precision.
fn force_u8_quantization() -> bool {
    static FORCE: OnceLock<bool> = OnceLock::new();
    *FORCE.get_or_init(|| {
        std::env::var("INFINITY_BMP_FORCE_U8")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    })
}

/// `BMP_BLOCK_SIZE` (`src/common/default_values.cppm:184`).
pub const BMP_BLOCK_SIZE: usize = 16;

/// Upper bound for the owned scratch and result vectors of a BMP probe. The
/// partitions' scores are reused one block at a time. The block order, query
/// terms and top-k entries also need room for sorting and capacity growth.
pub fn search_workspace_bytes(
    query_terms: usize,
    topk: usize,
    docs: usize,
    block_size: usize,
) -> usize {
    let blocks = docs.div_ceil(block_size.max(1));
    let scores = if docs == 0 { 0 } else { block_size };
    let candidates = topk.saturating_add(scores).min(docs);
    query_terms
        .saturating_add(blocks)
        .saturating_add(candidates)
        .saturating_mul(4 * size_of::<(usize, f32)>())
        .saturating_add(scores.saturating_mul(2 * size_of::<f32>()))
        .saturating_add(256)
}

/// A sparse vector: `(index, value)` pairs sorted by index.
pub type SparseVec = Vec<(u32, f32)>;

/// `BMPAlgBase::SearchKnn` options.
/// C++: `BmpSearchOptions` (`bmp_util.cppm:104`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BmpSearchOptions {
    pub alpha: f32,
    pub beta: f32,
    pub use_tail: bool,
}

impl Default for BmpSearchOptions {
    fn default() -> Self {
        Self {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
        }
    }
}

/// One term's postings inside a block.
///
/// Kept as an owned view for tests and callers that want a materialized block.
/// [`BlockFwd`] itself stores block terms in flat arrays so a block holding
/// thousands of distinct terms does not create thousands of tiny allocations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockTerm {
    pub term_id: u32,
    /// Offsets of the matching documents inside the block.
    pub block_offsets: Vec<u16>,
    /// Score of each document, parallel to `block_offsets`.
    pub values: Vec<f32>,
}

/// Documents buffered until a block fills.
/// C++: `TailFwd<DataType, IdxType>` (`bmp_fwd.cppm`).
#[derive(Clone, Debug, Default)]
pub struct TailFwd {
    docs: Vec<SparseVec>,
}

impl TailFwd {
    pub fn new() -> Self {
        Self::default()
    }

    /// C++: `TailFwd::AddDoc`; returns the number of buffered documents.
    pub fn add_doc(&mut self, doc: &[(u32, f32)]) -> usize {
        self.docs.push(doc.to_vec());
        self.docs.len()
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// C++: `GetTailTerms`.
    pub fn get_tail_terms(&self) -> &[SparseVec] {
        &self.docs
    }

    /// C++: `ToBlockFwd` — groups the buffered documents by term. The
    /// reference sorts by term only; ties are ordered by document offset here
    /// so the block layout is deterministic.
    pub fn to_block_fwd(&self) -> Vec<BlockTerm> {
        let mut pairs: Vec<(u32, u16, f32)> = Vec::new();
        for (offset, doc) in self.docs.iter().enumerate() {
            for &(term, value) in doc {
                pairs.push((term, offset as u16, value));
            }
        }
        pairs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut out: Vec<BlockTerm> = Vec::new();
        for (term, offset, value) in pairs {
            match out.last_mut() {
                Some(last) if last.term_id == term => {
                    last.block_offsets.push(offset);
                    last.values.push(value);
                }
                _ => out.push(BlockTerm {
                    term_id: term,
                    block_offsets: vec![offset],
                    values: vec![value],
                }),
            }
        }
        out
    }

    /// C++: `GetScores` — dot product of each buffered document with the
    /// query, in document order.
    pub fn get_scores(&self, query: &[(u32, f32)]) -> Vec<f32> {
        let mut res = vec![0.0f32; self.docs.len()];
        for (offset, doc) in self.docs.iter().enumerate() {
            let mut j = 0;
            for &(term, q_score) in query {
                while j < doc.len() && doc[j].0 < term {
                    j += 1;
                }
                if j == doc.len() {
                    break;
                }
                if doc[j].0 == term {
                    res[offset] += q_score * doc[j].1;
                    j += 1;
                }
            }
        }
        res
    }
}

/// Compact term-id array: u16 while all ids fit, promoted once to u32 if a
/// larger term appears.
#[derive(Clone, Debug)]
enum TermIds {
    U16(Vec<u16>),
    U32(Vec<u32>),
}

impl TermIds {
    fn new() -> Self {
        Self::U16(Vec::new())
    }

    fn len(&self) -> usize {
        match self {
            Self::U16(v) => v.len(),
            Self::U32(v) => v.len(),
        }
    }

    fn push(&mut self, term: u32) {
        match self {
            Self::U16(v) if term <= u32::from(u16::MAX) => v.push(term as u16),
            Self::U16(v) => {
                let mut wide: Vec<u32> = v.iter().map(|&t| u32::from(t)).collect();
                wide.push(term);
                *self = Self::U32(wide);
            }
            Self::U32(v) => v.push(term),
        }
    }

    fn get(&self, index: usize) -> u32 {
        match self {
            Self::U16(v) => u32::from(v[index]),
            Self::U32(v) => v[index],
        }
    }

    fn binary_search_range(
        &self,
        range: std::ops::Range<usize>,
        term: u32,
    ) -> Result<usize, usize> {
        let (mut lo, mut hi) = (range.start, range.end);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.get(mid).cmp(&term) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::U16(v) => v.capacity() * size_of::<u16>(),
            Self::U32(v) => v.capacity() * size_of::<u32>(),
        }
    }

    fn to_vec(&self) -> Vec<u32> {
        match self {
            Self::U16(v) => v.iter().map(|&x| u32::from(x)).collect(),
            Self::U32(v) => v.clone(),
        }
    }
}

impl Default for TermIds {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-block score quantization: decoded posting value = base + step * q.
#[derive(Clone, Copy, Debug)]
struct BlockQuant {
    base: f32,
    step: f32,
    /// Non-zero for an exact grid (`value = base + q / scale`); zero for the
    /// lossy fallback (`value = base + q * step`).
    scale: f32,
    /// max(|decoded value|) in the block; scales the per-term block maxima.
    abs_max: f32,
}

pub fn plan_quant(values: &[(u32, u16, f32)]) -> (f32, f32, u8, f32) {
    const SCALES: [f32; 21] = [
        1.0, 2.0, 4.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 250.0, 500.0, 1000.0, 2000.0,
        2500.0, 5000.0, 10000.0, 20000.0, 25000.0, 50000.0, 65535.0,
    ];
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for &(_, _, v) in values {
        if !v.is_finite() {
            return (0.0, 1.0, 8, 0.0);
        }
        min = min.min(v);
        max = max.max(v);
    }
    if !min.is_finite() || !max.is_finite() {
        return (0.0, 1.0, 8, 0.0);
    }
    // Non-negative blocks anchor at zero so `q / scale` reproduces the
    // original decimal `f32` value directly; signed blocks anchor at `min`.
    let base = if min >= 0.0 { 0.0 } else { min };
    let span = max - base;
    if span == 0.0 {
        return (base, 1.0, 8, 1.0);
    }
    for &scale in &SCALES {
        if span * scale <= 255.5 && fits_exact_grid(values, base, scale) {
            return (base, 1.0 / scale, 8, scale);
        }
    }
    if !force_u8_quantization() {
        for &scale in &SCALES {
            if span * scale <= 65535.5 && fits_exact_grid(values, base, scale) {
                return (base, 1.0 / scale, 16, scale);
            }
        }
    }
    if force_u8_quantization() {
        (base, span / 255.0, 8, 0.0)
    } else {
        // Arbitrary f32 data: keep 16-bit precision by default. The former
        // lossy u8 fallback changed near-tie rankings on amd64 CI; env
        // `INFINITY_BMP_FORCE_U8=1` remains the explicit memory/precision
        // trade-off.
        (base, span / 65535.0, 16, 0.0)
    }
}

pub fn encode_quant(value: f32, base: f32, step: f32, scale: f32) -> u16 {
    let q = if scale > 0.0 {
        ((value - base) * scale).round().max(0.0)
    } else {
        ((value - base) / step).round().max(0.0)
    };
    q.min(65535.0) as u16
}

pub fn decode_quant(q: u16, base: f32, step: f32, _scale: f32) -> f32 {
    // Multiply by the cached reciprocal step: one multiply-add per posting
    // instead of a division. The rounding difference is < 1 ulp per score.
    base + step * f32::from(q)
}

fn fits_exact_grid(values: &[(u32, u16, f32)], base: f32, scale: f32) -> bool {
    for &(_, _, v) in values {
        let q = ((v - base) * scale).round();
        if ((base + q / scale) - v).abs() > 1.5e-6 {
            return false;
        }
    }
    true
}

/// The forward index: per block, its terms sorted by term id.
///
/// Flat arrays with per-block u8/u16 score quantization; a sparse block with
/// `U` terms pays no per-term `Vec` allocations. C++:
/// `BlockFwd<DataType, IdxType, BMPOwnMem::kTrue>` (`bmp_fwd.cppm`).
#[derive(Clone, Debug)]
pub struct BlockFwd {
    block_size: usize,
    /// `block_term_starts[b]..block_term_starts[b + 1]` indexes `term_ids`.
    block_term_starts: Vec<u32>,
    term_ids: TermIds,
    /// Block-local posting prefix (`u16` while a block fits, promoted to u32
    /// if a block ever exceeds 65535 postings).
    term_post_starts: TermIds,
    /// Global posting start per block, including one trailing total.
    block_post_starts: Vec<u32>,
    offsets: Vec<u8>,
    values_u8: Vec<u8>,
    values_u16: Vec<u16>,
    use16: bool,
    block_quant: Vec<BlockQuant>,
    tail: TailFwd,
}

impl BlockFwd {
    /// C++: `BlockFwd(block_size)`. The on-disk layout stores u8 offsets, so
    /// a block holds at most 256 documents (the SQL option validates the same
    /// bound); clamping keeps a direct caller from silently wrapping an offset.
    pub fn new(block_size: usize) -> Self {
        Self {
            block_size: block_size.clamp(1, 256),
            block_term_starts: vec![0],
            term_ids: TermIds::new(),
            term_post_starts: TermIds::new(),
            block_post_starts: vec![0],
            offsets: Vec::new(),
            values_u8: Vec::new(),
            values_u16: Vec::new(),
            use16: false,
            block_quant: Vec::new(),
            tail: TailFwd::new(),
        }
    }

    /// C++: `AddDoc` — buffers a document and returns the documents of a block
    /// that just completed (the caller feeds them to the inverted index).
    pub fn add_doc(&mut self, doc: &[(u32, f32)]) -> Option<TailFwd> {
        if self.tail.add_doc(doc) < self.block_size {
            return None;
        }
        let done = std::mem::take(&mut self.tail);
        self.push_block(&done);
        Some(done)
    }

    fn promote_to_u16(&mut self) {
        if self.use16 {
            return;
        }
        self.values_u16.reserve(self.values_u8.len());
        self.values_u16
            .extend(self.values_u8.iter().map(|&q| u16::from(q)));
        self.values_u8 = Vec::new();
        self.use16 = true;
    }

    fn postings_len(&self) -> usize {
        if self.use16 {
            self.values_u16.len()
        } else {
            self.values_u8.len()
        }
    }

    fn q_at(&self, p: usize) -> u16 {
        if self.use16 {
            self.values_u16[p]
        } else {
            u16::from(self.values_u8[p])
        }
    }

    fn value_at(&self, block_id: usize, p: usize) -> f32 {
        let quant = self.block_quant[block_id];
        decode_quant(self.q_at(p), quant.base, quant.step, quant.scale)
    }

    fn block_abs_max(&self, block_id: usize) -> f32 {
        self.block_quant
            .get(block_id)
            .map(|q| q.abs_max)
            .unwrap_or(0.0)
    }

    fn decode_upper_bound(&self, block_id: usize, max_q: u16) -> f32 {
        if max_q == 0 {
            return 0.0;
        }
        self.block_abs_max(block_id) * (f32::from(max_q) / 65535.0) * (1.0 + 1e-6)
    }

    fn push_block(&mut self, done: &TailFwd) {
        let postings: usize = done.docs.iter().map(Vec::len).sum();
        let mut triples: Vec<(u32, u16, f32)> = Vec::with_capacity(postings);
        for (offset, doc) in done.docs.iter().enumerate() {
            let offset = offset as u16;
            for &(term, value) in doc {
                triples.push((term, offset, value));
            }
        }
        // Stable in effect: sorting on (term, offset) keeps the rows of a term
        // in document order, matching `TailFwd::ToBlockFwd`.
        triples.sort_unstable_by_key(|(term, offset, _)| (*term, *offset));
        let (base, step, bits, scale) = plan_quant(&triples);
        if bits > 8 {
            self.promote_to_u16();
        }
        let mut abs_max = 0.0f32;
        let mut i = 0usize;
        let block_post_base = *self.block_post_starts.last().unwrap_or(&0) as usize;
        while i < triples.len() {
            let term = triples[i].0;
            self.term_ids.push(term);
            self.term_post_starts
                .push((self.postings_len() - block_post_base) as u32);
            while i < triples.len() && triples[i].0 == term {
                let q = encode_quant(triples[i].2, base, step, scale);
                self.offsets.push(triples[i].1 as u8);
                if self.use16 {
                    self.values_u16.push(q);
                } else {
                    self.values_u8.push(q.min(255) as u8);
                }
                let decoded = decode_quant(q, base, step, scale);
                abs_max = abs_max.max(decoded.abs());
                i += 1;
            }
        }
        self.block_post_starts.push(self.postings_len() as u32);
        self.block_term_starts.push(self.term_ids.len() as u32);
        self.block_quant.push(BlockQuant {
            base,
            step,
            scale,
            abs_max,
        });
    }

    fn block_term_range(&self, block_id: usize) -> std::ops::Range<usize> {
        let blocks = self.block_num();
        if block_id >= blocks {
            return 0..0;
        }
        let start = self.block_term_starts[block_id] as usize;
        let end = self.block_term_starts[block_id + 1] as usize;
        start..end
    }

    fn post_range(&self, block_id: usize, ti: usize, term_end: usize) -> std::ops::Range<usize> {
        let base = self.block_post_starts[block_id] as usize;
        let start = base + self.term_post_starts.get(ti) as usize;
        let end = if ti + 1 < term_end {
            base + self.term_post_starts.get(ti + 1) as usize
        } else {
            self.block_post_starts[block_id + 1] as usize
        };
        start..end
    }

    /// C++: `GetBlockTerms`, materialized for tests. Production search walks
    /// the flat arrays directly and never allocates per term.
    pub fn get_block_terms(&self, block_id: usize) -> Vec<BlockTerm> {
        let range = self.block_term_range(block_id);
        let term_end = range.end;
        range
            .map(|ti| {
                let posts = self.post_range(block_id, ti, term_end);
                BlockTerm {
                    term_id: self.term_ids.get(ti),
                    block_offsets: self.offsets[posts.clone()]
                        .iter()
                        .map(|offset| u16::from(*offset))
                        .collect(),
                    values: posts.map(|p| self.value_at(block_id, p)).collect(),
                }
            })
            .collect()
    }

    /// C++: `GetScoresTail`.
    pub fn get_scores_tail(&self, query: &[(u32, f32)]) -> Vec<f32> {
        self.tail.get_scores(query)
    }

    /// C++: `Prefetch` (a SIMD hint; nothing to do here).
    pub fn prefetch(&self, _block_id: usize) {}

    /// C++: `GetTailFwd`.
    pub fn take_tail_fwd(&mut self) -> TailFwd {
        std::mem::take(&mut self.tail)
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// Number of *complete* blocks; the partial block lives in the tail.
    pub fn block_num(&self) -> usize {
        self.block_term_starts.len() - 1
    }

    /// Adds every posting of `block_id` matching `query` into `scores`.
    /// `query` must be sorted by term id.
    ///
    /// A sparse query selects between the two walks: few query terms binary
    /// search the block's sorted `term_ids` (O(Q log U)); a dense query (SMVE
    /// codes can have hundreds of terms) merges the whole block once
    /// (O(Q + U)). Scanning every block term for an 8-term query dominated
    /// dense-code block scoring when pruning had to visit most blocks.
    fn accumulate_block_scores(&self, block_id: usize, query: &[(u32, f32)], scores: &mut [f32]) {
        let range = self.block_term_range(block_id);
        let u = range.len();
        if u == 0 || query.is_empty() {
            return;
        }
        let term_end = range.end;
        let quant = self.block_quant[block_id];
        if query.len().saturating_mul(8) < u {
            for &(term, q_score) in query {
                let Ok(ti) = self.term_ids.binary_search_range(range.clone(), term) else {
                    continue;
                };
                for p in self.post_range(block_id, ti, term_end) {
                    let offset = usize::from(self.offsets[p]);
                    if let Some(slot) = scores.get_mut(offset) {
                        let value = quant.base + quant.step * f32::from(self.q_at(p));
                        *slot += q_score * value;
                    }
                }
            }
            return;
        }
        let mut qi = 0usize;
        for ti in range {
            let term = self.term_ids.get(ti);
            while qi < query.len() && query[qi].0 < term {
                qi += 1;
            }
            if qi == query.len() {
                break;
            }
            if query[qi].0 == term {
                let q_score = query[qi].1;
                for p in self.post_range(block_id, ti, term_end) {
                    let offset = usize::from(self.offsets[p]);
                    if let Some(slot) = scores.get_mut(offset) {
                        let value = quant.base + quant.step * f32::from(self.q_at(p));
                        *slot += q_score * value;
                    }
                }
            }
        }
    }
}

/// Memory cap for the transient top-1000 heaps used to derive per-term
/// thresholds. Only the first `budget / 1000` distinct terms get exact k-th
/// values; the rest fall back to zero thresholds (safe, just less pruning).
pub const THRESHOLD_HEAP_BUDGET_SLOTS: usize = 8_000_000;

#[derive(Clone, Copy, Debug)]
struct ScoreOrd(f32);

impl PartialEq for ScoreOrd {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == std::cmp::Ordering::Equal
    }
}
impl Eq for ScoreOrd {}
impl PartialOrd for ScoreOrd {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ScoreOrd {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Collects the per-term `[max, 10th, 100th]` score thresholds in one pass.
/// Keeping only the top 100 scores per term bounds memory regardless of the
/// number of documents, and stores 12 bytes per tracked term in the finished
/// map instead of a copy of every posting score.
type TermThresholdHeap = (usize, BinaryHeap<std::cmp::Reverse<ScoreOrd>>);

pub struct ThresholdBuilder {
    slots: HashMap<u32, TermThresholdHeap>,
    budget_slots: usize,
    used_slots: usize,
}

impl ThresholdBuilder {
    pub fn new(budget_slots: usize) -> Self {
        Self {
            slots: HashMap::new(),
            budget_slots,
            used_slots: 0,
        }
    }

    pub fn observe(&mut self, term: u32, value: f32) {
        self.observe_slice(term, &[value]);
    }

    /// `observe` for a whole term's values inside one block: one map lookup
    /// per term group instead of one per posting.
    pub fn observe_slice(&mut self, term: u32, values: &[f32]) {
        if values.is_empty() {
            return;
        }
        if !self.slots.contains_key(&term) {
            // Adaptive buckets: keep exact top-1000 while budget allows,
            // then fall back to top-100 / top-10 / max-only for remaining
            // terms instead of dropping their thresholds entirely. Values
            // below the kept `k` stay zero, which only weakens pruning.
            let remaining = self.budget_slots.saturating_sub(self.used_slots);
            let keep = if remaining >= 1000 {
                1000
            } else if remaining >= 100 {
                100
            } else if remaining >= 10 {
                10
            } else if remaining >= 1 {
                1
            } else {
                return;
            };
            self.used_slots += keep;
            self.slots.insert(
                term,
                (keep, BinaryHeap::with_capacity(keep.min(values.len()))),
            );
        }
        let Some((keep, heap)) = self.slots.get_mut(&term) else {
            return;
        };
        let keep = *keep;
        for &value in values {
            if heap.len() < keep {
                heap.push(std::cmp::Reverse(ScoreOrd(value)));
            } else if heap.peek().is_some_and(|worst| value > worst.0 .0) {
                if let Some(mut worst) = heap.peek_mut() {
                    *worst = std::cmp::Reverse(ScoreOrd(value));
                }
            }
        }
    }

    /// Returns `term -> [max, 10th, 100th, 1000th largest]`.
    pub fn finish(self) -> HashMap<u32, [f32; 4]> {
        let entries: Vec<(u32, TermThresholdHeap)> = self.slots.into_iter().collect();
        let finish_one = |(term, (_keep, heap)): (u32, TermThresholdHeap)| -> (u32, [f32; 4]) {
            let mut vals: Vec<f32> = heap.into_iter().map(|r| (r.0).0).collect();
            vals.sort_unstable_by(|a, b| b.total_cmp(a));
            let max = vals.first().copied().unwrap_or(0.0);
            let k10 = vals.get(9).copied().unwrap_or(0.0);
            let k100 = vals.get(99).copied().unwrap_or(0.0);
            let k1000 = vals.get(999).copied().unwrap_or(0.0);
            (term, [max, k10, k100, k1000])
        };
        let finished: Vec<(u32, [f32; 4])> = if entries.len() >= 64 {
            entries.into_par_iter().map(finish_one).collect()
        } else {
            entries.into_iter().map(finish_one).collect()
        };
        finished.into_iter().collect()
    }
}

/// Per-term postings over completed blocks: block ids, absolute block maxima
/// and compact k-th thresholds.
///
/// The stored block maxima are `max(|value|)` so an upper bound is valid for
/// signed sparse vectors and query weights as well: `sum |q| * max_abs >=
/// sum q * v` for every posting. `thresholds` holds exact max / 10th / 100th
/// largest term scores (zero when the term has fewer postings); k-th threshold
/// pruning is only enabled when the index and query are non-negative.
/// C++: `BlockPostings` + `BlockData<..., kCompressed, kTrue>` (`bmp_ivt.cppm`).
#[derive(Clone, Debug, Default)]
pub struct Postings {
    block_ids: TermIds,
    /// Per-entry term-block maximum as a normalized u16 fraction of the
    /// block's absolute maximum (see `BlockFwd::decode_upper_bound`).
    block_max_q: Vec<u16>,
    thresholds: [f32; 4],
}

impl Postings {
    /// C++: `BlockPostings::kth` — a safe lower bound on the k-th largest
    /// score of the term. Buckets mirror the reference's `10/100/1000` idea;
    /// k > 100 has no precomputed bound and returns 0.
    pub fn kth(&self, topk: usize) -> f32 {
        match topk {
            0 => 0.0,
            1 => self.thresholds[0],
            2..=10 => self.thresholds[1],
            11..=100 => self.thresholds[2],
            101..=1000 => self.thresholds[3],
            _ => 0.0,
        }
    }

    /// C++: `BlockData::block_ids`.
    pub fn block_ids(&self) -> Vec<u32> {
        self.block_ids.to_vec()
    }

    fn block_id(&self, index: usize) -> u32 {
        self.block_ids.get(index)
    }

    fn block_ids_len(&self) -> usize {
        self.block_ids.len()
    }

    pub fn max_q(&self, index: usize) -> u16 {
        self.block_max_q.get(index).copied().unwrap_or(0)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.block_ids.heap_bytes() + self.block_max_q.capacity() * size_of::<u16>()
    }
}

/// The inverted index over completed blocks.
/// C++: `BMPIvt<DataType, BMPCompressType::kCompressed, BMPOwnMem::kTrue>`.
#[derive(Clone, Debug, Default)]
pub struct BMPIvt {
    postings: HashMap<u32, Postings>,
    term_num: usize,
}

impl BMPIvt {
    /// C++: `BMPIvt(term_num)`.
    pub fn new(term_num: usize) -> Self {
        Self {
            postings: HashMap::new(),
            term_num,
        }
    }

    /// C++: `AddBlock` — records, for every term present in the block, the
    /// block id and the term's maximum absolute score in that block. Reads
    /// the already-grouped block terms once (linear in the block's postings).
    fn add_block(&mut self, block_id: u32, fwd: &BlockFwd) {
        let block_abs_max = fwd.block_abs_max(block_id as usize);
        let range = fwd.block_term_range(block_id as usize);
        let term_end = range.end;
        for ti in range {
            let term = fwd.term_ids.get(ti);
            let max_abs = fwd
                .post_range(block_id as usize, ti, term_end)
                .map(|p| fwd.value_at(block_id as usize, p).abs())
                .fold(0.0f32, f32::max);
            self.term_num = self.term_num.max(term as usize + 1);
            let entry = self.postings.entry(term).or_default();
            entry.block_ids.push(block_id);
            let q = if block_abs_max <= 0.0 {
                0
            } else {
                ((max_abs / block_abs_max) * 65535.0)
                    .ceil()
                    .clamp(0.0, 65535.0) as u16
            };
            entry.block_max_q.push(q);
        }
    }

    /// C++: `GetPostings`.
    pub fn get_postings(&self, term: u32) -> Option<&Postings> {
        self.postings.get(&term)
    }

    /// C++: `term_num`.
    pub fn term_num(&self) -> usize {
        self.term_num.max(self.postings.len())
    }
}

/// Block-max pruning index: `BMPIvt` + `BlockFwd` + a document count.
/// C++: `BMPAlg<DataType, IdxType, BMPCompressType::kCompressed, kTrue>`.
#[derive(Clone, Debug)]
pub struct BmpAlg {
    ivt: BMPIvt,
    fwd: BlockFwd,
    doc_count: usize,
    /// Whether any document value seen so far is negative. K-th threshold
    /// pruning assumes non-negative contributions; when this is set (or the
    /// query has a negative weight) search falls back to the safe
    /// `|q| * max_abs` block bounds and alpha early stop only.
    has_negative: bool,
    /// `BmpAlg::build` has run and thresholds are available.
    optimized: bool,
    /// Document count when the thresholds were last computed. Thresholds
    /// computed over a prefix are safe (a safe lower bound) for later appends;
    /// they are refreshed when the index has doubled.
    thresholds_at_docs: usize,
}

impl Default for BmpAlg {
    fn default() -> Self {
        Self::new(BMP_BLOCK_SIZE)
    }
}

impl BmpAlg {
    /// C++: `BMPAlg(term_num, block_size)`.
    pub fn new(block_size: usize) -> Self {
        Self {
            ivt: BMPIvt::new(0),
            fwd: BlockFwd::new(block_size),
            doc_count: 0,
            has_negative: false,
            optimized: false,
            thresholds_at_docs: 0,
        }
    }

    /// C++: `AddDoc` — appends a document (`doc_count` is its id) and, when a
    /// block completes, feeds the block to the inverted index.
    pub fn add_doc(&mut self, doc: &[(u32, f32)]) -> usize {
        let doc_id = self.doc_count;
        self.doc_count += 1;
        if doc.iter().any(|(_, v)| *v < 0.0) {
            self.has_negative = true;
        }
        if self.fwd.add_doc(doc).is_some() {
            let block_id = self.fwd.block_num().saturating_sub(1) as u32;
            self.ivt.add_block(block_id, &self.fwd);
        }
        if self.optimized
            && !self.has_negative
            && self.doc_count >= self.thresholds_at_docs.saturating_mul(2).max(256)
        {
            self.rebuild_thresholds();
        }
        doc_id
    }

    /// C++: `BMPIvt::Optimize` — must run before [`BmpAlg::search_knn`].
    pub fn build(&mut self) {
        if self.has_negative {
            // Threshold pruning is disabled for signed data; there is no point
            // scanning all postings for values that search will not use.
            self.thresholds_at_docs = self.doc_count;
        } else {
            self.rebuild_thresholds();
        }
        self.optimized = true;
    }

    pub fn is_optimized(&self) -> bool {
        self.optimized
    }

    /// Approximate resident heap bytes of this in-memory index (flat forward
    /// arrays, per-term postings, and the partial tail block).
    pub fn heap_bytes(&self) -> usize {
        let fwd = &self.fwd;
        let mut bytes = std::mem::size_of::<Self>()
            + fwd.block_term_starts.capacity() * size_of::<u32>()
            + fwd.term_ids.heap_bytes()
            + fwd.term_post_starts.heap_bytes()
            + fwd.block_post_starts.capacity() * size_of::<u32>()
            + fwd.offsets.capacity() * size_of::<u8>()
            + fwd.values_u8.capacity() * size_of::<u8>()
            + fwd.values_u16.capacity() * size_of::<u16>()
            + fwd.block_quant.capacity() * size_of::<BlockQuant>()
            + fwd
                .tail
                .docs
                .iter()
                .map(|d| 24 + d.capacity() * size_of::<(u32, f32)>())
                .sum::<usize>()
            + self.ivt.postings.capacity() * (size_of::<u32>() + size_of::<Postings>() + 8);
        for postings in self.ivt.postings.values() {
            bytes += postings.heap_bytes();
        }
        bytes
    }

    fn rebuild_thresholds(&mut self) {
        let mut builder = ThresholdBuilder::new(THRESHOLD_HEAP_BUDGET_SLOTS);
        let mut tmp = Vec::new();
        for block_id in 0..self.fwd.block_num() {
            let range = self.fwd.block_term_range(block_id);
            let term_end = range.end;
            for ti in range {
                let term = self.fwd.term_ids.get(ti);
                let posts = self.fwd.post_range(block_id, ti, term_end);
                tmp.clear();
                tmp.extend(posts.map(|p| self.fwd.value_at(block_id, p)));
                builder.observe_slice(term, &tmp);
            }
        }
        let mut found = builder.finish();
        for (term, postings) in self.ivt.postings.iter_mut() {
            postings.thresholds = found.remove(term).unwrap_or([0.0; 4]);
        }
        self.thresholds_at_docs = self.doc_count;
    }

    pub fn len(&self) -> usize {
        self.doc_count
    }

    pub fn is_empty(&self) -> bool {
        self.doc_count == 0
    }

    /// `BMPAlgBase::SearchKnn` (`bmp_alg.cppm:53`).
    pub fn search_knn(
        &self,
        query: &[(u32, f32)],
        topk: usize,
        options: BmpSearchOptions,
    ) -> Vec<(usize, f32)> {
        self.search_impl(query, topk, options, |_| true, false)
    }

    /// C++: `BMPAlgBase::SearchKnn` with the reference's per-document filter
    /// (`KnnFilter`/`BitmaskFilter`): only ids where `allowed[id]` is true are
    /// scored into the result heap.
    pub fn search_knn_filtered(
        &self,
        query: &[(u32, f32)],
        topk: usize,
        options: BmpSearchOptions,
        allowed: Option<&[bool]>,
    ) -> Vec<(usize, f32)> {
        self.search_impl(
            query,
            topk,
            options,
            |doc| allowed.is_none_or(|a| a.get(doc).copied().unwrap_or(false)),
            allowed.is_some(),
        )
    }

    /// Filter callback form: no full-column `Vec<bool>` allocation is needed
    /// when the caller's filter is a predicate over row ids.
    pub fn search_knn_filtered_fn<F>(
        &self,
        query: &[(u32, f32)],
        topk: usize,
        options: BmpSearchOptions,
        allow: F,
    ) -> Vec<(usize, f32)>
    where
        F: FnMut(usize) -> bool,
    {
        self.search_impl(query, topk, options, allow, true)
    }

    fn search_impl<F>(
        &self,
        query: &[(u32, f32)],
        topk: usize,
        options: BmpSearchOptions,
        mut allow: F,
        filtered: bool,
    ) -> Vec<(usize, f32)>
    where
        F: FnMut(usize) -> bool,
    {
        if topk == 0 || self.doc_count == 0 {
            return Vec::new();
        }
        let topk = topk.min(self.doc_count);

        // `beta < 1` keeps the strongest query terms.
        let mut q: Vec<(u32, f32)> = query.to_vec();
        if options.beta < 1.0 {
            let keep = ((query.len() as f32) * options.beta).ceil() as usize;
            q.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            q.truncate(keep.max(1));
        }
        q.sort_by_key(|(term, _)| *term);
        // Merge duplicate query terms: scoring walks block terms once and
        // takes one weight per term, so duplicate entries must be summed first.
        let mut merged: Vec<(u32, f32)> = Vec::with_capacity(q.len());
        for (term, value) in q {
            match merged.last_mut() {
                Some(last) if last.0 == term => last.1 += value,
                _ => merged.push((term, value)),
            }
        }
        let q = merged;

        let block_size = self.fwd.block_size();
        let block_num = self.fwd.block_num();
        let mut upper_bounds = vec![0.0f32; block_num];
        let mut threshold = 0.0f32;
        // K-th threshold pruning requires every contribution to be
        // non-negative; otherwise a later block with negative terms can make
        // the total score fall below the per-term bound. Filtered searches
        // disable it too: the threshold is computed over all documents, and a
        // filter can exclude the documents that attain it.
        let threshold_allowed = self.optimized
            && !self.has_negative
            && !filtered
            && q.iter().all(|(_, q_score)| *q_score >= 0.0);
        for &(term, q_score) in &q {
            let Some(postings) = self.ivt.get_postings(term) else {
                continue;
            };
            if threshold_allowed {
                threshold = threshold.max(q_score * postings.kth(topk));
            }
            let abs_q = q_score.abs();
            for i in 0..postings.block_ids_len() {
                let block = postings.block_id(i) as usize;
                if block < upper_bounds.len() {
                    upper_bounds[block] +=
                        abs_q * self.fwd.decode_upper_bound(block, postings.max_q(i));
                }
            }
        }

        let cutoff = if threshold > 0.0 {
            threshold * (1.0 - 1e-6)
        } else {
            0.0
        };
        // Linear radix ordering of candidate block upper bounds, descending
        // bound and ascending block id on ties.
        let block_order = order_blocks_by_bound(&upper_bounds, cutoff);

        // Min-heap of the current best (score, doc); `Reverse` keeps the worst
        // on top, matching `HeapResultHandler<CompareMin>`.
        let mut best: BinaryHeap<std::cmp::Reverse<OrdF32>> = BinaryHeap::new();
        let mut scores = vec![0.0f32; block_size];

        for &(ub_score, block_id) in &block_order {
            scores.fill(0.0);
            self.fwd.accumulate_block_scores(block_id, &q, &mut scores);
            let start = block_id * block_size;
            for (offset, &score) in scores.iter().enumerate() {
                let doc = start + offset;
                if doc < self.doc_count && allow(doc) {
                    push_topk(&mut best, score, doc, topk);
                }
            }
            if best.len() == topk {
                let min_score = best.peek().map(|r| (r.0).0).unwrap_or(0.0);
                if ub_score * options.alpha < min_score * (1.0 - 1e-6) {
                    break;
                }
            }
        }

        // The tail is a candidate source of its own: the block loop's early
        // stop says nothing about tail rows, so it is scored unconditionally
        // when `use_tail` is set (`bmp_alg.cppm:140`).
        if options.use_tail {
            for (i, score) in self.fwd.get_scores_tail(&q).into_iter().enumerate() {
                let doc = block_num * block_size + i;
                if doc < self.doc_count && allow(doc) {
                    push_topk(&mut best, score, doc, topk);
                }
            }
        }

        // Zero-bound blocks were skipped above. If the heap is still short
        // (fewer than `topk` rows matched, or `topk` is large) fill with their
        // zero-score rows in document order, matching the reference's `ub >=
        // threshold` candidate set.
        if best.len() < topk {
            for (block_id, &upper_bound) in upper_bounds.iter().enumerate() {
                if upper_bound > 0.0 {
                    continue;
                }
                let start = block_id * block_size;
                for offset in 0..block_size {
                    let doc = start + offset;
                    if doc >= self.doc_count {
                        break;
                    }
                    if allow(doc) {
                        push_topk(&mut best, 0.0, doc, topk);
                        if best.len() == topk {
                            break;
                        }
                    }
                }
                if best.len() == topk {
                    break;
                }
            }
        }

        let mut out: Vec<(usize, f32)> = best.into_iter().map(|r| ((r.0).1, (r.0).0)).collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }
}

/// Orders candidate blocks by descending upper bound (ties by ascending block
/// id) using an 8-bit LSD radix sort over the IEEE-754 bits. Replaces the
/// per-query `BinaryHeap` pop loop with an O(blocks) linear pass; all bounds
/// are non-negative finite floats after accumulation.
pub fn order_blocks_by_bound(bounds: &[f32], cutoff: f32) -> Vec<(f32, usize)> {
    let mut items: Vec<(u64, (f32, usize))> = bounds
        .iter()
        .enumerate()
        .filter(|(_, b)| **b > 0.0 && **b >= cutoff)
        .map(|(id, b)| {
            let key = (u64::from(b.to_bits()) << 32) | u64::from(u32::MAX - id as u32);
            (key, (*b, id))
        })
        .collect();
    if items.len() <= 1 {
        return items.into_iter().map(|(_, item)| item).collect();
    }
    let mut tmp = vec![(0u64, (0.0f32, 0usize)); items.len()];
    let mut counts = [0usize; 256];
    for shift in (0..64).step_by(8) {
        counts.fill(0);
        for &(key, _) in &items {
            counts[((key >> shift) & 0xff) as usize] += 1;
        }
        let mut sum = 0usize;
        for c in &mut counts {
            let n = *c;
            *c = sum;
            sum += n;
        }
        for &(key, item) in &items {
            let bucket = ((key >> shift) & 0xff) as usize;
            tmp[counts[bucket]] = (key, item);
            counts[bucket] += 1;
        }
        std::mem::swap(&mut items, &mut tmp);
    }
    items.into_iter().rev().map(|(_, item)| item).collect()
}

/// `HeapResultHandler::AddResult`: keep the largest `topk` scores.
fn push_topk(
    best: &mut BinaryHeap<std::cmp::Reverse<OrdF32>>,
    score: f32,
    doc: usize,
    topk: usize,
) {
    let entry = OrdF32(score, doc);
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

/// `(score, doc)` ordered so that the *smallest* value is the worst result the
/// heap may still evict: a lower score loses and, on a tie, the higher doc id
/// loses. This mirrors `CompareMin::Compare(a, b, i, j)` in the reference
/// (`result_handler.cppm:33`): `a < b || (a == b && i > j)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OrdF32(f32, usize);
impl Eq for OrdF32 {}
impl PartialOrd for OrdF32 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrdF32 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .partial_cmp(&other.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(other.1.cmp(&self.1))
    }
}

/// Inner product of two index-sorted sparse vectors.
#[cfg(test)]
fn dot(a: &[(u32, f32)], b: &[(u32, f32)]) -> f32 {
    let (mut i, mut j, mut s) = (0usize, 0usize, 0.0f32);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                s += a[i].1 * b[j].1;
                i += 1;
                j += 1;
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dataset(n: usize, nnz: usize, seed: u64) -> Vec<SparseVec> {
        let mut state = seed | 1;
        let mut next = || -> u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..n)
            .map(|_| {
                let mut terms: Vec<(u32, f32)> = (0..nnz)
                    .map(|_| ((next() % 64) as u32, ((next() % 100) as f32) / 100.0))
                    .collect();
                terms.sort_by_key(|(t, _)| *t);
                terms.dedup_by_key(|(t, _)| *t);
                terms
            })
            .collect()
    }

    /// Ported from `test_bmp_fwd_ut.cpp`: every document's terms must be
    /// recoverable from the block terms, and only complete blocks are kept.
    #[test]
    fn block_fwd_groups_docs_into_blocks() {
        let data = dataset(1000, 5, 3);
        let mut fwd = BlockFwd::new(BMP_BLOCK_SIZE);
        let mut completed = 0;
        for doc in &data {
            if fwd.add_doc(doc).is_some() {
                completed += 1;
            }
        }
        assert_eq!(fwd.block_size(), BMP_BLOCK_SIZE);
        assert_eq!(fwd.block_num(), 1000 / BMP_BLOCK_SIZE);
        assert_eq!(completed, fwd.block_num());

        for block_id in 0..fwd.block_num() {
            let terms = fwd.get_block_terms(block_id);
            let mut rebuilt: Vec<SparseVec> = vec![Vec::new(); BMP_BLOCK_SIZE];
            for term in &terms {
                for (offset, value) in term.block_offsets.iter().zip(&term.values) {
                    rebuilt[*offset as usize].push((term.term_id, *value));
                }
            }
            for (offset, doc) in rebuilt.iter_mut().enumerate() {
                doc.sort_by_key(|(t, _)| *t);
                let src = &data[block_id * BMP_BLOCK_SIZE + offset];
                assert_eq!(doc.len(), src.len(), "block {block_id} offset {offset}");
                for (got, want) in doc.iter().zip(src.iter()) {
                    assert_eq!(got.0, want.0, "block {block_id} offset {offset}");
                    assert!(
                        (got.1 - want.1).abs() < 1e-6,
                        "block {block_id} offset {offset}: {got:?} vs {want:?}"
                    );
                }
            }
            // Terms are sorted so `GetScores` can walk the query once.
            assert!(terms.windows(2).all(|w| w[0].term_id < w[1].term_id));
        }
        // The partial block stays in the tail.
        assert_eq!(fwd.take_tail_fwd().len(), 1000 % BMP_BLOCK_SIZE);
    }

    /// Ported from `test_bmp_ivt_ut.cpp`: per term the postings keep the block
    /// ids, the block maxima and the k-th score.
    /// C++: `BMPIndexTest.test2` (`test_bmp_index_ut.cpp`): six documents in
    /// blocks of two; the first document has the strongest match.
    #[test]
    fn bmp_index_ranks_documents_across_blocks() {
        let options = BmpSearchOptions {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
        };
        let mut index = BmpAlg::new(2);
        index.add_doc(&[(0, 3.0)]);
        index.add_doc(&[(1, 1.0)]);
        for _ in 0..4 {
            index.add_doc(&[(0, 1.0), (1, 1.0)]);
        }
        index.build();
        let hits = index.search_knn(&[(0, 1.0), (1, 1.0)], 5, options);
        let ids: Vec<usize> = hits.iter().map(|(doc, _)| *doc).collect();
        let scores: Vec<f32> = hits.iter().map(|(_, score)| *score).collect();
        assert_eq!(ids, vec![0, 2, 3, 4, 5]);
        assert_eq!(scores, vec![3.0, 2.0, 2.0, 2.0, 2.0]);
    }

    /// `CompareMin` breaks a score tie by keeping the *lower* document id
    /// (`result_handler.cppm:33`: `a == b && i > j`). With two identical
    /// documents and `topk=1` the first one wins, so a sparse index and the
    /// full-text/vector indexes all point at the same row.
    #[test]
    fn bmp_topk_ties_keep_the_lower_doc_id() {
        let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
        index.add_doc(&[(10000, 1.0)]);
        index.add_doc(&[(10000, 1.0)]);
        index.build();
        let hits = index.search_knn(&[(10000, 1.0)], 1, BmpSearchOptions::default());
        assert_eq!(hits, vec![(0, 1.0)]);

        // The tie-break also applies inside a single block, not just in the
        // tail/block split above.
        let mut index = BmpAlg::new(2);
        index.add_doc(&[(0, 1.0)]);
        index.add_doc(&[(0, 1.0)]);
        index.add_doc(&[(0, 1.0)]);
        index.build();
        let hits = index.search_knn(&[(0, 1.0)], 2, BmpSearchOptions::default());
        assert_eq!(
            hits.iter().map(|(doc, _)| *doc).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn bmp_ivt_keeps_block_maxima_and_kth() {
        let data = dataset(1000, 5, 5);
        let mut alg = BmpAlg::new(BMP_BLOCK_SIZE);
        for doc in &data {
            alg.add_doc(doc);
        }
        alg.build();

        // Recompute the expected per-term block maxima from the raw documents.
        let block_num = alg.fwd.block_num();
        let mut expected: HashMap<u32, Vec<f32>> = HashMap::new();
        for block_id in 0..block_num {
            let mut max: HashMap<u32, f32> = HashMap::new();
            for doc in &data[block_id * BMP_BLOCK_SIZE..(block_id + 1) * BMP_BLOCK_SIZE] {
                for &(term, score) in doc {
                    let e = max.entry(term).or_insert(score);
                    if score > *e {
                        *e = score;
                    }
                }
            }
            for (term, score) in max {
                expected.entry(term).or_default().push(score);
            }
        }
        for (term, maxima) in expected {
            let postings = alg.ivt.get_postings(term).expect("term present");
            assert_eq!(postings.block_ids().len(), maxima.len());
            for (i, block) in postings.block_ids().iter().enumerate() {
                let got = alg
                    .fwd
                    .decode_upper_bound(*block as usize, postings.max_q(i));
                let want = maxima[i];
                assert!(
                    got >= want * 0.999 && got <= want * 1.01 + 1e-4,
                    "term {term} block {block}: bound {got} vs max {want}"
                );
            }
            // `kth` is the k-th largest term score across the *complete* blocks
            // (`Optimize` is fed `GetIvtScores`, which excludes the tail).
            let mut all: Vec<f32> = data[..block_num * BMP_BLOCK_SIZE]
                .iter()
                .map(|d| {
                    d.iter()
                        .find(|(t, _)| *t == term)
                        .map(|(_, s)| *s)
                        .unwrap_or(0.0)
                })
                .collect();
            all.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            for k in [1usize, 10, 100, 1000] {
                if k > all.len() {
                    continue;
                }
                assert!(
                    (postings.kth(k) - all[k - 1]).abs() < 1e-5,
                    "term {term} k {k}: {} vs {}",
                    postings.kth(k),
                    all[k - 1]
                );
            }
        }
    }

    #[test]
    fn matches_brute_force() {
        let data = dataset(500, 8, 7);
        let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
        for d in &data {
            index.add_doc(d);
        }
        index.build();

        let mut state = 99u64;
        for _ in 0..20 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // One term: the block bound equals the term's max, so pruning is
            // exact and the result must match the brute-force top-k.
            let mut query: Vec<(u32, f32)> =
                vec![((state % 64) as u32, ((state % 90) as f32 + 10.0) / 100.0)];
            query.sort_by_key(|(t, _)| *t);
            query.dedup_by_key(|(t, _)| *t);

            let mut exact: Vec<(usize, f32)> = data
                .iter()
                .enumerate()
                .map(|(i, d)| (i, dot(&query, d)))
                .filter(|(_, s)| *s > 0.0)
                .collect();
            exact.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            });
            exact.truncate(10);

            let got: Vec<(usize, f32)> = index
                .search_knn(&query, 10, BmpSearchOptions::default())
                .into_iter()
                .filter(|(_, s)| *s > 0.0)
                .collect();
            // Block pruning may resolve equal-score ties differently from the
            // brute-force order (both are valid), so compare the score profile.
            assert_eq!(got.len(), exact.len());
            for (g, e) in got.iter().zip(exact.iter()) {
                assert!((g.1 - e.1).abs() < 1e-5, "got={got:?} exact={exact:?}");
            }
        }
    }

    #[test]
    fn beta_keeps_the_strongest_terms() {
        let data = dataset(200, 4, 11);
        let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
        for d in &data {
            index.add_doc(d);
        }
        index.build();
        let query = vec![(1u32, 0.9f32), (2, 0.1), (3, 0.2)];
        let all = index.search_knn(&query, 5, BmpSearchOptions::default());
        // beta = 0.34 keeps only the first term; the result must still be a
        // prefix-consistent top-k over that reduced query.
        let reduced = index.search_knn(
            &query,
            5,
            BmpSearchOptions {
                beta: 0.34,
                ..Default::default()
            },
        );
        assert!(reduced.len() <= all.len());
        assert!(reduced
            .iter()
            .all(|(doc, _)| all.iter().any(|(d, _)| d == doc)));
    }

    #[test]
    fn tail_documents_are_scored_when_the_block_does_not_fill() {
        let data = dataset(BMP_BLOCK_SIZE + 3, 4, 13);
        let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
        for d in &data {
            index.add_doc(d);
        }
        index.build();
        assert_eq!(index.fwd.block_num(), 1);

        let query = vec![(7u32, 1.0f32)];
        let mut exact: Vec<(usize, f32)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (i, dot(&query, d)))
            .filter(|(_, s)| *s > 0.0)
            .collect();
        exact.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        let got = index.search_knn(&query, exact.len(), BmpSearchOptions::default());
        assert_eq!(got.len(), exact.len());
        for (g, e) in got.iter().zip(exact.iter()) {
            assert_eq!(g.0, e.0);
            assert!((g.1 - e.1).abs() < 1e-6);
        }
    }

    /// C++: `BMPIndexTest.test2` (`test_bmp_index_ut.cpp`): a hand-built index
    /// over two columns, searched before `Optimize`, keeps the tie order by
    /// row id and drops the lower-scoring document.
    #[test]
    fn bmp_index_two_columns_topk() {
        let query = [(0u32, 1.0f32), (1, 1.0)];
        let mut index = BmpAlg::new(2);
        index.add_doc(&[(0, 3.0)]);
        index.add_doc(&[(1, 1.0)]);
        index.add_doc(&[(0, 1.0), (1, 1.0)]);
        index.add_doc(&[(0, 1.0), (1, 1.0)]);
        index.add_doc(&[(0, 1.0), (1, 1.0)]);
        index.add_doc(&[(0, 1.0), (1, 1.0)]);

        // C++ `SearchKnn(..., 0, ...)` returns an empty result.
        assert!(index
            .search_knn(&query, 0, BmpSearchOptions::default())
            .is_empty());

        let got = index.search_knn(&query, 5, BmpSearchOptions::default());
        assert_eq!(
            got.iter().map(|(doc, _)| *doc).collect::<Vec<_>>(),
            vec![0, 2, 3, 4, 5]
        );
        let scores: Vec<f32> = got.iter().map(|(_, score)| *score).collect();
        assert_eq!(scores, vec![3.0, 2.0, 2.0, 2.0, 2.0]);
    }
}

#[cfg(test)]
mod bmp_reference_suite {
    //! Ports of `BMPIndexTest.test1` (`test_bmp_index_ut.cpp`): search
    //! accuracy against the exact ground truth, before and after a disk
    //! round trip. The C++ test instantiates four type/compression
    //! combinations; the Rust implementation is type-erased, so the two block
    //! layouts are exercised instead.

    use super::*;
    use storage::bmp::{write_bmp_file, BmpReader, IdxWidth};

    fn dataset(rows: usize, cols: usize, sparsity: f32) -> Vec<Vec<(u32, f32)>> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || -> u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..rows)
            .map(|_| {
                let count = (cols as f32 * sparsity) as usize;
                let mut seen = std::collections::HashSet::new();
                let mut row = Vec::with_capacity(count);
                while row.len() < count {
                    let term = (next() % cols as u64) as u32;
                    if seen.insert(term) {
                        let value = (next() % 10_000) as f32 / 1000.0;
                        row.push((term, value));
                    }
                }
                row.sort_by_key(|(term, _)| *term);
                row
            })
            .collect()
    }

    fn groundtruth(
        dataset: &[Vec<(u32, f32)>],
        query: &[(u32, f32)],
        topk: usize,
        cols: usize,
    ) -> Vec<u32> {
        let mut scores = vec![0.0f32; dataset.len()];
        for &(term, value) in query {
            let _ = cols;
            for (row, doc) in dataset.iter().enumerate() {
                if let Some((_, doc_value)) = doc.iter().find(|(t, _)| *t == term) {
                    scores[row] += value * doc_value;
                }
            }
        }
        let mut hits: Vec<(u32, f32)> = scores
            .into_iter()
            .enumerate()
            .map(|(row, score)| (row as u32, score))
            .collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1));
        hits.truncate(topk);
        hits.into_iter().map(|(row, _)| row).collect()
    }

    fn assert_accuracy(hits: &[(usize, f32)], gt: &[u32]) -> (usize, usize) {
        let got: std::collections::HashSet<u32> = hits.iter().map(|(doc, _)| *doc as u32).collect();
        (gt.iter().filter(|row| got.contains(row)).count(), gt.len())
    }

    /// C++: `BMPIndexTest.test1`.
    ///
    /// The C++ case instantiates four `(DataType, IdxType, BMPCompressType)`
    /// combinations; this port is type-erased to `f32` and always uses the
    /// compressed block layout, so the two block sizes that change the block
    /// layout are exercised. `test_query` runs before and after `Optimize`,
    /// rejects `topk == 0`, and every save/load/mmap variant must still answer
    /// with the same top-k as the in-memory index.
    #[test]
    fn bmp_index_accuracy_and_disk_roundtrip() {
        let rows = 1000;
        let cols = 1000;
        let corpus = dataset(rows, cols, 0.05);
        let queries = dataset(100, cols, 0.05);
        let gt: Vec<Vec<u32>> = queries
            .iter()
            .map(|q| groundtruth(&corpus, q, 10, cols))
            .collect();

        let accuracy = |index: &BmpAlg| -> (usize, usize) {
            let mut hit = 0;
            let mut total = 0;
            for (q, gt) in queries.iter().zip(&gt) {
                let hits = index.search_knn(q, 10, BmpSearchOptions::default());
                let (h, t) = assert_accuracy(&hits, gt);
                hit += h;
                total += t;
            }
            (hit, total)
        };

        for block_size in [8usize, 64] {
            let options = BmpSearchOptions {
                alpha: 1.0,
                beta: 1.0,
                use_tail: true,
            };
            let mut index = BmpAlg::new(block_size);
            for doc in &corpus {
                index.add_doc(doc);
            }
            // C++ `test_query`: an empty top-k asks for nothing.
            assert!(index.search_knn(&queries[0], 0, options).is_empty());

            // C++ runs `test_query` once before `Optimize` (no k-th score
            // table yet, so every block is a candidate).
            let (hit, total) = accuracy(&index);
            assert!(
                hit as f32 >= total as f32 * 0.9,
                "pre-optimize block {block_size}: {hit}/{total}"
            );

            index.build();
            let (hit, total) = accuracy(&index);
            assert!(
                hit as f32 >= total as f32 * 0.9,
                "block {block_size}: {hit}/{total}"
            );

            // Disk round trip: the same corpus through the C++ BMP layout, and
            // every query must return the same top-k as the memory index.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bmp.idx");
            let docs: Vec<storage::bmp::SparseDoc> = corpus
                .iter()
                .enumerate()
                .map(|(row, doc)| {
                    (
                        row as u64,
                        doc.iter().map(|(t, v)| (*t as i32, *v)).collect(),
                    )
                })
                .collect();
            write_bmp_file(&path, block_size, IdxWidth::I32, &docs, cols).unwrap();
            let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
            assert_eq!(reader.doc_count(), rows);
            assert!(reader.search(&[], 0, Default::default()).is_empty());

            let mut hit = 0;
            let mut total = 0;
            for (q, gt) in queries.iter().zip(&gt) {
                let mem_hits = index.search_knn(q, 10, options);
                let query: Vec<(i32, f32)> = q.iter().map(|(t, v)| (*t as i32, *v)).collect();
                let disk_hits = reader.search(&query, 10, Default::default());
                assert_eq!(disk_hits.len(), mem_hits.len());
                for (mem, disk) in mem_hits.iter().zip(&disk_hits) {
                    assert_eq!(mem.0, disk.0, "doc id differs across the round trip");
                    // Scores are quantized to u8/u16 in both backings; the
                    // remaining difference is one f32 rounding step from the
                    // block accumulation order, not a posting mismatch.
                    assert!(
                        (mem.1 - disk.1).abs() < 1e-3,
                        "score differs across the round trip block {block_size} doc {}: {:?} vs {:?}",
                        mem.0,
                        mem.1,
                        disk.1
                    );
                }
                let (h, t) = assert_accuracy(&disk_hits, gt);
                hit += h;
                total += t;
            }
            assert!(
                hit as f32 >= total as f32 * 0.9,
                "disk block {block_size}: {hit}/{total}"
            );
        }
    }

    /// The tail is scored against the query, independently of the block loop.
    ///
    /// The tail's scores never enter `upper_bounds` (accumulated per posting
    /// block), so the block loop's early stop carries no information about it.
    /// Gating the tail scoring on that flag dropped tail rows that beat every
    /// block document. This pins the invariant: the best tail document wins
    /// top-1 even though a full block already filled the heap.
    #[test]
    fn bmp_tail_documents_are_scored_after_a_full_heap() {
        let options = BmpSearchOptions {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
        };
        let mut index = BmpAlg::new(16);
        // The first block fills top-1 at 10. The second block's upper bound
        // is 5, so it triggers the early stop before the tail is scored.
        for _ in 0..16 {
            index.add_doc(&[(0, 10.0)]);
        }
        for _ in 0..16 {
            index.add_doc(&[(0, 5.0)]);
        }
        // The tail's first document scores far higher than any block document.
        index.add_doc(&[(0, 1000.0)]);
        index.add_doc(&[(0, 1.0)]);
        index.add_doc(&[(0, 1.0)]);
        // A live memory index has no precomputed k-th score. Both blocks reach
        // the loop, including the weaker one that stops it.

        let hits = index.search_knn(&[(0, 1.0)], 1, options);
        assert_eq!(
            hits.first().map(|(doc, _)| *doc),
            Some(32),
            "the tail's strongest document must win top-1: {hits:?}"
        );
        // And with `use_tail` off it is not consulted, as the flag says.
        let off = BmpSearchOptions {
            use_tail: false,
            ..options
        };
        let hits = index.search_knn(&[(0, 1.0)], 1, off);
        assert_eq!(hits.first().map(|(doc, _)| *doc), Some(0));
    }

    #[test]
    fn signed_values_and_queries_match_brute_force() {
        // Values and query weights of both signs: the old `max` block bound
        // was not an upper bound, so pruning could drop the true top-k.
        let docs: Vec<SparseVec> = vec![
            vec![(0, -10.0), (1, 2.0)],
            vec![(0, 5.0), (1, -3.0)],
            vec![(0, -2.0), (1, 4.0)],
            vec![(0, 1.0), (1, 1.0)],
            vec![(0, 8.0)],
            vec![(1, -8.0)],
        ];
        let queries = [
            vec![(0u32, 1.0f32), (1, 1.0)],
            vec![(0, -1.0), (1, -1.0)],
            vec![(0, 2.0), (1, -0.5)],
            vec![(1, 1.0)],
        ];
        let mut index = BmpAlg::new(2);
        for doc in &docs {
            index.add_doc(doc);
        }
        index.build();
        for query in &queries {
            let got = index.search_knn(query, 4, BmpSearchOptions::default());
            let mut exact: Vec<(usize, f32)> = docs
                .iter()
                .enumerate()
                .map(|(i, d)| (i, dot(query, d)))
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
    fn filtered_search_does_not_prune_pruned_by_all_document_threshold() {
        // Block 0 has the high-score rows that attain the k-th threshold;
        // block 1 holds the only allowed row. Disabling the threshold for
        // filtered searches is required or the answer is empty.
        let mut index = BmpAlg::new(16);
        for _ in 0..16 {
            index.add_doc(&[(0, 10.0)]);
        }
        for _ in 0..16 {
            index.add_doc(&[(0, 1.0)]);
        }
        index.build();
        let mut allowed = vec![false; 32];
        allowed[16] = true;
        let got =
            index.search_knn_filtered(&[(0, 1.0)], 1, BmpSearchOptions::default(), Some(&allowed));
        assert_eq!(got, vec![(16, 1.0)]);

        // Unfiltered top-1 still comes from block 0.
        let got = index.search_knn(&[(0, 1.0)], 1, BmpSearchOptions::default());
        assert_eq!(got.first().map(|(doc, _)| *doc), Some(0));
    }

    #[test]
    fn incremental_appends_after_build_are_searchable() {
        let mut index = BmpAlg::new(4);
        for i in 0..20 {
            index.add_doc(&[(0, i as f32)]);
        }
        index.build();
        // Append enough rows to form new blocks and cross a threshold refresh.
        for i in 20..600 {
            index.add_doc(&[(0, i as f32)]);
        }
        let got = index.search_knn(&[(0, 1.0)], 1, BmpSearchOptions::default());
        assert_eq!(got, vec![(599, 599.0)]);
        assert!(index.heap_bytes() > 0);
    }

    #[test]
    fn large_incremental_appends_match_brute_force() {
        let mut docs = dataset(1024, 64, 0.25);
        let mut index = BmpAlg::new(16);
        for doc in &docs {
            index.add_doc(doc);
        }
        index.build();
        // Cross two threshold-refresh doublings after build.
        let extra = dataset(2048, 64, 0.25);
        for doc in &extra {
            index.add_doc(doc);
        }
        docs.extend(extra);
        assert_eq!(index.len(), docs.len());
        let state_seed: u64 = 0xDEAD_BEEF;
        for qn in 0..8u64 {
            let mut q: SparseVec = (0..4)
                .map(|k| {
                    let t = ((state_seed.wrapping_mul(qn + 1).wrapping_add(k * 17)) % 64) as u32;
                    (t, 0.5 + (k as f32) * 0.25)
                })
                .collect();
            q.sort_by_key(|(t, _)| *t);
            q.dedup_by_key(|(t, _)| *t);
            let mut exact: Vec<(usize, f32)> = docs
                .iter()
                .enumerate()
                .map(|(i, d)| (i, dot(&q, d)))
                .collect();
            exact.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            exact.truncate(10);
            let got = index.search_knn(&q, 10, BmpSearchOptions::default());
            assert_eq!(got.len(), exact.len(), "query {qn}");
            for (g, e) in got.iter().zip(&exact) {
                assert!((g.1 - e.1).abs() < 1e-5, "query {qn}: {got:?} vs {exact:?}");
                assert_eq!(g.0, e.0, "query {qn}: {got:?} vs {exact:?}");
            }
        }
    }
}
