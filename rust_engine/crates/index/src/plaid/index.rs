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

//! PLAID index: IVF over residual-quantized multi-vector documents.
//!
//! C++: `PlaidIndex` (`src/storage/knn_index/plaid/plaid_index.cppm` and
//! `plaid_index_impl.cpp`). A document is a list of token embeddings; search
//! pushes each query token to its nearest centroids, collects candidate
//! documents from the IVF lists, ranks them with a centroid approximation, then
//! re-scores the best with the dequantized residuals (MaxSim).
//!
//! Deviation: the reference keeps `centroid_ids` in an mmap when a chunk is
//! loaded through `LoadFromPtr`; this port always owns the data (the executor's
//! chunk loader decodes owned buffers, and mmap is an exempt primitive).

use std::simd::f32x8;
use std::simd::num::SimdFloat;
use std::sync::Arc;

use common::{Error, Result};

type CentroidProbe = (Vec<u32>, Vec<f32>, Option<Vec<u32>>);

fn reserve_elements<T>(reserve: &impl Fn(usize) -> Result<()>, count: usize) -> Result<()> {
    reserve(count.saturating_mul(size_of::<T>()).saturating_mul(2))
}

use super::centroids::{kmeans_l2, PlaidGlobalCentroids};
use super::quantizer::PlaidQuantizer;

/// C++: `Bitmask` (`roaring_bitmap.cppm`): the set of row ids a scan may return.
#[derive(Debug, Clone, Default)]
pub struct Bitmask {
    bits: Vec<u64>,
}

impl Bitmask {
    pub fn new(len: usize) -> Self {
        Self {
            bits: vec![0; len.div_ceil(64)],
        }
    }
    pub fn set(&mut self, id: u32) {
        let id = id as usize;
        if id / 64 >= self.bits.len() {
            self.bits.resize(id / 64 + 1, 0);
        }
        self.bits[id / 64] |= 1 << (id % 64);
    }
    pub fn is_true(&self, id: u32) -> bool {
        let id = id as usize;
        self.bits
            .get(id / 64)
            .is_some_and(|w| w & (1 << (id % 64)) != 0)
    }
    /// C++ `Bitmask::MakeSharedAllTrue(len)`: every id in `0..len` is set.
    pub fn new_all_true(len: usize) -> Self {
        let mut bits = vec![u64::MAX; len.div_ceil(64)];
        if let Some(last) = bits.last_mut() {
            let rem = len % 64;
            if rem != 0 {
                *last = (1u64 << rem) - 1;
            }
        }
        Self { bits }
    }
    /// C++ `Bitmask::SetFalse(id)`.
    pub fn set_false(&mut self, id: u32) {
        let id = id as usize;
        if let Some(word) = self.bits.get_mut(id / 64) {
            *word &= !(1 << (id % 64));
        }
    }
    pub fn len(&self) -> usize {
        self.bits.len() * 64
    }
    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|w| *w == 0)
    }
}

/// C++: `PlaidQueryResultType` (the `(count, scores, ids)` tuple).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaidQueryResult {
    /// MaxSim score per returned document.
    pub scores: Vec<f32>,
    /// Document ids, already offset by `start_segment_offset`.
    pub ids: Vec<u32>,
}

impl PlaidQueryResult {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// Parameters of PLAID's Gather candidate scoring (`search_gather_bounded`).
///
/// Gather replaces `approximate_score`'s per-candidate-token walk with posting-list
/// score accumulation: for each query token, the doc's coarse score is the best
/// similarity of the centroids probed for **that** token that the doc touches, and
/// a document's coarse score sums those maxima over query tokens. Disk format and
/// index build are unchanged.
#[derive(Debug, Clone, Copy)]
pub struct PlaidGatherConfig {
    /// Centroids probed per query token (top inner-product scores per token).
    pub n_ivf_probe: usize,
    /// Maximum documents returned in the result.
    pub top_n: usize,
    /// Optional relative coarse-score cut (`score >= s_k - |s_k| * alpha`); `<= 0` disables.
    pub alpha: f32,
    /// Reference rank `k` for the `alpha` cut (`0` falls back to `top_n`).
    pub alpha_k: usize,
    /// When `true` (and not ColBERT-SaR), run PLAID's residual `rerank` over the Gather
    /// coarse scores; when `false`, return the top `top_n` by Gather coarse score directly
    /// (intended for a caller that exact-rescores the shortlist from raw tokens).
    pub residual_rerank: bool,
    /// Residual rerank candidate budget when `residual_rerank` is `true`.
    pub n_full_scores: usize,
}

/// The mmap'd chunk a PLAID index was read from. Every mapped field below holds
/// one of these plus the byte range it points at, so the alias names the pair.
type MappedBacking = Arc<dyn AsRef<[u8]> + Send + Sync>;
type MappedSpan = (MappedBacking, std::ops::Range<usize>);

/// A `T` array that is either owned or a range inside the chunk mapping.
///
/// A loaded PLAID chunk keeps six arrays this way - the centroids, their norms,
/// the doc lengths, the doc offsets, the centroid ids and the IVF lists. Each is
/// fixed-width and contiguous in the file, so a load has nothing to decode;
/// only a mutation materializes one into a `Vec`.
struct MappedSlice<T> {
    owned: Vec<T>,
    /// `None` for an owned array.
    mapped: Option<MappedSpan>,
}

impl<T: bytemuck::Pod + Default> Default for MappedSlice<T> {
    fn default() -> Self {
        Self {
            owned: Vec::new(),
            mapped: None,
        }
    }
}

impl<T: bytemuck::Pod + Default> std::ops::Deref for MappedSlice<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: bytemuck::Pod + Default> MappedSlice<T> {
    fn owned(v: Vec<T>) -> Self {
        Self {
            owned: v,
            mapped: None,
        }
    }

    fn as_slice(&self) -> &[T] {
        match &self.mapped {
            Some((backing, range)) => {
                // The range was checked against the buffer when the field was
                // parsed, so this cannot fail.
                bytemuck::cast_slice(&backing.as_ref().as_ref()[range.clone()])
            }
            None => &self.owned,
        }
    }

    /// Whether the array is a window into the chunk mapping rather than an
    /// owned copy. A test asserts on this: comparing the values would pass
    /// either way, so only this distinguishes the two layouts.
    fn is_mapped(&self) -> bool {
        self.mapped.is_some()
    }

    /// The owned buffer, moving the mapped bytes into it first. Only a mutation
    /// needs this.
    fn to_mut(&mut self) -> &mut Vec<T> {
        if let Some((backing, range)) = self.mapped.take() {
            self.owned = bytemuck::cast_slice(&backing.as_ref().as_ref()[range]).to_vec();
        }
        &mut self.owned
    }

    fn from_mapped(
        backing: Arc<dyn AsRef<[u8]> + Send + Sync>,
        range: std::ops::Range<usize>,
    ) -> Self {
        Self {
            owned: Vec::new(),
            mapped: Some((backing, range)),
        }
    }
}

/// C++: `PlaidIndex`.
pub struct PlaidIndex {
    pub start_segment_offset: u32,
    pub embedding_dimension: u32,
    pub nbits: u32,
    pub requested_n_centroids: u32,
    pub centroid_batch_size: u32,
    n_centroids: u32,
    centroids_data: MappedSlice<f32>,
    centroid_norms_neg_half: MappedSlice<f32>,
    global_centroids: Option<Arc<PlaidGlobalCentroids>>,
    n_docs: u32,
    n_total_embeddings: u32,
    doc_lens: MappedSlice<u32>,
    doc_offsets: MappedSlice<u32>,
    centroid_ids: MappedSlice<u32>,
    packed_residuals: Vec<u8>,
    /// When the index came from an mmap'd chunk, the packed codes stay in the map
    /// (file-backed, like the reference's buffer-manager chunk) and
    /// `packed_residuals` is empty; a mutation materializes the codes into it
    /// first.
    packed_map: Option<MappedSpan>,
    ivf_lists: Vec<Vec<u32>>,
    ivf_data: MappedSlice<u32>,
    ivf_offsets: Vec<u32>,
    ivf_lengths: Vec<u32>,
    ivf_flattened: bool,
    quantizer: Option<PlaidQuantizer>,
    colbertsar_mode: bool,
}

impl PlaidIndex {
    /// C++: `PlaidIndex(start_segment_offset, embedding_dimension, nbits,
    /// n_centroids, colbertsar_mode)`.
    pub fn new(
        start_segment_offset: u32,
        embedding_dimension: u32,
        nbits: u32,
        n_centroids: u32,
        colbertsar_mode: bool,
    ) -> Result<Self> {
        let quantizer = if colbertsar_mode {
            None
        } else {
            Some(PlaidQuantizer::new(nbits, embedding_dimension)?)
        };
        Ok(Self {
            start_segment_offset,
            embedding_dimension,
            nbits,
            requested_n_centroids: n_centroids,
            centroid_batch_size: Self::DEFAULT_CENTROID_BATCH_SIZE,
            n_centroids: 0,
            centroids_data: MappedSlice::default(),
            centroid_norms_neg_half: MappedSlice::default(),
            global_centroids: None,
            n_docs: 0,
            n_total_embeddings: 0,
            doc_lens: MappedSlice::default(),
            doc_offsets: MappedSlice::default(),
            centroid_ids: MappedSlice::default(),
            packed_residuals: Vec::new(),
            packed_map: None,
            ivf_lists: Vec::new(),
            ivf_data: MappedSlice::default(),
            ivf_offsets: Vec::new(),
            ivf_lengths: Vec::new(),
            ivf_flattened: false,
            quantizer,
            colbertsar_mode,
        })
    }

    /// C++: `PlaidIndex::DEFAULT_CENTROID_BATCH_SIZE`.
    pub const DEFAULT_CENTROID_BATCH_SIZE: u32 = 4096;

    pub fn doc_num(&self) -> u32 {
        self.n_docs
    }
    pub fn total_embedding_num(&self) -> u32 {
        self.n_total_embeddings
    }
    pub fn n_centroids(&self) -> u32 {
        self.n_centroids
    }
    pub fn embedding_dimension(&self) -> u32 {
        self.embedding_dimension
    }
    pub fn is_colbertsar_mode(&self) -> bool {
        self.colbertsar_mode
    }
    /// C++ `PlaidIndex::IsMmap`. The reference may keep `centroid_ids` in an
    /// mmap after `LoadFromPtr`; this port always owns the data (the deviation
    /// is documented at the module level), so no index is ever mmapped.
    pub fn is_mmap(&self) -> bool {
        false
    }
    /// `SegmentIndexMeta::SavePlaidGlobalCentroids`: the
    /// `plaid_centroids.bin` sidecar of a dumped segment.
    ///
    /// `[u32 embedding_dim][u32 nbits][u32 n_centroids][bool has_quantizer]`,
    /// then the centroids (`n × embedding_dim` f32), their `-0.5·‖c‖²` table
    /// (`n` f32) and, when present, `PlaidQuantizer::Save`.
    pub fn save_plaid_centroids(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.embedding_dimension.to_le_bytes());
        out.extend_from_slice(&self.nbits.to_le_bytes());
        out.extend_from_slice(&self.n_centroids.to_le_bytes());
        // C++ `bool`, one byte.
        out.push(u8::from(self.quantizer.is_some()));
        for value in self.centroids_data() {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in self.centroid_norms_neg_half() {
            out.extend_from_slice(&value.to_le_bytes());
        }
        if let Some(quantizer) = &self.quantizer {
            quantizer.save(&mut out);
        }
        out
    }

    pub fn centroids_data(&self) -> &[f32] {
        match &self.global_centroids {
            Some(g) => g.centroids_data(),
            None => self.centroids_data.as_slice(),
        }
    }
    pub fn centroid_norms_neg_half(&self) -> &[f32] {
        match &self.global_centroids {
            Some(g) => g.centroid_norms_neg_half(),
            None => self.centroid_norms_neg_half.as_slice(),
        }
    }
    pub fn quantizer(&self) -> Option<&PlaidQuantizer> {
        self.quantizer.as_ref()
    }
    pub fn doc_lens(&self) -> &[u32] {
        self.doc_lens.as_slice()
    }
    pub fn doc_offsets(&self) -> &[u32] {
        self.doc_offsets.as_slice()
    }
    pub fn ivf_lists(&self) -> &[Vec<u32>] {
        &self.ivf_lists
    }
    pub fn centroid_ids(&self) -> &[u32] {
        self.centroid_ids.as_slice()
    }
    pub fn packed_residuals(&self) -> &[u8] {
        self.packed()
    }

    /// Whether the IVF id region is a window into the chunk mapping. Comparing
    /// the ids against an in-memory index passes for both layouts, so this is
    /// the only assertion that says the load did not copy them.
    pub fn is_ivf_data_mapped(&self) -> bool {
        self.ivf_data.is_mapped()
    }

    /// The same, for the arrays that are read-only after a load.
    pub fn is_centroids_data_mapped(&self) -> bool {
        self.centroids_data.is_mapped()
    }

    pub fn is_doc_lens_mapped(&self) -> bool {
        self.doc_lens.is_mapped()
    }

    pub fn is_doc_offsets_mapped(&self) -> bool {
        self.doc_offsets.is_mapped()
    }

    pub fn is_centroid_ids_mapped(&self) -> bool {
        self.centroid_ids.is_mapped()
    }

    pub fn is_centroid_norms_mapped(&self) -> bool {
        self.centroid_norms_neg_half.is_mapped()
    }

    /// Whether the quantizer's bucket tables are windows into the mapping.
    pub fn is_quantizer_mapped(&self) -> bool {
        self.quantizer
            .as_ref()
            .is_some_and(|q| q.is_bucket_tables_mapped())
    }

    /// The packed residual codes: the heap buffer, or the mmap'd chunk's slice.
    fn packed(&self) -> &[u8] {
        match &self.packed_map {
            Some((backing, range)) => &backing.as_ref().as_ref()[range.clone()],
            None => &self.packed_residuals,
        }
    }

    /// The heap buffer, copying the mmap'd codes into it the first time a
    /// mutation needs owned bytes.
    fn packed_mut(&mut self) -> &mut Vec<u8> {
        if let Some((backing, range)) = self.packed_map.take() {
            self.packed_residuals = backing.as_ref().as_ref()[range].to_vec();
        }
        &mut self.packed_residuals
    }

    fn set_packed(&mut self, packed: Vec<u8>) {
        self.packed_map = None;
        self.packed_residuals = packed;
    }

    fn clear_packed(&mut self) {
        self.packed_map = None;
        self.packed_residuals.clear();
    }

    /// Whether the codes are still file-backed (no heap copy).
    pub fn is_packed_mapped(&self) -> bool {
        self.packed_map.is_some()
    }
    pub fn packed_dim(&self) -> u32 {
        (self.embedding_dimension * self.nbits).div_ceil(8)
    }
    pub fn is_ivf_flattened(&self) -> bool {
        self.ivf_flattened
    }

    /// C++: `PlaidIndex::GetDocLen`.
    pub fn doc_len(&self, doc_id: u32) -> Result<u32> {
        self.doc_lens.get(doc_id as usize).copied().ok_or_else(|| {
            Error::Invalid(format!("PlaidIndex::GetDocLen: invalid doc_id {doc_id}"))
        })
    }

    /// C++: `PlaidIndex::ExpectLeastTrainingDataNum`.
    fn expect_least_training_data_num(&self) -> u64 {
        if self.colbertsar_mode {
            return (32 * self.n_centroids as u64).max(256);
        }
        let buckets = self
            .quantizer
            .as_ref()
            .map_or(16, PlaidQuantizer::n_buckets) as u64;
        (32 * self.n_centroids as u64).max(32 * buckets)
    }

