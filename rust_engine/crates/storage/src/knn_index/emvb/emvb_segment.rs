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

//! Multi-vector segment in the reference's EMVB layout.
//!
//! Mirrors `EMVBIndex::SaveIndexInner` (`emvb_index_impl.cpp:598`):
//!
//! ```text
//! u32 magic "EMVB" (0x454D5642), u32 version 1
//! u32 start_segment_offset, u32 embedding_dimension
//! u32 residual_pq_subspace_num, u32 residual_pq_subspace_bits
//! u32 n_centroids
//! u32 count + f32[] centroids_data
//! u32 count + f32[] centroid_norms_neg_half
//! u32 n_docs, u32 n_total_embeddings
//! u32 n + u32[] doc_lens
//! u32 n + u32[] doc_segment_offsets
//! u32 n + u32[] doc_offsets
//! u32 n + u32[] centroid_id_assignments
//! per centroid: u32 count + u32[] doc ids
//! PQ: (no subspaces) u32 0 encoded embeddings, u32 0 next id,
//!     f32[dim * dim] OPQ rotation matrix R
//! ```
//!
//! The residual product quantizer is written the way `OPQ::Save` writes it:
//! per-subspace centroids, the `-0.5*||c||` table, one code per embedding and
//! the trailing `matrix_R_` block. `R` is trained exactly like
//! `OPQ::Train` (`product_quantizer_impl.cpp:150`, six rounds of
//! k-means + two-sided Jacobi SVD, see
//! `index::emvb::OpqRotation`), the residuals are rotated before they
//! are quantised, and the query is rotated the same way at search time.
//! `EMVBIndex` always builds an OPQ (`emvb_index_impl.cpp:62`), never a plain
//! PQ, so an identity rotation here would make the chunk unscorable.

use std::path::Path;

use crate::mapped::MappedFile;

use index::emvb::OpqRotation;

use crate::format::FormatError;

const EMVB_MAGIC: u32 = 0x454D_5642;
const EMVB_VERSION: u32 = 1;

/// Coarse centroids: k-means over every token of the segment.
fn coarse_centroids(dims: usize, tokens: &[&[f32]], k: usize) -> Vec<f32> {
    let k = k.max(1);
    let mut centroids = vec![0.0f32; k * dims];
    for (c, chunk) in centroids.chunks_exact_mut(dims).enumerate() {
        let idx = (c * tokens.len()) / k;
        if let Some(t) = tokens.get(idx.min(tokens.len().saturating_sub(1))) {
            let n = chunk.len().min(t.len());
            chunk[..n].copy_from_slice(&t[..n]);
        }
    }
    for _ in 0..8 {
        let mut sums = vec![0.0f32; k * dims];
        let mut counts = vec![0usize; k];
        for t in tokens {
            let mut best = 0usize;
            let mut best_d = f32::INFINITY;
            for c in 0..k {
                let base = c * dims;
                let d: f32 = (0..dims.min(t.len()))
                    .map(|i| (centroids[base + i] - t[i]).powi(2))
                    .sum();
                if d < best_d {
                    best_d = d;
                    best = c;
                }
            }
            counts[best] += 1;
            let base = best * dims;
            for i in 0..dims.min(t.len()) {
                sums[base + i] += t[i];
            }
        }
        for (c, &count) in counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let base = c * dims;
            for i in 0..dims {
                centroids[base + i] = sums[base + i] / count as f32;
            }
        }
    }
    centroids
}

