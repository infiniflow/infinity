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

//! Global centroids shared by every PLAID chunk of a segment.
//!
//! C++: `PlaidGlobalCentroids` (`src/storage/knn_index/plaid/plaid_global_centroids.cppm`
//! and `_impl.cpp`). Centroids are trained once (sampled k-means) and never
//! change, so chunks can share them and merges are a direct data merge. The
//! residual quantizer lives here as well; ColBERTSaR mode has none.

use common::{Error, Result};

use super::quantizer::PlaidQuantizer;

/// C++: `GetKMeansCentroids` for the L2 metric
/// (`src/storage/knn_index/knn_ivf/kmeans_partition.cppm`).
///
/// Samples down to `max_points_per_centroid * partition_num` vectors, seeds the
/// centroids from a random permutation, then alternates assignment and
/// mean-update. Empty partitions split the largest one with the reference's
/// ±1/1024 perturbation. Stops early when the total distance stops improving.
pub fn kmeans_l2(
    dimension: usize,
    vectors: &[f32],
    vector_count: usize,
    partition_num: usize,
    iteration_max: usize,
) -> Result<Vec<f32>> {
    validate_kmeans_inputs(dimension, vectors.len(), vector_count, partition_num)?;
    let iteration_max = iteration_max.max(1);
    let max_num = 256 * partition_num;
    let (training, training_num) =
        sample_training_vectors(vectors, vector_count, dimension, max_num);
    let mut centroids = seed_centroids(&training, training_num, dimension, partition_num);

    let mut partition_id = vec![0u32; training_num];
    let mut previous_total = f32::MAX;
    let threads = super::plaid_kmeans_threads();
    for _ in 0..iteration_max {
        // Assign every training vector to its nearest centroid.
        //
        // This is the whole cost of the iteration - `training_num` vectors
        // against `partition_num` centroids - and one thread walked all of it.
        // The assignments are independent, so the rows are split evenly and
        // each thread sums its own distance; the per-thread sums are then added
        // in a fixed order so the result does not depend on thread arrival.
        let total_distance = assign_all_rows(
            &training,
            dimension,
            partition_num,
            &centroids,
            &mut partition_id,
            training_num,
            threads,
        );
        let mut counts = vec![0u32; partition_num];
        for &p in &partition_id {
            counts[p as usize] += 1;
        }
        update_centroids_means(
            &training,
            dimension,
            partition_num,
            &partition_id,
            &counts,
            &mut centroids,
        );
        split_empty_partitions(&mut counts, &mut centroids, partition_num, dimension);
        if total_distance >= previous_total {
            break;
        }
        previous_total = total_distance;
    }
    Ok(centroids)
}

fn validate_kmeans_inputs(
    dimension: usize,
    buffer_len: usize,
    vector_count: usize,
    partition_num: usize,
) -> Result<()> {
    if dimension == 0 || vector_count == 0 {
        return Err(Error::Invalid(
            "GetKMeansCentroids: dimension and vector_count must be positive".into(),
        ));
    }
    if partition_num == 0 || partition_num > vector_count {
        return Err(Error::Invalid(
            "GetKMeansCentroids: partition_num cannot exceed vector_count".into(),
        ));
    }
    if buffer_len < vector_count * dimension {
        return Err(Error::Invalid(
            "GetKMeansCentroids: vector buffer too short".into(),
        ));
    }
    Ok(())
}

fn sample_training_vectors(
    vectors: &[f32],
    vector_count: usize,
    dimension: usize,
    max_num: usize,
) -> (Vec<f32>, usize) {
    if vector_count <= max_num {
        return (vectors[..vector_count * dimension].to_vec(), vector_count);
    }
    let ids = random_permutation(vector_count, max_num);
    let mut sampled = Vec::with_capacity(max_num * dimension);
    for id in ids {
        let id = id as usize;
        sampled.extend_from_slice(&vectors[id * dimension..(id + 1) * dimension]);
    }
    (sampled, max_num)
}