    /// C++: `PlaidIndex::Train`.
    pub fn train(
        &mut self,
        centroids_num: u32,
        embedding_data: &[f32],
        embedding_num: usize,
        iter_cnt: u32,
    ) -> Result<()> {
        self.n_centroids = centroids_num;
        if centroids_num == 0 || !centroids_num.is_multiple_of(8) {
            return Err(Error::Invalid(format!(
                "PlaidIndex::Train: n_centroids must be a multiple of 8, got {centroids_num}"
            )));
        }
        self.ivf_lists = vec![Vec::new(); centroids_num as usize];
        let dim = self.embedding_dimension as usize;
        if embedding_data.len() < embedding_num * dim {
            return Err(Error::Invalid(
                "PlaidIndex::Train: embedding buffer too short".into(),
            ));
        }
        // `256 * K` vectors per anchor is the K-means convention, which PLAID
        // inherits. ColBERT-SaR's objective is quadratic in the sample - three
        // `batch x batch x dim` products per batch - and the paper only asks for
        // "a sample of the document token embeddings", so the bound is a knob
        // here: 32 vectors an anchor train the same coarse anchor matrix for an
        // eighth of the arithmetic, and `INF_SAR_SAMPLES_PER_ANCHOR` exists to
        // measure that trade instead of asserting it.
        let per_anchor = if self.colbertsar_mode {
            std::env::var("INF_SAR_SAMPLES_PER_ANCHOR")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(256)
        } else {
            256
        };
        let max_sample_size = (centroids_num as u64) * per_anchor;
        // The reference only warns when the corpus is below this bound;
        // training still proceeds (with reduced quality).
        let _ = self.expect_least_training_data_num();
        let actual_sample_size = max_sample_size.min(embedding_num as u64) as usize;
        let training: Vec<f32> = if actual_sample_size < embedding_num {
            let ids = sample_indices(embedding_num, actual_sample_size);
            let mut sampled = Vec::with_capacity(actual_sample_size * dim);
            for id in ids {
                sampled.extend_from_slice(&embedding_data[id * dim..(id + 1) * dim]);
            }
            sampled
        } else {
            embedding_data[..embedding_num * dim].to_vec()
        };
        let training_num = if actual_sample_size < embedding_num {
            actual_sample_size
        } else {
            embedding_num
        };

        if self.colbertsar_mode {
            // The reference's `batch = 2048, epochs = 50` costs
            // `2 * N * batch * dim` per epoch once the two Gram matrices are the
            // one residual Gram (§`train_query_aware_centroids`): 69 G MAC per
            // epoch on a 262 k-vector sample, 3.4 T MAC over 50 epochs. Kept as
            // the reference has it - the batch is the paper's in-batch pseudo
            // query set, so shrinking it changes what the objective sees, not
            // just how long it takes.
            self.train_query_aware_centroids(
                centroids_num,
                &training,
                training_num,
                2048,
                50,
                1e-4,
            )?;
            return Ok(());
        }

        self.centroids_data = MappedSlice::owned(kmeans_l2(
            dim,
            &training,
            training_num,
            centroids_num as usize,
            iter_cnt as usize,
        )?);
        self.compute_centroid_norms();

        // Train the residual quantizer on up to 50K sampled residuals.
        const MAX_SAMPLE_FOR_QUANTIZER: usize = 50_000;
        let sample_size = MAX_SAMPLE_FOR_QUANTIZER.min(embedding_num);
        let ids = sample_indices(embedding_num, sample_size);
        let mut sample = Vec::with_capacity(sample_size * dim);
        for &id in &ids {
            sample.extend_from_slice(&embedding_data[id * dim..(id + 1) * dim]);
        }
        let mut centroid_ids = vec![0u32; sample_size];
        self.assign_nearest_parallel(&sample, sample_size, &mut centroid_ids);
        let centroids = self.centroids_data();
        let mut residuals = vec![0f32; sample_size * dim];
        for (i, &cid) in centroid_ids.iter().enumerate() {
            let centroid = &centroids[cid as usize * dim..(cid as usize + 1) * dim];
            for d in 0..dim {
                residuals[i * dim + d] = sample[i * dim + d] - centroid[d];
            }
        }
        self.quantizer
            .as_mut()
            .expect("PLAID mode has a quantizer")
            .train(&residuals, sample_size)
    }

    /// Assigns `n` embeddings to their nearest centroid, splitting the rows
    /// across the available parallelism.
    ///
    /// Training the quantizer scores 50K sampled residuals against the whole
    /// centroid table, so it does the same `n * n_centroids * dim` work
    /// `add_multiple_docs_embeddings` already spreads over threads.
    #[allow(clippy::needless_range_loop)]
    fn assign_nearest_parallel(&self, embeddings: &[f32], n: usize, out: &mut [u32]) {
        let dim = self.embedding_dimension as usize;
        let threads = std::thread::available_parallelism()
            .map(|x| x.get())
            .unwrap_or(1);
        let chunk = if threads <= 1 || n < 4096 {
            n.max(1)
        } else {
            n.div_ceil(threads)
        };
        std::thread::scope(|scope| {
            let mut rest: &mut [u32] = out;
            let mut handles = Vec::new();
            let mut start = 0usize;
            while start < n {
                let end = (start + chunk).min(n);
                let (mine, tail) = rest.split_at_mut(end - start);
                rest = tail;
                let index = self;
                handles.push(scope.spawn(move || {
                    for (offset, slot) in mine.iter_mut().enumerate() {
                        let i = start + offset;
                        *slot = index.nearest_centroid(&embeddings[i * dim..(i + 1) * dim]);
                    }
                }));
                start = end;
            }
            for h in handles {
                h.join().unwrap();
            }
        });
    }

    fn compute_centroid_norms(&mut self) {
        let dim = self.embedding_dimension as usize;
        self.centroid_norms_neg_half = MappedSlice::owned(
            self.centroids_data
                .chunks_exact(dim)
                .map(|c| -0.5 * c.iter().map(|v| v * v).sum::<f32>())
                .collect(),
        );
    }

    /// `FindNearestCentroid` over the index's (possibly shared) centroids.
    ///
    /// ColBERTSaR assigns by pure dot product, PLAID by L2 (`dot - 0.5||c||²`).
    fn nearest_centroid(&self, embedding: &[f32]) -> u32 {
        let dim = self.embedding_dimension as usize;
        let centroids = self.centroids_data();
        let norms = self.centroid_norms_neg_half();
        let mut best = 0u32;
        let mut best_neg = f32::MIN;
        // Walk the centroid table as one flat slice: `k * dim` indexing forced a
        // bounds check per centroid, and this loop runs
        // `embedding_num * n_centroids` times over a build (80k * 2048 here).
        let n = self.n_centroids as usize;
        if self.colbertsar_mode {
            for (k, c) in centroids.chunks_exact(dim).take(n).enumerate() {
                let neg = crate::simd::ip(embedding, c);
                if neg > best_neg {
                    best_neg = neg;
                    best = k as u32;
                }
            }
        } else {
            for (k, c) in centroids.chunks_exact(dim).take(n).enumerate() {
                let neg = crate::simd::ip(embedding, c) + norms[k];
                if neg > best_neg {
                    best_neg = neg;
                    best = k as u32;
                }
            }
        }
        best
    }

    /// C++: `PlaidIndex::ComputeAutoNCentroids`.
    pub fn compute_auto_n_centroids(embedding_count: u64) -> u32 {
        if embedding_count < 256 {
            return 8;
        }
        let sqrt_n = (embedding_count as f64).sqrt();
        let log2_val = (16.0 * sqrt_n).log2();
        let mut n_centroids = if log2_val < 3.0 {
            8
        } else {
            1u32 << log2_val.floor() as u32
        };
        n_centroids = n_centroids.min(embedding_count as u32);
        while n_centroids > 8 && embedding_count < 32 * n_centroids as u64 {
            n_centroids >>= 1;
        }
        n_centroids = n_centroids.div_ceil(8) * 8;
        n_centroids.max(8)
    }

    /// C++: `PlaidIndex::TrainQueryAwareCentroids` (ColBERTSaR mode).
    ///
    /// Every batch row contributes two similarities - to the centroid its row was
    /// assigned (`qc`) and to the exact row (`qd`) - so one batch costs three
    /// `batch x batch x dim` products: the two Gram matrices and the gradient.
    /// The reference takes the two Gram matrices from
    /// `matrixA_multiply_transpose_matrixB_output_to_C`; this port ran all three
    /// as scalar double loops, which at the measured scalar rate (2.2 G MAC/s) is
    /// 0.73 s per batch - 93 s per epoch, 78 minutes for the 50 epochs a build
    /// asks for, against the 30 s plain k-means spends on the same corpus. The
    /// kernels below are those products through [`crate::simd::ip`], split over
    /// batch rows across threads the way `kmeans_l2` splits its own.
    #[allow(clippy::too_many_arguments)]
    fn train_query_aware_centroids(
        &mut self,
        n_centroids: u32,
        embedding_data: &[f32],
        embedding_num: usize,
        batch_size: u32,
        n_epochs: u32,
        learning_rate: f32,
    ) -> Result<()> {
        let dim = self.embedding_dimension as usize;
        let k = n_centroids as usize;
        if embedding_num == 0 {
            return Err(Error::Invalid(
                "TrainQueryAwareCentroids: no embeddings".into(),
            ));
        }
        // Initial centroids: K distinct random embeddings.
        let mut seen = std::collections::HashSet::new();
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        self.centroids_data = MappedSlice::owned(vec![0f32; k * dim]);
        let mut filled = 0usize;
        while filled < k {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let idx = (rng % embedding_num as u64) as usize;
            if seen.insert(idx) {
                self.centroids_data.to_mut()[filled * dim..(filled + 1) * dim]
                    .copy_from_slice(&embedding_data[idx * dim..(idx + 1) * dim]);
                filled += 1;
                if seen.len() == embedding_num && filled < k {
                    // Fewer distinct embeddings than centroids: cycle.
                    seen.clear();
                }
            }
        }
        self.compute_centroid_norms();

        let threads = std::env::var("INF_KMEANS_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
            });
        let batch_size = batch_size.max(1) as usize;
        // Working copies: the kernels read plain slices instead of going through
        // `MappedSlice` per element, and one batch's buffers are reused by every
        // batch instead of being allocated 128 times per epoch.
        let mut centroids = self.centroids_data.to_vec();
        let mut batch_buf = vec![0f32; batch_size * dim];
        let mut residual = vec![0f32; batch_size * dim];
        let mut diff = vec![0f32; batch_size * batch_size];
        let mut diff_t = vec![0f32; batch_size * batch_size];
        let mut assignments = vec![0u32; batch_size];
        let mut grad = vec![0f32; k * dim];
        let mut per_thread: Vec<Vec<f32>> = vec![vec![0f32; k * dim]; threads];
        let mut indices: Vec<usize> = (0..embedding_num).collect();

