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

//! The reference's EMVB search stages over a trained residual-PQ index.
//!
//! [`EmvbView`] borrows the persisted arrays of one EMVB segment (coarse
//! centroids, centroid assignments, the residual product quantizer and the
//! per-document layout) and runs the same three-stage search as the reference:
//!
//!   1. `find_candidate_docs` — per query token, keep the best `nprobe`
//!      centroids above `threshold_first`; their documents are the candidates.
//!   2. `compute_hit_frequency` — rank candidates by how many query tokens
//!      their embeddings' centroids cover (`n_doc_to_score`).
//!   3. `second_stage_filtering` — approximate MaxSim with the centroid inner
//!      products only (`out_second_stage`).
//!   4. `compute_topk_documents_selected` — refine with the residual PQ code
//!      and keep the top-k.
//!
//! C++: `EMVBIndex::GetQueryResult` / `EMVBSearch` (`src/storage/knn_index/
//! emvb/emvb_search_impl.cpp`).

/// Search options; the defaults mirror `PLAID_*` in
/// `src/common/default_values.cppm:154`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmvbSearchOptions {
    pub centroid_nprobe: usize,
    pub threshold_first: f32,
    pub n_doc_to_score: usize,
    pub out_second_stage: usize,
    pub threshold_final: f32,
}