fn nearest(centroids: &[f32], dims: usize, token: &[f32]) -> u32 {
    let mut best = 0u32;
    let mut best_d = f32::INFINITY;
    for c in 0..centroids.len() / dims {
        let base = c * dims;
        let d: f32 = (0..dims.min(token.len()))
            .map(|i| (centroids[base + i] - token[i]).powi(2))
            .sum();
        if d < best_d {
            best_d = d;
            best = c as u32;
        }
    }
    best
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32s(out: &mut Vec<u8>, vs: &[u32]) {
    push_u32(out, vs.len() as u32);
    for v in vs {
        push_u32(out, *v);
    }
}

fn push_f32s(out: &mut Vec<u8>, vs: &[f32]) {
    push_u32(out, vs.len() as u32);
    for v in vs {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn emvb_u32_at(m: &[u8], o: usize) -> Option<u32> {
    m.get(o..o + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn emvb_f32_vec(m: &[u8], at: usize, count: usize) -> Option<Vec<f32>> {
    if m.len() < at + count * 4 {
        return None;
    }
    Some(
        (0..count)
            .map(|i| f32::from_le_bytes(m[at + i * 4..at + i * 4 + 4].try_into().unwrap()))
            .collect(),
    )
}

fn emvb_u32_vec(m: &[u8], o: usize) -> Option<(Vec<u32>, usize)> {
    let n = emvb_u32_at(m, o)? as usize;
    if m.len() < o + 4 + n * 4 {
        return None;
    }
    let values = (0..n)
        .map(|i| u32::from_le_bytes(m[o + 4 + i * 4..o + 8 + i * 4].try_into().unwrap()))
        .collect();
    Some((values, o + 4 + n * 4))
}

fn emvb_read_codes(m: &[u8], at: usize, sn: usize) -> Option<(Vec<u8>, usize)> {
    let code_len = emvb_u32_at(m, at)? as usize;
    let start = at + 4;
    let code_bytes = code_len * sn;
    if m.len() < start + code_bytes {
        return None;
    }
    Some((m[start..start + code_bytes].to_vec(), start + code_bytes))
}

fn emvb_read_rotation(m: &[u8], at: usize, dims: usize) -> Option<Vec<f32>> {
    if m.len() < at + 4 {
        return None;
    }
    emvb_f32_vec(m, at + 4, dims * dims)
}

fn build_centroids_to_docid(
    doc_lens: &[u32],
    assignments: &[u32],
    centroids_to_docid: &mut [Vec<u32>],
) {
    let mut offset = 0u32;
    for (doc, &len) in doc_lens.iter().enumerate() {
        for e in offset..offset + len {
            if let Some(&c) = assignments.get(e as usize) {
                if let Some(list) = centroids_to_docid.get_mut(c as usize) {
                    list.push(doc as u32);
                }
            }
        }
        offset += len;
    }
}

/// Residual product quantizer (`PQ::Save` / `OPQ::Save`): per-subspace
/// centroids over `(token - coarse centroid)·R`, their `-0.5 * norm` table and
/// one code per embedding. `R` is the trained `matrix_R_`; the encoded data
/// only makes sense in the rotated space.
struct ResidualPq {
    subspace_num: usize,
    bits: u32,
    centroids: Vec<f32>,
    norms: Vec<f32>,
    codes: Vec<Vec<u8>>,
}

fn train_residual_pq(
    dims: usize,
    subspace_num: usize,
    bits: u32,
    mut residuals: Vec<Vec<f32>>,
    rotation: &OpqRotation,
) -> ResidualPq {
    // `subspace_num` must divide `dims`. The reference's `GetEMVBOPQ` rejects
    // anything else with an unrecoverable error, and the DDL accepts it, so
    // the only place the combination can arrive is a build - `TENSOR(FLOAT,4)`
    // with `pq_subspace_num = 8` is exactly what
    // `test_multiple_index_types_parallel` creates.
    //
    // Without this the split below runs out of coordinates: `width` is
    // `dims.div_ceil(subspace_num)` = 1, so subspace 5 has `lo = 5 > hi = 4`
    // and `sub_dim = hi - lo` **underflows** a `usize`. The codebook then
    // reserves a nonsense capacity (the `capacity overflow` panic seen in
    // `build_emvb_with`) or slices out of bounds. Clamping costs this build a
    // coarser quantizer, which is what a dimension that cannot be split evenly
    // can have; refusing to build would lose the index the DDL accepted.
    let subspace_num = subspace_num.max(1).min(dims.max(1));
    let width = dims.div_ceil(subspace_num);
    let k = 1usize << bits.min(8);
    // `OPQ::AddEmbeddings` / `OPQ::Train`: quantize `x·R`, not `x`. Rotated in
    // place through one scratch vector: collecting a rotated copy per residual
    // doubled this phase's heap (a 64 MiB segment paid another 64 MiB here).
    rotate_residuals(&mut residuals, rotation, dims);
    let mut centroids = Vec::with_capacity(subspace_num * k * width);
    let mut norms = Vec::with_capacity(subspace_num * k);
    // Sample so training stays bounded on large segments.
    let sample: Vec<&Vec<f32>> = residuals
        .iter()
        .step_by((residuals.len() / 4096).max(1))
        .collect();
    for sub in 0..subspace_num {
        let lo = sub * width;
        let hi = (lo + width).min(dims);
        let sub_dim = hi - lo;
        let mut cs = vec![0.0f32; k * sub_dim];
        seed_subspace_codebook(&mut cs, &sample, lo, sub_dim, k);
        train_subspace_codebook(&sample, lo, hi, k, sub_dim, &mut cs);
        for c in 0..k {
            let norm: f32 = cs[c * sub_dim..(c + 1) * sub_dim]
                .iter()
                .map(|x| x * x)
                .sum::<f32>()
                .sqrt();
            norms.push(-0.5 * norm);
        }
        centroids.extend_from_slice(&cs);
    }
    // Encode every embedding.
    let codes = encode_residual_codes(&residuals, subspace_num, width, dims, k, &centroids);
    ResidualPq {
        subspace_num,
        bits,
        centroids,
        norms,
        codes,
    }
}

fn rotate_residuals(residuals: &mut [Vec<f32>], rotation: &OpqRotation, dims: usize) {
    let mut scratch = vec![0.0f32; dims];
    for r in residuals {
        if r.len() == dims {
            rotation.rotate_into(r, &mut scratch);
            r.copy_from_slice(&scratch);
        } else {
            *r = rotation.rotate(r);
        }
    }
}

fn seed_subspace_codebook(
    cs: &mut [f32],
    sample: &[&Vec<f32>],
    lo: usize,
    sub_dim: usize,
    k: usize,
) {
    for c in 0..k {
        let t = sample.get((c * sample.len()) / k.max(1)).copied();
        if let Some(t) = t {
            let n = sub_dim.min(t.len().saturating_sub(lo));
            cs[c * sub_dim..c * sub_dim + n].copy_from_slice(&t[lo..lo + n]);
        }
    }
}

fn train_subspace_codebook(
    sample: &[&Vec<f32>],
    lo: usize,
    hi: usize,
    k: usize,
    sub_dim: usize,
    cs: &mut [f32],
) {
    for _ in 0..4 {
        let mut sums = vec![0.0f32; k * sub_dim];
        let mut counts = vec![0usize; k];
        for t in sample {
            if lo >= t.len() {
                continue;
            }
            let v = &t[lo..hi.min(t.len())];
            let mut best = 0usize;
            let mut best_d = f32::INFINITY;
            for c in 0..k {
                let d: f32 = cs[c * sub_dim..c * sub_dim + v.len()]
                    .iter()
                    .zip(v)
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum();
                if d < best_d {
                    best_d = d;
                    best = c;
                }
            }
            counts[best] += 1;
            for (acc, x) in sums[best * sub_dim..best * sub_dim + v.len()]
                .iter_mut()
                .zip(v)
            {
                *acc += x;
            }
        }
        for (c, &count) in counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            for i in 0..sub_dim {
                cs[c * sub_dim + i] = sums[c * sub_dim + i] / count as f32;
            }
        }
    }
}

fn encode_residual_codes(
    residuals: &[Vec<f32>],
    subspace_num: usize,
    width: usize,
    dims: usize,
    k: usize,
    centroids: &[f32],
) -> Vec<Vec<u8>> {
    let mut codes = Vec::with_capacity(residuals.len());
    for r in residuals {
        let mut code = Vec::with_capacity(subspace_num);
        for sub in 0..subspace_num {
            let lo = sub * width;
            let hi = (lo + width).min(dims);
            let sub_dim = hi - lo;
            let v = if lo < r.len() {
                &r[lo..hi.min(r.len())]
            } else {
                &[][..]
            };
            let mut best = 0u8;
            let mut best_d = f32::INFINITY;
            for c in 0..k {
                let base = (sub * k + c) * sub_dim;
                let d: f32 = centroids[base..base + sub_dim]
                    .iter()
                    .zip(v)
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum();
                if d < best_d {
                    best_d = d;
                    best = c as u8;
                }
            }
            code.push(best);
        }
        codes.push(code);
    }
    codes
}

/// Encodes one multi-vector segment. `docs` are `(row offset, tokens)` in row
/// order.
pub fn encode_emvb(
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, Vec<Vec<f32>>)],
) -> Vec<u8> {
    let refs: Vec<(u32, &[Vec<f32>])> = docs
        .iter()
        .map(|(row, tokens)| (*row, tokens.as_slice()))
        .collect();
    encode_emvb_refs(dims, start_segment_offset, &refs)
}

/// The EMVB arrays of one segment, before serialization.
pub struct EmvbData {
    pub start_segment_offset: u32,
    pub dims: usize,
    pub subspace_num: usize,
    pub subspace_bits: u32,
    pub n_centroids: usize,
    pub centroids: Vec<f32>,
    /// `-0.5 * ||centroid||`, the reference's `centroid_norms_neg_half_`.
    pub centroid_norms: Vec<f32>,
    /// Residual-PQ codeword norms, `subspace_num * k`.
    pub pq_norms: Vec<f32>,
    pub doc_lens: Vec<u32>,
    pub doc_segment_offsets: Vec<u32>,
    pub doc_offsets: Vec<u32>,
    pub assignments: Vec<u32>,
    pub centroids_to_docid: Vec<Vec<u32>>,
    pub codebook: Vec<f32>,
    pub codes: Vec<u8>,
    /// OPQ `matrix_R_`, `dims * dims` row-major (`OPQ::Save`'s last block).
    pub rotation: Vec<f32>,
}

impl EmvbData {
    /// A borrowed view for `EMVBIndex::GetQueryResult`.
    pub fn view(&self) -> index::emvb::EmvbView<'_> {
        index::emvb::EmvbView {
            dims: self.dims,
            subspace_num: self.subspace_num,
            sub_dim: self.dims.div_ceil(self.subspace_num.max(1)),
            k: 1usize << self.subspace_bits.min(8),
            centroids: &self.centroids,
            codebook: &self.codebook,
            codes: &self.codes,
            assignments: &self.assignments,
            doc_lens: &self.doc_lens,
            doc_segment_offsets: &self.doc_segment_offsets,
            centroids_to_docid: &self.centroids_to_docid,
            rotation: Some(&self.rotation),
        }
    }

    /// `EMVBIndex::SaveIndexInner` + `PQ::Save`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, EMVB_MAGIC);
        push_u32(&mut out, EMVB_VERSION);
        push_u32(&mut out, self.start_segment_offset);
        push_u32(&mut out, self.dims as u32);
        push_u32(&mut out, self.subspace_num as u32);
        push_u32(&mut out, self.subspace_bits);
        push_u32(&mut out, self.n_centroids as u32);
        push_f32s(&mut out, &self.centroids);
        push_f32s(&mut out, &self.centroid_norms);
        push_u32(&mut out, self.doc_lens.len() as u32);
        // One code per embedding per subspace.
        push_u32(
            &mut out,
            (self.codes.len() / self.subspace_num.max(1)) as u32,
        );
        push_u32s(&mut out, &self.doc_lens);
        push_u32s(&mut out, &self.doc_segment_offsets);
        push_u32s(&mut out, &self.doc_offsets);
        push_u32s(&mut out, &self.assignments);
        for list in &self.centroids_to_docid {
            push_u32s(&mut out, list);
        }
        // Residual PQ (`PQ::Save` / `OPQ::Save`): per-subspace centroids, their
        // -0.5*norm table, the codes, `next_embedding_id` and the OPQ rotation.
        let sub_dim = self.dims.div_ceil(self.subspace_num.max(1));
        let k = 1usize << self.subspace_bits.min(8);
        for sub in 0..self.subspace_num {
            let base = sub * k * sub_dim;
            for v in &self.codebook[base..base + k * sub_dim] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for v in &self.pq_norms {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let n_embeddings = self.codes.len() / self.subspace_num.max(1);
        push_u32(&mut out, n_embeddings as u32);
        out.extend_from_slice(&self.codes);
        push_u32(&mut out, n_embeddings as u32); // next_embedding_id
                                                 // `OPQ::Save`: `matrix_R_`, `dim * dim` f32s.
        for v in &self.rotation {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }
}

fn default_subspaces(dims: usize) -> usize {
    if dims.is_multiple_of(8) {
        8
    } else {
        1
    }
}

fn coarse_centroid_count(tokens: usize) -> usize {
    let sqrt = (tokens as f64).sqrt() as usize;
    (sqrt.min(tokens / 32).saturating_add(7) & !7).max(8)
}

/// Workspace for building an inferred EMVB index during a query, including
/// the finished index while its residuals and training tables are still live.
pub fn build_emvb_workspace_bytes(dims: usize, documents: usize, tokens: usize) -> usize {
    let subspaces = default_subspaces(dims);
    let codewords = 256usize;
    let centroids = coarse_centroid_count(tokens);
    let per_token = dims
        .saturating_mul(size_of::<f32>())
        // Residual header, borrowed input and training sample, coarse postings,
        // and the per-embedding and flattened PQ codes.
        .saturating_add(4 * size_of::<Vec<f32>>())
        .saturating_add(4 * size_of::<u32>())
        .saturating_add(2 * subspaces);
    let per_doc = size_of::<[u64; 8]>();
    let coarse = centroids
        .saturating_mul(dims)
        .saturating_mul(2 * size_of::<f32>())
        .saturating_add(centroids.saturating_mul(2 * size_of::<Vec<u32>>()));
    let pq = codewords
        .saturating_mul(dims.saturating_add(subspaces))
        .saturating_mul(4 * size_of::<f32>());
    tokens
        .saturating_mul(per_token)
        .saturating_add(documents.saturating_mul(per_doc))
        .saturating_add(coarse)
        .saturating_add(pq)
        .saturating_add(OpqRotation::training_workspace_bytes(
            dims, subspaces, codewords, tokens,
        ))
}

/// Builds the EMVB arrays for one segment (`EMVBIndex::Train` + `AddOneDocEmbeddings`).
pub fn build_emvb(dims: usize, start_segment_offset: u32, docs: &[(u32, &[Vec<f32>])]) -> EmvbData {
    // The reference has no defaults (`CREATE INDEX … USING EMVB` must name
    // both), so the inference below only serves callers without an index
    // definition.
    let subspace_num = default_subspaces(dims);
    build_emvb_with(dims, start_segment_offset, docs, subspace_num, 8)
}

/// Like [`build_emvb`] but with the index's `pq_subspace_num` /
/// `pq_subspace_bits`.
pub fn build_emvb_with(
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, &[Vec<f32>])],
    subspace_num: usize,
    subspace_bits: u32,
) -> EmvbData {
    let tokens: Vec<&[f32]> = docs
        .iter()
        .flat_map(|(_, t)| t.iter().map(|v| v.as_slice()))
        .collect();
    // `EMVBIndex::BuildEMVBIndex`: `min(sqrt(n), n / 32)` rounded **up** to a
    // multiple of 8 (`emvb_index_impl.cpp:152-157`).
    let n_centroids = coarse_centroid_count(tokens.len());
    let centroids = coarse_centroids(dims, &tokens, n_centroids);
    let mut centroid_norms = Vec::with_capacity(n_centroids);
    for c in 0..n_centroids {
        let base = c * dims;
        let norm: f32 = (0..dims)
            .map(|i| centroids[base + i].powi(2))
            .sum::<f32>()
            .sqrt();
        centroid_norms.push(-0.5 * norm);
    }

    let mut doc_lens = Vec::with_capacity(docs.len());
    let mut doc_segment_offsets = Vec::with_capacity(docs.len());
    let mut doc_offsets = Vec::with_capacity(docs.len());
    let mut assignments: Vec<u32> = Vec::with_capacity(tokens.len());
    let mut centroids_to_docid: Vec<Vec<u32>> = vec![Vec::new(); n_centroids];
    let mut offset = 0u32;
    for (doc_id, (row, toks)) in docs.iter().enumerate() {
        doc_lens.push(toks.len() as u32);
        doc_segment_offsets.push(*row);
        doc_offsets.push(offset);
        for t in *toks {
            let c = nearest(&centroids, dims, t);
            assignments.push(c);
            centroids_to_docid[c as usize].push(doc_id as u32);
            offset += 1;
        }
    }

    // Residuals feed the product quantizer: one vector per embedding.
    let mut residuals: Vec<Vec<f32>> = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        let c = assignments[i] as usize;
        let base = c * dims;
        residuals.push(
            (0..dims)
                .map(|j| t.get(j).copied().unwrap_or(0.0) - centroids[base + j])
                .collect(),
        );
    }
    // `EMVBIndex::Train` ends with `product_quantizer_->Train(residuals, n, 20)`,
    // i.e. `OPQ::Train` with 20 iterations.
    let rotation = {
        let residual_refs: Vec<&[f32]> = residuals.iter().map(|v| v.as_slice()).collect();
        OpqRotation::train(
            dims,
            subspace_num,
            1usize << subspace_bits.min(16),
            &residual_refs,
            20,
        )
    };
    let pq = train_residual_pq(dims, subspace_num, subspace_bits, residuals, &rotation);

    // The codebook layout is `subspace_num * k * sub_dim`.
    let sub_dim = dims.div_ceil(pq.subspace_num);
    let k = 1usize << pq.bits.min(8);
    let mut codebook = Vec::with_capacity(pq.subspace_num * k * sub_dim);
    for sub in 0..pq.subspace_num {
        let base = sub * k * sub_dim;
        codebook.extend_from_slice(&pq.centroids[base..base + k * sub_dim]);
    }

    EmvbData {
        start_segment_offset,
        dims,
        subspace_num: pq.subspace_num,
        subspace_bits: pq.bits,
        n_centroids,
        centroids,
        centroid_norms,
        pq_norms: pq.norms.clone(),
        doc_lens,
        doc_segment_offsets,
        doc_offsets,
        assignments,
        centroids_to_docid,
        codebook,
        codes: pq.codes.into_iter().flatten().collect(),
        rotation: rotation.matrix().to_vec(),
    }
}