        for _ in 0..n_epochs {
            // Fisher-Yates shuffle with the same deterministic RNG.
            for i in (1..embedding_num).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let j = (rng % (i as u64 + 1)) as usize;
                indices.swap(i, j);
            }
            for offset in (0..embedding_num).step_by(batch_size) {
                let cur = batch_size.min(embedding_num - offset);
                // The batch is gathered once: the kernels below index rows of a
                // contiguous buffer rather than following the shuffle.
                for (j, &id) in indices[offset..offset + cur].iter().enumerate() {
                    batch_buf[j * dim..(j + 1) * dim]
                        .copy_from_slice(&embedding_data[id * dim..(id + 1) * dim]);
                }
                let batch = &batch_buf[..cur * dim];
                let chunks = row_chunks(cur, threads);

                // 1. The nearest centroid of every batch row, which is the argmax
                //    of `qc` and assigns the row to a centroid.
                {
                    let mut rest: &mut [u32] = &mut assignments[..cur];
                    std::thread::scope(|scope| {
                        for &(start, end) in &chunks {
                            let (mine, tail) = rest.split_at_mut(end - start);
                            rest = tail;
                            let centroids = centroids.as_slice();
                            scope.spawn(move || {
                                for (r, slot) in mine.iter_mut().enumerate() {
                                    let row = &batch[(start + r) * dim..(start + r + 1) * dim];
                                    let mut best = 0usize;
                                    let mut best_val = f32::MIN;
                                    for (c, cent) in centroids.chunks_exact(dim).enumerate() {
                                        let val = crate::simd::ip(row, cent);
                                        if val > best_val {
                                            best_val = val;
                                            best = c;
                                        }
                                    }
                                    *slot = best as u32;
                                }
                            });
                        }
                    });
                }

                // 2. The residual of every row against the centroid it was
                //    assigned: `r_j = c_{a(j)} - x_j`. The paper's approximation
                //    error (§3.2, Eq. 7) is `Σ_i q_i · r_{m(i)}`, so the quantity
                //    the objective needs is `diff[i][j] = x_i · r_j` - **one**
                //    product, `X · Rᵀ`.
                //
                //    The reference builds `qc = X · Aᵀ` and `qd = X · Xᵀ` and
                //    subtracts them, which is the same matrix at half again the
                //    arithmetic and with the low bits of the difference gone
                //    exactly when the residuals are small - i.e. when the anchors
                //    are good, which is the regime the optimiser is driving
                //    toward. Folding the two into the residual Gram is both
                //    cheaper and better conditioned.
                for j in 0..cur {
                    let at = assignments[j] as usize * dim;
                    for d in 0..dim {
                        residual[j * dim + d] = centroids[at + d] - batch[j * dim + d];
                    }
                }
                let residual = &residual[..cur * dim];
                {
                    let mut rest: &mut [f32] = &mut diff[..cur * cur];
                    std::thread::scope(|scope| {
                        for &(start, end) in &chunks {
                            let (mine, tail) = rest.split_at_mut((end - start) * cur);
                            rest = tail;
                            scope.spawn(move || {
                                for (r, out) in mine.chunks_exact_mut(cur).enumerate() {
                                    let row = &batch[(start + r) * dim..(start + r + 1) * dim];
                                    for (j, slot) in out.iter_mut().enumerate() {
                                        *slot =
                                            crate::simd::ip(row, &residual[j * dim..(j + 1) * dim]);
                                    }
                                }
                            });
                        }
                    });
                }

                // 3. `diff` transposed and normalised by its row norm, the form
                //    the gradient below consumes.
                for i in 0..cur {
                    let mut norm_sq = 0.0f32;
                    for j in 0..cur {
                        let d = diff[i * cur + j];
                        diff_t[j * cur + i] = d;
                        norm_sq += d * d;
                    }
                    let norm = norm_sq.sqrt();
                    let inv = if norm > 1e-12 { 1.0 / norm } else { 0.0 };
                    for j in 0..cur {
                        diff_t[j * cur + i] *= inv;
                    }
                }

                // 5. One `diffᵀ[j] · batch` per batch row, into a buffer of the
                //    thread's own: two rows assigned to the same centroid would
                //    otherwise race on the same gradient slots.
                let scale = 1.0f32 / cur as f32;
                for buffer in per_thread.iter_mut() {
                    buffer.fill(0.0);
                }
                {
                    let diff_t = &diff_t[..cur * cur];
                    let assignments = &assignments[..cur];
                    std::thread::scope(|scope| {
                        for (buffer, &(start, end)) in per_thread.iter_mut().zip(&chunks) {
                            let g = buffer.as_mut_slice();
                            scope.spawn(move || {
                                for j in start..end {
                                    let at = assignments[j] as usize * dim;
                                    let row = &diff_t[j * cur..(j + 1) * cur];
                                    let mut d0 = 0usize;
                                    while d0 + 8 <= dim {
                                        let mut acc = f32x8::splat(0.0);
                                        for (i, &coef) in row.iter().enumerate() {
                                            acc += f32x8::splat(coef)
                                                * f32x8::from_slice(&batch[i * dim + d0..]);
                                        }
                                        let stepped = f32x8::from_slice(&g[at + d0..])
                                            + f32x8::splat(scale) * acc;
                                        g[at + d0..at + d0 + 8]
                                            .copy_from_slice(&stepped.to_array());
                                        d0 += 8;
                                    }
                                    for d in d0..dim {
                                        let mut sum = 0.0f32;
                                        for (i, &coef) in row.iter().enumerate() {
                                            sum += coef * batch[i * dim + d];
                                        }
                                        g[at + d] += scale * sum;
                                    }
                                }
                            });
                        }
                    });
                }

                // 6. Sum the per-thread gradients and step the centroids.
                grad.copy_from_slice(&per_thread[0]);
                for buffer in &per_thread[1..] {
                    for (slot, add) in grad.iter_mut().zip(buffer.iter()) {
                        *slot += *add;
                    }
                }
                for (c, delta) in grad.chunks_exact(dim).enumerate() {
                    let at = c * dim;
                    for d in 0..dim {
                        centroids[at + d] -= learning_rate * delta[d];
                    }
                }
            }
            self.centroids_data.to_mut().copy_from_slice(&centroids);
            self.compute_centroid_norms();
        }
        Ok(())
    }

    /// C++: `PlaidIndex::CopyCentroidsFrom`.
    pub fn copy_centroids_from(
        &mut self,
        centroids_data: &[f32],
        centroid_norms_neg_half: &[f32],
        n_centroids: u32,
        quantizer: Option<&PlaidQuantizer>,
        preserve_ivf_lists: bool,
    ) -> Result<()> {
        self.n_centroids = n_centroids;
        self.centroids_data = MappedSlice::owned(centroids_data.to_vec());
        self.centroid_norms_neg_half = MappedSlice::owned(centroid_norms_neg_half.to_vec());
        if let (Some(src), Some(dst)) = (quantizer, self.quantizer.as_mut()) {
            dst.copy_from(src)?;
        }
        if !preserve_ivf_lists {
            self.ivf_lists = vec![Vec::new(); n_centroids as usize];
        }
        Ok(())
    }

    /// C++: `PlaidIndex::ShareGlobalCentroids`.
    pub fn share_global_centroids(
        &mut self,
        global_centroids: Arc<PlaidGlobalCentroids>,
    ) -> Result<()> {
        if !global_centroids.is_trained() {
            return Err(Error::Invalid(
                "PlaidIndex::ShareGlobalCentroids: Global centroids not trained".into(),
            ));
        }
        self.n_centroids = global_centroids.n_centroids();
        if let (Some(src), Some(dst)) = (global_centroids.quantizer(), self.quantizer.as_mut()) {
            dst.copy_from(src)?;
        }
        self.global_centroids = Some(global_centroids);
        self.ivf_lists = vec![Vec::new(); self.n_centroids as usize];
        self.centroids_data.to_mut().clear();
        self.centroid_norms_neg_half.to_mut().clear();
        Ok(())
    }

    fn ensure_mutable_ivf(&mut self) {
        if !self.ivf_flattened {
            return;
        }
        self.ivf_lists = (0..self.n_centroids as usize)
            .map(|i| {
                let at = self.ivf_offsets[i] as usize;
                let len = self.ivf_lengths[i] as usize;
                self.ivf_data[at..at + len].to_vec()
            })
            .collect();
        self.ivf_data = MappedSlice::default();
        self.ivf_offsets.clear();
        self.ivf_lengths.clear();
        self.ivf_flattened = false;
    }

    /// C++: `PlaidIndex::FinalizeIVF`.
    pub fn finalize_ivf(&mut self) {
        if self.ivf_flattened || self.ivf_lists.is_empty() {
            return;
        }
        let total: usize = self.ivf_lists.iter().map(Vec::len).sum();
        self.ivf_data = MappedSlice::owned(Vec::with_capacity(total));
        self.ivf_offsets = vec![0; self.n_centroids as usize];
        self.ivf_lengths = vec![0; self.n_centroids as usize];
        for i in 0..self.n_centroids as usize {
            self.ivf_offsets[i] = self.ivf_data.len() as u32;
            self.ivf_lengths[i] = self.ivf_lists[i].len() as u32;
            self.ivf_data.to_mut().extend_from_slice(&self.ivf_lists[i]);
        }
        self.ivf_lists = Vec::new();
        self.ivf_flattened = true;
    }

    /// C++: `PlaidIndex::GetIVFListData` / `GetIVFListLength`.
    pub fn ivf_list(&self, centroid_id: u32) -> &[u32] {
        if centroid_id >= self.n_centroids {
            return &[];
        }
        if self.ivf_flattened {
            let at = self.ivf_offsets[centroid_id as usize] as usize;
            let len = self.ivf_lengths[centroid_id as usize] as usize;
            return &self.ivf_data[at..at + len];
        }
        self.ivf_lists
            .get(centroid_id as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// C++: `PlaidIndex::AddMultipleDocsEmbeddings`.
    pub fn add_multiple_docs_embeddings(
        &mut self,
        embedding_data: &[f32],
        doc_lens: &[u32],
    ) -> Result<()> {
        if doc_lens.is_empty() {
            return Ok(());
        }
        self.ensure_mutable_ivf();
        let dim = self.embedding_dimension as usize;
        let total: usize = doc_lens.iter().map(|&l| l as usize).sum();
        if embedding_data.len() < total * dim {
            return Err(Error::Invalid(
                "PlaidIndex::AddMultipleDocsEmbeddings: buffer too short".into(),
            ));
        }
        let old_docs = self.n_docs;
        let old_embeddings = self.n_total_embeddings;
        let packed_dim = self.packed_dim() as usize;

        // Assign every embedding to its nearest centroid and collect the
        // residual. Both steps only read the centroid table, so the rows are
        // independent and split across the available parallelism; 80k
        // embeddings against 2048 centroids on one thread was the whole
        // remaining cost of a 20k-row build.
        let mut assignments = vec![0u32; total];
        let mut residuals = if self.colbertsar_mode {
            Vec::new()
        } else {
            vec![0f32; total * dim]
        };
        {
            let index = &*self;
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let chunk = if threads <= 1 || total < 4096 {
                total.max(1)
            } else {
                total.div_ceil(threads)
            };
            std::thread::scope(|scope| {
                let mut rest_a: &mut [u32] = &mut assignments;
                let mut rest_r: &mut [f32] = &mut residuals;
                let mut handles = Vec::new();
                let mut start = 0usize;
                while start < total {
                    let end = (start + chunk).min(total);
                    let (mine_a, tail_a) = rest_a.split_at_mut(end - start);
                    rest_a = tail_a;
                    let mine_r = if index.colbertsar_mode {
                        &mut [][..]
                    } else {
                        let (mine_r, tail_r) = rest_r.split_at_mut((end - start) * dim);
                        rest_r = tail_r;
                        mine_r
                    };
                    handles.push(scope.spawn(move || {
                        for (offset, slot) in mine_a.iter_mut().enumerate() {
                            let i = start + offset;
                            let emb = &embedding_data[i * dim..(i + 1) * dim];
                            let cid = index.nearest_centroid(emb);
                            *slot = cid;
                            if let Some(row) = mine_r.get_mut(offset * dim..(offset + 1) * dim) {
                                let centroid = &index.centroids_data()
                                    [cid as usize * dim..(cid as usize + 1) * dim];
                                for d in 0..dim {
                                    row[d] = emb[d] - centroid[d];
                                }
                            }
                        }
                    }));
                    start = end;
                }
                for h in handles {
                    h.join().unwrap();
                }
            });
        }
        // One batch quantize rather than one call per embedding: the quantizer
        // walks the residuals anyway, and a call per row allocated a buffer for
        // each.
        if !self.colbertsar_mode && total > 0 {
            let packed = self
                .quantizer
                .as_ref()
                .expect("PLAID mode has a quantizer")
                .quantize(&residuals, total)?;
            debug_assert_eq!(packed.len(), total * packed_dim);
            self.packed_mut().extend_from_slice(&packed);
        }

        self.centroid_ids.to_mut().extend_from_slice(&assignments);
        // A document's tokens may land in one centroid list non-contiguously;
        // a per-centroid marker keeps the doc id in each list once, rather
        // than relying on the previous token having picked a different list.
        let mut seen = vec![u32::MAX; self.n_centroids as usize];
        let mut offset = 0usize;
        for (doc_idx, &len) in doc_lens.iter().enumerate() {
            let doc_id = old_docs + doc_idx as u32;
            for &cid in &assignments[offset..offset + len as usize] {
                let slot = &mut seen[cid as usize];
                if *slot != doc_id {
                    *slot = doc_id;
                    self.ivf_lists[cid as usize].push(doc_id);
                }
            }
            offset += len as usize;
        }
        let mut current = old_embeddings;
        for &len in doc_lens {
            self.doc_lens.to_mut().push(len);
            self.doc_offsets.to_mut().push(current);
            current += len;
        }
        self.n_total_embeddings = current;
        self.n_docs += doc_lens.len() as u32;
        Ok(())
    }

    /// C++: `PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids`.
    pub fn add_multiple_docs_embeddings_with_centroids(
        &mut self,
        doc_lens: &[u32],
        centroid_ids: &[u32],
        packed_residuals: Option<&[u8]>,
        packed_dim: u32,
    ) -> Result<()> {
        if doc_lens.is_empty() {
            return Ok(());
        }
        self.ensure_mutable_ivf();
        let total: usize = doc_lens.iter().map(|&l| l as usize).sum();
        if centroid_ids.len() < total {
            return Err(Error::Invalid(
                "PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids: centroid ids too short".into(),
            ));
        }
        let old_docs = self.n_docs;
        let old_embeddings = self.n_total_embeddings;

        self.centroid_ids
            .to_mut()
            .extend_from_slice(&centroid_ids[..total]);
        if !self.colbertsar_mode {
            let expected = self.packed_dim();
            if packed_dim != expected {
                return Err(Error::Invalid(format!(
                    "PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids: packed_dim mismatch. Expected {expected}, got {packed_dim}"
                )));
            }
            let packed = packed_residuals.ok_or_else(|| {
                Error::Invalid(
                    "PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids: missing packed residuals"
                        .into(),
                )
            })?;
            let need = total * packed_dim as usize;
            if packed.len() < need {
                return Err(Error::Invalid(
                    "PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids: residual buffer too short"
                        .into(),
                ));
            }
            self.packed_mut().extend_from_slice(&packed[..need]);
        }

        let mut seen = vec![u32::MAX; self.n_centroids as usize];
        let mut offset = 0usize;
        for (doc_idx, &len) in doc_lens.iter().enumerate() {
            let doc_id = old_docs + doc_idx as u32;
            for &cid in &centroid_ids[offset..offset + len as usize] {
                if cid >= self.n_centroids {
                    return Err(Error::Invalid(format!(
                        "PlaidIndex::AddMultipleDocsEmbeddingsWithCentroids: invalid centroid_id {cid} (n_centroids={})",
                        self.n_centroids
                    )));
                }
                let slot = &mut seen[cid as usize];
                if *slot != doc_id {
                    *slot = doc_id;
                    self.ivf_lists[cid as usize].push(doc_id);
                }
            }
            offset += len as usize;
        }
        let mut current = old_embeddings;
        for &len in doc_lens {
            self.doc_lens.to_mut().push(len);
            self.doc_offsets.to_mut().push(current);
            current += len;
        }
        self.n_total_embeddings = current;
        self.n_docs += doc_lens.len() as u32;
        Ok(())
    }

    /// C++: `PlaidIndex::ComputeQueryCentroidScores`.
    fn compute_query_centroid_scores(&self, query: &[f32], n_query_tokens: usize) -> Vec<f32> {
        let dim = self.embedding_dimension as usize;
        let k = self.n_centroids as usize;
        let centroids = self.centroids_data();
        let norms = self.centroid_norms_neg_half();
        let mut scores = vec![0f32; n_query_tokens * k];
        // One SIMD dot product per (token, centroid) instead of a scalar loop
        // over the dimensions: every query pays this over the whole table.
        for q in 0..n_query_tokens {
            let token = &query[q * dim..(q + 1) * dim];
            let row = &mut scores[q * k..(q + 1) * k];
            if self.colbertsar_mode {
                for (slot, cent) in row.iter_mut().zip(centroids.chunks_exact(dim)) {
                    *slot = crate::simd::ip(token, cent);
                }
            } else {
                for ((slot, cent), &norm) in
                    row.iter_mut().zip(centroids.chunks_exact(dim)).zip(norms)
                {
                    *slot = crate::simd::ip(token, cent) + norm;
                }
            }
        }
        scores
    }

    /// C++: `PlaidIndex::ApproximateScore` and `ApproximateScoreSparse`.
    ///
    /// `scores` is centroid-major - one query token's score for every centroid
    /// of the probe sits in a `stride`-long row, padding `f32::MIN` - so a
    /// document token's whole score vector is contiguous and the maxima are
    /// lane-wise vector maxima. `map` translates a centroid id to its row when
    /// the table holds only the probed centroids.
    ///
    /// The sum of the per-query-token maxima is what the token-major walk
    /// computed; a query token whose centroid was never scored stays at
    /// `f32::MIN` and is left out, exactly as before.
    fn approximate_score(
        doc_centroid_ids: &[u32],
        scores: &[f32],
        n_query_tokens: usize,
        stride: usize,
        map: Option<&[u32]>,
    ) -> f32 {
        // Up to `MAX_LANES * 8` query tokens stay in registers; a wider query
        // falls back to the scalar walk over the same rows.
        const MAX_LANES: usize = 8;
        let lanes = stride / 8;
        if lanes > MAX_LANES {
            let mut total = 0f32;
            for q in 0..n_query_tokens {
                let mut best = f32::MIN;
                for &cid in doc_centroid_ids {
                    let at = match map {
                        Some(map) => match map.get(cid as usize) {
                            Some(&i) if i != u32::MAX => i as usize,
                            _ => continue,
                        },
                        None => cid as usize,
                    };
                    best = best.max(scores[at * stride + q]);
                }
                if best > f32::MIN {
                    total += best;
                }
            }
            return total;
        }
        let mut acc = [f32x8::splat(f32::MIN); MAX_LANES];
        for &cid in doc_centroid_ids {
            let at = match map {
                Some(map) => match map.get(cid as usize) {
                    Some(&i) if i != u32::MAX => i as usize,
                    _ => continue,
                },
                None => cid as usize,
            };
            let row = &scores[at * stride..(at + 1) * stride];
            for (lane, chunk) in acc.iter_mut().zip(row.as_chunks::<8>().0) {
                *lane = lane.simd_max(f32x8::from_slice(chunk));
            }
        }
        let mut total = 0f32;
        for (lane, acc) in acc.iter().enumerate().take(lanes) {
            for (i, &value) in acc.to_array().iter().enumerate() {
                if lane * 8 + i < n_query_tokens && value > f32::MIN {
                    total += value;
                }
            }
        }
        total
    }

    /// One f32 row per candidate token: `centroid[centroid_ids[t]] +
    /// bucket_weight[code[t]]`.
    ///
    /// Every exact score is `max over the document's tokens of q·(centroid +
    /// residual)`, so the row is what the score is taken from. Reconstructing it
    /// once and taking one dot product per (query token, doc token) pair costs
    /// `dim/8` vector operations; the LUT path this replaces scanned a 256-entry
    /// table once per pair and built `n_query_tokens` of those tables per query,
    /// re-reading the same code byte for every query token. This is MARS §4.2's
    /// "unpack each compressed document token only once for all query tokens".
    ///
    /// The rounding differs in the last bits - the LUT summed the buckets of a
    /// byte before multiplying - but the score is the same sum in another order,
    /// the same trade [`crate::simd`] makes for the reference's intrinsics.
    ///
    /// No `1/‖recon‖` factor: this port's scores are the un-normalized MaxSim,
    /// the same scale `batched_ivf_probe` builds its centroid cut on (`q·c -
    /// ½‖c‖²`). Dividing by the reconstruction's norm ranked a short-norm token
    /// above the exact winner. The quantization error such a division was meant
    /// to absorb is removed by re-scoring from the column instead
    /// (`ExactScorer` in the executor).
    fn reconstruct_rows(
        &self,
        doc_ids: &[u32],
        doc_starts: &[usize],
        total_tokens: usize,
    ) -> Vec<f32> {
        let dim = self.embedding_dimension as usize;
        let packed_dim = self.packed_dim() as usize;
        let centroids = self.centroids_data();
        let packed = self.packed();
        let quantizer = self.quantizer.as_ref().expect("PLAID mode has a quantizer");
        let mut rows = vec![0f32; total_tokens * dim];
        for (i, &did) in doc_ids.iter().enumerate() {
            let doc_start = self.doc_offsets[did as usize] as usize;
            for d in 0..self.doc_lens[did as usize] as usize {
                let emb = doc_start + d;
                let cid = self.centroid_ids[emb] as usize;
                let at = doc_starts[i] + d;
                quantizer.unpack_row_add_centroid(
                    &packed[emb * packed_dim..(emb + 1) * packed_dim],
                    &centroids[cid * dim..(cid + 1) * dim],
                    &mut rows[at * dim..(at + 1) * dim],
                );
            }
        }
        rows
    }

    /// MaxSim of every candidate against `rows`, one documents after another.
    fn maxsim_rows(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        doc_ids: &[u32],
        doc_starts: &[usize],
        rows: &[f32],
        dim: usize,
    ) -> Vec<f32> {
        doc_ids
            .iter()
            .enumerate()
            .map(|(i, &did)| {
                let doc_len = self.doc_lens[did as usize] as usize;
                let start = doc_starts[i];
                let mut total = 0f32;
                for token in query.chunks_exact(dim).take(n_query_tokens) {
                    let mut max_score = f32::MIN;
                    for d in 0..doc_len {
                        let row = &rows[(start + d) * dim..(start + d + 1) * dim];
                        max_score = max_score.max(crate::simd::ip(token, row));
                    }
                    if max_score > f32::MIN {
                        total += max_score;
                    }
                }
                total
            })
            .collect()
    }

    /// C++: `PlaidIndex::ExactScore`.
    pub fn exact_score(&self, query: &[f32], n_query_tokens: usize, doc_id: u32) -> f32 {
        let dim = self.embedding_dimension as usize;
        let doc_len = self.doc_lens[doc_id as usize] as usize;
        if doc_len == 0 {
            return 0.0;
        }
        let rows = self.reconstruct_rows(&[doc_id], &[0], doc_len);
        self.maxsim_rows(query, n_query_tokens, &[doc_id], &[0], &rows, dim)[0]
    }

    /// C++: `PlaidIndex::ExactScoreBatch`.
    pub fn exact_score_batch(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        candidates: &[u32],
    ) -> Vec<f32> {
        self.exact_score_batch_bounded(query, n_query_tokens, candidates, &|_| Ok(()))
            .expect("unmetered PLAID scoring does not reject allocations")
    }

    fn exact_score_batch_bounded(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        candidates: &[u32],
        reserve: &impl Fn(usize) -> Result<()>,
    ) -> Result<Vec<f32>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let dim = self.embedding_dimension as usize;
        reserve_elements::<f32>(reserve, candidates.len())?;
        let max_doc = candidates
            .iter()
            .map(|&did| self.doc_lens[did as usize] as usize)
            .max()
            .unwrap_or(0);
        if max_doc == 0 {
            return Ok(vec![0.0; candidates.len()]);
        }
        // Reconstruct **one document at a time** into a reused buffer sized by
        // the longest candidate, not all candidates at once. A 1000-token
        // candidate at dim 2560 is a 10 MiB row buffer; the old batch buffer
        // multiplied that by the whole rerank pool.
        reserve_elements::<f32>(reserve, max_doc.saturating_mul(dim))?;
        let packed_dim = self.packed_dim() as usize;
        let centroids = self.centroids_data();
        let packed = self.packed();
        let quantizer = self.quantizer.as_ref().expect("PLAID mode has a quantizer");
        let mut buf = vec![0f32; max_doc * dim];
        let mut out = Vec::with_capacity(candidates.len());
        for &did in candidates {
            let doc_len = self.doc_lens[did as usize] as usize;
            if doc_len == 0 {
                out.push(0.0);
                continue;
            }
            let doc_start = self.doc_offsets[did as usize] as usize;
            let rows = &mut buf[..doc_len * dim];
            for d in 0..doc_len {
                let emb = doc_start + d;
                let cid = self.centroid_ids[emb] as usize;
                quantizer.unpack_row_add_centroid(
                    &packed[emb * packed_dim..(emb + 1) * packed_dim],
                    &centroids[cid * dim..(cid + 1) * dim],
                    &mut rows[d * dim..(d + 1) * dim],
                );
            }
            let mut total = 0f32;
            for token in query.chunks_exact(dim).take(n_query_tokens) {
                let mut best = f32::MIN;
                for d in 0..doc_len {
                    best = best.max(crate::simd::ip(token, &rows[d * dim..(d + 1) * dim]));
                }
                if best > f32::MIN {
                    total += best;
                }
            }
            out.push(total);
        }
        Ok(out)
    }

    /// C++: `PlaidIndex::BatchedIVFProbe`.
    #[allow(clippy::too_many_arguments)]
    fn batched_ivf_probe(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        n_ivf_probe: usize,
        centroid_score_threshold: f32,
        batch_size: u32,
        reserve: &impl Fn(usize) -> Result<()>,
    ) -> Result<CentroidProbe> {
        let dim = self.embedding_dimension as usize;
        let k = self.n_centroids as usize;
        let nq_pad = n_query_tokens.next_multiple_of(8);
        let batch_size = if batch_size == 0 {
            Self::DEFAULT_CENTROID_BATCH_SIZE
        } else {
            batch_size
        } as usize;
        let centroids = self.centroids_data();
        let norms = self.centroid_norms_neg_half();
        // When the whole query x anchor matrix fits in this budget, keep it: the
        // reference's stage-2 slices `S` - the full matrix - by the anchors a
        // candidate carries, and holding it here costs one write per product the
        // router already takes. Above the budget the sparse table bounds the
        // memory, and `search_batched` scores the shortlist's own anchors.
        const DENSE_FLOATS: usize = 2 << 20; // 8 MB
        let dense = k.saturating_mul(nq_pad) <= DENSE_FLOATS;
        let mut scores_rm = if dense {
            reserve_elements::<f32>(reserve, n_query_tokens.saturating_mul(k))?;
            vec![0f32; n_query_tokens * k]
        } else {
            Vec::new()
        };
        // Per-token top-k: (score, centroid id), sorted descending.
        reserve_elements::<Vec<(f32, u32)>>(reserve, n_query_tokens)?;
        reserve_elements::<(f32, u32)>(reserve, n_query_tokens.saturating_mul(n_ivf_probe.min(k)))?;
        reserve_elements::<(f32, u32, bool)>(reserve, k)?;
        let mut heaps: Vec<Vec<(f32, u32)>> = vec![Vec::new(); n_query_tokens];
        let mut centroid_max_score = vec![f32::MIN; k];
        for start in (0..k).step_by(batch_size) {
            let end = (start + batch_size).min(k);
            for q in 0..n_query_tokens {
                let token = &query[q * dim..(q + 1) * dim];
                for c in start..end {
                    let cent = &centroids[c * dim..(c + 1) * dim];
                    let mut score = crate::simd::ip(token, cent);
                    if !self.colbertsar_mode {
                        score += norms[c];
                    }
                    if dense {
                        scores_rm[q * k + c] = score;
                    }
                    centroid_max_score[c] = centroid_max_score[c].max(score);
                    if n_ivf_probe == 0 {
                        continue;
                    }
                    push_top(&mut heaps[q], n_ivf_probe, score, c as u32);
                }
            }
        }
        let mut selected = vec![false; k];
        let mut probed = Vec::new();
        for heap in &heaps {
            for &(_, cid) in heap {
                if !selected[cid as usize] {
                    selected[cid as usize] = true;
                    probed.push(cid);
                }
            }
        }
        if centroid_score_threshold != 0.0 {
            reserve_elements::<(bool, u32)>(reserve, k)?;
            // Same rule as the standard path: an all-discarding cut is the
            // threshold being below the data's scale, so the nearest centroid
            // of each token stays.
            let nearest: Vec<u32> = {
                let mut seen = vec![false; k];
                let mut out = Vec::new();
                for heap in &heaps {
                    if let Some(&(_, cid)) = heap.first() {
                        if !seen[cid as usize] {
                            seen[cid as usize] = true;
                            out.push(cid);
                        }
                    }
                }
                out
            };
            probed.retain(|&cid| centroid_max_score[cid as usize] >= centroid_score_threshold);
            if probed.is_empty() {
                probed = nearest;
            }
        }
        if dense {
            reserve_elements::<f32>(reserve, k.saturating_mul(nq_pad))?;
            return Ok((
                probed,
                transpose_centroid_major(&scores_rm, k, n_query_tokens, nq_pad),
                None,
            ));
        }
        // Sparse scores, layout [n_sparse, nq_pad] so a row is a whole number of
        // lanes and the padding - `f32::MIN`, never a maximum - lets the
        // candidate approximation take lane-wise maxima.
        reserve_elements::<f32>(reserve, probed.len().saturating_mul(nq_pad))?;
        reserve_elements::<u32>(reserve, k)?;
        let mut sparse = vec![f32::MIN; probed.len() * nq_pad];
        let mut id_map = vec![u32::MAX; k];
        for (i, &cid) in probed.iter().enumerate() {
            id_map[cid as usize] = i as u32;
            let cent = &centroids[cid as usize * dim..(cid as usize + 1) * dim];
            for q in 0..n_query_tokens {
                let token = &query[q * dim..(q + 1) * dim];
                let mut score = crate::simd::ip(token, cent);
                if !self.colbertsar_mode {
                    score += norms[cid as usize];
                }
                sparse[i * nq_pad + q] = score;
            }
        }
        Ok((probed, sparse, Some(id_map)))
    }

    /// C++: `PlaidIndex::SearchWithBitmask`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_bitmask(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        top_n: usize,
        bitmask: &Bitmask,
        n_ivf_probe: usize,
        centroid_score_threshold: f32,
        n_doc_to_score: usize,
        n_full_scores: usize,
    ) -> PlaidQueryResult {
        self.search_with_bitmask_bounded(
            query,
            n_query_tokens,
            top_n,
            bitmask,
            n_ivf_probe,
            centroid_score_threshold,
            n_doc_to_score,
            n_full_scores,
            |_| Ok(()),
        )
        .expect("unmetered PLAID search does not reject allocations")
    }

    /// Unmetered [`Self::search_gather_bounded`].
    pub fn search_gather(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        bitmask: &Bitmask,
        config: PlaidGatherConfig,
    ) -> PlaidQueryResult {
        self.search_gather_bounded(query, n_query_tokens, bitmask, config, |_| Ok(()))
            .expect("unmetered PLAID Gather search does not reject allocations")
    }

    /// Gather-based PLAID search: routes each query token to its top `n_ivf_probe`
    /// centroids (by inner product), accumulates coarse document scores directly
    /// from those centroids' IVF posting lists (honouring `bitmask`), and either
    /// returns the top `config.top_n` coarse candidates for an external exact
    /// reranker (`residual_rerank = false`) or runs PLAID's residual rerank on them.
    pub fn search_gather_bounded(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        bitmask: &Bitmask,
        config: PlaidGatherConfig,
        reserve: impl Fn(usize) -> Result<()>,
    ) -> Result<PlaidQueryResult> {
        if self.n_docs == 0 || self.n_centroids == 0 || n_query_tokens == 0 {
            return Ok(PlaidQueryResult::default());
        }
        let dim = self.embedding_dimension as usize;
        if query.len() < n_query_tokens.saturating_mul(dim) {
            return Ok(PlaidQueryResult::default());
        }

        // Per-token top-k centroids by inner product, computed in centroid blocks
        // so a large K never materialises an `n_query_tokens * K` score matrix.
        let k = self.n_centroids as usize;
        let take = config.n_ivf_probe.max(1).min(k);
        let block = k.clamp(1, 4096);
        reserve_elements::<f32>(&reserve, block)?;
        reserve_elements::<Vec<(u32, f32)>>(&reserve, n_query_tokens)?;
        reserve_elements::<(u32, f32)>(&reserve, n_query_tokens.saturating_mul(take))?;
        let mut row_buf = vec![0f32; block];
        let centroids = self.centroids_data();
        let mut probed_per_token: Vec<Vec<(u32, f32)>> = Vec::with_capacity(n_query_tokens);
        for q in 0..n_query_tokens {
            let qt = &query[q * dim..(q + 1) * dim];
            let mut top: Vec<(f32, u32)> = Vec::with_capacity(take);
            for start in (0..k).step_by(block) {
                let end = (start + block).min(k);
                for (cid, slot) in (start..end).zip(row_buf.iter_mut()) {
                    *slot = crate::simd::ip(qt, &centroids[cid * dim..(cid + 1) * dim]);
                }
                for (off, &score) in row_buf[..end - start].iter().enumerate() {
                    push_top(&mut top, take, score, (start + off) as u32);
                }
            }
            probed_per_token.push(top.into_iter().map(|(s, id)| (id, s)).collect());
        }

        // Gather coarse scoring (inverted-list accumulation): per query token keep the
        // best similarity among only that token's probed centroids, then sum per doc.
        let n_docs = self.n_docs as usize;
        for _ in 0..4 {
            reserve_elements::<u32>(&reserve, n_docs)?;
        }
        let mut best_stamp = vec![0u32; n_docs];
        let mut best_val = vec![0f32; n_docs];
        let mut in_q_stamp = vec![0u32; n_docs];
        let mut doc_score = vec![0f32; n_docs];
        reserve_elements::<u32>(&reserve, n_docs)?;
        let mut token_docs: Vec<u32> = Vec::new();
        reserve_elements::<u32>(&reserve, n_docs)?;
        let mut query_docs: Vec<u32> = Vec::new();
        let mut t_counter = 0u32;
        let q_tag = 1u32;
        for row in &probed_per_token {
            t_counter = t_counter.wrapping_add(1);
            if t_counter == 0 {
                best_stamp.fill(0);
                t_counter = 1;
            }
            let token_tag = t_counter;
            token_docs.clear();
            for &(cid, sim) in row {
                for &doc_id in self.ivf_list(cid) {
                    if !bitmask.is_true(doc_id) {
                        continue;
                    }
                    let d = doc_id as usize;
                    if best_stamp[d] != token_tag {
                        best_stamp[d] = token_tag;
                        best_val[d] = sim;
                        token_docs.push(doc_id);
                    } else if sim > best_val[d] {
                        best_val[d] = sim;
                    }
                }
            }
            for &doc_id in &token_docs {
                let d = doc_id as usize;
                if in_q_stamp[d] != q_tag {
                    in_q_stamp[d] = q_tag;
                    doc_score[d] = 0.0;
                    query_docs.push(doc_id);
                }
                doc_score[d] += best_val[d];
            }
        }

        reserve_elements::<(f32, u32)>(&reserve, query_docs.len())?;
        let mut doc_scores: Vec<(f32, u32)> = query_docs
            .iter()
            .map(|&d| (doc_score[d as usize], d))
            .collect();
        sort_desc(&mut doc_scores);
        if config.alpha > 0.0 && !doc_scores.is_empty() {
            let alpha_k = if config.alpha_k == 0 {
                config.top_n.max(1)
            } else {
                config.alpha_k
            };
            let kth = alpha_k.min(doc_scores.len()) - 1;
            let reference = doc_scores[kth].0;
            let threshold = reference - reference.abs() * config.alpha;
            doc_scores.retain(|x| x.0 >= threshold);
        }

        if !config.residual_rerank || self.colbertsar_mode {
            Ok(self.finish(doc_scores, config.top_n))
        } else {
            let pool = doc_scores.len();
            self.rerank(
                query,
                n_query_tokens,
                config.top_n,
                pool,
                config.n_full_scores,
                doc_scores,
                &reserve,
            )
        }
    }

    /// Runs the normal search with an admission callback before allocating
    /// the query's centroid tables, candidates, and result buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_bitmask_bounded(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        top_n: usize,
        bitmask: &Bitmask,
        n_ivf_probe: usize,
        centroid_score_threshold: f32,
        n_doc_to_score: usize,
        n_full_scores: usize,
        reserve: impl Fn(usize) -> Result<()>,
    ) -> Result<PlaidQueryResult> {
        if self.n_docs == 0 || self.n_centroids == 0 {
            return Ok(PlaidQueryResult::default());
        }
        let dim = self.embedding_dimension as usize;
        if query.len() < n_query_tokens.saturating_mul(dim) {
            return Ok(PlaidQueryResult::default());
        }
        if self.n_centroids > self.centroid_batch_size {
            return self.search_batched(
                query,
                n_query_tokens,
                top_n,
                bitmask,
                n_ivf_probe,
                centroid_score_threshold,
                n_doc_to_score,
                n_full_scores,
                &reserve,
            );
        }

        let k = self.n_centroids as usize;
        reserve_elements::<f32>(&reserve, n_query_tokens.saturating_mul(k))?;
        let scores = self.compute_query_centroid_scores(query, n_query_tokens);
        // Per-token top `n_ivf_probe`, then the union.
        reserve_elements::<(bool, u32, u32)>(&reserve, k)?;
        let mut selected = vec![false; k];
        let mut probed = Vec::new();
        // The nearest centroid of each query token, kept aside: see the comment
        // on the threshold below.
        let mut nearest = Vec::new();
        // Only the top `n_ivf_probe` matter, and `k` is the whole centroid
        // table: ranking `k` entries to read 8 of them allocated `k` tuples per
        // query token and wrote the whole row out. The bound is `n_ivf_probe`
        // wide, so the scan keeps that many and drops the rest on one compare.
        let take = n_ivf_probe.min(k);
        reserve_elements::<(f32, u32)>(&reserve, take)?;
        let mut top: Vec<(f32, u32)> = Vec::with_capacity(take);
        for q in 0..n_query_tokens {
            top.clear();
            let row = &scores[q * k..(q + 1) * k];
            for (c, &score) in row.iter().enumerate() {
                push_top(&mut top, take, score, c as u32);
            }
            if let Some(&(_, cid)) = top.first() {
                if !nearest.contains(&cid) {
                    nearest.push(cid);
                }
            }
            for &(_, cid) in &top {
                if !selected[cid as usize] {
                    selected[cid as usize] = true;
                    probed.push(cid);
                }
            }
        }
        if centroid_score_threshold != 0.0 {
            probed.retain(|&cid| {
                (0..n_query_tokens)
                    .map(|q| scores[q * k + cid as usize])
                    .fold(f32::MIN, f32::max)
                    >= centroid_score_threshold
            });
            // A cut that discards **every** probed centroid is the threshold
            // being below the data's scale, not "nothing is relevant": the
            // score is `q·c - ½‖c‖²`, which for an un-normalized row sits far
            // under the reference's `-0.1` even at the nearest centroid. The
            // reference would answer with nothing here; answering from the
            // nearest centroid at least keeps a complete index from looking
            // empty, and it never widens the candidate set beyond one list per
            // query token.
            if probed.is_empty() {
                probed = nearest;
            }
        }

        let candidates = self.collect_candidates(&probed, bitmask, &reserve)?;
        if candidates.is_empty() {
            return Ok(PlaidQueryResult::default());
        }
        // The scores are what makes the approximation cheap to read; the copy
        // that lays them out centroid-major is paid for by the candidates below,
        // so it waits until their count is known.
        let nq_pad = n_query_tokens.next_multiple_of(8);
        reserve_elements::<f32>(&reserve, k.saturating_mul(nq_pad))?;
        let scores_cm = transpose_centroid_major(&scores, k, n_query_tokens, nq_pad);
        reserve_elements::<(f32, u32)>(&reserve, candidates.len())?;
        let doc_scores: Vec<(f32, u32)> = candidates
            .iter()
            .map(|&doc_id| {
                let start = self.doc_offsets[doc_id as usize] as usize;
                let len = self.doc_lens[doc_id as usize] as usize;
                let ids = &self.centroid_ids[start..start + len];
                (
                    Self::approximate_score(ids, &scores_cm, n_query_tokens, nq_pad, None),
                    doc_id,
                )
            })
            .collect();

        self.rerank(
            query,
            n_query_tokens,
            top_n,
            n_doc_to_score,
            n_full_scores,
            doc_scores,
            &reserve,
        )
    }

    fn collect_candidates(
        &self,
        probed: &[u32],
        bitmask: &Bitmask,
        reserve: &impl Fn(usize) -> Result<()>,
    ) -> Result<Vec<u32>> {
        reserve_elements::<bool>(reserve, self.n_docs as usize)?;
        let mut marker = vec![false; self.n_docs as usize];
        let mut candidates = Vec::new();
        for &cid in probed {
            for &doc_id in self.ivf_list(cid) {
                if bitmask.is_true(doc_id) && !marker[doc_id as usize] {
                    reserve_elements::<u32>(reserve, 1)?;
                    marker[doc_id as usize] = true;
                    candidates.push(doc_id);
                }
            }
        }
        Ok(candidates)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_batched(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        top_n: usize,
        bitmask: &Bitmask,
        n_ivf_probe: usize,
        centroid_score_threshold: f32,
        n_doc_to_score: usize,
        n_full_scores: usize,
        reserve: &impl Fn(usize) -> Result<()>,
    ) -> Result<PlaidQueryResult> {
        let (probed, mut sparse, id_map) = self.batched_ivf_probe(
            query,
            n_query_tokens,
            n_ivf_probe,
            centroid_score_threshold,
            self.centroid_batch_size,
            reserve,
        )?;
        if probed.is_empty() {
            return Ok(PlaidQueryResult::default());
        }
        let candidates = self.collect_candidates(&probed, bitmask, reserve)?;
        if candidates.is_empty() {
            return Ok(PlaidQueryResult::default());
        }
        // Stage-2 scores every anchor the shortlist carries, not only the ones
        // the probe visited. A document enters through one probed list but keeps
        // tokens in many others; the reference's `S` is the full query x anchor
        // matrix and `nprobe` only decides which documents become candidates, so
        // a term whose best anchor sits outside the probe still contributes.
        // Without the terms it does not hold, the sum loses score mass by an
        // amount that grows with `K` - exactly the regime this path exists for.
        //
        // When the whole matrix was affordable, `batched_ivf_probe` returned it
        // and no anchor is missing. Otherwise the sparse table holds the probed
        // anchors and the shortlist's own anchors are scored here, bounded by how
        // many distinct anchors those documents carry rather than by `K`.
        let nq_pad = n_query_tokens.next_multiple_of(8);
        let mut id_map = id_map;
        if let Some(map) = id_map.as_mut() {
            let k = self.n_centroids as usize;
            let dim = self.embedding_dimension as usize;
            let mut missing = Vec::new();
            reserve_elements::<bool>(reserve, k)?;
            let mut seen = vec![false; k];
            for &doc_id in &candidates {
                let start = self.doc_offsets[doc_id as usize] as usize;
                let len = self.doc_lens[doc_id as usize] as usize;
                for &cid in &self.centroid_ids[start..start + len] {
                    let cid = cid as usize;
                    if map[cid] == u32::MAX && !seen[cid] {
                        reserve_elements::<u32>(reserve, 1)?;
                        seen[cid] = true;
                        missing.push(cid as u32);
                    }
                }
            }
            if !missing.is_empty() {
                let centroids = self.centroids_data();
                let norms = self.centroid_norms_neg_half();
                let base = sparse.len() / nq_pad;
                reserve_elements::<f32>(reserve, missing.len().saturating_mul(nq_pad))?;
                sparse.resize((base + missing.len()) * nq_pad, f32::MIN);
                for (i, &cid) in missing.iter().enumerate() {
                    let row = base + i;
                    map[cid as usize] = row as u32;
                    let cent = &centroids[cid as usize * dim..(cid as usize + 1) * dim];
                    for (q, token) in query.chunks_exact(dim).take(n_query_tokens).enumerate() {
                        let mut score = crate::simd::ip(token, cent);
                        if !self.colbertsar_mode {
                            score += norms[cid as usize];
                        }
                        sparse[row * nq_pad + q] = score;
                    }
                }
            }
        }
        reserve_elements::<(f32, u32)>(reserve, candidates.len())?;
        let doc_scores: Vec<(f32, u32)> = candidates
            .iter()
            .map(|&doc_id| {
                let start = self.doc_offsets[doc_id as usize] as usize;
                let len = self.doc_lens[doc_id as usize] as usize;
                let ids = &self.centroid_ids[start..start + len];
                (
                    Self::approximate_score(
                        ids,
                        &sparse,
                        n_query_tokens,
                        nq_pad,
                        id_map.as_deref(),
                    ),
                    doc_id,
                )
            })
            .collect();
        self.rerank(
            query,
            n_query_tokens,
            top_n,
            n_doc_to_score,
            n_full_scores,
            doc_scores,
            reserve,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rerank(
        &self,
        query: &[f32],
        n_query_tokens: usize,
        top_n: usize,
        n_doc_to_score: usize,
        n_full_scores: usize,
        mut doc_scores: Vec<(f32, u32)>,
        reserve: &impl Fn(usize) -> Result<()>,
    ) -> Result<PlaidQueryResult> {
        reserve_elements::<(f32, u32)>(reserve, top_n.min(doc_scores.len()))?;
        if self.colbertsar_mode {
            select_best(&mut doc_scores, top_n);
            return Ok(self.finish(doc_scores, top_n));
        }
        let n_rerank = n_full_scores.min(n_doc_to_score).min(doc_scores.len());
        if n_rerank == 0 {
            return Ok(PlaidQueryResult::default());
        }
        let n_rerank = select_with_ties(&mut doc_scores, n_rerank, n_doc_to_score.max(n_rerank));
        reserve_elements::<u32>(reserve, n_rerank)?;
        reserve_elements::<(f32, u32)>(reserve, n_rerank)?;
        let rerank_ids: Vec<u32> = doc_scores[..n_rerank].iter().map(|x| x.1).collect();
        let exact = self.exact_score_batch_bounded(query, n_query_tokens, &rerank_ids, reserve)?;
        let mut final_scores: Vec<(f32, u32)> = exact.into_iter().zip(rerank_ids).collect();
        sort_desc(&mut final_scores);
        Ok(self.finish(final_scores, top_n))
    }

    fn finish(&self, scores: Vec<(f32, u32)>, top_n: usize) -> PlaidQueryResult {
        let n = top_n.min(scores.len());
        PlaidQueryResult {
            scores: scores[..n].iter().map(|x| x.0).collect(),
            ids: scores[..n]
                .iter()
                .map(|x| x.1 + self.start_segment_offset)
                .collect(),
        }
    }

    /// C++: `PlaidIndex::MergeChunks`.
    pub fn merge_chunks(&mut self, chunks: &[(u32, &PlaidIndex)]) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let packed_dim = self.packed_dim() as usize;
        let total_docs: usize = chunks.iter().map(|(_, c)| c.doc_num() as usize).sum();
        let total_embeddings: usize = chunks
            .iter()
            .map(|(_, c)| c.total_embedding_num() as usize)
            .sum();
        let mut doc_lens = Vec::with_capacity(total_docs);
        let mut doc_offsets = Vec::with_capacity(total_docs);
        let mut centroid_ids = Vec::with_capacity(total_embeddings);
        let mut packed = Vec::with_capacity(if self.colbertsar_mode {
            0
        } else {
            total_embeddings * packed_dim
        });
        let mut embedding_offset = 0u32;
        for (_, chunk) in chunks {
            for (i, &len) in chunk.doc_lens().iter().enumerate() {
                doc_lens.push(len);
                doc_offsets.push(embedding_offset + chunk.doc_offsets()[i]);
            }
            centroid_ids.extend_from_slice(chunk.centroid_ids());
            if !self.colbertsar_mode {
                packed.extend_from_slice(chunk.packed_residuals());
            }
            embedding_offset += chunk.total_embedding_num();
        }
        let mut ivf = vec![Vec::new(); self.n_centroids as usize];
        let mut seen = vec![u32::MAX; self.n_centroids as usize];
        for doc_id in 0..total_docs {
            let start = doc_offsets[doc_id] as usize;
            let len = doc_lens[doc_id] as usize;
            let id = doc_id as u32;
            for &cid in &centroid_ids[start..start + len] {
                let slot = &mut seen[cid as usize];
                if *slot != id {
                    *slot = id;
                    ivf[cid as usize].push(id);
                }
            }
        }
        self.ensure_mutable_ivf();
        self.doc_lens = MappedSlice::owned(doc_lens);
        self.doc_offsets = MappedSlice::owned(doc_offsets);
        self.centroid_ids = MappedSlice::owned(centroid_ids);
        if !self.colbertsar_mode {
            self.set_packed(packed);
        }
        self.ivf_lists = ivf;
        self.n_docs = total_docs as u32;
        self.n_total_embeddings = total_embeddings as u32;
        Ok(())
    }

    /// C++: `PlaidIndex::InitializeMerge`.
    pub fn initialize_merge(&mut self, n_centroids: u32) {
        self.doc_lens.to_mut().clear();
        self.doc_offsets.to_mut().clear();
        self.centroid_ids.to_mut().clear();
        self.clear_packed();
        self.n_centroids = n_centroids;
        self.ivf_lists = vec![Vec::new(); n_centroids as usize];
        self.ivf_data = MappedSlice::default();
        self.ivf_offsets.clear();
        self.ivf_lengths.clear();
        self.ivf_flattened = false;
        self.n_docs = 0;
        self.n_total_embeddings = 0;
    }

    /// C++: `PlaidIndex::MergeOneChunk`.
    pub fn merge_one_chunk(&mut self, chunk: &PlaidIndex, doc_offset: u32) -> Result<()> {
        self.ensure_mutable_ivf();
        let current_embeddings = self.n_total_embeddings;
        let chunk_docs = chunk.doc_num() as usize;
        for i in 0..chunk_docs {
            self.doc_lens.to_mut().push(chunk.doc_lens()[i]);
            self.doc_offsets
                .to_mut()
                .push(current_embeddings + chunk.doc_offsets()[i]);
        }
        self.centroid_ids
            .to_mut()
            .extend_from_slice(chunk.centroid_ids());
        if !self.colbertsar_mode {
            self.packed_mut()
                .extend_from_slice(chunk.packed_residuals());
        }
        let mut seen = vec![u32::MAX; self.n_centroids as usize];
        for i in 0..chunk_docs {
            let global_doc_id = doc_offset + i as u32;
            let doc_len = chunk.doc_lens()[i] as usize;
            let local_offset = chunk.doc_offsets()[i] as usize;
            for j in 0..doc_len {
                let cid = chunk.centroid_ids()[local_offset + j];
                if cid >= self.n_centroids {
                    continue;
                }
                let slot = &mut seen[cid as usize];
                if *slot != global_doc_id {
                    *slot = global_doc_id;
                    self.ivf_lists[cid as usize].push(global_doc_id);
                }
            }
        }
        self.n_docs += chunk.doc_num();
        self.n_total_embeddings += chunk.total_embedding_num();
        Ok(())
    }

    /// C++: `PlaidIndex::FinalizeMerge`.
    pub fn finalize_merge(&self) {}

    /// C++: `PlaidIndex::AcceptMergedData`.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_merged_data(
        &mut self,
        doc_lens: Vec<u32>,
        doc_offsets: Vec<u32>,
        centroid_ids: Vec<u32>,
        packed_residuals: Vec<u8>,
        ivf_lists: Vec<Vec<u32>>,
        total_docs: u32,
        total_embeddings: u32,
    ) -> Result<()> {
        if ivf_lists.len() != self.n_centroids as usize {
            return Err(Error::Invalid(format!(
                "PlaidIndex::AcceptMergedData: IVF lists size {} doesn't match n_centroids {}",
                ivf_lists.len(),
                self.n_centroids
            )));
        }
        if doc_lens.len() != total_docs as usize || doc_offsets.len() != total_docs as usize {
            return Err(Error::Invalid(
                "PlaidIndex::AcceptMergedData: document metadata size mismatch".into(),
            ));
        }
        if centroid_ids.len() != total_embeddings as usize {
            return Err(Error::Invalid(
                "PlaidIndex::AcceptMergedData: centroid_ids size mismatch".into(),
            ));
        }
        if !self.colbertsar_mode {
            let expected = total_embeddings as usize * self.packed_dim() as usize;
            if packed_residuals.len() != expected {
                return Err(Error::Invalid(format!(
                    "PlaidIndex::AcceptMergedData: packed_residuals_size {} doesn't match expected {}",
                    packed_residuals.len(),
                    expected
                )));
            }
            if let Some(global) = &self.global_centroids {
                if let (Some(src), Some(dst)) = (global.quantizer(), self.quantizer.as_mut()) {
                    dst.copy_from(src)?;
                }
                self.centroids_data = MappedSlice::owned(global.centroids_data().to_vec());
                self.centroid_norms_neg_half =
                    MappedSlice::owned(global.centroid_norms_neg_half().to_vec());
                self.global_centroids = None;
            }
            self.set_packed(packed_residuals);
        }
        self.doc_lens = MappedSlice::owned(doc_lens);
        self.doc_offsets = MappedSlice::owned(doc_offsets);
        self.centroid_ids = MappedSlice::owned(centroid_ids);
        self.ivf_lists = ivf_lists;
        self.ivf_data = MappedSlice::default();
        self.ivf_offsets.clear();
        self.ivf_lengths.clear();
        self.ivf_flattened = false;
        self.n_docs = total_docs;
        self.n_total_embeddings = total_embeddings;
        Ok(())
    }

    /// C++: `PlaidIndex::FindOutliers`.
    pub fn find_outliers(&self, embeddings: &[f32], threshold_sq: f32) -> Vec<u64> {
        let dim = self.embedding_dimension as usize;
        let centroids = self.centroids_data();
        let norms = self.centroid_norms_neg_half();
        let mut outliers = Vec::new();
        for i in 0..embeddings.len() / dim {
            let emb = &embeddings[i * dim..(i + 1) * dim];
            let mut max_neg = f32::MIN;
            for c in 0..self.n_centroids as usize {
                let cent = &centroids[c * dim..(c + 1) * dim];
                let dot: f32 = emb.iter().zip(cent).map(|(a, b)| a * b).sum();
                max_neg = max_neg.max(dot + norms[c]);
            }
            let norm_sq: f32 = emb.iter().map(|v| v * v).sum();
            if norm_sq - 2.0 * max_neg > threshold_sq {
                outliers.push(i as u64);
            }
        }
        outliers
    }

    /// C++: `PlaidIndex::ExpandCentroids`.
    pub fn expand_centroids(
        &mut self,
        new_embeddings: &[f32],
        cluster_threshold: f32,
    ) -> Result<u32> {
        let dim = self.embedding_dimension as usize;
        let n_new = new_embeddings.len() / dim;
        if n_new == 0 || self.n_centroids == 0 {
            return Ok(0);
        }
        self.ensure_mutable_ivf();
        let outliers = self.find_outliers(new_embeddings, cluster_threshold * cluster_threshold);
        if outliers.is_empty() {
            return Ok(0);
        }
        const MAX_POINTS_PER_CENTROID: u32 = 256;
        let target = (outliers.len() as f64 / MAX_POINTS_PER_CENTROID as f64)
            .ceil()
            .max(1.0) as u32
            * 4;
        let mut k_update = target.min(outliers.len() as u32).div_ceil(8) * 8;
        k_update = k_update.max(8);
        if k_update as usize > outliers.len() {
            k_update = ((outliers.len() as u32) / 8) * 8;
            if k_update == 0 {
                k_update = 8;
            }
        }
        let mut outlier_data = Vec::with_capacity(outliers.len() * dim);
        for &idx in &outliers {
            let at = idx as usize * dim;
            outlier_data.extend_from_slice(&new_embeddings[at..at + dim]);
        }
        let new_centroids = kmeans_l2(dim, &outlier_data, outliers.len(), k_update as usize, 4)?;
        if let Some(global) = self.global_centroids.take() {
            self.centroids_data = MappedSlice::owned(global.centroids_data().to_vec());
            self.centroid_norms_neg_half =
                MappedSlice::owned(global.centroid_norms_neg_half().to_vec());
            if let (Some(src), Some(dst)) = (global.quantizer(), self.quantizer.as_mut()) {
                dst.copy_from(src)?;
            }
        }
        let old = self.n_centroids;
        self.centroids_data
            .to_mut()
            .extend_from_slice(&new_centroids);
        self.centroid_norms_neg_half
            .to_mut()
            .resize((old + k_update) as usize, 0.0);
        for i in 0..k_update as usize {
            let at = (old as usize + i) * dim;
            let c = &self.centroids_data[at..at + dim];
            self.centroid_norms_neg_half.to_mut()[old as usize + i] =
                -0.5 * c.iter().map(|v| v * v).sum::<f32>();
        }
        self.ivf_lists.resize((old + k_update) as usize, Vec::new());
        self.n_centroids = old + k_update;
        Ok(k_update)
    }

    /// C++: `PlaidIndex::SaveIndexInner`, streamed into `w`.
    ///
    /// The serialized form is the index's own buffers concatenated, so writing
    /// it needs no copy of the whole image: [`Self::to_bytes`] built one, which
    /// put a second full-size allocation beside the index at the moment a chunk
    /// was written - the peak a large dump could not afford.
    pub fn write_to<W: std::io::Write + ?Sized>(&self, w: &mut W) -> std::io::Result<()> {
        /// Little-endian `u32`s, one write per run rather than one per value:
        /// a `centroid_ids` run is `n_total_embeddings` long.
        fn write_u32s<W: std::io::Write + ?Sized>(
            w: &mut W,
            values: &[u32],
        ) -> std::io::Result<()> {
            let mut chunk = Vec::with_capacity(16 * 1024);
            for value in values {
                chunk.extend_from_slice(&value.to_le_bytes());
                if chunk.len() >= 16 * 1024 {
                    w.write_all(&chunk)?;
                    chunk.clear();
                }
            }
            w.write_all(&chunk)
        }
        fn write_f32s<W: std::io::Write + ?Sized>(
            w: &mut W,
            values: &[f32],
        ) -> std::io::Result<()> {
            let mut chunk = Vec::with_capacity(16 * 1024);
            for value in values {
                chunk.extend_from_slice(&value.to_le_bytes());
                if chunk.len() >= 16 * 1024 {
                    w.write_all(&chunk)?;
                    chunk.clear();
                }
            }
            w.write_all(&chunk)
        }

        let format_version: u32 = u32::from(self.colbertsar_mode) + 1;
        w.write_all(&format_version.to_le_bytes())?;
        w.write_all(&self.start_segment_offset.to_le_bytes())?;
        w.write_all(&self.embedding_dimension.to_le_bytes())?;
        w.write_all(&self.nbits.to_le_bytes())?;
        w.write_all(&self.n_centroids.to_le_bytes())?;
        w.write_all(&self.n_docs.to_le_bytes())?;
        w.write_all(&self.n_total_embeddings.to_le_bytes())?;

        write_f32s(w, self.centroids_data())?;
        write_f32s(w, self.centroid_norms_neg_half())?;

        w.write_all(&(self.doc_lens.len() as u32).to_le_bytes())?;
        write_u32s(w, &self.doc_lens)?;
        w.write_all(&(self.doc_offsets.len() as u32).to_le_bytes())?;
        write_u32s(w, &self.doc_offsets)?;
        w.write_all(&(self.centroid_ids.len() as u32).to_le_bytes())?;
        write_u32s(w, &self.centroid_ids)?;
        for i in 0..self.n_centroids {
            let list = self.ivf_list(i);
            w.write_all(&(list.len() as u32).to_le_bytes())?;
            write_u32s(w, list)?;
        }
        if !self.colbertsar_mode {
            let packed = self.packed();
            w.write_all(&(packed.len() as u32).to_le_bytes())?;
            w.write_all(packed)?;
            w.write_all(
                &self
                    .quantizer
                    .as_ref()
                    .expect("PLAID mode has a quantizer")
                    .to_bytes(),
            )?;
        }
        Ok(())
    }

    /// C++: `PlaidIndex::CalcSize` / `SaveIndexInner`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.calc_size());
        // Writing into a `Vec` cannot fail; the image is the same bytes
        // `write_to` streams to a file.
        self.write_to(&mut out).expect("a Vec write cannot fail");
        out
    }

    /// C++: `PlaidIndex::ReadIndexInner` / `LoadFromPtr`.
    pub fn from_bytes(
        start_segment_offset: u32,
        embedding_dimension: u32,
        nbits: u32,
        bytes: &[u8],
    ) -> Result<(Self, usize)> {
        Self::parse(
            start_segment_offset,
            embedding_dimension,
            nbits,
            bytes,
            None,
        )
    }

    /// `from_bytes` over a shared, file-backed backing (an mmap'd chunk): the
    /// packed residual codes stay in it instead of being copied onto the heap,
    /// which is what lets a large index be searched without a matching anonymous
    /// allocation.
    pub fn from_shared(
        backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
        embedding_dimension: u32,
        nbits: u32,
    ) -> Result<Self> {
        let (index, _) = Self::parse(
            0,
            embedding_dimension,
            nbits,
            backing.as_ref().as_ref(),
            Some(&backing),
        )?;
        Ok(index)
    }

    fn parse(
        start_segment_offset: u32,
        embedding_dimension: u32,
        nbits: u32,
        bytes: &[u8],
        mapped: Option<&std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    ) -> Result<(Self, usize)> {
        let mut at = 0usize;
        let read_u32 = |at: &mut usize| -> Result<u32> {
            let v = bytes
                .get(*at..*at + 4)
                .ok_or_else(|| Error::Invalid("PlaidIndex::Load: truncated".into()))?;
            *at += 4;
            Ok(u32::from_le_bytes(v.try_into().unwrap()))
        };
        let format_version = read_u32(&mut at)?;
        let stored_start = read_u32(&mut at)?;
        let stored_dim = read_u32(&mut at)?;
        let stored_nbits = read_u32(&mut at)?;
        if stored_start != start_segment_offset
            || stored_dim != embedding_dimension
            || stored_nbits != nbits
        {
            return Err(Error::Invalid("PlaidIndex::Load: header mismatch".into()));
        }
        let colbertsar = format_version == 2;
        let mut index = Self::new(
            start_segment_offset,
            embedding_dimension,
            nbits,
            0,
            colbertsar,
        )?;
        index.n_centroids = read_u32(&mut at)?;
        index.n_docs = read_u32(&mut at)?;
        index.n_total_embeddings = read_u32(&mut at)?;
        let k = index.n_centroids as usize;
        let dim = embedding_dimension as usize;
        // Every array below is fixed-width and contiguous, so a mapped chunk
        // keeps it where it lies: the loader records the range and `as_slice`
        // casts it. Decoding them into `Vec`s copied the whole index - the
        // centroids alone are `k * dim` floats.
        macro_rules! take_array {
            ($field:ident, $ty:ty, $count:expr) => {{
                let count: usize = $count;
                let start = at;
                at += count * std::mem::size_of::<$ty>();
                if at > bytes.len() {
                    return Err(Error::Invalid("PlaidIndex::Load: truncated".into()));
                }
                match mapped {
                    Some(backing) => {
                        index.$field =
                            MappedSlice::from_mapped(std::sync::Arc::clone(backing), start..at);
                    }
                    None => {
                        index.$field = MappedSlice::owned(
                            bytemuck::try_cast_slice::<u8, $ty>(&bytes[start..at])
                                .map_err(|_| Error::Invalid("PlaidIndex::Load: misaligned".into()))?
                                .to_vec(),
                        );
                    }
                }
            }};
        }
        take_array!(centroids_data, f32, k * dim);
        take_array!(centroid_norms_neg_half, f32, k);
        let doc_lens_len = read_u32(&mut at)? as usize;
        take_array!(doc_lens, u32, doc_lens_len);
        let doc_offsets_len = read_u32(&mut at)? as usize;
        take_array!(doc_offsets, u32, doc_offsets_len);
        let centroid_ids_len = read_u32(&mut at)? as usize;
        take_array!(centroid_ids, u32, centroid_ids_len);
        // The IVF lists are the same fixed-width, contiguous `u32`s as the
        // arrays above, stored as a count then that many ids per centroid. A
        // mapped chunk keeps the ids where they lie and records where each
        // centroid's block starts, which is the flattened form `ivf_list`
        // already answers queries from - so no `Vec<Vec<u32>>` is built at all.
        let ivf_start = {
            let mut starts = Vec::with_capacity(k);
            let mut lens = Vec::with_capacity(k);
            for _ in 0..k {
                let len = read_u32(&mut at)? as usize;
                starts.push(at);
                lens.push(len);
                at += len * 4;
                if at > bytes.len() {
                    return Err(Error::Invalid("PlaidIndex::Load: truncated".into()));
                }
            }
            (starts, lens)
        };
        let (starts, lens) = ivf_start;
        // The whole IVF region as one `u32` range: `count, ids..., count, ids...`
        // per centroid. Keeping the region whole - rather than concatenating the
        // id blocks - is what lets a mapped chunk read the ids in place;
        // `ivf_offsets` then names each block's position *inside that range*.
        let ivf_at = starts.first().copied().unwrap_or(at);
        // The last block ends where the next field begins, which is `at`.
        let ivf_end = lens
            .iter()
            .zip(&starts)
            .map(|(l, s)| s + l * 4)
            .max()
            .unwrap_or(ivf_at);
        let mut block_offsets: Vec<u32> = Vec::with_capacity(k);
        for &start in &starts {
            block_offsets.push(((start - ivf_at) / 4) as u32);
        }
        index.ivf_data = match mapped {
            Some(backing) if ivf_end > ivf_at => {
                MappedSlice::from_mapped(std::sync::Arc::clone(backing), ivf_at..ivf_end)
            }
            _ => {
                let data: &[u32] = bytemuck::try_cast_slice(&bytes[ivf_at..ivf_end])
                    .map_err(|_| Error::Invalid("PlaidIndex::Load: misaligned".into()))?;
                MappedSlice::owned(data.to_vec())
            }
        };
        index.ivf_offsets = block_offsets;
        index.ivf_lengths = lens.iter().map(|&l| l as u32).collect();
        index.ivf_lists = Vec::new();
        index.ivf_flattened = true;
        if format_version == 1 {
            let packed_len = read_u32(&mut at)? as usize;
            let end = at + packed_len;
            if end > bytes.len() {
                return Err(Error::Invalid("PlaidIndex::Load: truncated".into()));
            }
            match mapped {
                // Keep the codes file-backed; the map outlives the borrow.
                Some(backing) => {
                    index.packed_map = Some((std::sync::Arc::clone(backing), at..end));
                }
                None => index.packed_residuals = bytes[at..end].to_vec(),
            }
            at = end;
            let (quantizer, used) =
                PlaidQuantizer::from_bytes_with(nbits, embedding_dimension, &bytes[at..], mapped)?;
            at += used;
            index.quantizer = Some(quantizer);
        }
        Ok((index, at))
    }

    /// Total IVF references, i.e. the sum of the serialized lists' lengths.
    fn ivf_ref_count(&self) -> usize {
        (0..self.n_centroids).map(|i| self.ivf_list(i).len()).sum()
    }

    /// C++: `PlaidIndex::CalcSize` (the serialized length), computed from the
    /// buffer lengths.
    ///
    /// It used to serialize the index and measure the result, so a caller that
    /// asked for the size - every `mem_usage` accounting pass - paid a full copy
    /// of the image.
    pub fn calc_size(&self) -> usize {
        let mut size = 7 * 4;
        size += self.centroids_data().len() * 4;
        size += self.centroid_norms_neg_half().len() * 4;
        size += 4 + self.doc_lens.len() * 4;
        size += 4 + self.doc_offsets.len() * 4;
        size += 4 + self.centroid_ids.len() * 4;
        size += self.ivf_ref_count() * 4 + self.n_centroids as usize * 4;
        if !self.colbertsar_mode {
            size += 4 + self.packed().len();
            if let Some(quantizer) = self.quantizer.as_ref() {
                size += quantizer.byte_len();
            }
        }
        size
    }

    /// C++: `PlaidIndex::MemUsage`. The chunk's serialized size is what a
    /// loaded index holds (its packed codes may be file-backed, so this is an
    /// upper bound rather than an allocator measurement).
    pub fn mem_usage(&self) -> usize {
        self.calc_size()
    }
}

