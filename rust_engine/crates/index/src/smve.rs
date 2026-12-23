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

//! SMVE: multi-vector → sparse-vector index.
//!
//! C++: `SMVETransform` / `GenerateProjectionMatrix`
//! (`src/storage/knn_index/smve/smve_transform.cppm`) and `SMVEIndexInMem`
//! (`smve_index.cppm`). A random unit-column projection turns each token into a
//! sparse top-k code; query codes are summed, document codes averaged, and the
//! documents are searched with the BMP (block-max) index.

use common::{Error, Result};

use crate::sparse::{BmpAlg, BmpSearchOptions};

/// One document's sparse code: the `(term, value)` pairs of its top-k tokens.
type EncodedDoc = Result<Vec<(u32, f32)>>;

/// C++: `SMVEResult`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SmveResult {
    pub indices: Vec<u32>,
    pub values: Vec<f32>,
}

use common::mt19937::Mt19937;

/// C++: `GenerateProjectionMatrix`.
///
/// `dim × width`, each column normalized to unit length, drawn from
/// `std::mt19937(42)` through `std::normal_distribution<float>` — the same
/// sequence and the same `float` arithmetic, because the matrix is written
/// into the index chunk.
pub fn generate_projection_matrix(dim: usize, width: usize) -> Vec<f32> {
    let mut normal = Mt19937::new(42);
    let mut mat = vec![0f32; width * dim];
    for j in 0..width {
        let mut sum_sq = 0.0f32;
        for i in 0..dim {
            let val = normal.gaussian();
            mat[j * dim + i] = val;
            sum_sq += val * val;
        }
        let norm = sum_sq.sqrt();
        if norm > 1e-12 {
            for i in 0..dim {
                mat[j * dim + i] /= norm;
            }
        }
    }
    mat
}

/// C++: `SMVETransform`.
///
/// Projects every token, keeps its `topk` largest coordinates, then pools:
/// sum for a query, average of the non-zero values for a document.
pub fn smve_transform(
    tensor: &[f32],
    n_tokens: usize,
    dim: usize,
    projection_matrix: &[f32],
    width: usize,
    topk: usize,
    is_query: bool,
) -> Result<SmveResult> {
    if dim == 0 || width == 0 {
        return Err(Error::Invalid("SMVETransform: empty dimension".into()));
    }
    if tensor.len() < n_tokens * dim || projection_matrix.len() < width * dim {
        return Err(Error::Invalid("SMVETransform: buffer too short".into()));
    }
    let keep = topk.min(width);
    if keep == 0 || n_tokens == 0 {
        return Ok(SmveResult::default());
    }
    // Column-major projection with an online per-token top-k: each column is
    // read from memory once and dotted with every token, and only the `keep`
    // winners per token are retained. This avoids materializing the whole
    // `tokens × width` score matrix (the old token-major loop additionally
    // streamed the `dim × width` matrix once per token).
    let tokens: Vec<&[f32]> = (0..n_tokens)
        .map(|t| &tensor[t * dim..(t + 1) * dim])
        .collect();
    let mut bests: Vec<Vec<(f32, u32)>> = (0..n_tokens)
        .map(|_| Vec::with_capacity(keep + 1))
        .collect();
    let mut worsts = vec![f32::NEG_INFINITY; n_tokens];
    let mut column_scores = vec![0f32; n_tokens];
    for j in 0..width {
        let col = &projection_matrix[j * dim..(j + 1) * dim];
        for t in 0..n_tokens {
            column_scores[t] = crate::simd::ip(tokens[t], col);
        }
        for t in 0..n_tokens {
            let score = column_scores[t];
            let best = &mut bests[t];
            if best.len() == keep && score <= worsts[t] {
                continue;
            }
            let at = best.partition_point(|(s, _)| *s >= score);
            best.insert(at, (score, j as u32));
            if best.len() > keep {
                best.pop();
                worsts[t] = best.last().map(|(s, _)| *s).unwrap_or(f32::NEG_INFINITY);
            }
        }
    }
    let mut sums = vec![0f32; width];
    let mut counts = vec![0usize; width];
    for best in &bests {
        for &(score, idx) in best {
            let idx = idx as usize;
            if is_query {
                sums[idx] += score;
            } else if score.abs() > 1e-12 {
                sums[idx] += score;
                counts[idx] += 1;
            }
        }
    }
    let mut indices = Vec::new();
    let mut values = Vec::new();
    if is_query {
        for (j, &sum) in sums.iter().enumerate() {
            if sum.abs() > 1e-12 {
                indices.push(j as u32);
                values.push(sum);
            }
        }
    } else {
        for (j, &sum) in sums.iter().enumerate() {
            if counts[j] > 0 {
                indices.push(j as u32);
                values.push(sum / counts[j] as f32);
            }
        }
    }
    Ok(SmveResult { indices, values })
}

