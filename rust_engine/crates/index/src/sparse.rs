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
/// C++: `BmpSearchOptions` (`bmp_util.cppm:104`), plus the opt-in
/// `query_cut` IVT term limit (0 = off, the default).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BmpSearchOptions {
    pub alpha: f32,
    pub beta: f32,
    pub use_tail: bool,
    /// When > 0 and smaller than the query's term count, only the `query_cut`
    /// strongest query terms (by `|q_score|`) are used for IVT lookup and
    /// block upper-bound accumulation. Candidate blocks are still scored
    /// with the full `beta`-filtered query.
    ///
    /// Unlike `beta` (which drops weak terms from scoring too), scoring stays
    /// exact over the kept candidate blocks. The upper bound and `alpha`
    /// early stop only account for the kept subset, so this is an approximate
    /// latency knob and is disabled by default (`query_cut = 0`).
    pub query_cut: usize,
}

impl Default for BmpSearchOptions {
    fn default() -> Self {
        Self {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
            query_cut: 0,
        }
    }
}

/// Picks the query term subset used for IVT upper-bound accumulation when
/// `query_cut` is enabled. Borrows `q` without allocating in the default case.
pub fn select_query_cut<'a, T: Copy>(
    q: &'a [T],
    query_cut: usize,
    weight: impl Fn(&T) -> f32,
    term: impl Fn(&T) -> i64,
) -> std::borrow::Cow<'a, [T]> {
    if query_cut == 0 || q.len() <= query_cut {
        return std::borrow::Cow::Borrowed(q);
    }
    let mut subset: Vec<T> = q.to_vec();
    subset.select_nth_unstable_by(query_cut, |a, b| {
        weight(b)
            .abs()
            .total_cmp(&weight(a).abs())
            .then_with(|| term(a).cmp(&term(b)))
    });
    subset.truncate(query_cut);
    subset.sort_by_key(|item| term(item));
    std::borrow::Cow::Owned(subset)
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
            Self::U16(values) => values.len(),
            Self::U32(values) => values.len(),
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
    /// Start of this block's quantized codes in its own typed array
    /// (`values_u8` when `bits == 8`, `values_u16` when `bits == 16`).
    q_start: u32,
    /// Score width for this block only (8 or 16): one block needing u16 no
    /// longer widens all blocks of the index.
    bits: u8,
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

    fn q_at_local(&self, quant: BlockQuant, local_post: usize) -> u16 {
        let index = quant.q_start as usize + local_post;
        if quant.bits == 16 {
            self.values_u16[index]
        } else {
            u16::from(self.values_u8[index])
        }
    }

    fn value_at(&self, block_id: usize, p: usize) -> f32 {
        let quant = self.block_quant[block_id];
        let local = p - self.block_post_starts[block_id] as usize;
        decode_quant(
            self.q_at_local(quant, local),
            quant.base,
            quant.step,
            quant.scale,
        )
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
        let is_u16 = bits > 8;
        let q_start = if is_u16 {
            self.values_u16.len() as u32
        } else {
            self.values_u8.len() as u32
        };
        let mut abs_max = 0.0f32;
        let mut i = 0usize;
        let block_post_base = self.offsets.len();
        while i < triples.len() {
            let term = triples[i].0;
            self.term_ids.push(term);
            self.term_post_starts
                .push((self.offsets.len() - block_post_base) as u32);
            while i < triples.len() && triples[i].0 == term {
                let q = encode_quant(triples[i].2, base, step, scale);
                self.offsets.push(triples[i].1 as u8);
                if is_u16 {
                    self.values_u16.push(q);
                } else {
                    self.values_u8.push(q.min(255) as u8);
                }
                let decoded = decode_quant(q, base, step, scale);
                abs_max = abs_max.max(decoded.abs());
                i += 1;
            }
        }
        self.block_post_starts.push(self.offsets.len() as u32);
        self.block_term_starts.push(self.term_ids.len() as u32);
        self.block_quant.push(BlockQuant {
            base,
            step,
            scale,
            abs_max,
            q_start,
            bits: if is_u16 { 16 } else { 8 },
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
    fn accumulate_term_postings(
        &self,
        block_id: usize,
        ti: usize,
        term_end: usize,
        quant: BlockQuant,
        q_score: f32,
        scores: &mut [f32],
    ) {
        let range = self.post_range(block_id, ti, term_end);
        let base = self.block_post_starts[block_id] as usize;
        // Compute block-local code offsets once; score_bits branch is outside
        // the posting loop.
        let ls = (range.start - base) + quant.q_start as usize;
        let le = (range.end - base) + quant.q_start as usize;
        let offs = &self.offsets[range];
        if quant.bits == 16 {
            for (&off, &q) in offs.iter().zip(&self.values_u16[ls..le]) {
                let value = quant.base + quant.step * f32::from(q);
                if let Some(slot) = scores.get_mut(usize::from(off)) {
                    *slot += q_score * value;
                }
            }
        } else {
            for (&off, &q) in offs.iter().zip(&self.values_u8[ls..le]) {
                let value = quant.base + quant.step * f32::from(q);
                if let Some(slot) = scores.get_mut(usize::from(off)) {
                    *slot += q_score * value;
                }
            }
        }
    }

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
                self.accumulate_term_postings(block_id, ti, term_end, quant, q_score, scores);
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
                self.accumulate_term_postings(block_id, ti, term_end, quant, q_score, scores);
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
        // Sequential finish: stays on the caller thread / blocking job rather
        // than fanning out to a second scheduler pool (AGENTS.md §7.5).
        let finished: Vec<(u32, [f32; 4])> = entries.into_iter().map(finish_one).collect();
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
        self.search_knn_filtered(query, topk, options, None)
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
        let q = prepare_search_query(query, options);
        let block_size = self.fwd.block_size();
        let block_num = self.fwd.block_num();
        // K-th threshold pruning requires every contribution to be
        // non-negative; otherwise a later block with negative terms can make
        // the total score fall below the per-term bound. Filtered searches
        // disable it too: the threshold is computed over all documents, and a
        // filter can exclude the documents that attain it.
        // `query_cut` restricts only the IVT term set used for bounds; block
        // scoring and tail scoring still use the full query `q`.
        let q_bounds = select_query_cut(&q, options.query_cut, |e| e.1.abs(), |e| i64::from(e.0));
        let threshold_allowed =
            self.optimized && !self.has_negative && !self.allow_threshold(&q_bounds) && !filtered;
        let (upper_bounds, threshold) =
            self.compute_upper_bounds(&q_bounds, topk, threshold_allowed);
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
        self.scan_blocks(
            &q,
            options,
            topk,
            &block_order,
            &mut allow,
            &mut best,
            &mut scores,
        );
        // The tail is a candidate source of its own: the block loop's early
        // stop says nothing about tail rows, so it is scored unconditionally
        // when `use_tail` is set (`bmp_alg.cppm:140`).
        if options.use_tail {
            self.scan_tail(&q, topk, block_num * block_size, &mut allow, &mut best);
        }
        // Zero-bound blocks were skipped above. If the heap is still short
        // (fewer than `topk` rows matched, or `topk` is large) fill with their
        // zero-score rows in document order, matching the reference's `ub >=
        // threshold` candidate set.
        if best.len() < topk {
            self.fill_zero_bound_blocks(
                &upper_bounds,
                &q,
                &mut scores,
                topk,
                &mut allow,
                &mut best,
            );
        }
        collect_search_results(best)
    }

    fn allow_threshold(&self, q: &[(u32, f32)]) -> bool {
        !q.iter().all(|(_, q_score)| *q_score >= 0.0)
    }

    fn compute_upper_bounds(
        &self,
        q: &[(u32, f32)],
        topk: usize,
        threshold_allowed: bool,
    ) -> (Vec<f32>, f32) {
        let block_num = self.fwd.block_num();
        let mut upper_bounds = vec![0.0f32; block_num];
        let mut threshold = 0.0f32;
        for &(term, q_score) in q {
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
        (upper_bounds, threshold)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_blocks<F>(
        &self,
        q: &[(u32, f32)],
        options: BmpSearchOptions,
        topk: usize,
        block_order: &[(f32, usize)],
        allow: &mut F,
        best: &mut BinaryHeap<std::cmp::Reverse<OrdF32>>,
        scores: &mut [f32],
    ) where
        F: FnMut(usize) -> bool,
    {
        let block_size = self.fwd.block_size();
        for &(ub_score, block_id) in block_order {
            scores.fill(0.0);
            self.fwd.accumulate_block_scores(block_id, q, scores);
            let start = block_id * block_size;
            for (offset, &score) in scores.iter().enumerate() {
                let doc = start + offset;
                if doc < self.doc_count && allow(doc) {
                    push_topk(best, score, doc, topk);
                }
            }
            if best.len() == topk {
                let min_score = best.peek().map(|r| (r.0).0).unwrap_or(0.0);
                if ub_score * options.alpha < min_score * (1.0 - 1e-6) {
                    break;
                }
            }
        }
    }

    fn scan_tail<F>(
        &self,
        q: &[(u32, f32)],
        topk: usize,
        tail_start: usize,
        allow: &mut F,
        best: &mut BinaryHeap<std::cmp::Reverse<OrdF32>>,
    ) where
        F: FnMut(usize) -> bool,
    {
        for (i, score) in self.fwd.get_scores_tail(q).into_iter().enumerate() {
            let doc = tail_start + i;
            if doc < self.doc_count && allow(doc) {
                push_topk(best, score, doc, topk);
            }
        }
    }

    fn fill_zero_bound_blocks<F>(
        &self,
        upper_bounds: &[f32],
        q: &[(u32, f32)],
        scores: &mut [f32],
        topk: usize,
        allow: &mut F,
        best: &mut BinaryHeap<std::cmp::Reverse<OrdF32>>,
    ) where
        F: FnMut(usize) -> bool,
    {
        let block_size = self.fwd.block_size();
        for (block_id, &upper_bound) in upper_bounds.iter().enumerate() {
            if upper_bound > 0.0 {
                continue;
            }
            // Zero bound over a `query_cut` subset is not zero full-query
            // score: score the fallback block with the full query.
            scores.fill(0.0);
            self.fwd.accumulate_block_scores(block_id, q, scores);
            let start = block_id * block_size;
            for (offset, &score) in scores.iter().enumerate() {
                let doc = start + offset;
                if doc >= self.doc_count {
                    break;
                }
                if allow(doc) {
                    push_topk(best, score, doc, topk);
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
}

fn prepare_search_query(query: &[(u32, f32)], options: BmpSearchOptions) -> Vec<(u32, f32)> {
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
    common::utility::merge_adjacent_terms(&q)
}

fn collect_search_results(best: BinaryHeap<std::cmp::Reverse<OrdF32>>) -> Vec<(usize, f32)> {
    common::utility::sorted_ranked_heap(best)
}

/// Orders candidate blocks by descending upper bound (ties by ascending block
/// id) using an 8-bit LSD radix sort over packed `u64` keys. Replaces the
/// per-query `BinaryHeap` pop loop with an O(blocks) linear pass; all bounds
/// are non-negative finite floats after accumulation.
///
/// Keys pack `(ub_bits << 32) | (u32::MAX - block_id)` into a single `u64`
/// (8 bytes moved per pass instead of a 24-byte tuple), and byte positions
/// whose byte is identical across every key are skipped.
pub fn order_blocks_by_bound(bounds: &[f32], cutoff: f32) -> Vec<(f32, usize)> {
    let mut keys: Vec<u64> = Vec::with_capacity(bounds.len());
    let mut or_all = 0u64;
    let mut and_all = u64::MAX;
    for (id, b) in bounds.iter().enumerate() {
        if *b > 0.0 && *b >= cutoff {
            let key = (u64::from(b.to_bits()) << 32) | u64::from(u32::MAX - id as u32);
            keys.push(key);
            or_all |= key;
            and_all &= key;
        }
    }
    if keys.len() <= 1 {
        return keys
            .into_iter()
            .map(|key| {
                let ub = f32::from_bits((key >> 32) as u32);
                let id = (u32::MAX - (key & 0xffff_ffff) as u32) as usize;
                (ub, id)
            })
            .collect();
    }
    let mut tmp = vec![0u64; keys.len()];
    let mut counts = [0usize; 256];
    for shift in (0..64).step_by(8) {
        if ((or_all ^ and_all) >> shift) & 0xff == 0 {
            continue;
        }
        counts.fill(0);
        for &key in &keys {
            counts[((key >> shift) & 0xff) as usize] += 1;
        }
        let mut sum = 0usize;
        for c in &mut counts {
            let n = *c;
            *c = sum;
            sum += n;
        }
        for &key in &keys {
            let bucket = ((key >> shift) & 0xff) as usize;
            tmp[counts[bucket]] = key;
            counts[bucket] += 1;
        }
        std::mem::swap(&mut keys, &mut tmp);
    }
    keys.into_iter()
        .rev()
        .map(|key| {
            let ub = f32::from_bits((key >> 32) as u32);
            let id = (u32::MAX - (key & 0xffff_ffff) as u32) as usize;
            (ub, id)
        })
        .collect()
}

/// `HeapResultHandler::AddResult`: keep the largest `topk` scores.
fn push_topk(
    best: &mut BinaryHeap<std::cmp::Reverse<OrdF32>>,
    score: f32,
    doc: usize,
    topk: usize,
) {
    common::utility::push_topk(best, OrdF32(score, doc), topk);
}

/// `(score, doc)` ordered so that the *smallest* value is the worst result the
/// heap may still evict: a lower score loses and, on a tie, the higher doc id
/// loses. This mirrors `CompareMin::Compare(a, b, i, j)` in the reference
/// (`result_handler.cppm:33`): `a < b || (a == b && i > j)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OrdF32(f32, usize);
impl common::utility::RankedScore for OrdF32 {
    fn into_ranked(self) -> (usize, f32) {
        (self.1, self.0)
    }
}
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

/// Recursive graph bisection document reordering (PISA / C++
/// `BPReordering`, `src/storage/knn_index/sparse/bp_reordering.cppm`).
///
/// Returns a permutation `perm` of `0..doc_count`: document `perm[new_pos]`
/// belongs at `new_pos`. Documents sharing many terms end up in the same
/// bisection leaves, and therefore in the same BMP blocks once `block_size`
/// documents are packed in order. Block maxima are recomputed after grouping,
/// so they remain strict upper bounds over their (reordered) block.
///
/// `terminate_length` is the leaf size at which recursion stops (C++ default
/// 32). The port runs sequentially (no helper threads) so results are
/// deterministic across runs and platforms.
pub fn bp_reorder_permutation(
    doc_count: usize,
    terminate_length: usize,
    mut terms_of: impl FnMut(usize) -> Vec<i32>,
) -> Vec<usize> {
    let mut perm: Vec<usize> = (0..doc_count).collect();
    if doc_count <= 1 {
        return perm;
    }
    let mut raw_terms: Vec<Vec<i32>> = (0..doc_count)
        .map(|i| {
            let mut t = terms_of(i);
            t.sort_unstable();
            t.dedup();
            t
        })
        .collect();
    let max_term = raw_terms
        .iter()
        .flat_map(|t| t.iter().map(|&v| v as i64))
        .max()
        .unwrap_or(-1);
    if max_term < 0 {
        return perm;
    }
    // Map occurring term ids to dense 0..term_space slots with a direct table
    // lookup (no HashMap probing per term in the inner loops).
    let mut dense_of = vec![u32::MAX; max_term as usize + 1];
    let mut term_space = 0u32;
    for t in raw_terms.iter_mut() {
        for v in t.iter_mut() {
            let slot = &mut dense_of[*v as usize];
            if *slot == u32::MAX {
                *slot = term_space;
                term_space += 1;
            }
            *v = *slot as i32;
        }
    }
    drop(dense_of);
    // Flatten doc term lists into CSR arrays: contiguous per-doc slices in the
    // inner loops instead of pointer chasing through Vec<Vec<usize>>.
    let mut term_flat: Vec<usize> = Vec::new();
    let mut doc_offsets: Vec<usize> = Vec::with_capacity(doc_count + 1);
    doc_offsets.push(0);
    for t in &raw_terms {
        term_flat.extend(t.iter().map(|&v| v as usize));
        doc_offsets.push(term_flat.len());
    }
    drop(raw_terms);

    let term_space = term_space as usize;
    let mut state = BpState {
        terminate_length: terminate_length.max(2),
        iter_n: 4,
        term_flat: &term_flat,
        doc_offsets: &doc_offsets,
        ldegs: vec![0; term_space],
        rdegs: vec![0; term_space],
        gains_toright: vec![0.0f32; term_space],
        gains_toleft: vec![0.0f32; term_space],
        gain_gen_right: vec![0u32; term_space],
        gain_gen_left: vec![0u32; term_space],
        gains: vec![0.0f32; doc_count],
        gains_permu: vec![0usize; doc_count],
        touched: Vec::with_capacity(term_space.min(8192)),
        gen_counter: 0,
        sort_buf: vec![(0u32, 0u32); doc_count],
    };
    state.work(0, doc_count, &mut perm);
    perm
}

struct BpState<'a> {
    terminate_length: usize,
    iter_n: usize,
    term_flat: &'a [usize],
    doc_offsets: &'a [usize],
    ldegs: Vec<i32>,
    rdegs: Vec<i32>,
    gains_toright: Vec<f32>,
    gains_toleft: Vec<f32>,
    gain_gen_right: Vec<u32>,
    gain_gen_left: Vec<u32>,
    gains: Vec<f32>,
    gains_permu: Vec<usize>,
    touched: Vec<usize>,
    gen_counter: u32,
    sort_buf: Vec<(u32, u32)>,
}

impl<'a> BpState<'a> {
    #[inline]
    fn doc_terms(&self, doc: usize) -> &'a [usize] {
        &self.term_flat[self.doc_offsets[doc]..self.doc_offsets[doc + 1]]
    }

    fn work(&mut self, start: usize, end: usize, perm: &mut [usize]) {
        if end - start <= self.terminate_length {
            // Keep the BP-partitioned order inside the leaf; sorting a leaf
            // back to original doc ids undoes the local grouping when the
            // leaf is packed into BMP blocks.
            return;
        }
        perm[start..end].sort_unstable();
        let mid = (start + end) / 2;
        self.bisection(start, mid, end, perm);
        self.work(start, mid, perm);
        self.work(mid, end, perm);
    }

    fn reset_degrees(&mut self) {
        for &term in &self.touched {
            self.ldegs[term] = 0;
            self.rdegs[term] = 0;
        }
        self.touched.clear();
    }

    fn bisection(&mut self, start: usize, mid: usize, end: usize, perm: &mut [usize]) {
        self.touched.clear();
        for (i, &doc) in perm.iter().enumerate().take(end).skip(start) {
            let side_left = i < mid;
            for &term in self.doc_terms(doc) {
                if self.ldegs[term] == 0 && self.rdegs[term] == 0 {
                    self.touched.push(term);
                }
                if side_left {
                    self.ldegs[term] += 1;
                } else {
                    self.rdegs[term] += 1;
                }
            }
        }
        let left_log_n = ((mid - start) as f32).log2();
        let right_log_n = ((end - mid) as f32).log2();

        for _iter in 0..self.iter_n {
            self.gen_counter = self.gen_counter.wrapping_add(1);
            let gen = self.gen_counter;
            let mut swapped = false;
            compute_half_gains(
                self.term_flat,
                self.doc_offsets,
                &perm[start..mid],
                left_log_n,
                right_log_n,
                &self.ldegs,
                &self.rdegs,
                &mut self.gains_toright,
                &mut self.gain_gen_right,
                gen,
                &mut self.gains[start..mid],
            );
            compute_half_gains(
                self.term_flat,
                self.doc_offsets,
                &perm[mid..end],
                right_log_n,
                left_log_n,
                &self.rdegs,
                &self.ldegs,
                &mut self.gains_toleft,
                &mut self.gain_gen_left,
                gen,
                &mut self.gains[mid..end],
            );

            // Sort contiguous (ordered-f32-bits, position) pairs instead of
            // indirect positions: comparators stay inside one small slice.
            let to_ord_u32 = |g: f32| -> u32 {
                let b = g.to_bits();
                if b & 0x8000_0000 != 0 {
                    !b
                } else {
                    b ^ 0x8000_0000
                }
            };
            for k in start..end {
                self.sort_buf[k] = (to_ord_u32(self.gains[k]), k as u32);
            }
            self.sort_buf[start..mid]
                .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            self.sort_buf[mid..end]
                .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for i in start..end {
                self.gains_permu[i] = self.sort_buf[i].1 as usize;
            }
            let left_len = mid - start;
            for k in 0..left_len {
                let li = self.gains_permu[start + k];
                let ri = self.gains_permu[mid + k];
                if self.gains[li] + self.gains[ri] <= 0.0 {
                    break;
                }
                swapped = true;
                for &term in
                    &self.term_flat[self.doc_offsets[perm[li]]..self.doc_offsets[perm[li] + 1]]
                {
                    self.ldegs[term] -= 1;
                    self.rdegs[term] += 1;
                }
                for &term in
                    &self.term_flat[self.doc_offsets[perm[ri]]..self.doc_offsets[perm[ri] + 1]]
                {
                    self.rdegs[term] -= 1;
                    self.ldegs[term] += 1;
                }
                perm.swap(li, ri);
            }
            if !swapped {
                break;
            }
        }
        self.reset_degrees();
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_half_gains(
    term_flat: &[usize],
    doc_offsets: &[usize],
    perm_slice: &[usize],
    from_log_n: f32,
    to_log_n: f32,
    from_degs: &[i32],
    to_degs: &[i32],
    term_gains: &mut [f32],
    cache_gen: &mut [u32],
    gen: u32,
    out: &mut [f32],
) {
    for (&doc, slot) in perm_slice.iter().zip(out.iter_mut()) {
        let mut gain = 0.0f32;
        for &term in &term_flat[doc_offsets[doc]..doc_offsets[doc + 1]] {
            if cache_gen[term] != gen {
                cache_gen[term] = gen;
                term_gains[term] =
                    compute_term_gain(from_degs[term], from_log_n, to_degs[term], to_log_n);
            }
            gain += term_gains[term];
        }
        *slot = gain;
    }
}

fn compute_term_gain(deg1: i32, log_n1: f32, deg2: i32, log_n2: f32) -> f32 {
    term_cost(deg1, log_n1, deg2, log_n2) - term_cost(deg1 - 1, log_n1, deg2 + 1, log_n2)
}

fn term_cost(deg1: i32, log_n1: f32, deg2: i32, log_n2: f32) -> f32 {
    let d1 = deg1 as f32;
    let d2 = deg2 as f32;
    d1 * log_n1 - d1 * (d1 + 1.0).log2() + d2 * log_n2 - d2 * (d2 + 1.0).log2()
}

#[cfg(test)]
use crate::vector::sparse_ip as dot;

#[cfg(test)]
#[path = "sparse_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[path = "sparse_bmp_reference_suite_ut.rs"]
mod bmp_reference_suite;