/// Like [`encode_emvb`] but borrowing the token rows.
pub fn encode_emvb_refs(
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, &[Vec<f32>])],
) -> Vec<u8> {
    build_emvb(dims, start_segment_offset, docs).encode()
}

/// Writes the segment to `path`.
pub fn write_emvb_segment(
    path: &Path,
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, Vec<Vec<f32>>)],
) -> Result<(), FormatError> {
    let bytes = encode_emvb(dims, start_segment_offset, docs);
    write_bytes(path, bytes)
}

/// [`encode_emvb_refs`] with the index's `pq_subspace_num` /
/// `pq_subspace_bits`.
///
/// The chunk records them in its header, and a reader that trains its own
/// residual codes on them must see the index's values, not the inference
/// `build_emvb` makes for a column without an `USING EMVB` definition.
pub fn encode_emvb_refs_with(
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, &[Vec<f32>])],
    subspace_num: usize,
    subspace_bits: u32,
) -> Vec<u8> {
    build_emvb_with(
        dims,
        start_segment_offset,
        docs,
        subspace_num,
        subspace_bits,
    )
    .encode()
}

/// Like [`write_emvb_segment`] but with borrowed token rows.
pub fn write_emvb_segment_refs(
    path: &Path,
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, &[Vec<f32>])],
) -> Result<(), FormatError> {
    let bytes = encode_emvb_refs(dims, start_segment_offset, docs);
    write_bytes(path, bytes)
}