/// C++: `SMVEIndexInMem` (the in-memory build and search path).
pub struct SmveIndex {
    width: u32,
    topk: u32,
    embedding_dim: u32,
    projection_matrix: Vec<f32>,
    bmp: BmpAlg,
    /// The sparse code of each document, in insertion order: the BMP writer
    /// needs the documents, and the chunk carries them.
    docs: Vec<(u32, Vec<(u32, f32)>)>,
    /// Row id of each BMP document id.
    labels: Vec<u32>,
    built: bool,
}

impl SmveIndex {
    /// C++: `SMVEIndexInMem(begin_row_id, index_base, column_def)`.
    pub fn new(width: u32, topk: u32, embedding_dim: u32) -> Self {
        Self {
            width,
            topk,
            embedding_dim,
            projection_matrix: generate_projection_matrix(embedding_dim as usize, width as usize),
            bmp: BmpAlg::new(crate::sparse::BMP_BLOCK_SIZE),
            docs: Vec::new(),
            labels: Vec::new(),
            built: false,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn topk(&self) -> u32 {
        self.topk
    }
    pub fn embedding_dim(&self) -> u32 {
        self.embedding_dim
    }
    pub fn row_count(&self) -> usize {
        self.labels.len()
    }

    /// Restores an index from already-encoded sparse documents and the
    /// persisted projection matrix (the SMVE chunk format). Avoids re-reading
    /// and re-projecting the tensor column on cold start.
    pub fn from_encoded_docs(
        width: u32,
        topk: u32,
        embedding_dim: u32,
        projection_matrix: Vec<f32>,
        docs: Vec<(u32, Vec<(u32, f32)>)>,
    ) -> Result<Self> {
        if width == 0 || embedding_dim == 0 {
            return Err(Error::Invalid("SMVEIndexInMem: empty dimension".into()));
        }
        let expected = (width as usize)
            .checked_mul(embedding_dim as usize)
            .ok_or_else(|| Error::Invalid("SMVEIndexInMem: projection size overflow".into()))?;
        if projection_matrix.len() != expected {
            return Err(Error::Invalid(format!(
                "SMVEIndexInMem: projection has {} values, expected {expected}",
                projection_matrix.len()
            )));
        }
        let mut index = Self {
            width,
            topk,
            embedding_dim,
            projection_matrix,
            bmp: BmpAlg::new(crate::sparse::BMP_BLOCK_SIZE),
            docs: Vec::with_capacity(docs.len()),
            labels: Vec::with_capacity(docs.len()),
            built: false,
        };
        for (row_id, entries) in docs {
            index.bmp.add_doc(&entries);
            index.docs.push((row_id, entries));
            index.labels.push(row_id);
        }
        index.bmp.build();
        index.built = true;
        Ok(index)
    }

    /// C++: `SMVEIndexInMem::BuildFromColumn` — the sparse code of each
    /// document is its average-pooled SMVE transform.
    pub fn build_from_column(&mut self, docs: &[(u32, Vec<Vec<f32>>)]) -> Result<usize> {
        let refs: Vec<(u32, &[Vec<f32>])> = docs
            .iter()
            .map(|(row, tokens)| (*row, tokens.as_slice()))
            .collect();
        self.build_from_column_refs(&refs)
    }

    /// `build_from_column` over borrowed token rows: avoids cloning the whole
    /// tensor tail just to encode it.
    pub fn build_from_column_refs(&mut self, docs: &[(u32, &[Vec<f32>])]) -> Result<usize> {
        // The transform only reads the projection matrix, so the documents are
        // independent: encode them across the available parallelism and add
        // the codes in order, which keeps the BMP's document ids stable.
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let encoded: Vec<EncodedDoc> = if threads <= 1 || docs.len() < 4096 {
            docs.iter()
                .map(|(_, tokens)| self.encode_tokens(tokens))
                .collect()
        } else {
            let chunk = docs.len().div_ceil(threads);
            let index = &*self;
            let mut slots: Vec<Option<EncodedDoc>> = (0..docs.len()).map(|_| None).collect();
            std::thread::scope(|scope| {
                let mut rest: &mut [Option<EncodedDoc>] = &mut slots;
                let mut start = 0usize;
                let mut handles = Vec::new();
                while start < docs.len() {
                    let end = (start + chunk).min(docs.len());
                    let (mine, tail) = rest.split_at_mut(end - start);
                    rest = tail;
                    handles.push(scope.spawn(move || {
                        for (offset, slot) in mine.iter_mut().enumerate() {
                            *slot = Some(index.encode_tokens(docs[start + offset].1));
                        }
                    }));
                    start = end;
                }
                for h in handles {
                    h.join().unwrap();
                }
            });
            slots
                .into_iter()
                .map(|s| s.expect("every slot is filled"))
                .collect()
        };
        for ((row_id, _), toks) in docs.iter().zip(encoded) {
            let toks = toks?;
            self.bmp.add_doc(&toks);
            self.docs.push((*row_id, toks));
            self.labels.push(*row_id);
        }
        self.bmp.build();
        self.built = true;
        Ok(self.labels.len())
    }

    /// The SMVE sparse code of one document's tokens.
    fn encode_tokens(&self, tokens: &[Vec<f32>]) -> Result<Vec<(u32, f32)>> {
        let flat: Vec<f32> = tokens.iter().flatten().copied().collect();
        let smve = smve_transform(
            &flat,
            tokens.len(),
            self.embedding_dim as usize,
            &self.projection_matrix,
            self.width as usize,
            self.topk as usize,
            false,
        )?;
        Ok(smve
            .indices
            .into_iter()
            .zip(smve.values)
            .filter(|(_, v)| *v != 0.0)
            .collect())
    }

    /// One row of `BuildFromColumn` (also the incremental insert path).
    pub fn add_document(&mut self, row_id: u32, tokens: &[Vec<f32>]) -> Result<()> {
        let flat: Vec<f32> = tokens.iter().flatten().copied().collect();
        let smve = smve_transform(
            &flat,
            tokens.len(),
            self.embedding_dim as usize,
            &self.projection_matrix,
            self.width as usize,
            self.topk as usize,
            false,
        )?;
        let entries: Vec<(u32, f32)> = smve
            .indices
            .into_iter()
            .zip(smve.values)
            .filter(|(_, v)| *v != 0.0)
            .collect();
        self.bmp.add_doc(&entries);
        self.docs.push((row_id, entries));
        self.labels.push(row_id);
        // Do NOT rebuild thresholds here: `BmpAlg::build` sorts/scans every
        // posting, so doing it per inserted row made incremental SMVE inserts
        // quadratic. Append-only updates keep the previous thresholds (a safe
        // lower bound); `BmpAlg::add_doc` refreshes them on doubling.
        if !self.bmp.is_optimized() && self.labels.len() >= 256 {
            self.bmp.build();
        }
        self.built = true;
        Ok(())
    }

    /// Workspace for the query projection, BMP probe, and scored ids.
    pub fn search_workspace_bytes(
        &self,
        query_tokens: usize,
        top_k: usize,
        overfetch: usize,
    ) -> usize {
        let width = self.width as usize;
        let candidates = top_k.saturating_mul(overfetch.max(1));
        let transform = query_tokens
            .saturating_mul((self.embedding_dim as usize).saturating_add(width))
            .saturating_mul(2 * size_of::<f32>())
            .saturating_add(width.saturating_mul(8 * size_of::<(f32, u32)>()));
        transform
            .saturating_add(crate::sparse::search_workspace_bytes(
                width,
                candidates,
                self.labels.len(),
                crate::sparse::BMP_BLOCK_SIZE,
            ))
            .saturating_add(
                candidates
                    .min(self.labels.len())
                    .saturating_mul(4 * size_of::<(f32, u32)>()),
            )
    }

    fn search_candidates_impl<F>(
        &self,
        query: &[Vec<f32>],
        candidate_k: usize,
        mut allow: F,
        filtered: bool,
    ) -> (Vec<f32>, Vec<u32>)
    where
        F: FnMut(u32) -> bool,
    {
        if !self.built || candidate_k == 0 {
            return (Vec::new(), Vec::new());
        }
        let flat: Vec<f32> = query.iter().flatten().copied().collect();
        let Ok(smve) = smve_transform(
            &flat,
            query.len(),
            self.embedding_dim as usize,
            &self.projection_matrix,
            self.width as usize,
            self.topk as usize,
            true,
        ) else {
            return (Vec::new(), Vec::new());
        };
        if smve.indices.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let query: Vec<(u32, f32)> = smve.indices.into_iter().zip(smve.values).collect();
        let options = BmpSearchOptions {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
        };
        // Filter by callback over BMP doc id → label instead of materializing
        // an N-sized `Vec<bool>` per query. Unfiltered searches keep the BMP
        // k-th threshold enabled; filtered ones disable it safely.
        let mut hits: Vec<(u32, f32)> = if filtered {
            self.bmp
                .search_knn_filtered_fn(&query, candidate_k, options, |doc| {
                    self.labels.get(doc).is_some_and(|label| allow(*label))
                })
                .into_iter()
                .filter_map(|(doc, score)| self.labels.get(doc).map(|label| (*label, score)))
                .collect()
        } else {
            self.bmp
                .search_knn(&query, candidate_k, options)
                .into_iter()
                .filter_map(|(doc, score)| self.labels.get(doc).map(|label| (*label, score)))
                .collect()
        };
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        (
            hits.iter().map(|(_, score)| *score).collect(),
            hits.iter().map(|(id, _)| *id).collect(),
        )
    }

    /// C++: `SMVEIndexInMem::Search`.
    ///
    /// The query transform is sum-pooled; BMP returns up to `candidate_k`
    /// candidates ordered by the approximate sparse score. The caller exact
    /// re-ranks all of them (`search_candidates`) so `overfetch` actually buys
    /// recall instead of being truncated before re-ranking.
    pub fn search_candidates(
        &self,
        query: &[Vec<f32>],
        candidate_k: usize,
        allowed: Option<&[bool]>,
    ) -> (Vec<f32>, Vec<u32>) {
        match allowed {
            Some(allowed) => self.search_candidates_impl(
                query,
                candidate_k,
                |label| allowed.get(label as usize).copied().unwrap_or(false),
                true,
            ),
            None => self.search_candidates_impl(query, candidate_k, |_| true, false),
        }
    }

    /// Filtered candidate retrieval with a predicate over stored labels: the
    /// executor can check tombstones/`allowed` by row id without allocating an
    /// O(N) `Vec<bool>` for every lookup.
    pub fn search_candidates_filtered<F>(
        &self,
        query: &[Vec<f32>],
        candidate_k: usize,
        allow: F,
    ) -> (Vec<f32>, Vec<u32>)
    where
        F: FnMut(u32) -> bool,
    {
        self.search_candidates_impl(query, candidate_k, allow, true)
    }

    pub fn search(
        &self,
        query: &[Vec<f32>],
        top_k: usize,
        overfetch: usize,
        allowed: Option<&[bool]>,
    ) -> (Vec<f32>, Vec<u32>) {
        let candidate_k = top_k.saturating_mul(overfetch.max(1));
        let (scores, docs) = self.search_candidates(query, candidate_k, allowed);
        let n = top_k.min(docs.len());
        (scores[..n].to_vec(), docs[..n].to_vec())
    }

    /// Resident heap bytes of the projection matrix, encoded documents, label
    /// table and the underlying BMP index.
    pub fn heap_bytes(&self) -> usize {
        let docs = self
            .docs
            .iter()
            .map(|(_, entries)| {
                size_of::<(u32, f32)>() * entries.capacity() + size_of::<(u32, Vec<(u32, f32)>)>()
            })
            .sum::<usize>();
        std::mem::size_of::<Self>()
            + self.projection_matrix.capacity() * size_of::<f32>()
            + self.labels.capacity() * size_of::<u32>()
            + self.docs.capacity() * size_of::<(u32, Vec<(u32, f32)>)>()
            + docs
            + self.bmp.heap_bytes()
    }

    /// C++: `SMVEIndexInMem::GetSizeInBytes`.
    pub fn size_in_bytes(&self) -> usize {
        self.heap_bytes()
    }

    /// The `dim × width` projection matrix (the reference's own sequence).
    pub fn projection(&self) -> &[f32] {
        &self.projection_matrix
    }

    /// Each document's sparse code, in insertion order: `(row id, [(term, value)])`.
    pub fn docs(&self) -> &[(u32, Vec<(u32, f32)>)] {
        &self.docs
    }

    /// C++: `SMVEIndexInMem::GetChunkIndexMetaInfo` (row count part).
    pub fn chunk_row_count(&self) -> u32 {
        self.labels.len() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs(n: usize) -> Vec<(u32, Vec<Vec<f32>>)> {
        let mut state = 7u64;
        (0..n)
            .map(|i| {
                let tokens = (0..4)
                    .map(|_| {
                        (0..8)
                            .map(|_| {
                                state ^= state << 13;
                                state ^= state >> 7;
                                state ^= state << 17;
                                ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5
                            })
                            .collect()
                    })
                    .collect();
                (i as u32, tokens)
            })
            .collect()
    }

    #[test]
    fn projection_columns_are_unit_vectors() {
        let mat = generate_projection_matrix(8, 4);
        assert_eq!(mat.len(), 32);
        for j in 0..4 {
            let norm: f32 = mat[j * 8..(j + 1) * 8].iter().map(|v| v * v).sum();
            assert!((norm - 1.0).abs() < 1e-5, "{norm}");
        }
        // Deterministic: the same matrix is regenerated for queries.
        assert_eq!(mat, generate_projection_matrix(8, 4));
    }

    #[test]
    fn query_codes_are_sum_pooled_and_docs_averaged() {
        let projection = generate_projection_matrix(4, 8);
        let tokens = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0]];
        let flat: Vec<f32> = tokens.iter().flatten().copied().collect();
        let q = smve_transform(&flat, 2, 4, &projection, 8, 4, true).unwrap();
        let d = smve_transform(&flat, 2, 4, &projection, 8, 4, false).unwrap();
        assert!(q.indices.len() <= 8 && !q.indices.is_empty());
        // Averaging divides each per-token non-zero by its count.
        for (idx, value) in d.indices.iter().zip(&d.values) {
            if let Some(pos) = q.indices.iter().position(|x| x == idx) {
                assert!(value.abs() <= q.values[pos].abs() + 1e-5);
            }
        }
    }

    #[test]
    fn search_returns_the_closest_document_and_honours_the_filter() {
        let data = docs(40);
        let mut index = SmveIndex::new(64, 8, 8);
        index.build_from_column(&data).unwrap();
        assert_eq!(index.row_count(), 40);
        let query = data[7].1.clone();
        let (scores, ids) = index.search(&query, 3, 4, None);
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], 7);
        assert!(scores[0] >= scores[1]);
        let mut allowed = vec![false; 40];
        allowed[5] = true;
        let (_, ids) = index.search(&query, 3, 4, Some(&allowed));
        assert_eq!(ids, vec![5]);
        assert!(index.size_in_bytes() > 0);
        assert!(index.heap_bytes() > 0);
    }

    #[test]
    fn incremental_adds_after_build_are_searchable_and_keep_candidates() {
        let mut data = docs(40);
        let mut index = SmveIndex::new(64, 8, 8);
        index.build_from_column(&data).unwrap();
        let query = data[7].1.clone();
        let (_, ids) = index.search(&query, 2, 5, None);
        assert_eq!(ids.len(), 2);
        // Candidate retrieval returns the over-fetched set, sorted.
        let (cand_scores, cand_ids) = index.search_candidates(&query, 10, None);
        assert!(cand_ids.len() >= 2 && cand_ids.len() <= 10);
        assert!(cand_scores.windows(2).all(|w| w[0] >= w[1]));
        assert!(cand_ids.contains(&7));

        // Append a document after the build (the incremental insert path):
        // no per-row rebuild, and the new row must be visible immediately.
        let mut new_doc = data[7].1.clone();
        new_doc[0][0] = 5.0;
        data.push((40, new_doc.clone()));
        index.add_document(40, &new_doc).unwrap();
        assert_eq!(index.row_count(), 41);
        let (_, ids) = index.search(&data[40].1, 1, 5, None);
        assert_eq!(ids.first().copied(), Some(40));
    }

    /// The projection matrix is written into the chunk, so it has to be the
    /// reference's sequence: `std::mt19937(42)` through
    /// `std::normal_distribution<float>` (polar method, second value cached),
    /// with the same `float` arithmetic. Expected values taken from the
    /// reference's own `chunk_0.idx` for a `TENSOR(FLOAT,4)` column.
    #[test]
    fn the_projection_matrix_matches_the_reference_sequence() {
        let matrix = generate_projection_matrix(4, 2048);
        let expected = [
            0.701_173_96_f32,
            -0.296_649_04,
            0.499_022_36,
            0.413_921_65,
            0.618_849_8,
            0.630_404_7,
            -0.072_897_69,
            -0.462_926_4,
        ];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(matrix[i], *want, "element {i}");
        }
    }
}