fn sort_desc(scores: &mut [(f32, u32)]) {
    scores.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
}

/// `[n_query_tokens][k]` → centroid-major `[k][nq_pad]`, padding `f32::MIN`.
///
/// The probe's threshold check and the candidate approximation both read one
/// centroid's scores for every query token, which the router's row-major product
/// makes a stride-`k` walk: one cache line per (document token, query token)
/// pair, and 9x the work of the lane-wise maxima the centroid-major table
/// allows. Tiling 32x32 keeps both sides of the copy in cache, and the copy is
/// an eighth of the strided reads it replaces.
fn transpose_centroid_major(
    scores: &[f32],
    k: usize,
    n_query_tokens: usize,
    nq_pad: usize,
) -> Vec<f32> {
    const T: usize = 32;
    let mut out = vec![f32::MIN; k * nq_pad];
    for c0 in (0..k).step_by(T) {
        let c_end = (c0 + T).min(k);
        for q0 in (0..n_query_tokens).step_by(T) {
            let q_end = (q0 + T).min(n_query_tokens);
            for q in q0..q_end {
                let src = &scores[q * k + c0..q * k + c_end];
                for (c, &value) in (c0..c_end).zip(src) {
                    out[c * nq_pad + q] = value;
                }
            }
        }
    }
    out
}