/// [`write_emvb_segment_refs`] with the index's residual-PQ parameters.
pub fn write_emvb_segment_refs_with(
    path: &Path,
    dims: usize,
    start_segment_offset: u32,
    docs: &[(u32, &[Vec<f32>])],
    subspace_num: usize,
    subspace_bits: u32,
) -> Result<(), FormatError> {
    let bytes = encode_emvb_refs_with(
        dims,
        start_segment_offset,
        docs,
        subspace_num,
        subspace_bits,
    );
    write_bytes(path, bytes)
}

fn write_bytes(path: &Path, bytes: Vec<u8>) -> Result<(), FormatError> {
    crate::format::write_format_file(path, &bytes, false)
}

/// The persisted residual product quantizer of one EMVB segment (plan #82).
/// C++ reference: `EMVBIndex::SaveIndexInner` + `PQ::Save`.
pub struct EmvbPqIndex {
    pub dims: usize,
    pub subspace_num: usize,
    pub sub_dim: usize,
    pub k: usize,
    pub centroids: Vec<f32>,
    pub codebook: Vec<f32>,
    pub codes: Vec<u8>,
    pub assignments: Vec<u32>,
    pub doc_lens: Vec<u32>,
    pub doc_segment_offsets: Vec<u32>,
    /// Documents per coarse centroid (the reference's `centroids_to_docid_`).
    pub centroids_to_docid: Vec<Vec<u32>>,
    /// OPQ `matrix_R_` (`dims * dims`). Both a chunk written here and one
    /// written by the reference carry it as `OPQ::Save`'s last block, so the
    /// residual codes stay scorable across implementations.
    pub rotation: Vec<f32>,
}