fn seed_centroids(
    training: &[f32],
    training_num: usize,
    dimension: usize,
    partition_num: usize,
) -> Vec<f32> {
    let seed_ids = random_permutation(training_num, partition_num);
    let mut centroids = Vec::with_capacity(partition_num * dimension);
    for id in seed_ids {
        let id = id as usize;
        centroids.extend_from_slice(&training[id * dimension..(id + 1) * dimension]);
    }
    centroids
}

#[allow(clippy::too_many_arguments)]
fn assign_all_rows(
    training: &[f32],
    dimension: usize,
    partition_num: usize,
    centroids: &[f32],
    partition_id: &mut [u32],
    training_num: usize,
    threads: usize,
) -> f32 {
    if threads <= 1 || training_num < 4096 {
        return assign_rows(
            training,
            dimension,
            partition_num,
            centroids,
            partition_id,
            0,
        );
    }
    let chunk = training_num.div_ceil(threads);
    let mut sums = vec![0f32; threads];
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        let mut rest: &mut [u32] = partition_id;
        for (t, slot) in sums.iter_mut().enumerate() {
            let start = t * chunk;
            let end = (start + chunk).min(training_num);
            if start >= end {
                *slot = 0.0;
                continue;
            }
            // Take the next slice off the front: `rest` has already
            // lost the previous chunks, so the offset inside it is
            // always zero.
            let (mine, tail) = rest.split_at_mut(end - start);
            rest = tail;
            let training = &training;
            let centroids = &centroids;
            handles.push(scope.spawn(move || {
                *slot = assign_rows(training, dimension, partition_num, centroids, mine, start);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    });
    sums.iter().sum::<f32>()
}

fn update_centroids_means(
    training: &[f32],
    dimension: usize,
    partition_num: usize,
    partition_id: &[u32],
    counts: &[u32],
    centroids: &mut [f32],
) {
    // Recompute centroids as the mean of their members.
    let mut sums = vec![0f32; partition_num * dimension];
    for (i, &p) in partition_id.iter().enumerate() {
        let at = p as usize * dimension;
        for d in 0..dimension {
            sums[at + d] += training[i * dimension + d];
        }
    }
    for k in 0..partition_num {
        if counts[k] > 0 {
            let inv = 1.0f32 / counts[k] as f32;
            for d in 0..dimension {
                centroids[k * dimension + d] = sums[k * dimension + d] * inv;
            }
        }
    }
}

fn split_empty_partitions(
    counts: &mut [u32],
    centroids: &mut [f32],
    partition_num: usize,
    dimension: usize,
) {
    // A vacant partition splits the largest one.
    for i in 0..partition_num {
        if counts[i] != 0 {
            continue;
        }
        let mut max_id = 0usize;
        let mut max_count = 0u32;
        for (j, &c) in counts.iter().enumerate() {
            if c > max_count {
                max_id = j;
                max_count = c;
            }
        }
        counts[i] = max_count / 2;
        counts[max_id] -= counts[i];
        let src = centroids[max_id * dimension..(max_id + 1) * dimension].to_vec();
        centroids[i * dimension..(i + 1) * dimension].copy_from_slice(&src);
        const EPSILON: f32 = 1.0 / 1024.0;
        let plus = 1.0 + EPSILON;
        let minus = 1.0 - EPSILON;
        for d in 0..dimension {
            centroids[i * dimension + d] *= if d & 1 == 1 { plus } else { minus };
            centroids[max_id * dimension + d] *= if d & 1 == 1 { minus } else { plus };
        }
    }
}

/// Assigns the training rows in `slots` to their nearest centroid, returning
/// the summed distance. `first` is the row index `slots[0]` stands for.
fn assign_rows(
    training: &[f32],
    dimension: usize,
    partition_num: usize,
    centroids: &[f32],
    slots: &mut [u32],
    first: usize,
) -> f32 {
    // `|v - c|^2 = |v|^2 - 2 v.c + |c|^2`, and `|v|^2` does not change which
    // centroid wins, so the comparison is on `|c|^2 - 2 v.c` - one dot product
    // per centroid instead of a subtract-square-add over the dimensions. The
    // squared distance is still reported for the convergence test.
    let norms: Vec<f32> = centroids
        .chunks_exact(dimension)
        .take(partition_num)
        .map(|c| c.iter().map(|x| x * x).sum::<f32>())
        .collect();
    use std::simd::f32x8;
    // The centroids transposed: `transposed[d * partition_num + k]` is the
    // `d`-th component of centroid `k`. The kernels below read eight
    // consecutive centroids for one dimension, which is one vector load; the
    // row-major layout made that eight strided scalar reads per dimension and
    // ate the whole gain.
    let mut transposed = vec![0f32; dimension * partition_num];
    for k in 0..partition_num {
        for d in 0..dimension {
            transposed[d * partition_num + k] = centroids[k * dimension + d];
        }
    }
    let mut total = 0.0f32;
    // Four rows against eight centroids per block: the centroids are loaded
    // once and reused by all four rows, which is the reuse the reference gets
    // from its SGEMM (`matrixA_multiply_transpose_matrixB`) instead of a dot
    // product per (row, centroid) pair.
    let mut at = 0usize;
    while at < slots.len() {
        let rows = (slots.len() - at).min(4);
        let mut best_k = [0usize; 4];
        let mut best_neg = [f32::INFINITY; 4];
        // `|c|^2 - 2 v.c` per lane; a lane holds one centroid of the block.
        let mut k = 0usize;
        while k < partition_num {
            let lanes = (partition_num - k).min(8);
            let mut acc = [f32x8::splat(0.0); 4];
            for d in 0..dimension {
                let base = d * partition_num + k;
                let cd = if lanes == 8 {
                    f32x8::from_slice(&transposed[base..])
                } else {
                    let mut col = [0.0f32; 8];
                    col[..lanes].copy_from_slice(&transposed[base..base + lanes]);
                    f32x8::from_array(col)
                };
                for (r, a) in acc.iter_mut().enumerate().take(rows) {
                    let row = first + at + r;
                    *a += f32x8::splat(training[row * dimension + d]) * cd;
                }
            }
            for r in 0..rows {
                let mut neg = f32x8::splat(-2.0) * acc[r];
                for lane in 0..lanes {
                    neg[lane] += norms[k + lane];
                }
                for lane in 0..lanes {
                    if neg[lane] < best_neg[r] {
                        best_neg[r] = neg[lane];
                        best_k[r] = k + lane;
                    }
                }
            }
            k += lanes;
        }
        for r in 0..rows {
            let row = first + at + r;
            let v = &training[row * dimension..(row + 1) * dimension];
            slots[at + r] = best_k[r] as u32;
            total += crate::simd::ip(v, v) + best_neg[r];
        }
        at += rows;
    }
    total
}

/// C++: `RandomPermutatePartially` (`kmeans_partition.cppm`).
///
/// C++ returns the whole permutation and callers read its first `random_num`
/// entries; here the truncated prefix is returned instead.
fn random_permutation(vector_count: usize, random_num: usize) -> Vec<u32> {
    let random_num = random_num.min(vector_count);
    let mut perm: Vec<u32> = (0..vector_count as u32).collect();
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    for i in 0..random_num {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let span = (vector_count - i) as u64;
        let j = i + (rng % span) as usize;
        perm.swap(i, j);
    }
    perm.truncate(random_num);
    perm
}

/// C++: `PlaidGlobalCentroids`.
#[derive(Debug, Clone)]
pub struct PlaidGlobalCentroids {
    embedding_dimension: u32,
    nbits: u32,
    n_centroids: u32,
    /// `n_centroids * embedding_dimension` floats, row-major.
    centroids_data: Vec<f32>,
    /// `-0.5 * ||centroid||^2`, for fast L2 comparison.
    centroid_norms_neg_half: Vec<f32>,
    /// `None` in ColBERTSaR mode.
    quantizer: Option<PlaidQuantizer>,
}

fn read_global_u32(bytes: &[u8], at: &mut usize) -> Result<u32> {
    super::read_u32_le_at(bytes, at, "PlaidGlobalCentroids::Load: truncated")
}

fn read_global_f32(bytes: &[u8], at: &mut usize) -> Result<f32> {
    let v = bytes
        .get(*at..*at + 4)
        .ok_or_else(|| Error::Invalid("PlaidGlobalCentroids::Load: truncated".into()))?;
    *at += 4;
    Ok(f32::from_le_bytes(v.try_into().unwrap()))
}

fn read_global_header(
    bytes: &[u8],
    at: &mut usize,
    embedding_dimension: u32,
    nbits: u32,
) -> Result<u32> {
    let stored_dim = read_global_u32(bytes, at)?;
    let stored_nbits = read_global_u32(bytes, at)?;
    if stored_dim != embedding_dimension || stored_nbits != nbits {
        return Err(Error::Invalid(
            "PlaidGlobalCentroids::Load: header mismatch".into(),
        ));
    }
    read_global_u32(bytes, at)
}

fn read_global_quantizer_flag(bytes: &[u8], at: &mut usize) -> Result<bool> {
    let flag = *bytes
        .get(*at)
        .ok_or_else(|| Error::Invalid("PlaidGlobalCentroids::Load: truncated".into()))?;
    *at += 1;
    Ok(flag != 0)
}

fn read_global_float_arrays(
    bytes: &[u8],
    at: &mut usize,
    count: usize,
    n_centroids: usize,
) -> Result<(Vec<f32>, Vec<f32>)> {
    let centroids_data = (0..count)
        .map(|_| read_global_f32(bytes, at))
        .collect::<Result<_>>()?;
    let centroid_norms = (0..n_centroids)
        .map(|_| read_global_f32(bytes, at))
        .collect::<Result<_>>()?;
    Ok((centroids_data, centroid_norms))
}

fn read_global_quantizer(
    this: &mut PlaidGlobalCentroids,
    bytes: &[u8],
    at: &mut usize,
) -> Result<()> {
    let quantizer = this.quantizer.as_ref().ok_or_else(|| {
        Error::Invalid(
            "PlaidGlobalCentroids::Load: file has quantizer but instance was created without one"
                .into(),
        )
    })?;
    let (loaded, used) =
        PlaidQuantizer::from_bytes(quantizer.nbits(), quantizer.embedding_dim(), &bytes[*at..])?;
    *at += used;
    this.quantizer = Some(loaded);
    Ok(())
}

impl PlaidGlobalCentroids {
    /// C++: `PlaidGlobalCentroids::PlaidGlobalCentroids`.
    pub fn new(embedding_dimension: u32, nbits: u32, colbertsar_mode: bool) -> Result<Self> {
        let quantizer = if colbertsar_mode {
            None
        } else {
            Some(PlaidQuantizer::new(nbits, embedding_dimension)?)
        };
        Ok(Self {
            embedding_dimension,
            nbits,
            n_centroids: 0,
            centroids_data: Vec::new(),
            centroid_norms_neg_half: Vec::new(),
            quantizer,
        })
    }

    /// C++: `PlaidGlobalCentroids::Train`.
    pub fn train(
        &mut self,
        n_centroids: u32,
        embedding_data: &[f32],
        embedding_num: usize,
        iter_cnt: u32,
    ) -> Result<()> {
        if n_centroids == 0 || !n_centroids.is_multiple_of(8) {
            return Err(Error::Invalid(format!(
                "PlaidGlobalCentroids::Train: n_centroids must be a multiple of 8, got {n_centroids}"
            )));
        }
        let dim = self.embedding_dimension as usize;
        if embedding_data.len() < embedding_num * dim {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::Train: embedding buffer too short".into(),
            ));
        }
        self.n_centroids = n_centroids;
        // next-plaid's sampling bound: k * 256 embeddings.
        let max_sample_size = n_centroids as u64 * 256;
        let actual_sample_size = max_sample_size.min(embedding_num as u64) as usize;
        let training: Vec<f32> = if actual_sample_size < embedding_num {
            let ids = random_permutation(embedding_num, actual_sample_size);
            let mut sampled = Vec::with_capacity(actual_sample_size * dim);
            for id in ids {
                sampled
                    .extend_from_slice(&embedding_data[id as usize * dim..(id as usize + 1) * dim]);
            }
            sampled
        } else {
            embedding_data[..embedding_num * dim].to_vec()
        };
        self.centroids_data = kmeans_l2(
            dim,
            &training,
            actual_sample_size,
            n_centroids as usize,
            iter_cnt as usize,
        )?;
        self.compute_centroid_norms();

        if self.quantizer.is_none() {
            // ColBERTSaR mode: no residual quantizer.
            return Ok(());
        }
        // Sample up to 50K embeddings, assign each to a centroid, and train the
        // quantizer on the residuals.
        const MAX_SAMPLE_FOR_QUANTIZER: usize = 50_000;
        let sample_size = MAX_SAMPLE_FOR_QUANTIZER.min(embedding_num);
        let ids = random_permutation(embedding_num, sample_size);
        let mut sample = Vec::with_capacity(sample_size * dim);
        for &id in &ids {
            sample.extend_from_slice(&embedding_data[id as usize * dim..(id as usize + 1) * dim]);
        }
        let mut centroid_ids = vec![0u32; sample_size];
        self.find_nearest_centroids(&sample, sample_size, &mut centroid_ids)?;
        let mut residuals = vec![0f32; sample_size * dim];
        self.compute_residuals(&sample, sample_size, &centroid_ids, &mut residuals)?;
        self.quantizer
            .as_mut()
            .expect("checked above")
            .train(&residuals, sample_size)
    }

    /// C++: `PlaidGlobalCentroids::ComputeCentroidNorms`.
    fn compute_centroid_norms(&mut self) {
        let dim = self.embedding_dimension as usize;
        self.centroid_norms_neg_half = self
            .centroids_data
            .chunks_exact(dim)
            .map(|c| -0.5 * c.iter().map(|v| v * v).sum::<f32>())
            .collect();
    }

    pub fn is_trained(&self) -> bool {
        self.n_centroids > 0
    }
    pub fn n_centroids(&self) -> u32 {
        self.n_centroids
    }
    pub fn embedding_dimension(&self) -> u32 {
        self.embedding_dimension
    }
    pub fn nbits(&self) -> u32 {
        self.nbits
    }
    pub fn centroids_data(&self) -> &[f32] {
        &self.centroids_data
    }
    pub fn centroid_norms_neg_half(&self) -> &[f32] {
        &self.centroid_norms_neg_half
    }
    pub fn quantizer(&self) -> Option<&PlaidQuantizer> {
        self.quantizer.as_ref()
    }
    pub fn quantizer_mut(&mut self) -> Option<&mut PlaidQuantizer> {
        self.quantizer.as_mut()
    }

    fn nearest_centroid_of(&self, embedding: &[f32]) -> u32 {
        let dim = self.embedding_dimension as usize;
        let mut max_neg = f32::MIN;
        let mut nearest = 0u32;
        for k in 0..self.n_centroids as usize {
            let c = &self.centroids_data[k * dim..(k + 1) * dim];
            let dot: f32 = embedding.iter().zip(c).map(|(a, b)| a * b).sum();
            let neg = dot + self.centroid_norms_neg_half[k];
            if neg > max_neg {
                max_neg = neg;
                nearest = k as u32;
            }
        }
        nearest
    }

    /// C++: `PlaidGlobalCentroids::FindNearestCentroid`.
    pub fn find_nearest_centroid(&self, embedding: &[f32]) -> Result<u32> {
        if self.n_centroids == 0 {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::FindNearestCentroid: Centroids not trained".into(),
            ));
        }
        let dim = self.embedding_dimension as usize;
        if embedding.len() < dim {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::FindNearestCentroid: buffer too short".into(),
            ));
        }
        Ok(self.nearest_centroid_of(embedding))
    }

    /// C++: `PlaidGlobalCentroids::FindNearestCentroids`.
    pub fn find_nearest_centroids(
        &self,
        embeddings: &[f32],
        n_embeddings: usize,
        centroid_ids: &mut [u32],
    ) -> Result<()> {
        if self.n_centroids == 0 {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::FindNearestCentroids: Centroids not trained".into(),
            ));
        }
        let dim = self.embedding_dimension as usize;
        if embeddings.len() < n_embeddings * dim || centroid_ids.len() < n_embeddings {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::FindNearestCentroids: buffer too short".into(),
            ));
        }
        for i in 0..n_embeddings {
            let emb = &embeddings[i * dim..(i + 1) * dim];
            centroid_ids[i] = self.nearest_centroid_of(emb);
        }
        Ok(())
    }

    /// C++: `PlaidGlobalCentroids::ComputeCentroidScores`.
    pub fn compute_centroid_scores(
        &self,
        query: &[f32],
        n_query_tokens: usize,
    ) -> Result<Vec<f32>> {
        let dim = self.embedding_dimension as usize;
        if query.len() < n_query_tokens * dim {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::ComputeCentroidScores: buffer too short".into(),
            ));
        }
        let k = self.n_centroids as usize;
        let mut scores = vec![0f32; n_query_tokens * k];
        for i in 0..n_query_tokens {
            let q = &query[i * dim..(i + 1) * dim];
            for c in 0..k {
                let cent = &self.centroids_data[c * dim..(c + 1) * dim];
                let dot: f32 = q.iter().zip(cent).map(|(a, b)| a * b).sum();
                scores[i * k + c] = dot + self.centroid_norms_neg_half[c];
            }
        }
        Ok(scores)
    }

    /// C++: `PlaidGlobalCentroids::ComputeResiduals`.
    pub fn compute_residuals(
        &self,
        embeddings: &[f32],
        n_embeddings: usize,
        centroid_ids: &[u32],
        residuals: &mut [f32],
    ) -> Result<()> {
        let dim = self.embedding_dimension as usize;
        if embeddings.len() < n_embeddings * dim
            || centroid_ids.len() < n_embeddings
            || residuals.len() < n_embeddings * dim
        {
            return Err(Error::Invalid(
                "PlaidGlobalCentroids::ComputeResiduals: buffer too short".into(),
            ));
        }
        for i in 0..n_embeddings {
            let emb = &embeddings[i * dim..(i + 1) * dim];
            let cid = centroid_ids[i] as usize;
            let centroid = &self.centroids_data[cid * dim..(cid + 1) * dim];
            for j in 0..dim {
                residuals[i * dim + j] = emb[j] - centroid[j];
            }
        }
        Ok(())
    }

    /// C++: `PlaidGlobalCentroids::Save` / `SaveToPtr`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        super::push_plaid_centroid_header(
            &mut out,
            self.embedding_dimension,
            self.nbits,
            self.n_centroids,
            self.quantizer.is_some(),
        );
        for v in &self.centroids_data {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in &self.centroid_norms_neg_half {
            out.extend_from_slice(&v.to_le_bytes());
        }
        if let Some(q) = &self.quantizer {
            out.extend_from_slice(&q.to_bytes());
        }
        out
    }

    /// C++: `PlaidGlobalCentroids::Load` / `LoadFromPtr`.
    pub fn from_bytes(
        embedding_dimension: u32,
        nbits: u32,
        colbertsar_mode: bool,
        bytes: &[u8],
    ) -> Result<(Self, usize)> {
        let mut this = Self::new(embedding_dimension, nbits, colbertsar_mode)?;
        let mut at = 0usize;
        let n_centroids = read_global_header(bytes, &mut at, embedding_dimension, nbits)?;
        this.n_centroids = n_centroids;
        let has_quantizer = read_global_quantizer_flag(bytes, &mut at)?;
        let count = this.n_centroids as usize * embedding_dimension as usize;
        let (centroids_data, centroid_norms) =
            read_global_float_arrays(bytes, &mut at, count, this.n_centroids as usize)?;
        this.centroids_data = centroids_data;
        this.centroid_norms_neg_half = centroid_norms;
        if has_quantizer {
            read_global_quantizer(&mut this, bytes, &mut at)?;
        }
        Ok((this, at))
    }

    /// C++: `PlaidGlobalCentroids::MemUsage`.    /// C++: `PlaidGlobalCentroids::MemUsage`.
    pub fn mem_usage(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.centroids_data.len() * 4
            + self.centroid_norms_neg_half.len() * 4
            + self.quantizer.as_ref().map_or(0, PlaidQuantizer::mem_usage)
    }
}

#[cfg(test)]
#[path = "centroids_tests_ut.rs"]
mod tests;