/// `(start, end)` row ranges covering `rows` in `threads` contiguous chunks.
fn row_chunks(rows: usize, threads: usize) -> Vec<(usize, usize)> {
    let threads = threads.max(1);
    let chunk = rows.div_ceil(threads).max(1);
    (0..threads)
        .map(|t| (t * chunk, ((t + 1) * chunk).min(rows)))
        .filter(|(start, end)| start < end)
        .collect()
}

/// Keeps `top` the `take` highest `(score, id)` pairs seen, descending by score.
///
/// The probe of each query token only ever reads `n_ivf_probe` centroids, so the
/// scan keeps that many instead of ranking the whole `k`-wide table. A later id
/// does not displace an equal score, which is the tie order the stable sort over
/// the id-ascending scan produced; `select_nth_unstable_by` was free to return
/// either, so this is also the first deterministic version.
#[inline]
fn push_top(top: &mut Vec<(f32, u32)>, take: usize, score: f32, id: u32) {
    if take == 0 {
        return;
    }
    if top.len() < take {
        let at = top.iter().position(|x| x.0 < score).unwrap_or(top.len());
        top.insert(at, (score, id));
    } else if score > top[take - 1].0 {
        let at = top[..take - 1]
            .iter()
            .position(|x| x.0 < score)
            .unwrap_or(take - 1);
        top.pop();
        top.insert(at, (score, id));
    }
}