impl EmvbPqIndex {
    /// Approximate MaxSim ranking through the reference's three search stages
    /// (`EMVBIndex::GetQueryResult`). Returns **document indices** best-first.
    pub fn prefilter(&self, query: &[Vec<f32>], k: usize) -> Vec<usize> {
        self.prefilter_filtered(query, k, &|_| true)
    }

    /// [`Self::prefilter`] with the scan's filter applied to the **candidates**,
    /// before the `k` cut (`EMVBIndex::GetQueryResult`'s
    /// `candidate_docs_filtered`). `keep` sees a dense document id, the same id
    /// this returns, so a caller can resolve it to a row id without a mapping
    /// table. Returns the best `k` *kept* documents, not the best `k` documents
    /// with the rejected ones dropped - the difference is the whole point.
    pub fn prefilter_filtered(
        &self,
        query: &[Vec<f32>],
        k: usize,
        keep: &dyn Fn(usize) -> bool,
    ) -> Vec<usize> {
        if self.doc_lens.is_empty() || k == 0 || self.dims == 0 {
            return Vec::new();
        }
        if self.centroids.len() < self.dims
            || self.codebook.len() < self.subspace_num * self.k * self.sub_dim
        {
            return Vec::new();
        }
        let view = index::emvb::EmvbView {
            dims: self.dims,
            subspace_num: self.subspace_num,
            sub_dim: self.sub_dim,
            k: self.k,
            centroids: &self.centroids,
            codebook: &self.codebook,
            codes: &self.codes,
            assignments: &self.assignments,
            doc_lens: &self.doc_lens,
            doc_segment_offsets: &self.doc_segment_offsets,
            centroids_to_docid: &self.centroids_to_docid,
            rotation: Some(&self.rotation),
        };
        let mut hits =
            view.search_filtered(query, k, index::emvb::EmvbSearchOptions::for_topk(k), keep);
        common::utility::sort_desc_then_id(&mut hits);
        // The view returns segment offsets; callers index by dense document id.
        if self
            .doc_segment_offsets
            .iter()
            .enumerate()
            .all(|(i, &off)| off == i as u32)
        {
            return hits.into_iter().map(|(doc, _)| doc as usize).collect();
        }
        let dense: std::collections::HashMap<u32, usize> = self
            .doc_segment_offsets
            .iter()
            .enumerate()
            .map(|(i, &off)| (off, i))
            .collect();
        hits.into_iter()
            .filter_map(|(offset, _)| dense.get(&offset).copied())
            .collect()
    }
}