/// Squared L2 distance used when training EMVB centroids and PQ codewords.
pub fn squared_l2(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// Borrows each document's token vectors as a slice.
pub fn borrowed_docs(docs: &[(u32, Vec<Vec<f32>>)]) -> Vec<(u32, &[Vec<f32>])> {
    docs.iter()
        .map(|(row, tokens)| (*row, tokens.as_slice()))
        .collect()
}

fn rank_score_desc(a: &(f32, u32), b: &(f32, u32)) -> std::cmp::Ordering {
    b.0.partial_cmp(&a.0)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then(a.1.cmp(&b.1))
}

impl EmvbSearchOptions {
    /// `PLAID_N_IVF_PROBE = 8`, `PLAID_CENTROID_SCORE_THRESHOLD = -0.1`,
    /// `PLAID_N_DOC_TO_SCORE_FACTOR = 100`, `PLAID_N_FULL_SCORES_FACTOR = 10`.
    pub fn for_topk(topk: usize) -> Self {
        Self {
            centroid_nprobe: 8,
            threshold_first: -0.1,
            n_doc_to_score: topk.saturating_mul(100),
            out_second_stage: topk.saturating_mul(10),
            threshold_final: 0.0,
        }
    }
}

impl Default for EmvbSearchOptions {
    fn default() -> Self {
        Self::for_topk(1)
    }
}

/// Optimised-product-quantisation rotation of the residual codebook.
///
/// C++: `OPQ` (`src/storage/knn_index/emvb/product_quantizer.cppm`) and
/// `OPQ::Train` (`product_quantizer_impl.cpp:150`). The reference multiplies
/// row vectors on the right, so the encoder maps `x -> x·R`, and
/// `GetIPDistanceTable` maps the query the same way (`R^T·q` in column form),
/// which leaves every inner product unchanged. `EMVBIndex` always builds an
/// OPQ (`emvb_index_impl.cpp:62`), never a plain PQ.
#[derive(Clone, Debug, PartialEq)]
pub struct OpqRotation {
    dims: usize,
    /// `dims * dims`, row-major, applied as `x·R`.
    matrix: Vec<f32>,
}

const MAX_OPQ_TRAIN_SAMPLE: usize = 2048;

impl OpqRotation {
    /// Heap for OPQ's sampled residuals, codebooks and SVD matrices.
    pub fn training_workspace_bytes(
        dims: usize,
        subspaces: usize,
        k: usize,
        tokens: usize,
    ) -> usize {
        let samples = tokens.min(MAX_OPQ_TRAIN_SAMPLE);
        let sample_row = dims
            .saturating_mul(4 * size_of::<f32>())
            .saturating_add(4 * size_of::<Vec<f32>>())
            .saturating_add(subspaces);
        let matrices = dims
            .saturating_mul(dims)
            .saturating_mul(6 * size_of::<f32>());
        let codebook = k.saturating_mul(dims).saturating_mul(2 * size_of::<f32>());
        samples
            .saturating_mul(sample_row)
            .saturating_add(matrices)
            .saturating_add(codebook)
            .saturating_add(k.saturating_mul(size_of::<usize>()))
    }

    pub fn identity(dims: usize) -> Self {
        let mut matrix = vec![0.0f32; dims * dims];
        for i in 0..dims {
            matrix[i * dims + i] = 1.0;
        }
        Self { dims, matrix }
    }

    pub fn dims(&self) -> usize {
        self.dims
    }

    pub fn matrix(&self) -> &[f32] {
        &self.matrix
    }

    pub fn is_identity(&self) -> bool {
        let dims = self.dims;
        self.matrix.len() == dims * dims
            && self.matrix.iter().enumerate().all(|(i, v)| {
                let diagonal = dims > 0 && i / dims == i % dims;
                *v == if diagonal { 1.0 } else { 0.0 }
            })
    }

    /// `OPQ::Train(embedding_data, embedding_num, iter_cnt)`.
    ///
    /// `residuals` are the `token - coarse centroid` vectors; `k` is the
    /// residual codebook size per subspace (`1 << residual_pq_subspace_bits`)
    /// and `iter_cnt` the k-means iteration budget the index trains with
    /// (`EMVBIndex::Train(..., 20)`). Returns the rotation the reference would
    /// store in `matrix_R_`.
    pub fn train(
        dims: usize,
        subspace_num: usize,
        k: usize,
        residuals: &[&[f32]],
        iter_cnt: usize,
    ) -> Self {
        if invalid_opq_train_args(dims, subspace_num, k, residuals) {
            return Self::identity(dims);
        }
        let Some((sample, k)) = opq_training_sample(residuals, dims, k) else {
            return Self::identity(dims);
        };
        let mut rotation = Self::identity(dims);
        // `loop_short` / `loop_middle` / `loop_long` from `OPQ::Train`
        // (`(iter_cnt + 1) / 2` there is `iter_cnt.div_ceil(2)`).
        let loop_short = 3.min(iter_cnt.div_ceil(2));
        let loop_middle = 3.max(iter_cnt.div_ceil(2));
        let loop_long = iter_cnt;
        let sub_dim = dims / subspace_num;
        let mut pq = ResidualPqModel::new(subspace_num, sub_dim, k.min(sample.len()));
        let mut transformed: Vec<Vec<f32>> = vec![Vec::with_capacity(dims); sample.len()];
        let mut codes = vec![0u8; sample.len() * subspace_num];
        let mut decoded = vec![0.0f32; sample.len() * dims];
        for i in 0..6 {
            let train_iter = if i < 3 {
                loop_short
            } else if i < 5 {
                loop_middle
            } else {
                loop_long
            };
            opq_train_iteration(
                &mut rotation,
                &sample,
                &mut pq,
                &mut transformed,
                &mut codes,
                &mut decoded,
                dims,
                subspace_num,
                train_iter,
            );
        }
        rotation
    }

    /// `x·R`; a row vector times the rotation    /// `x·R`; a row vector times the rotation, as `matrixA_multiply_matrixB_output_to_C`
    /// does for both `AddEmbeddings` and `GetIPDistanceTable`.
    pub fn rotate(&self, v: &[f32]) -> Vec<f32> {
        if self.matrix.len() != self.dims * self.dims {
            return v.to_vec();
        }
        mul_row(&self.matrix, self.dims, v)
    }

    /// `v·R` written into `out`, which must be `dims` long.
    ///
    /// The same mapping as [`Self::rotate`] without the per-vector allocation,
    /// so a caller rotating a whole segment can reuse one scratch vector.
    pub fn rotate_into(&self, v: &[f32], out: &mut [f32]) {
        if self.matrix.len() != self.dims * self.dims || out.len() < self.dims {
            let n = v.len().min(out.len());
            out[..n].copy_from_slice(&v[..n]);
            return;
        }
        let n = self.dims.min(v.len());
        for (col, slot) in out[..self.dims].iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for row in 0..n {
                acc += v[row] * self.matrix[row * self.dims + col];
            }
            *slot = acc;
        }
    }

    /// `OPQ::Save`'s trailing block: `dim * dim` raw `f32`s.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.matrix.len() * 4);
        for v in &self.matrix {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// `OPQ::Load`'s trailing block.
    pub fn from_bytes(dims: usize, bytes: &[u8]) -> Option<Self> {
        let n = dims.checked_mul(dims)?;
        if bytes.len() < n * 4 {
            return None;
        }
        let matrix = (0..n)
            .map(|i| f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect();
        Some(Self { dims, matrix })
    }
}

fn invalid_opq_train_args(
    dims: usize,
    subspace_num: usize,
    k: usize,
    residuals: &[&[f32]],
) -> bool {
    [
        dims == 0,
        subspace_num == 0,
        k < 2,
        !dims.is_multiple_of(subspace_num),
        residuals.is_empty(),
    ]
    .contains(&true)
}

fn opq_training_sample(
    residuals: &[&[f32]],
    dims: usize,
    k: usize,
) -> Option<(Vec<Vec<f32>>, usize)> {
    // The reference trains on a random sample (`GetKMeansCentroids` caps it
    // at `256 * k` points); a fixed stride keeps the build deterministic.
    // The codebook only has to expose the subspace variance while `R` is
    // being learnt — the persistent codebook is retrained at full rate on
    // the rotated residuals afterwards — so the sample and the k-means
    // width are also capped to bound the build cost.
    const MAX_KMEANS_WORK: usize = 3_000_000;
    let stride = residuals.len().div_ceil(MAX_OPQ_TRAIN_SAMPLE).max(1);
    let sample: Vec<&[f32]> = residuals.iter().step_by(stride).copied().collect();
    if sample.len() < 2 {
        return None;
    }
    let per_centroid = (sample.len() * dims).max(1);
    let k = k
        .min(sample.len())
        .min((MAX_KMEANS_WORK / per_centroid).max(2))
        .max(2);
    let sample: Vec<Vec<f32>> = sample
        .iter()
        .map(|r| {
            let mut v = r.to_vec();
            v.resize(dims, 0.0);
            v
        })
        .collect();
    Some((sample, k))
}

#[allow(clippy::too_many_arguments)]
fn opq_train_iteration(
    rotation: &mut OpqRotation,
    sample: &[Vec<f32>],
    pq: &mut ResidualPqModel,
    transformed: &mut [Vec<f32>],
    codes: &mut [u8],
    decoded: &mut [f32],
    dims: usize,
    subspace_num: usize,
    train_iter: usize,
) {
    // transformed = X·R
    for (dst, src) in transformed.iter_mut().zip(sample) {
        dst.clear();
        dst.extend_from_slice(&mul_row(&rotation.matrix, dims, src));
    }
    pq.train(transformed, train_iter);
    for (j, x) in transformed.iter().enumerate() {
        pq.encode(x, &mut codes[j * subspace_num..(j + 1) * subspace_num]);
        pq.decode(
            &codes[j * subspace_num..(j + 1) * subspace_num],
            &mut decoded[j * dims..(j + 1) * dims],
        );
    }
    // A = X^T · decoded, then A = U·S·V^T and R = U·V^T.
    let mut a = vec![0.0f32; dims * dims];
    accumulate_cross_covariance(sample, decoded, dims, &mut a);
    let mut u = vec![0.0f32; dims * dims];
    let mut v = vec![0.0f32; dims * dims];
    jacobi_svd(dims, &mut a, &mut u, &mut v);
    // R = U·V^T (either factor's sign is free, and flipping a column of
    // both leaves `U·S·V^T` invariant, hence `U·V^T` too).
    let mut next = vec![0.0f32; dims * dims];
    multiply_uv_transpose(&u, &v, dims, &mut next);
    rotation.matrix = next;
}

fn accumulate_cross_covariance(sample: &[Vec<f32>], decoded: &[f32], dims: usize, a: &mut [f32]) {
    for (src, dec) in sample.iter().zip(decoded.chunks_exact(dims)) {
        for row in 0..dims {
            let xi = src[row];
            if xi == 0.0 {
                continue;
            }
            for col in 0..dims {
                a[row * dims + col] += xi * dec[col];
            }
        }
    }
}

fn multiply_uv_transpose(u: &[f32], v: &[f32], dims: usize, next: &mut [f32]) {
    for row in 0..dims {
        for col in 0..dims {
            let mut acc = 0.0f32;
            for j in 0..dims {
                acc += u[row * dims + j] * v[col * dims + j];
            }
            next[row * dims + col] = acc;
        }
    }
}

fn argmax_centroid(row: &[f32]) -> usize {
    let mut argmax = 0usize;
    for c in 1..row.len() {
        if row[c] > row[argmax] {
            argmax = c;
        }
    }
    argmax
}

fn sort_centroids_by_score(filtered: &mut [usize], row: &[f32]) {
    filtered.sort_by(|&a, &b| {
        row[b]
            .partial_cmp(&row[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
}

/// `out = x·R` for a row vector `x`. C++: `matrixA_multiply_matrixB_output_to_C`.
fn mul_row(rotation: &[f32], dims: usize, x: &[f32]) -> Vec<f32> {
    let n = dims.min(x.len());
    let mut out = vec![0.0f32; dims];
    for (col, slot) in out.iter_mut().enumerate() {
        let mut acc = 0.0f32;
        for row in 0..n {
            acc += x[row] * rotation[row * dims + col];
        }
        *slot = acc;
    }
    out
}

/// Residual product quantizer used only while learning `R`.
///
/// C++: the `PQ` base of `OPQ` (`PQ::Train` / `PQ::EncodeEmbedding` /
/// `PQ::DecodeEmbedding`); a nearest-code lookup by inner product, which is the
/// same argmin the reference takes for L2.
struct ResidualPqModel {
    subspace_num: usize,
    sub_dim: usize,
    k: usize,
    /// `subspace_num * k * sub_dim`.
    centroids: Vec<f32>,
}

impl ResidualPqModel {
    fn new(subspace_num: usize, sub_dim: usize, k: usize) -> Self {
        Self {
            subspace_num,
            sub_dim,
            k: k.max(1),
            centroids: vec![0.0f32; subspace_num * k.max(1) * sub_dim],
        }
    }

    fn train(&mut self, data: &[Vec<f32>], iters: usize) {
        let (k, sub_dim) = (self.k, self.sub_dim);
        for sub in 0..self.subspace_num {
            let lo = sub * sub_dim;
            let base = sub * k * sub_dim;
            for c in 0..k {
                let idx = (c * data.len()) / k;
                let src = &data[idx.min(data.len() - 1)][lo..lo + sub_dim];
                self.centroids[base + c * sub_dim..base + (c + 1) * sub_dim].copy_from_slice(src);
            }
            let mut sums = vec![0.0f32; k * sub_dim];
            let mut counts = vec![0usize; k];
            for _ in 0..iters.max(1) {
                sums.fill(0.0);
                counts.fill(0);
                for x in data {
                    let part = &x[lo..lo + sub_dim];
                    let mut best = 0usize;
                    let mut best_d = f32::INFINITY;
                    for c in 0..k {
                        let d = squared_l2(
                            &self.centroids[base + c * sub_dim..base + (c + 1) * sub_dim],
                            part,
                        );
                        if d < best_d {
                            best_d = d;
                            best = c;
                        }
                    }
                    counts[best] += 1;
                    for (acc, v) in sums[best * sub_dim..(best + 1) * sub_dim]
                        .iter_mut()
                        .zip(part)
                    {
                        *acc += v;
                    }
                }
                for c in 0..k {
                    if counts[c] == 0 {
                        continue;
                    }
                    let inv = 1.0 / counts[c] as f32;
                    for i in 0..sub_dim {
                        self.centroids[base + c * sub_dim + i] = sums[c * sub_dim + i] * inv;
                    }
                }
            }
        }
    }

    fn encode(&self, x: &[f32], out: &mut [u8]) {
        for (sub, slot) in out.iter_mut().enumerate().take(self.subspace_num) {
            let lo = sub * self.sub_dim;
            let base = sub * self.k * self.sub_dim;
            let mut best = 0usize;
            let mut best_d = f32::INFINITY;
            for c in 0..self.k {
                let d = squared_l2(
                    &self.centroids[base + c * self.sub_dim..base + (c + 1) * self.sub_dim],
                    &x[lo..lo + self.sub_dim],
                );
                if d < best_d {
                    best_d = d;
                    best = c;
                }
            }
            *slot = best as u8;
        }
    }

    fn decode(&self, codes: &[u8], out: &mut [f32]) {
        for (sub, &code) in codes.iter().enumerate().take(self.subspace_num) {
            let lo = sub * self.sub_dim;
            let base = (sub * self.k + code as usize) * self.sub_dim;
            out[lo..lo + self.sub_dim].copy_from_slice(&self.centroids[base..base + self.sub_dim]);
        }
    }
}

/// C++: `Eigen::JacobiSVDSolve` (`third_party/eigen-3.4.0/JacobiSVD.h`), the
/// variant `EMVBSVDSolve` (`eigen_svd_impl.cpp`) calls: a two-sided Jacobi SVD
/// of a square matrix, `A = U·S·V^T`, without sorting the singular values.
/// Negative diagonal entries are folded into the matching column of `U` so the
/// singular values come out non-negative.
fn jacobi_svd(dim: usize, a: &mut [f32], u: &mut [f32], v: &mut [f32]) {
    let precision = 2.0 * f32::EPSILON;
    let consider_as_zero = f32::MIN_POSITIVE;
    let scale = a.iter().fold(0.0f32, |acc, x| acc.max(x.abs()));
    let scale = if scale == 0.0 { 1.0 } else { scale };
    if scale != 1.0 {
        for x in a.iter_mut() {
            *x /= scale;
        }
    }
    u.fill(0.0);
    v.fill(0.0);
    for i in 0..dim {
        u[i * dim + i] = 1.0;
        v[i * dim + i] = 1.0;
    }
    let mut max_diag = (0..dim).fold(0.0f32, |acc, i| acc.max(a[i * dim + i].abs()));
    let mut finished = false;
    while !finished {
        finished = true;
        for p in 1..dim {
            for q in 0..p {
                let threshold = consider_as_zero.max(precision * max_diag);
                if a[p * dim + q].abs() > threshold || a[q * dim + p].abs() > threshold {
                    finished = false;
                    let (j_left, j_right) = real_2x2_jacobi_svd(a, dim, p, q);
                    apply_on_the_left(a, dim, p, q, j_left);
                    apply_on_the_right(u, dim, p, q, j_left.transpose());
                    apply_on_the_right(a, dim, p, q, j_right);
                    apply_on_the_right(v, dim, p, q, j_right);
                    max_diag = max_diag.max(a[p * dim + p].abs()).max(a[q * dim + q].abs());
                }
            }
        }
    }
    // Make the diagonal (the singular values) non-negative by flipping `U`.
    let negative: Vec<usize> = (0..dim).filter(|&i| a[i * dim + i] < 0.0).collect();
    for col in negative {
        for row in 0..dim {
            u[row * dim + col] = -u[row * dim + col];
        }
    }
}

/// C++: `JacobiRotation`.
#[derive(Clone, Copy)]
struct JacobiRotation {
    c: f32,
    s: f32,
}

impl JacobiRotation {
    fn mul(self, other: Self) -> Self {
        Self {
            c: self.c * other.c - self.s * other.s,
            s: self.c * other.s + self.s * other.c,
        }
    }

    fn transpose(self) -> Self {
        Self {
            c: self.c,
            s: -self.s,
        }
    }
}

/// C++: `JacobiRotation::makeJacobi`.
fn make_jacobi(x: f32, y: f32, z: f32) -> JacobiRotation {
    let deno = 2.0 * y.abs();
    if deno < f32::MIN_POSITIVE {
        return JacobiRotation { c: 1.0, s: 0.0 };
    }
    let tau = (x - z) / deno;
    let w = (1.0 + tau * tau).sqrt();
    let t = 1.0 / if tau > 0.0 { tau + w } else { tau - w };
    let n = 1.0 / (1.0 + t * t).sqrt();
    let s = if y.is_sign_negative() { t * n } else { -t * n };
    JacobiRotation { c: n, s }
}

/// C++: `Matrix::applyOnTheLeft` — rotates rows `p` and `q` in place.
fn apply_on_the_left(a: &mut [f32], dim: usize, p: usize, q: usize, j: JacobiRotation) {
    if j.c == 1.0 && j.s == 0.0 {
        return;
    }
    for k in 0..dim {
        let x = a[p * dim + k];
        let y = a[q * dim + k];
        a[p * dim + k] = j.c * x + j.s * y;
        a[q * dim + k] = -j.s * x + j.c * y;
    }
}

/// C++: `Matrix::applyOnTheRight` — rotates columns `p` and `q` in place.
fn apply_on_the_right(a: &mut [f32], dim: usize, p: usize, q: usize, j: JacobiRotation) {
    let jt = j.transpose();
    if jt.c == 1.0 && jt.s == 0.0 {
        return;
    }
    for k in 0..dim {
        let x = a[k * dim + p];
        let y = a[k * dim + q];
        a[k * dim + p] = jt.c * x + jt.s * y;
        a[k * dim + q] = -jt.s * x + jt.c * y;
    }
}

/// C++: `internal::real_2x2_jacobi_svd` (`src/misc/RealSvd2x2.h`).
fn real_2x2_jacobi_svd(
    a: &[f32],
    dim: usize,
    p: usize,
    q: usize,
) -> (JacobiRotation, JacobiRotation) {
    let mut m = [
        a[p * dim + p],
        a[p * dim + q],
        a[q * dim + p],
        a[q * dim + q],
    ];
    let t = m[0] + m[3];
    let d = m[2] - m[1];
    let rot1 = if d.abs() < f32::MIN_POSITIVE {
        JacobiRotation { c: 1.0, s: 0.0 }
    } else {
        let u = t / d;
        let tmp = (1.0 + u * u).sqrt();
        JacobiRotation {
            c: u / tmp,
            s: 1.0 / tmp,
        }
    };
    apply_on_the_left(&mut m, 2, 0, 1, rot1);
    let j_right = make_jacobi(m[0], m[1], m[3]);
    let j_left = rot1.mul(j_right.transpose());
    (j_left, j_right)
}

/// A borrowed EMVB segment.
pub struct EmvbView<'a> {
    pub dims: usize,
    pub subspace_num: usize,
    pub sub_dim: usize,
    pub k: usize,
    /// Coarse centroids, `n_centroids * dims`.
    pub centroids: &'a [f32],
    /// Residual codebook, `subspace_num * k * sub_dim`.
    pub codebook: &'a [f32],
    /// One codeword per (embedding, subspace).
    pub codes: &'a [u8],
    /// Coarse centroid of every embedding.
    pub assignments: &'a [u32],
    pub doc_lens: &'a [u32],
    pub doc_segment_offsets: &'a [u32],
    /// Documents per coarse centroid (the reference's `centroids_to_docid_`).
    pub centroids_to_docid: &'a [Vec<u32>],
    /// `OPQ`'s `matrix_R_` (`dims * dims`, row-major). The residual codebook
    /// lives in the rotated space, so the query is rotated the same way before
    /// the residual inner products; the coarse-centroid scores stay unrotated,
    /// exactly as in `EMVBSearch`. An identity matrix is equivalent to `None`.
    pub rotation: Option<&'a [f32]>,
}

impl EmvbView<'_> {
    /// Workspace for centroid scores, token masks and residual lookup tables,
    /// plus candidate and score vectors that can grow to the document count.
    pub fn search_workspace_bytes(&self, tokens: usize) -> usize {
        let centroids = self.n_centroids();
        let tables = tokens
            .saturating_mul(
                centroids
                    .saturating_add(self.subspace_num.saturating_mul(self.k))
                    .saturating_add(self.dims),
            )
            .saturating_mul(4 * size_of::<f32>());
        let masks = centroids
            .saturating_mul(tokens.div_ceil(64))
            .saturating_mul(size_of::<u64>())
            .saturating_add(centroids.saturating_mul(4 * size_of::<Vec<u64>>()));
        let token_headers = tokens
            .saturating_mul(self.subspace_num.saturating_add(4))
            .saturating_mul(2 * size_of::<Vec<f32>>());
        tables
            .saturating_add(masks)
            .saturating_add(token_headers)
            .saturating_add(self.doc_lens.len().saturating_mul(16 * size_of::<u32>()))
    }

    fn n_centroids(&self) -> usize {
        if self.dims == 0 {
            0
        } else {
            self.centroids.len().checked_div(self.dims).unwrap_or(0)
        }
    }

    fn doc_offsets(&self) -> Vec<u32> {
        let mut offsets = Vec::with_capacity(self.doc_lens.len());
        let mut at = 0u32;
        for len in self.doc_lens {
            offsets.push(at);
            at += *len;
        }
        offsets
    }

    /// C++: `EMVBSearch::GetQueryResult`.
    ///
    /// Returns `(segment offset, score)` best-first.
    pub fn search(
        &self,
        query: &[Vec<f32>],
        top_n: usize,
        options: EmvbSearchOptions,
    ) -> Vec<(u32, f32)> {
        self.search_filtered(query, top_n, options, &|_| true)
    }

    /// [`Self::search`] with the reference's `Bitmask`.
    ///
    /// `keep` sees a **dense document id** (the internal `0..n_docs` the caller
    /// maps back with its own row list) and decides whether the document may
    /// take part at all. It runs where the reference runs
    /// `candidate_docs_filtered` (`emvb_search_impl.cpp:397-417`): after the
    /// centroid probe, **before** `compute_hit_frequency`, `second_stage_filtering`
    /// and the `k` cut. A rejected document therefore never occupies a result
    /// slot, which is what makes the answer hold `top_n` *live* rows whenever
    /// they exist - filtering after the cut returned fewer rows than the exact
    /// scan for the same query.
    pub fn search_filtered(
        &self,
        query: &[Vec<f32>],
        top_n: usize,
        options: EmvbSearchOptions,
        keep: &dyn Fn(usize) -> bool,
    ) -> Vec<(u32, f32)> {
        if self.search_inputs_empty(query, top_n) {
            return Vec::new();
        }
        let dims = self.dims;
        let n_centroids = self.n_centroids();
        let n_docs = self.doc_lens.len();
        let doc_offsets = self.doc_offsets();

        // Stage 1a: `q_t · centroid_c` for every query token.
        let scores = self.stage1_token_scores(query, dims, n_centroids);

        // Stage 1b: `find_candidate_docs`.
        let (selected, masks) = self.select_probe_centroids(&scores, n_centroids, options);

        // Candidate documents: the union of the selected centroids' doc lists,
        // minus everything `keep` rejects - the filter runs here, on the
        // candidates, so the stages below only ever rank live documents.
        let candidates = self.candidate_docs(&selected, n_centroids, n_docs, keep);

        // Stage 2: `compute_hit_frequency`.
        let n_doc_to_score = options.n_doc_to_score.max(top_n);
        let scored_docs =
            self.hit_frequency_shortlist(candidates, n_doc_to_score, &doc_offsets, &masks);

        // Stage 3: `second_stage_filtering` — MaxSim over centroid scores.
        let out_second_stage = options.out_second_stage.max(top_n);
        let stage2 =
            self.second_stage_scores(&scored_docs, &doc_offsets, &scores, out_second_stage);

        // Stage 4: `compute_topk_documents_selected` — residual-PQ refine.
        self.refine_scores(query, &stage2, &doc_offsets, &scores, options, top_n)
    }

    fn search_inputs_empty(&self, query: &[Vec<f32>], top_n: usize) -> bool {
        [
            top_n == 0,
            self.doc_lens.is_empty(),
            query.is_empty(),
            self.n_centroids() == 0,
        ]
        .contains(&true)
    }

    fn stage1_token_scores(
        &self,
        query: &[Vec<f32>],
        dims: usize,
        n_centroids: usize,
    ) -> Vec<Vec<f32>> {
        let mut scores: Vec<Vec<f32>> = Vec::with_capacity(query.len());
        for q in query {
            let mut row = vec![f32::NEG_INFINITY; n_centroids];
            if q.len() == dims {
                for (c, score) in row.iter_mut().enumerate() {
                    let base = c * dims;
                    *score = q
                        .iter()
                        .zip(&self.centroids[base..base + dims])
                        .map(|(a, b)| a * b)
                        .sum();
                }
            }
            scores.push(row);
        }
        scores
    }

    fn select_probe_centroids(
        &self,
        scores: &[Vec<f32>],
        n_centroids: usize,
        options: EmvbSearchOptions,
    ) -> (Vec<Vec<u32>>, Vec<Vec<u64>>) {
        let nqt = scores.len();
        let nprobe = options.centroid_nprobe.clamp(1, n_centroids);
        let words = nqt.div_ceil(64);
        let mut masks = vec![vec![0u64; words]; n_centroids];
        let mut selected: Vec<Vec<u32>> = Vec::with_capacity(nqt);
        for (qt, row) in scores.iter().enumerate() {
            let mut filtered: Vec<usize> = (0..n_centroids)
                .filter(|&c| row[c] >= options.threshold_first)
                .collect();
            if filtered.is_empty() {
                // No centroid passes the threshold: take the closest one.
                let argmax = argmax_centroid(row);
                selected.push(vec![argmax as u32]);
            } else {
                if filtered.len() > nprobe {
                    sort_centroids_by_score(&mut filtered, row);
                    filtered.truncate(nprobe);
                }
                selected.push(filtered.into_iter().map(|c| c as u32).collect());
            }
            for &c in selected.last().expect("just pushed") {
                masks[c as usize][qt / 64] |= 1u64 << (qt % 64);
            }
        }
        (selected, masks)
    }

    fn candidate_docs(
        &self,
        selected: &[Vec<u32>],
        n_centroids: usize,
        n_docs: usize,
        keep: &dyn Fn(usize) -> bool,
    ) -> Vec<u32> {
        let mut seen_centroid = vec![false; n_centroids];
        let mut seen_doc = vec![false; n_docs];
        let mut candidates: Vec<u32> = Vec::new();
        for qsel in selected {
            for &c in qsel {
                let c = c as usize;
                if seen_centroid[c] {
                    continue;
                }
                seen_centroid[c] = true;
                if let Some(docs) = self.centroids_to_docid.get(c) {
                    for &doc in docs {
                        let doc = doc as usize;
                        if doc < n_docs && !seen_doc[doc] && keep(doc) {
                            seen_doc[doc] = true;
                            candidates.push(doc as u32);
                        }
                    }
                }
            }
        }
        candidates
    }

    fn hit_frequency_shortlist(
        &self,
        candidates: Vec<u32>,
        n_doc_to_score: usize,
        doc_offsets: &[u32],
        masks: &[Vec<u64>],
    ) -> Vec<u32> {
        if candidates.len() <= n_doc_to_score {
            return candidates;
        }
        let mut hits: Vec<(u32, u32)> = candidates
            .iter()
            .map(|&doc| (self.query_token_hits(doc as usize, doc_offsets, masks), doc))
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        hits.truncate(n_doc_to_score);
        hits.into_iter().map(|(_, doc)| doc).collect()
    }

    fn second_stage_scores(
        &self,
        scored_docs: &[u32],
        doc_offsets: &[u32],
        scores: &[Vec<f32>],
        out_second_stage: usize,
    ) -> Vec<(f32, u32)> {
        let mut stage2: Vec<(f32, u32)> = scored_docs
            .iter()
            .map(|&doc| (self.centroid_maxsim(doc as usize, doc_offsets, scores), doc))
            .collect();
        stage2.sort_by(rank_score_desc);
        stage2.truncate(out_second_stage);
        stage2
    }

    fn refine_scores(
        &self,
        query: &[Vec<f32>],
        stage2: &[(f32, u32)],
        doc_offsets: &[u32],
        scores: &[Vec<f32>],
        options: EmvbSearchOptions,
        top_n: usize,
    ) -> Vec<(u32, f32)> {
        let table = self.ip_table(query);
        let mut refined: Vec<(f32, u32)> = stage2
            .iter()
            .map(|&(_, doc)| {
                (
                    self.residual_maxsim(doc as usize, doc_offsets, scores, &table, options),
                    doc,
                )
            })
            .collect();
        refined.sort_by(rank_score_desc);
        refined.truncate(top_n);
        refined
            .into_iter()
            .map(|(score, doc)| {
                (
                    self.doc_segment_offsets
                        .get(doc as usize)
                        .copied()
                        .unwrap_or(doc),
                    score,
                )
            })
            .collect()
    }

    /// Number of distinct query tokens covered by the centroids of a document's    /// Number of distinct query tokens covered by the centroids of a document's
    /// embeddings (`compute_hit_frequency`'s `mask.count()`).
    fn query_token_hits(&self, doc: usize, offsets: &[u32], masks: &[Vec<u64>]) -> u32 {
        let len = self.doc_lens[doc] as usize;
        let start = offsets[doc] as usize;
        let words = masks.first().map(Vec::len).unwrap_or(0);
        let mut mask = vec![0u64; words];
        for e in start..start + len {
            let Some(&c) = self.assignments.get(e) else {
                break;
            };
            if let Some(m) = masks.get(c as usize) {
                for (acc, w) in mask.iter_mut().zip(m) {
                    *acc |= *w;
                }
            }
        }
        mask.iter().map(|w| w.count_ones()).sum()
    }

    /// `second_stage_filtering`: `sum_qt max_j score[qt][centroid(embedding_j)]`.
    fn centroid_maxsim(&self, doc: usize, offsets: &[u32], scores: &[Vec<f32>]) -> f32 {
        let len = self.doc_lens[doc] as usize;
        let start = offsets[doc] as usize;
        let mut total = 0.0f32;
        for row in scores {
            let mut best = f32::NEG_INFINITY;
            for e in start..start + len {
                let Some(&c) = self.assignments.get(e) else {
                    break;
                };
                if let Some(&s) = row.get(c as usize) {
                    if s > best {
                        best = s;
                    }
                }
            }
            if best != f32::NEG_INFINITY {
                total += best;
            }
        }
        total
    }

    /// `EMVBProductQuantizer::GetIPDistanceTable`: `table[qt][sub][code]`.
    ///
    /// `OPQ::GetIPDistanceTable` rotates the query first (`R^T·q` in column
    /// form, i.e. `q·R` for the row vectors used throughout this module); the
    /// codebook was trained on rotated residuals, so without the rotation the
    /// residual scores are meaningless.
    fn ip_table(&self, query: &[Vec<f32>]) -> Vec<Vec<Vec<f32>>> {
        let sn = self.subspace_num;
        let rotated: Option<Vec<Vec<f32>>> = self
            .rotation
            .filter(|r| r.len() == self.dims * self.dims)
            .map(|r| query.iter().map(|q| mul_row(r, self.dims, q)).collect());
        let query = rotated.as_deref().unwrap_or(query);
        let mut table = Vec::with_capacity(query.len());
        for q in query {
            let mut per_sub = Vec::with_capacity(sn);
            for sub in 0..sn {
                let lo = sub * self.sub_dim;
                let hi = (lo + self.sub_dim).min(self.dims);
                let mut row = vec![0.0f32; self.k];
                if lo < self.dims && q.len() == self.dims {
                    for (code, slot) in row.iter_mut().enumerate() {
                        let base = (sub * self.k + code) * self.sub_dim;
                        *slot = q[lo..hi]
                            .iter()
                            .zip(&self.codebook[base..base + (hi - lo)])
                            .map(|(a, b)| a * b)
                            .sum();
                    }
                }
                per_sub.push(row);
            }
            table.push(per_sub);
        }
        table
    }

    fn pq_ip(&self, table: &[Vec<Vec<f32>>], embedding: usize, qt: usize) -> f32 {
        let mut sum = 0.0f32;
        for sub in 0..self.subspace_num {
            let Some(&code) = self.codes.get(embedding * self.subspace_num + sub) else {
                break;
            };
            if let Some(&v) = table
                .get(qt)
                .and_then(|t| t.get(sub))
                .and_then(|r| r.get(code as usize))
            {
                sum += v;
            }
        }
        sum
    }

    /// `compute_topk_documents_selected`: per query token keep the best
    /// embedding score (centroid IP + residual PQ), then sum over tokens.
    fn residual_maxsim(
        &self,
        doc: usize,
        offsets: &[u32],
        scores: &[Vec<f32>],
        table: &[Vec<Vec<f32>>],
        options: EmvbSearchOptions,
    ) -> f32 {
        let len = self.doc_lens[doc] as usize;
        let start = offsets[doc] as usize;
        let mut total = 0.0f32;
        for (qt, row) in scores.iter().enumerate() {
            let mut eligible = Vec::new();
            let mut best = f32::NEG_INFINITY;
            for e in start..start + len {
                let Some(&c) = self.assignments.get(e) else {
                    break;
                };
                let centroid = row.get(c as usize).copied().unwrap_or(f32::NEG_INFINITY);
                if centroid >= options.threshold_final {
                    eligible.push((e, centroid));
                }
            }
            if eligible.is_empty() {
                // `filter_scores_output_ids` left nothing: exhaustive refine.
                for e in start..start + len {
                    let Some(&c) = self.assignments.get(e) else {
                        break;
                    };
                    let centroid = row.get(c as usize).copied().unwrap_or(0.0);
                    let s = centroid + self.pq_ip(table, e, qt);
                    if s > best {
                        best = s;
                    }
                }
            } else {
                for (e, centroid) in eligible {
                    let s = centroid + self.pq_ip(table, e, qt);
                    if s > best {
                        best = s;
                    }
                }
            }
            if best != f32::NEG_INFINITY {
                total += best;
            }
        }
        total
    }
}

#[cfg(test)]
#[path = "emvb_tests_ut.rs"]
mod tests;