/// Keeps the best `keep` entries of `scores`, in the `sort_desc` order.
///
/// The candidate list of a probe is a large fraction of the table (every
/// document that shares a probed centroid), while only `n_full_scores` of them
/// are ever read: sorting all of it to look at a hundred was the query's second
/// cost after the candidate scan itself. `select_nth_unstable_by` partitions in
/// O(n) and the `keep` survivors - a hundred - are the only part that gets
/// sorted.
fn select_best(scores: &mut Vec<(f32, u32)>, keep: usize) {
    if keep < scores.len() {
        // Same comparator as the sort, so the partition keeps exactly the prefix
        // `sort_desc` would have produced.
        scores.select_nth_unstable_by(keep, |a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        scores.truncate(keep);
    }
    sort_desc(scores);
}

/// [`select_best`], but the cut falls **after** every entry tied with the last
/// one kept, up to `cap`.
///
/// The first pass scores a document by the centroids its tokens fell in
/// ([`PlaidIndex::approximate_score`]), which is one value per centroid list:
/// every document sharing a probed centroid carries exactly the same score.
/// Cutting such a tie at `n_full_scores` keeps an arbitrary slice of it -
/// `sort_desc` breaks ties by document id - so the document the exact pass
/// would have ranked first is usually left outside the slice. A 900-document
/// column trained to 8 centroids answered `176, 177, 178` for a query whose
/// answer was `133, 132, 134`, every time, because the rerank never saw the
/// right list. `n_doc_to_score` is the budget for exact scoring, so the tie is
/// what that budget is spent on.
///
/// Returns the number of entries kept; `scores` is truncated to them.
fn select_with_ties(scores: &mut Vec<(f32, u32)>, keep: usize, cap: usize) -> usize {
    if keep >= scores.len() {
        sort_desc(scores);
        return scores.len();
    }
    let cmp = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1));
    scores.select_nth_unstable_by(keep, cmp);
    let borderline = scores[keep].0;
    let tied = scores.iter().filter(|entry| entry.0 >= borderline).count();
    let keep = tied.clamp(keep, cap.max(keep)).min(scores.len());
    if keep < scores.len() {
        scores.select_nth_unstable_by(keep, cmp);
        scores.truncate(keep);
    }
    sort_desc(scores);
    scores.len()
}