/// Header of an EMVB segment, enough to validate the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmvbHeader {
    pub start_segment_offset: u32,
    pub dims: u32,
    pub subspace_num: u32,
    pub subspace_bits: u32,
    pub n_centroids: u32,
    pub n_docs: u32,
    pub n_embeddings: u32,
}

/// A segment mapped read-only.
pub struct EmvbReader {
    map: MappedFile,
    header: EmvbHeader,
}

impl EmvbReader {
    pub fn open(path: &Path) -> Result<Self, FormatError> {
        // The chunk store owns the bytes: a persistence profile may hold this
        // file only as an object part.
        let map = crate::chunk_store::chunk_store()
            .open(path)
            .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))?;
        if map.len() < 16 {
            return Err(FormatError::Truncated {
                need: 16,
                got: map.len(),
            });
        }
        let u32_at = |o: usize| u32::from_le_bytes(map[o..o + 4].try_into().unwrap());
        if u32_at(0) != EMVB_MAGIC {
            return Err(FormatError::BadMagic(u32_at(0) as u64));
        }
        if u32_at(4) != EMVB_VERSION {
            return Err(FormatError::BadMagic(u32_at(4) as u64));
        }
        // Walk to the document counts past the centroid tables.
        let mut at = 28;
        let centroids = u32_at(at) as usize;
        at += 4 + centroids * 4;
        let norms = u32_at(at) as usize;
        at += 4 + norms * 4;
        let n_docs = u32_at(at);
        let n_embeddings = u32_at(at + 4);
        Ok(Self {
            header: EmvbHeader {
                start_segment_offset: u32_at(8),
                dims: u32_at(12),
                subspace_num: u32_at(16),
                subspace_bits: u32_at(20),
                n_centroids: u32_at(24),
                n_docs,
                n_embeddings,
            },
            map,
        })
    }

    pub fn header(&self) -> EmvbHeader {
        self.header
    }

    /// Parses the residual PQ tables (`PQ::Save`) that follow the document and
    /// centroid tables. `None` when the file is truncated or carries no codes.
    pub fn pq_index(&self) -> Option<EmvbPqIndex> {
        let m = &self.map;
        let mut at = 28usize;
        // Coarse centroids (floats) and their -0.5*norm table.
        let clen = emvb_u32_at(m, at)? as usize;
        at += 4;
        let centroids = emvb_f32_vec(m, at, clen)?;
        at += clen * 4;
        let nlen = emvb_u32_at(m, at)? as usize;
        at += 4 + nlen * 4;
        // n_docs / n_embeddings.
        at += 8;
        let (doc_lens, next) = emvb_u32_vec(m, at)?;
        at = next;
        let (doc_segment_offsets, next) = emvb_u32_vec(m, at)?;
        at = next;
        let (_doc_offsets, next) = emvb_u32_vec(m, at)?;
        at = next;
        let (assignments, next) = emvb_u32_vec(m, at)?;
        at = next;
        for _ in 0..self.header.n_centroids {
            let (_, next) = emvb_u32_vec(m, at)?;
            at = next;
        }
        let sn = self.header.subspace_num as usize;
        let dims = self.header.dims as usize;
        if sn == 0 || dims == 0 {
            return None;
        }
        let k = 1usize << self.header.subspace_bits.min(8);
        let sub_dim = dims.div_ceil(sn);
        let cb_len = sn * k * sub_dim;
        let codebook = emvb_f32_vec(m, at, cb_len)?;
        at += cb_len * 4;
        // Residual-code norms: one per code word.
        at += sn * k * 4;
        // The prefix counts embeddings; each code is `subspace_num` bytes.
        let (codes, at) = emvb_read_codes(m, at, sn)?;
        // `next_embedding_id`, then `OPQ::Save`'s `matrix_R_` block.
        let rotation = emvb_read_rotation(m, at, dims)?;
        // `centroids_to_docid_`: one document list per coarse centroid.
        let n_centroids = self.header.n_centroids as usize;
        let mut centroids_to_docid: Vec<Vec<u32>> = vec![Vec::new(); n_centroids];
        build_centroids_to_docid(&doc_lens, &assignments, &mut centroids_to_docid);
        Some(EmvbPqIndex {
            dims,
            subspace_num: sn,
            sub_dim,
            k,
            centroids,
            codebook,
            codes,
            assignments,
            doc_lens,
            doc_segment_offsets,
            centroids_to_docid,
            rotation,
        })
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
#[path = "emvb_segment_tests_ut.rs"]
mod tests;