/// Reservoir sampling of `count` embedding indices (`RandomPermutatePartially` +
/// reservoir in the reference).
fn sample_indices(n: usize, count: usize) -> Vec<usize> {
    let count = count.min(n);
    let mut chosen: Vec<usize> = (0..count).collect();
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    for i in count..n {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let j = (rng % (i as u64 + 1)) as usize;
        if j < count {
            chosen[j] = i;
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Normal(u64);

    impl Normal {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }
        fn next_f32(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            let u = ((self.0 >> 11) as f64) / ((1u64 << 53) as f64);
            let v = ((self.0.rotate_left(21) >> 11) as f64) / ((1u64 << 53) as f64);
            let u = u.max(1e-12);
            ((-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()) as f32
        }
        fn data(&mut self, n: usize) -> Vec<f32> {
            (0..n).map(|_| self.next_f32()).collect()
        }
    }

    fn trained_index() -> (PlaidIndex, Vec<Vec<f32>>) {
        const DIM: u32 = 32;
        const K: u32 = 8;
        const TRAIN: usize = 512;
        const DOCS: usize = 10;
        const PER_DOC: usize = 8;
        let mut rng = Normal::new(42);
        let train = rng.data(TRAIN * DIM as usize);
        let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
        index.train(K, &train, TRAIN, 4).unwrap();
        let mut docs = Vec::with_capacity(DOCS);
        for _ in 0..DOCS {
            docs.push(rng.data(PER_DOC * DIM as usize));
        }
        let lens = vec![PER_DOC as u32; DOCS];
        let flat: Vec<f32> = docs.iter().flatten().copied().collect();
        index.add_multiple_docs_embeddings(&flat, &lens).unwrap();
        (index, docs)
    }

    /// C++: `PlaidIndexTest.test_basic_construction`.
    #[test]
    fn basic_construction() {
        let index = PlaidIndex::new(0, 32, 4, 8, false).unwrap();
        assert_eq!(index.embedding_dimension(), 32);
        assert_eq!(index.n_centroids(), 0);
        assert_eq!(index.doc_num(), 0);
        assert_eq!(index.total_embedding_num(), 0);
    }

    /// C++: `PlaidIndexTest.test_train_and_add`.
    #[test]
    fn train_and_add() {
        let (index, _) = trained_index();
        assert_eq!(index.n_centroids(), 8);
        assert_eq!(index.doc_num(), 10);
        assert_eq!(index.total_embedding_num(), 80);
        for doc in 0..10 {
            assert_eq!(index.doc_len(doc).unwrap(), 8);
        }
        // Every IVF list points at real documents and covers all of them.
        for cid in 0..index.n_centroids() {
            for &doc in index.ivf_list(cid) {
                assert!(doc < index.doc_num());
            }
        }
        assert!(index.quantizer().unwrap().is_trained());
    }

    #[test]
    fn bounded_search_yields_the_same_scores_and_reports_exhaustion() {
        let (mut index, docs) = trained_index();
        let query = &docs[0][..index.embedding_dimension() as usize];
        let mask = Bitmask::new_all_true(index.doc_num() as usize);
        for batch_size in [PlaidIndex::DEFAULT_CENTROID_BATCH_SIZE, 4] {
            index.centroid_batch_size = batch_size;
            let unbounded = index.search_with_bitmask(query, 1, 2, &mask, 8, 0.0, 10, 10);
            let bytes = std::cell::Cell::new(0);
            let bounded = index
                .search_with_bitmask_bounded(query, 1, 2, &mask, 8, 0.0, 10, 10, |size| {
                    bytes.set(bytes.get() + size);
                    Ok(())
                })
                .unwrap();
            assert_eq!(bounded.ids, unbounded.ids);
            assert_eq!(bounded.scores, unbounded.scores);
            let remaining = std::cell::Cell::new(bytes.get() - 1);
            let error =
                index.search_with_bitmask_bounded(query, 1, 2, &mask, 8, 0.0, 10, 10, |size| {
                    let available = remaining.get().checked_sub(size).ok_or_else(|| {
                        Error::ResourceLimit("PLAID test budget exhausted".into())
                    })?;
                    remaining.set(available);
                    Ok(())
                });
            assert!(matches!(error, Err(Error::ResourceLimit(_))));
        }
    }

    #[test]
    fn gather_search_respects_bitmask_and_budget() {
        let (index, docs) = trained_index();
        let dim = index.embedding_dimension() as usize;
        let nq = docs[0].len() / dim;
        let query = &docs[0];
        let mask = Bitmask::new_all_true(index.doc_num() as usize);

        // Raw shortlist over all centroids returns top_n coarse candidates.
        let all = index.search_gather(
            query,
            nq,
            &mask,
            PlaidGatherConfig {
                n_ivf_probe: 64,
                top_n: 10,
                alpha: 0.0,
                alpha_k: 5,
                residual_rerank: false,
                n_full_scores: 10,
            },
        );
        assert_eq!(all.ids.len(), index.doc_num() as usize);
        for w in all.scores.windows(2) {
            assert!(w[0] >= w[1]);
        }

        // Bitmask excludes docs from the posting walk itself.
        let mut filtered = Bitmask::new_all_true(index.doc_num() as usize);
        for d in 0..index.doc_num() {
            if d % 2 == 0 {
                filtered.set_false(d);
            }
        }
        let odd = index.search_gather(
            query,
            nq,
            &filtered,
            PlaidGatherConfig {
                n_ivf_probe: 8,
                top_n: 10,
                alpha: 0.0,
                alpha_k: 5,
                residual_rerank: false,
                n_full_scores: 10,
            },
        );
        assert!(!odd.ids.is_empty());
        assert!(odd.ids.iter().all(|&id| id % 2 == 1));

        // Empty bitmask returns nothing.
        let empty = index.search_gather(
            query,
            nq,
            &Bitmask::new(index.doc_num() as usize),
            PlaidGatherConfig {
                n_ivf_probe: 8,
                top_n: 5,
                alpha: 0.0,
                alpha_k: 0,
                residual_rerank: false,
                n_full_scores: 5,
            },
        );
        assert!(empty.is_empty());

        // Residual rerank path honours top_n and allocation budget callback.
        let reranked = index.search_gather(
            query,
            nq,
            &mask,
            PlaidGatherConfig {
                n_ivf_probe: 8,
                top_n: 3,
                alpha: 0.0,
                alpha_k: 0,
                residual_rerank: true,
                n_full_scores: 5,
            },
        );
        assert_eq!(reranked.ids.len(), 3);
        // Cross-check Gather coarse scores against an independent HashMap reference.
        {
            use std::collections::HashMap;
            let k = index.n_centroids() as usize;
            let take = 4usize.min(k);
            let mut ref_scores: HashMap<u32, f32> = HashMap::new();
            for q in 0..nq {
                let qt = &query[q * dim..(q + 1) * dim];
                let mut scores: Vec<(f32, u32)> = (0..k)
                    .map(|c| {
                        (
                            crate::simd::ip(qt, &index.centroids_data()[c * dim..(c + 1) * dim]),
                            c as u32,
                        )
                    })
                    .collect();
                scores.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                scores.truncate(take);
                let mut best: HashMap<u32, f32> = HashMap::new();
                for &(sim, cid) in &scores {
                    for &doc_id in index.ivf_list(cid) {
                        best.entry(doc_id)
                            .and_modify(|b| *b = b.max(sim))
                            .or_insert(sim);
                    }
                }
                for (d, b) in best {
                    *ref_scores.entry(d).or_insert(0.0) += b;
                }
            }
            let mut expected: Vec<(f32, u32)> =
                ref_scores.into_iter().map(|(d, s)| (s, d)).collect();
            sort_desc(&mut expected);
            expected.truncate(5);
            let got = index.search_gather(
                query,
                nq,
                &mask,
                PlaidGatherConfig {
                    n_ivf_probe: 4,
                    top_n: 5,
                    alpha: 0.0,
                    alpha_k: 0,
                    residual_rerank: false,
                    n_full_scores: 5,
                },
            );
            let got_pairs: Vec<(u32, f32)> = got
                .ids
                .iter()
                .copied()
                .zip(got.scores.iter().copied())
                .collect();
            let want_pairs: Vec<(u32, f32)> = expected.into_iter().map(|(s, d)| (d, s)).collect();
            assert_eq!(got_pairs, want_pairs);
        }
        let exhausted = index.search_gather_bounded(
            query,
            nq,
            &mask,
            PlaidGatherConfig {
                n_ivf_probe: 8,
                top_n: 3,
                alpha: 0.0,
                alpha_k: 0,
                residual_rerank: true,
                n_full_scores: 5,
            },
            |_| Err(Error::ResourceLimit("test budget".into())),
        );
        assert!(matches!(exhausted, Err(Error::ResourceLimit(_))));
    }

    /// The first pass scores a document by the centroids its tokens landed in,
    /// so every document of one centroid list is an exact tie; the exact pass
    /// used to be handed an arbitrary slice of that tie (ties broke by document
    /// id, highest first). The answer then came from the wrong part of the
    /// table every time: 900 unit vectors on a circle answered `176, 177, 178`
    /// for a query whose answer is `133, 132, 134`.
    #[test]
    fn the_exact_pass_sees_the_whole_tie_at_its_cut() {
        const DIM: u32 = 4;
        const K: u32 = 8;
        const DOCS: usize = 900;
        let mut flat = Vec::with_capacity(DOCS * DIM as usize);
        let mut angles = Vec::with_capacity(DOCS);
        for i in 0..DOCS {
            let angle = std::f32::consts::TAU * i as f32 / DOCS as f32;
            angles.push(angle);
            flat.extend_from_slice(&[angle.cos(), angle.sin(), 0.0, 0.0]);
        }
        let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
        index.train(K, &flat, DOCS, 4).unwrap();
        index
            .add_multiple_docs_embeddings(&flat, &vec![1u32; DOCS])
            .unwrap();

        // `SEARCH MATCH TENSOR (... 'topn=3')` with the statement's defaults.
        let query = [0.6f32, 0.8, 0.0, 0.0];
        let bitmask = Bitmask::new_all_true(DOCS);
        let result = index.search_with_bitmask(&query, 1, 3, &bitmask, 8, 0.0, 300, 30);
        // What the query's own score is, per document, out of the column: the
        // ranking the index approximates.
        let score = |id: usize| 0.6f32 * angles[id].cos() + 0.8 * angles[id].sin();
        let mut exact: Vec<usize> = (0..DOCS).collect();
        exact.sort_by(|a, b| score(*b).total_cmp(&score(*a)));
        // 900 points 0.4 degrees apart: a 4-bit code cannot order the four
        // documents around the query, so the assertion is that the answer is a
        // genuine neighbour set - every hit within 1e-2 of the best score -
        // not that it reproduces the exact ranking. The arbitary slice failed
        // this by 0.04 (documents 17 degrees away scored 0.955 against 0.999).
        let best = score(exact[0]);
        assert_eq!(result.ids.len(), 3);
        assert!(
            result
                .ids
                .iter()
                .all(|id| score(*id as usize) >= best - 1e-2),
            "the answer came from outside the tie the cut fell in: {:?} (best {:?})",
            result.ids,
            &exact[..3]
        );
    }

    /// C++: `PlaidIndexTest.test_search` plus a recall assertion: querying a
    /// document's own token must rank it first.
    #[test]
    fn search_ranks_the_queried_document_first() {
        let (index, docs) = trained_index();
        let mut bitmask = Bitmask::new(index.doc_num() as usize);
        for doc in 0..index.doc_num() {
            bitmask.set(doc);
        }
        for (doc, tokens) in docs.iter().enumerate() {
            let query = &tokens[..32]; // first token
            let result = index.search_with_bitmask(query, 1, 1, &bitmask, 8, 0.0, 20, 20);
            assert_eq!(result.ids.len(), 1);
            assert_eq!(result.ids[0], doc as u32, "query {doc}");
        }
    }

    /// The reconstruct-and-dot kernel against the position-LUT one it replaced.
    ///
    /// Both compute `Σ_i max_j q_i·(centroid_j + bucket_weight(code_j))`; the LUT
    /// adds the buckets of a byte before multiplying and the reconstruct path
    /// multiplies first, so the two can differ in the last bits and nothing
    /// else. A score that moved further would change which documents the
    /// shortlist keeps, which is what recall depends on.
    #[test]
    fn the_reconstruct_path_scores_what_the_lut_scored() {
        let (index, docs) = trained_index();
        let quantizer = index.quantizer.as_ref().unwrap();
        let dim = index.embedding_dimension as usize;
        let packed_dim = index.packed_dim() as usize;
        let doc_id = 2u32;
        let n_q = 4usize;
        let query = &docs[doc_id as usize][..n_q * dim];
        let offsets = index.doc_offsets();
        let start = offsets[doc_id as usize] as usize;
        let len = index.doc_lens()[doc_id as usize] as usize;

        let mut lut_total = 0.0f32;
        for q in 0..n_q {
            let token = &query[q * dim..(q + 1) * dim];
            let table = quantizer.ip_distance_table(token).unwrap();
            let mut lut = vec![0f32; packed_dim * 256];
            quantizer.build_position_lut(&table, &mut lut).unwrap();
            let mut best = f32::MIN;
            for d in 0..len {
                let emb = start + d;
                let cid = index.centroid_ids()[emb] as usize;
                let centroid = &index.centroids_data()[cid * dim..(cid + 1) * dim];
                let residual = quantizer.single_ip_distance_from_lut(emb, &lut, index.packed());
                best = best.max(crate::simd::ip(token, centroid) + residual);
            }
            if best > f32::MIN {
                lut_total += best;
            }
        }

        let got = index.exact_score(query, n_q, doc_id);
        assert!(
            (got - lut_total).abs() <= 1e-5 * lut_total.abs().max(1.0),
            "reconstruct path {got} vs position LUT {lut_total}"
        );
    }

    #[test]
    fn bitmask_filters_candidates() {
        let (index, _) = trained_index();
        let mut bitmask = Bitmask::new(index.doc_num() as usize);
        bitmask.set(3);
        bitmask.set(7);
        let query = index.centroid_ids()[index.doc_offsets()[3] as usize] as usize;
        let probe = index.centroids_data()[query * 32..(query + 1) * 32].to_vec();
        let result = index.search_with_bitmask(&probe, 1, 10, &bitmask, 8, 0.0, 20, 20);
        assert!(result.ids.iter().all(|id| *id == 3 || *id == 7));
        assert!(!result.ids.is_empty());
    }

    /// C++: `PlaidIndexTest.test_save_load`.
    #[test]
    fn save_and_load_roundtrip() {
        let (index, docs) = trained_index();
        let bytes = index.to_bytes();
        assert_eq!(bytes.len(), index.calc_size());
        let (loaded, used) = PlaidIndex::from_bytes(0, 32, 4, &bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(loaded.n_centroids(), index.n_centroids());
        assert_eq!(loaded.doc_num(), index.doc_num());
        assert_eq!(loaded.total_embedding_num(), index.total_embedding_num());
        assert_eq!(loaded.doc_lens(), index.doc_lens());
        assert_eq!(loaded.centroid_ids(), index.centroid_ids());
        assert_eq!(loaded.packed_residuals(), index.packed_residuals());
        let probe = &docs[2][..32];
        let a = index.exact_score(probe, 1, 2);
        let b = loaded.exact_score(probe, 1, 2);
        assert!((a - b).abs() < 1e-6, "{a} vs {b}");
    }

    /// C++: `PlaidIndexTest.test_mem_usage`.
    #[test]
    fn mem_usage_matches_calc_size() {
        let (index, _) = trained_index();
        assert!(index.mem_usage() > 0);
        assert_eq!(index.mem_usage(), index.calc_size());
    }

    /// C++: `PlaidIndexTest.test_move_semantics` — Rust moves by default.
    #[test]
    fn move_moves_the_index() {
        let (index, _) = trained_index();
        let moved = index;
        assert_eq!(moved.n_centroids(), 8);
        assert_eq!(moved.doc_num(), 10);
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_*`.
    ///
    /// `#[ignore]`d for the unit lane: the training this case builds dominates
    /// the crate's wall time. `--ignored` still runs it.
    #[ignore = "slow: ColBERT-SaR training"]
    #[test]
    fn colbertsar_mode_trains_and_searches_without_residuals() {
        const DIM: u32 = 32;
        let mut rng = Normal::new(7);
        let train = rng.data(512 * DIM as usize);
        let mut index = PlaidIndex::new(0, DIM, 4, 8, true).unwrap();
        index.train(8, &train, 512, 4).unwrap();
        assert!(index.quantizer().is_none());
        assert_eq!(index.n_centroids(), 8);
        let docs: Vec<f32> = rng.data(10 * 8 * DIM as usize);
        index
            .add_multiple_docs_embeddings(&docs, &[8u32; 10])
            .unwrap();
        assert_eq!(index.doc_num(), 10);
        assert_eq!(index.total_embedding_num(), 80);
        assert!(index.packed_residuals().is_empty());

        let bytes = index.to_bytes();
        let (loaded, used) = PlaidIndex::from_bytes(0, DIM, 4, &bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert!(loaded.is_colbertsar_mode());
        assert_eq!(loaded.doc_num(), 10);
        assert!(loaded.quantizer().is_none());

        let mut bitmask = Bitmask::new(10);
        (0..10).for_each(|d| bitmask.set(d));
        let result = index.search_with_bitmask(&docs[..32], 1, 3, &bitmask, 8, 0.0, 10, 10);
        assert!(!result.is_empty());
    }

    #[test]
    fn merge_keeps_documents_and_scores() {
        let (index, docs) = trained_index();
        // Split the index into two chunks and merge them back.
        let (mut first, _) = trained_index();
        let (mut second, _) = trained_index();
        let half = 5usize;
        first.doc_lens.to_mut().truncate(half);
        first.doc_offsets.to_mut().truncate(half);
        first.n_docs = half as u32;
        first.n_total_embeddings = first.doc_offsets[half - 1] + first.doc_lens[half - 1];
        let start = first.n_total_embeddings as usize;
        first.centroid_ids.to_mut().truncate(start);
        first
            .packed_residuals
            .truncate(start * first.packed_dim() as usize);
        second.doc_lens = MappedSlice::owned(second.doc_lens[half..].to_vec());
        second.doc_offsets = MappedSlice::owned(
            second.doc_offsets[half..]
                .iter()
                .map(|o| o - start as u32)
                .collect(),
        );
        second.centroid_ids = MappedSlice::owned(second.centroid_ids[start..].to_vec());
        second.packed_residuals =
            second.packed_residuals[start * second.packed_dim() as usize..].to_vec();
        second.n_docs = (second.doc_num() as usize - half) as u32;
        second.n_total_embeddings -= start as u32;
        second.ivf_lists = vec![Vec::new(); second.n_centroids as usize];
        for doc in 0..second.doc_num() {
            let at = second.doc_offsets[doc as usize] as usize;
            let len = second.doc_lens[doc as usize] as usize;
            for &cid in &second.centroid_ids[at..at + len] {
                let list = &mut second.ivf_lists[cid as usize];
                if list.last() != Some(&doc) {
                    list.push(doc);
                }
            }
        }
        let mut merged = PlaidIndex::new(0, 32, 4, 8, false).unwrap();
        merged
            .copy_centroids_from(
                index.centroids_data(),
                index.centroid_norms_neg_half(),
                8,
                index.quantizer(),
                false,
            )
            .unwrap();
        merged
            .merge_chunks(&[(0, &first), (half as u32, &second)])
            .unwrap();
        assert_eq!(merged.doc_num(), index.doc_num());
        assert_eq!(merged.total_embedding_num(), index.total_embedding_num());
        assert_eq!(merged.doc_lens(), index.doc_lens());
        assert_eq!(merged.centroid_ids(), index.centroid_ids());
        let probe = &docs[6][..32];
        let a = index.exact_score(probe, 1, 6);
        let b = merged.exact_score(probe, 1, 6);
        assert!((a - b).abs() < 1e-6, "{a} vs {b}");
    }

    // ── ColBERTSaR mode (`PlaidIndexColBERTSaRTest`) ──
    //
    // `GenerateData(data, count, seed)` in the reference is a fixed-seed
    // normal sample; `Normal::new(seed).data(count * dim)` is the same shape.

    const COLBERTSAR_DIM: u32 = 16;
    const COLBERTSAR_K: u32 = 8;
    const COLBERTSAR_TRAIN: usize = 512;
    const COLBERTSAR_PER_DOC: u32 = 6;

    fn colbertsar_data(count: usize, seed: u64) -> Vec<f32> {
        Normal::new(seed).data(count * COLBERTSAR_DIM as usize)
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_construction`
    /// (`test_plaid_ut.cpp:334`): an untrained ColBERTSaR index reports its
    /// mode and dimension, with no centroids, documents or embeddings, and is
    /// not mmapped.
    #[test]
    fn colbertsar_construction() {
        let index = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        assert!(index.is_colbertsar_mode());
        assert_eq!(index.embedding_dimension(), COLBERTSAR_DIM);
        assert_eq!(index.n_centroids(), 0);
        assert_eq!(index.doc_num(), 0);
        assert_eq!(index.total_embedding_num(), 0);
        assert!(!index.is_mmap());
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_move_semantics`
    /// (`test_plaid_ut.cpp:484`): a move construction and a move assignment
    /// both preserve the ColBERTSaR flag, the centroids and the document.
    ///
    /// `#[ignore]`d for the unit lane; `--ignored` still runs it.
    #[ignore = "slow: ColBERT-SaR training"]
    #[test]
    fn colbertsar_move_semantics() {
        let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
        let mut index1 = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        assert!(index1.is_colbertsar_mode());
        index1
            .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
            .unwrap();
        index1
            .add_multiple_docs_embeddings(&train, &[8u32])
            .unwrap();

        // Move construct.
        let index2 = index1;
        assert!(index2.is_colbertsar_mode());
        assert_eq!(index2.n_centroids(), COLBERTSAR_K);
        assert_eq!(index2.doc_num(), 1);

        // Move assign.
        let mut index3 = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        assert_eq!(index3.doc_num(), 0, "the assigned-to index starts empty");
        index3 = index2;
        assert!(index3.is_colbertsar_mode());
        assert_eq!(index3.n_centroids(), COLBERTSAR_K);
        assert_eq!(index3.doc_num(), 1);
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_mem_usage`
    /// (`test_plaid_ut.cpp:509`): `MemUsage` is positive and equals the
    /// serialized size.
    ///
    /// `#[ignore]`d for the unit lane; `--ignored` still runs it.
    #[ignore = "slow: ColBERT-SaR training"]
    #[test]
    fn colbertsar_mem_usage() {
        let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
        let mut index = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        index
            .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
            .unwrap();
        index.add_multiple_docs_embeddings(&train, &[8u32]).unwrap();

        let mem_usage = index.mem_usage();
        assert!(mem_usage > 0);
        assert_eq!(mem_usage, index.calc_size());
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_merge`
    /// (`test_plaid_ut.cpp:526`): two 5-document chunks sharing the primary's
    /// centroids merge into one 10-document index without residuals.
    ///
    /// `#[ignore]`d for the unit lane; `--ignored` still runs it.
    #[ignore = "slow: ColBERT-SaR training"]
    #[test]
    fn colbertsar_merge() {
        let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
        let mut primary = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        primary
            .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
            .unwrap();

        let make_chunk = |seed_start: u64| {
            let mut chunk = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
            chunk
                .copy_centroids_from(
                    primary.centroids_data(),
                    primary.centroid_norms_neg_half(),
                    COLBERTSAR_K,
                    None,
                    false,
                )
                .unwrap();
            let mut lens = Vec::new();
            let mut embeddings = Vec::new();
            for doc in 0..5u64 {
                embeddings.extend_from_slice(&colbertsar_data(
                    COLBERTSAR_PER_DOC as usize,
                    seed_start + doc,
                ));
                lens.push(COLBERTSAR_PER_DOC);
            }
            chunk
                .add_multiple_docs_embeddings(&embeddings, &lens)
                .unwrap();
            assert_eq!(chunk.doc_num(), 5);
            chunk
        };
        let chunk1 = make_chunk(200);
        let chunk2 = make_chunk(300);

        let mut merged = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        merged
            .copy_centroids_from(
                primary.centroids_data(),
                primary.centroid_norms_neg_half(),
                COLBERTSAR_K,
                None,
                false,
            )
            .unwrap();
        merged.merge_chunks(&[(0, &chunk1), (0, &chunk2)]).unwrap();
        assert_eq!(merged.doc_num(), 10);
        assert_eq!(merged.total_embedding_num(), 10 * COLBERTSAR_PER_DOC);
        assert!(merged.packed_residuals().is_empty());
    }

    /// A chunk loaded from a mapped file keeps its packed residual codes
    /// file-backed (`from_shared`) instead of copying them onto the heap, and
    /// decodes to the same bytes.
    #[test]
    fn mapped_chunk_keeps_packed_codes_file_backed() {
        const DIM: u32 = 8;
        const K: u32 = 8;
        const DOCS: usize = 32;
        const PER_DOC: usize = 4;
        let mut flat = Vec::new();
        let mut lens = Vec::new();
        for doc in 0..DOCS {
            lens.push(PER_DOC as u32);
            for token in 0..PER_DOC {
                for j in 0..DIM as usize {
                    flat.push(((doc + token + j) % 7) as f32 * 0.25);
                }
            }
        }
        let total = DOCS * PER_DOC;
        let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
        index.train(K, &flat, total, 4).unwrap();
        index.add_multiple_docs_embeddings(&flat, &lens).unwrap();
        let bytes = index.to_bytes();
        let packed_len = index.packed_residuals().len();
        assert!(packed_len > 0, "the residual table is empty");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_0.idx");
        std::fs::write(&path, &bytes).unwrap();
        let mapped = std::sync::Arc::new(storage::buffer::mapped::MappedFile::open(&path).unwrap());
        let loaded = PlaidIndex::from_shared(mapped, DIM, 4).unwrap();
        assert!(
            loaded.is_packed_mapped(),
            "the packed codes were copied onto the heap"
        );
        assert_eq!(loaded.packed_residuals().len(), packed_len);
        assert_eq!(loaded.packed_residuals(), index.packed_residuals());
        assert_eq!(loaded.doc_num(), index.doc_num());
        // Every array a chunk stores, not just the codes: a wrong range for any
        // of these searches the wrong centroid and still returns a distance.
        assert_eq!(loaded.centroids_data(), index.centroids_data());
        assert_eq!(
            loaded.centroid_norms_neg_half(),
            index.centroid_norms_neg_half()
        );
        assert_eq!(loaded.doc_lens(), index.doc_lens());
        assert_eq!(loaded.doc_offsets(), index.doc_offsets());
        assert_eq!(loaded.centroid_ids(), index.centroid_ids());
        // The IVF lists are flattened on load; compare per centroid so the
        // layout change cannot hide a divergence.
        for c in 0..index.n_centroids() {
            assert_eq!(
                loaded.ivf_list(c),
                index.ivf_list(c),
                "centroid {c} ivf list"
            );
        }
        // Comparing values cannot tell a mapped array from a copied one - both
        // hold the same numbers - so the layout itself is asserted here. These
        // are the arrays a chunk load must not copy.
        assert!(
            loaded.is_ivf_data_mapped(),
            "the IVF ids were copied out of the mapping"
        );
        assert!(loaded.is_centroids_data_mapped(), "centroids were copied");
        assert!(
            loaded.is_centroid_norms_mapped(),
            "centroid norms were copied"
        );
        assert!(loaded.is_doc_lens_mapped(), "doc_lens was copied");
        assert!(loaded.is_doc_offsets_mapped(), "doc_offsets was copied");
        assert!(loaded.is_centroid_ids_mapped(), "centroid_ids was copied");
        assert!(
            loaded.is_quantizer_mapped(),
            "the quantizer bucket tables were copied"
        );

        // A mutation materializes them (the file is read-only) and keeps working.
        let mut loaded = loaded;
        loaded
            .add_multiple_docs_embeddings(&flat[..PER_DOC * DIM as usize], &[PER_DOC as u32])
            .unwrap();
        assert!(!loaded.is_packed_mapped());
        assert_eq!(loaded.doc_num(), index.doc_num() + 1);
    }

    /// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_size_smaller_than_plaid`
    /// (`test_plaid_ut.cpp:571`): ColBERTSaR stores no packed residuals, so
    /// its serialized size is smaller by at least `n_total_emb * packed_dim`
    /// bytes.
    ///
    /// `#[ignore]`d for the unit lane; `--ignored` still runs it.
    #[ignore = "slow: ColBERT-SaR training"]
    #[test]
    fn colbertsar_size_smaller_than_plaid() {
        const DIM: u32 = 32;
        const K: u32 = 8;
        const TRAIN: usize = 512;
        const DOCS: usize = 10;
        const PER_DOC: usize = 8;
        let mut rng = Normal::new(42);
        let train = rng.data(TRAIN * DIM as usize);
        let mut doc_lens = Vec::new();
        let mut embeddings = Vec::new();
        for _ in 0..DOCS {
            embeddings.extend_from_slice(&rng.data(PER_DOC * DIM as usize));
            doc_lens.push(PER_DOC as u32);
        }

        let mut colbertsar = PlaidIndex::new(0, DIM, 4, K, true).unwrap();
        colbertsar.train(K, &train, TRAIN, 4).unwrap();
        colbertsar
            .add_multiple_docs_embeddings(&embeddings, &doc_lens)
            .unwrap();
        let colbertsar_size = colbertsar.calc_size();

        let mut plaid = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
        plaid.train(K, &train, TRAIN, 4).unwrap();
        plaid
            .add_multiple_docs_embeddings(&embeddings, &doc_lens)
            .unwrap();
        let plaid_size = plaid.calc_size();

        assert!(
            plaid_size > colbertsar_size,
            "PLAID {plaid_size} should exceed ColBERTSaR {colbertsar_size}"
        );
        let packed_dim = (DIM as usize * 4).div_ceil(8);
        assert!(
            plaid_size - colbertsar_size >= DOCS * PER_DOC * packed_dim,
            "difference {} should cover the packed residuals {}",
            plaid_size - colbertsar_size,
            DOCS * PER_DOC * packed_dim
        );
    }
}
