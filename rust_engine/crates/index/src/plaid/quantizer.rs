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

//! Residual quantizer of the PLAID multi-vector index.
//!
//! C++: `PlaidQuantizer` (`src/storage/knn_index/plaid/plaid_quantizer.cppm` and
//! `plaid_quantizer_impl.cpp`). Residuals are centred by their global mean,
//! split into `2^nbits` quantile buckets (2- or 4-bit), packed most-significant
//! bit first, and reconstructed as `centroid + bucket_weight` followed by L2
//! normalization.

use common::{Error, Result};

/// Maximum number of residual *values* used for training; larger inputs are
/// reservoir-sampled down to this bound (`MAX_RESIDUAL_VALUES`).
pub const MAX_RESIDUAL_VALUES: u64 = 50_000 * 1024;

/// An `f32` table that is either owned or a range in the chunk mapping.
///
/// The bucket cutoffs and weights: `n_buckets` floats each, contiguous in the
/// file, so a load keeps them where they lie.
#[derive(Clone)]
pub enum MappedF32 {
    Owned(Vec<f32>),
    Mapped(
        std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
        std::ops::Range<usize>,
    ),
}

impl std::fmt::Debug for MappedF32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl Default for MappedF32 {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl PartialEq for MappedF32 {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl std::ops::Deref for MappedF32 {
    type Target = [f32];

    fn deref(&self) -> &[f32] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(owner, range) => {
                // The range was bounds-checked when the table was located, and
                // `owner` is the mapping it points into.
                bytemuck::cast_slice(&owner.as_ref().as_ref()[range.clone()])
            }
        }
    }
}

impl MappedF32 {
    pub fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(..))
    }
}

/// C++: `PlaidQuantizer`.
#[derive(Debug, Clone)]
pub struct PlaidQuantizer {
    nbits: u32,
    embedding_dim: u32,
    n_buckets: u32,
    packed_dim: u32,
    /// `n_buckets - 1` quantile boundaries.
    bucket_cutoffs: MappedF32,
    /// `n_buckets` reconstruction values.
    bucket_weights: MappedF32,
    /// Mean residual removed before bucketing and added back on reconstruction.
    avg_residual: f32,
    /// Bit reversal per byte, used to unpack the MSB-first stream.
    byte_reversed_bits_map: [u8; 256],
    /// `[256, keys_per_byte]` bucket indices of each packed byte.
    bucket_weight_indices_lookup: Vec<u8>,
}

impl PlaidQuantizer {
    /// C++: `PlaidQuantizer::PlaidQuantizer`.
    /// C++ `PlaidQuantizer::Save`: `[u32 nbits][u32 embedding_dim]
    /// [f32 avg_residual][u32 n_cutoffs][f32 cutoffs…][u32 n_buckets]
    /// [f32 weights…]`.
    pub fn save(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.nbits.to_le_bytes());
        out.extend_from_slice(&self.embedding_dim.to_le_bytes());
        out.extend_from_slice(&self.avg_residual.to_le_bytes());
        let n_cutoffs = self.n_buckets.saturating_sub(1);
        out.extend_from_slice(&n_cutoffs.to_le_bytes());
        for value in self.bucket_cutoffs.iter().take(n_cutoffs as usize) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.n_buckets.to_le_bytes());
        for value in self.bucket_weights.iter() {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    pub fn new(nbits: u32, embedding_dim: u32) -> Result<Self> {
        if nbits != 2 && nbits != 4 {
            return Err(Error::Invalid(
                "PlaidQuantizer: nbits must be 2 or 4".into(),
            ));
        }
        if embedding_dim == 0 {
            return Err(Error::Invalid(
                "PlaidQuantizer: embedding_dim must be > 0".into(),
            ));
        }
        let n_buckets = 1u32 << nbits;
        let packed_dim = (embedding_dim * nbits).div_ceil(8);
        let (byte_reversed_bits_map, bucket_weight_indices_lookup) = build_lookup_tables(nbits);
        Ok(Self {
            nbits,
            embedding_dim,
            n_buckets,
            packed_dim,
            bucket_cutoffs: MappedF32::default(),
            bucket_weights: MappedF32::default(),
            avg_residual: 0.0,
            byte_reversed_bits_map,
            bucket_weight_indices_lookup,
        })
    }

    pub fn nbits(&self) -> u32 {
        self.nbits
    }
    pub fn embedding_dim(&self) -> u32 {
        self.embedding_dim
    }
    pub fn n_buckets(&self) -> u32 {
        self.n_buckets
    }
    pub fn packed_dim(&self) -> u32 {
        self.packed_dim
    }
    pub fn avg_residual(&self) -> f32 {
        self.avg_residual
    }
    pub fn bucket_cutoffs(&self) -> &[f32] {
        &self.bucket_cutoffs
    }
    pub fn bucket_weights(&self) -> &[f32] {
        &self.bucket_weights
    }

    /// Whether the bucket tables are windows into the chunk mapping. Comparing
    /// their values passes for a copy too, so this is what a test asserts.
    pub fn is_bucket_tables_mapped(&self) -> bool {
        self.bucket_cutoffs.is_mapped() && self.bucket_weights.is_mapped()
    }
    pub fn is_trained(&self) -> bool {
        !self.bucket_weights.is_empty()
    }

    /// C++: `PlaidQuantizer::Train`.
    ///
    /// Computes the global mean in one pass, then reserves the (possibly
    /// sampled) residuals, sorts them and takes the quantile boundaries and
    /// midpoints used by next-plaid.
    pub fn train(&mut self, residuals: &[f32], n_embeddings: usize) -> Result<()> {
        if n_embeddings == 0 {
            return Err(Error::Invalid(
                "PlaidQuantizer::Train: n_embeddings must be > 0".into(),
            ));
        }
        let dim = self.embedding_dim as usize;
        let total_values = n_embeddings * dim;
        if residuals.len() < total_values {
            return Err(Error::Invalid(format!(
                "PlaidQuantizer::Train: expected {total_values} values, got {}",
                residuals.len()
            )));
        }
        let sum: f64 = residuals[..total_values].iter().map(|&v| v as f64).sum();
        self.avg_residual = (sum / total_values as f64) as f32;

        let max_values = MAX_RESIDUAL_VALUES;
        let max_embeddings_for_limit = (max_values / dim as u64).max(1) as usize;
        let mut all: Vec<f32> = Vec::new();
        if total_values as u64 <= max_values {
            all.extend(
                residuals[..total_values]
                    .iter()
                    .map(|&v| v - self.avg_residual),
            );
        } else {
            // Reservoir sampling over embedding rows (`Train`'s memory bound).
            let count = max_embeddings_for_limit.min(n_embeddings);
            let mut indices: Vec<usize> = (0..count).collect();
            let mut rng = 0x9E37_79B9_7F4A_7C15u64;
            for i in count..n_embeddings {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let j = (rng % (i as u64 + 1)) as usize;
                if j < count {
                    indices[j] = i;
                }
            }
            all.reserve(count * dim);
            for &idx in &indices {
                let base = idx * dim;
                all.extend(
                    residuals[base..base + dim]
                        .iter()
                        .map(|&v| v - self.avg_residual),
                );
            }
        }
        all.sort_by(f32::total_cmp);

        let len = all.len();
        let last = len - 1;
        self.bucket_cutoffs = MappedF32::Owned(
            (1..self.n_buckets)
                .map(|i| {
                    let q = i as f64 / self.n_buckets as f64;
                    all[((q * len as f64) as usize).min(last)]
                })
                .collect(),
        );
        self.bucket_weights = MappedF32::Owned(
            (0..self.n_buckets)
                .map(|i| {
                    let q = (i as f64 + 0.5) / self.n_buckets as f64;
                    all[((q * len as f64) as usize).min(last)] + self.avg_residual
                })
                .collect(),
        );
        Ok(())
    }

    /// C++: `PlaidQuantizer::Quantize`.
    ///
    /// Packs each element's bucket index most-significant bit first into the
    /// row's `packed_dim` bytes.
    pub fn quantize(&self, residuals: &[f32], n_embeddings: usize) -> Result<Vec<u8>> {
        if !self.is_trained() {
            return Err(Error::Invalid(
                "PlaidQuantizer::Quantize: must call Train first".into(),
            ));
        }
        let dim = self.embedding_dim as usize;
        let packed_dim = self.packed_dim as usize;
        if residuals.len() < n_embeddings * dim {
            return Err(Error::Invalid(
                "PlaidQuantizer::Quantize: residual buffer too short".into(),
            ));
        }
        let mut packed = vec![0u8; n_embeddings * packed_dim];
        for i in 0..n_embeddings {
            let residual = &residuals[i * dim..(i + 1) * dim];
            let row = &mut packed[i * packed_dim..(i + 1) * packed_dim];
            let mut bit_idx = 0usize;
            for &r in residual {
                let val = r - self.avg_residual;
                let mut bucket = 0u32;
                for (k, cutoff) in self.bucket_cutoffs.iter().enumerate() {
                    if val > *cutoff {
                        bucket = k as u32 + 1;
                    } else {
                        break;
                    }
                }
                for b in 0..self.nbits {
                    let bit = ((bucket >> b) & 1) as u8;
                    let byte_idx = bit_idx / 8;
                    let bit_pos = 7 - (bit_idx % 8);
                    row[byte_idx] |= bit << bit_pos;
                    bit_idx += 1;
                }
            }
        }
        Ok(packed)
    }

    /// C++: `PlaidQuantizer::Dequantize`.
    ///
    /// Reconstructs `centroid + bucket_weight` and L2-normalizes each vector.
    pub fn dequantize(
        &self,
        centroid_ids: &[u32],
        packed_residuals: &[u8],
        n_embeddings: usize,
        output: &mut [f32],
        centroids_data: &[f32],
        n_centroids: u32,
    ) -> Result<()> {
        if !self.is_trained() {
            return Err(Error::Invalid(
                "PlaidQuantizer::Dequantize: must call Train first".into(),
            ));
        }
        let dim = self.embedding_dim as usize;
        let packed_dim = self.packed_dim as usize;
        let keys_per_byte = (8 / self.nbits) as usize;
        if centroid_ids.len() < n_embeddings
            || packed_residuals.len() < n_embeddings * packed_dim
            || output.len() < n_embeddings * dim
            || (n_centroids as usize) * dim > centroids_data.len()
        {
            return Err(Error::Invalid(
                "PlaidQuantizer::Dequantize: buffer too short".into(),
            ));
        }
        for i in 0..n_embeddings {
            let centroid_id = centroid_ids[i] as usize;
            if centroid_id >= n_centroids as usize {
                return Err(Error::Invalid(format!(
                    "PlaidQuantizer::Dequantize: centroid id {centroid_id} out of range"
                )));
            }
            let packed = &packed_residuals[i * packed_dim..(i + 1) * packed_dim];
            let out = &mut output[i * dim..(i + 1) * dim];
            let centroid = &centroids_data[centroid_id * dim..(centroid_id + 1) * dim];
            let mut residual_idx = 0usize;
            for &byte_val in packed {
                let reversed = self.byte_reversed_bits_map[byte_val as usize];
                let indices = &self.bucket_weight_indices_lookup[reversed as usize * keys_per_byte
                    ..reversed as usize * keys_per_byte + keys_per_byte];
                for &bucket in indices {
                    if residual_idx >= dim {
                        break;
                    }
                    out[residual_idx] =
                        centroid[residual_idx] + self.bucket_weights[bucket as usize];
                    residual_idx += 1;
                }
            }
            let norm_sq: f32 = out.iter().map(|v| v * v).sum();
            let norm = norm_sq.sqrt();
            if norm > 1e-12 {
                for v in out.iter_mut() {
                    *v /= norm;
                }
            }
        }
        Ok(())
    }

    /// C++: `PlaidQuantizer::GetIPDistanceTable`.
    pub fn ip_distance_table(&self, query: &[f32]) -> Result<Vec<f32>> {
        let mut table = vec![0.0f32; self.embedding_dim as usize * self.n_buckets as usize];
        self.ip_distance_table_to(query, &mut table)?;
        Ok(table)
    }

    /// C++: `PlaidQuantizer::GetIPDistanceTableTo`.
    pub fn ip_distance_table_to(&self, query: &[f32], output: &mut [f32]) -> Result<()> {
        if !self.is_trained() {
            return Err(Error::Invalid(
                "PlaidQuantizer::GetIPDistanceTableTo: must call Train first".into(),
            ));
        }
        let dim = self.embedding_dim as usize;
        let n_buckets = self.n_buckets as usize;
        if query.len() < dim || output.len() < dim * n_buckets {
            return Err(Error::Invalid(
                "PlaidQuantizer::GetIPDistanceTableTo: buffer too short".into(),
            ));
        }
        for (d, row) in output.chunks_exact_mut(n_buckets).take(dim).enumerate() {
            let q = query[d];
            for (slot, weight) in row.iter_mut().zip(self.bucket_weights.iter()) {
                *slot = q * *weight;
            }
        }
        Ok(())
    }

    /// C++: `PlaidQuantizer::BuildPositionLUT`.
    pub fn build_position_lut(&self, ip_table: &[f32], lut_out: &mut [f32]) -> Result<()> {
        let keys_per_byte = (8 / self.nbits) as usize;
        let n_buckets = self.n_buckets as usize;
        let dim = self.embedding_dim as usize;
        let packed_dim = self.packed_dim as usize;
        if ip_table.len() < dim * n_buckets || lut_out.len() < packed_dim * 256 {
            return Err(Error::Invalid(
                "PlaidQuantizer::BuildPositionLUT: buffer too short".into(),
            ));
        }
        // Decoding a byte into its bucket indices does not depend on the
        // position, so it happens once instead of `packed_dim` times. The
        // accumulation order is unchanged (one running total, ascending `k`),
        // so the table is bit-for-bit what the per-position loop produced.
        // A fixed stack buffer: `keys_per_byte` is 1, 2, 4 or 8, so 2048 bytes
        // cover the widest case and the build stays allocation-free. Laid out as
        // `decoded[k * 256 + v]` so the inner loop indexes it without building a
        // sub-slice per byte value.
        let mut scratch = [0u8; 256 * 8];
        for v in 0..256 {
            let base = self.byte_reversed_bits_map[v] as usize * keys_per_byte;
            for k in 0..keys_per_byte {
                scratch[k * 256 + v] = self.bucket_weight_indices_lookup[base + k];
            }
        }
        let (lut_rows, _) = lut_out.as_chunks_mut::<256>();
        for (j, row) in lut_rows.iter_mut().take(packed_dim).enumerate() {
            let first = j * keys_per_byte;
            // When `dim * nbits` is not a multiple of 8 the last byte carries
            // padding bits that address no embedding dimension. Only the keys
            // that still do contribute; the padded slots are skipped, which is
            // also what keeps the row read inside `ip_table` - clamping the end
            // of the slice to `dim * n_buckets` rather than to the packed
            // width.
            let valid = keys_per_byte.min(dim - first);
            let buckets = &ip_table[first * n_buckets..(first + valid) * n_buckets];
            for (v, slot) in row.iter_mut().enumerate() {
                let mut contrib = 0.0f32;
                for k in 0..valid {
                    contrib += buckets[k * n_buckets + scratch[k * 256 + v] as usize];
                }
                *slot = contrib;
            }
        }
        Ok(())
    }

    /// C++: `PlaidQuantizer::GetSingleIPDistanceFromLUT`.
    pub fn single_ip_distance_from_lut(
        &self,
        embedding_id: usize,
        position_lut: &[f32],
        packed_residuals: &[u8],
    ) -> f32 {
        let packed_dim = self.packed_dim as usize;
        let packed = &packed_residuals[embedding_id * packed_dim..(embedding_id + 1) * packed_dim];
        assert!(
            position_lut.len() >= packed_dim * 256,
            "position LUT is shorter than the packed dimension"
        );
        // One 256-float row per packed byte: indexing a row with a byte lets the
        // compiler prove the bound, where the flat `j * 256 + byte` form needed a
        // check per lookup against a slice that grew with `j`. The accumulation
        // order is the same single running total, so the score is bit-for-bit
        // what the four-way unroll produced.
        let mut result = 0.0f32;
        let (lut_rows, _) = position_lut.as_chunks::<256>();
        for (row, &byte) in lut_rows.iter().zip(packed) {
            result += row[byte as usize];
        }
        result
    }

    /// `centroid + bucket_weight` for one token, without the L2 normalization
    /// [`Self::dequantize`] applies.
    ///
    /// The exact-score stage scores a shortlist by reconstructing each token once
    /// and taking a MaxSim over the rows: one dot product per (query token, doc
    /// token) pair, against the LUT path's table scan per pair. Same sum, other
    /// order, so the last bits of a score can differ.
    pub(crate) fn unpack_row_add_centroid(&self, packed: &[u8], centroid: &[f32], out: &mut [f32]) {
        let dim = self.embedding_dim as usize;
        let keys_per_byte = (8 / self.nbits) as usize;
        let mut residual_idx = 0usize;
        for &byte_val in packed {
            let reversed = self.byte_reversed_bits_map[byte_val as usize];
            let indices = &self.bucket_weight_indices_lookup[reversed as usize * keys_per_byte
                ..reversed as usize * keys_per_byte + keys_per_byte];
            for &bucket in indices {
                if residual_idx >= dim {
                    break;
                }
                out[residual_idx] = centroid[residual_idx] + self.bucket_weights[bucket as usize];
                residual_idx += 1;
            }
        }
    }

    /// C++: `PlaidQuantizer::GetSingleIPDistance`.
    pub fn single_ip_distance(
        &self,
        embedding_id: usize,
        ip_table: &[f32],
        packed_residuals: &[u8],
    ) -> f32 {
        let dim = self.embedding_dim as usize;
        let packed_dim = self.packed_dim as usize;
        let keys_per_byte = (8 / self.nbits) as usize;
        let n_buckets = self.n_buckets as usize;
        let packed = &packed_residuals[embedding_id * packed_dim..(embedding_id + 1) * packed_dim];
        let mut result = 0.0f32;
        let mut residual_idx = 0usize;
        for &byte_val in packed {
            let reversed = self.byte_reversed_bits_map[byte_val as usize];
            let indices = &self.bucket_weight_indices_lookup[reversed as usize * keys_per_byte
                ..reversed as usize * keys_per_byte + keys_per_byte];
            for &bucket in indices {
                if residual_idx >= dim {
                    break;
                }
                result += ip_table[residual_idx * n_buckets + bucket as usize];
                residual_idx += 1;
            }
        }
        result
    }

    /// C++: `PlaidQuantizer::GetMultipleIPDistance`.
    pub fn multiple_ip_distance(
        &self,
        embedding_offset: usize,
        n_embeddings: usize,
        ip_table: &[f32],
        packed_residuals: &[u8],
        output: &mut [f32],
    ) {
        for (i, slot) in output.iter_mut().take(n_embeddings).enumerate() {
            *slot = self.single_ip_distance(embedding_offset + i, ip_table, packed_residuals);
        }
    }

    /// The byte length [`Self::to_bytes`] produces, without building it: a
    /// caller sizing a chunk (`PlaidIndex::calc_size`) must not allocate the
    /// bytes just to measure them.
    pub fn byte_len(&self) -> usize {
        16 + self.bucket_cutoffs.len() * 4 + 4 + self.bucket_weights.len() * 4
    }

    /// C++: `PlaidQuantizer::Save` / `SaveToPtr`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(32 + self.bucket_cutoffs.len() * 4 + self.bucket_weights.len() * 4);
        out.extend_from_slice(&self.nbits.to_le_bytes());
        out.extend_from_slice(&self.embedding_dim.to_le_bytes());
        out.extend_from_slice(&self.avg_residual.to_le_bytes());
        let n_cutoffs = self.bucket_cutoffs.len() as u32;
        out.extend_from_slice(&n_cutoffs.to_le_bytes());
        for c in self.bucket_cutoffs.iter() {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&self.n_buckets.to_le_bytes());
        for w in self.bucket_weights.iter() {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// C++: `PlaidQuantizer::Load` / `LoadFromPtr`.
    /// `count` `f32`s at `at`: a range in `backing` when there is one, else a
    /// copy. Returns the table and the offset just past it.
    fn take_floats(
        bytes: &[u8],
        at: usize,
        count: usize,
        backing: Option<&std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    ) -> Result<(MappedF32, usize)> {
        let end = at + count * 4;
        let slice = bytes
            .get(at..end)
            .ok_or_else(|| Error::Invalid("PlaidQuantizer::Load: truncated".into()))?;
        // The packing before this table is a byte count, so the table need not
        // start on a `f32` boundary; `bytemuck` in `Deref` requires one. An
        // unaligned table falls back to the copy rather than panicking at query
        // time.
        let aligned = (slice.as_ptr() as usize).is_multiple_of(std::mem::align_of::<f32>());
        let table = match backing.filter(|_| aligned) {
            Some(owner) => {
                // The table is `f32`s inside the mapping; record where.
                let base = owner.as_ref().as_ref().as_ptr() as usize;
                MappedF32::Mapped(
                    std::sync::Arc::clone(owner),
                    (slice.as_ptr() as usize - base)..(slice.as_ptr() as usize - base + count * 4),
                )
            }
            // The owned path copies from whatever buffer the caller has, which
            // need not be aligned as `f32` (a caller may hand a slice that
            // starts mid-buffer); `pod_read_unaligned` is what the scalar
            // `from_le_bytes` loop did.
            None => MappedF32::Owned(
                slice
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect(),
            ),
        };
        Ok((table, end))
    }

    pub fn from_bytes(nbits: u32, embedding_dim: u32, bytes: &[u8]) -> Result<(Self, usize)> {
        Self::from_bytes_with(nbits, embedding_dim, bytes, None)
    }

    /// [`Self::from_bytes`] taking the bucket tables from `backing`.
    ///
    /// The cutoffs and weights are `f32` arrays, so a load has nothing to
    /// decode: with a backing they become ranges in the chunk mapping, and only
    /// a quantizer built from raw training data copies them.
    pub fn from_bytes_with(
        nbits: u32,
        embedding_dim: u32,
        bytes: &[u8],
        backing: Option<&std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    ) -> Result<(Self, usize)> {
        let mut quantizer = Self::new(nbits, embedding_dim)?;
        let mut at = 0usize;
        let read_u32 = |at: &mut usize| -> Result<u32> {
            let v = bytes
                .get(*at..*at + 4)
                .ok_or_else(|| Error::Invalid("PlaidQuantizer::Load: truncated".into()))?;
            *at += 4;
            Ok(u32::from_le_bytes(v.try_into().unwrap()))
        };
        let read_f32 = |at: &mut usize| -> Result<f32> {
            let v = bytes
                .get(*at..*at + 4)
                .ok_or_else(|| Error::Invalid("PlaidQuantizer::Load: truncated".into()))?;
            *at += 4;
            Ok(f32::from_le_bytes(v.try_into().unwrap()))
        };
        let read_nbits = read_u32(&mut at)?;
        let read_dim = read_u32(&mut at)?;
        if read_nbits != nbits || read_dim != embedding_dim {
            return Err(Error::Invalid(
                "PlaidQuantizer::Load: dimension mismatch".into(),
            ));
        }
        quantizer.avg_residual = read_f32(&mut at)?;
        let n_cutoffs = read_u32(&mut at)? as usize;
        let (cutoffs, cutoffs_end) = Self::take_floats(bytes, at, n_cutoffs, backing)?;
        at = cutoffs_end;
        quantizer.bucket_cutoffs = cutoffs;
        let n_buckets = read_u32(&mut at)?;
        if n_buckets != quantizer.n_buckets {
            return Err(Error::Invalid(
                "PlaidQuantizer::Load: n_buckets mismatch".into(),
            ));
        }
        let (weights, weights_end) = Self::take_floats(bytes, at, n_buckets as usize, backing)?;
        at = weights_end;
        quantizer.bucket_weights = weights;
        Ok((quantizer, at))
    }

    /// C++: `PlaidQuantizer::MemUsage`.
    pub fn mem_usage(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.bucket_cutoffs.len() * 4
            + self.bucket_weights.len() * 4
            + self.byte_reversed_bits_map.len()
            + self.bucket_weight_indices_lookup.len()
    }

    /// C++: `PlaidQuantizer::CopyFrom`.
    pub fn copy_from(&mut self, other: &Self) -> Result<()> {
        if other.nbits != self.nbits || other.embedding_dim != self.embedding_dim {
            return Err(Error::Invalid(
                "PlaidQuantizer::CopyFrom: dimension mismatch".into(),
            ));
        }
        self.avg_residual = other.avg_residual;
        self.bucket_cutoffs.clone_from(&other.bucket_cutoffs);
        self.bucket_weights.clone_from(&other.bucket_weights);
        Ok(())
    }
}

/// C++: `PlaidQuantizer::BuildLookupTables`.
fn build_lookup_tables(nbits: u32) -> ([u8; 256], Vec<u8>) {
    let nbits_mask = (1u32 << nbits) - 1;
    let mut reversed_map = [0u8; 256];
    for (i, slot) in reversed_map.iter_mut().enumerate() {
        let val = i as u32;
        let mut out = 0u32;
        let mut pos = 8i32;
        while pos >= nbits as i32 {
            let segment = (val >> (pos - nbits as i32)) & nbits_mask;
            let mut rev_segment = 0u32;
            for k in 0..nbits {
                if segment & (1u32 << k) != 0 {
                    rev_segment |= 1u32 << (nbits - 1 - k);
                }
            }
            out |= rev_segment;
            if pos > nbits as i32 {
                out <<= nbits;
            }
            pos -= nbits as i32;
        }
        *slot = out as u8;
    }
    let keys_per_byte = (8 / nbits) as usize;
    let mut indices = vec![0u8; 256 * keys_per_byte];
    let mask = (1u32 << nbits) - 1;
    for byte_val in 0..256u32 {
        for k in 0..keys_per_byte {
            let shift = (keys_per_byte - 1 - k) * nbits as usize;
            let index = (byte_val >> shift) & mask;
            indices[byte_val as usize * keys_per_byte + k] = index as u8;
        }
    }
    (reversed_map, indices)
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
    }

    /// C++: `PlaidQuantizerTest.test_train_quantize_dequantize`.
    #[test]
    fn train_quantize_dequantize() {
        let (nbits, dim, n) = (4u32, 32u32, 256usize);
        let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
        assert_eq!(q.nbits(), nbits);
        assert_eq!(q.embedding_dim(), dim);
        assert_eq!(q.n_buckets(), 16);
        assert_eq!(q.packed_dim(), (dim * nbits).div_ceil(8));

        let mut rng = Normal::new(42);
        let residuals: Vec<f32> = (0..n * dim as usize)
            .map(|_| rng.next_f32() * 0.1)
            .collect();
        q.train(&residuals, n).unwrap();
        let packed = q.quantize(&residuals, n).unwrap();
        assert_eq!(packed.len(), n * q.packed_dim() as usize);

        let centroid_ids = vec![0u32; n];
        let centroids = vec![0f32; dim as usize];
        let mut reconstructed = vec![0f32; n * dim as usize];
        q.dequantize(&centroid_ids, &packed, n, &mut reconstructed, &centroids, 1)
            .unwrap();
        assert!(reconstructed.iter().all(|v| v.is_finite()));
    }

    /// C++: `PlaidQuantizerTest.test_2bit_quantization`.
    #[test]
    fn two_bit_quantization() {
        let (nbits, dim, n) = (2u32, 16u32, 64usize);
        let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
        assert_eq!(q.n_buckets(), 4);
        let mut rng = Normal::new(42);
        let residuals: Vec<f32> = (0..n * dim as usize)
            .map(|_| rng.next_f32() * 0.1)
            .collect();
        q.train(&residuals, n).unwrap();
        let packed = q.quantize(&residuals, n).unwrap();
        assert_eq!(packed.len(), n * ((dim * nbits).div_ceil(8) as usize));
    }

    /// Timing harness for the two halves of a PLAID exact score: building the
    /// position LUT (once per query token) and walking embeddings through it
    /// (once per candidate token, the hottest loop of a search).
    ///
    /// ```text
    /// cargo test --release -p index --lib position_lut_throughput -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "bench: timing"]
    fn position_lut_throughput() {
        let (nbits, dim) = (4u32, 128u32);
        let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
        let n = 4096usize;
        let residuals: Vec<f32> = (0..n * dim as usize)
            .map(|i| ((i % 37) as f32) * 0.01)
            .collect();
        q.train(&residuals, n).unwrap();
        let packed = q.quantize(&residuals, n).unwrap();
        let query: Vec<f32> = (0..dim).map(|i| i as f32 * 0.5).collect();
        let table = q.ip_distance_table(&query).unwrap();
        let mut lut = vec![0f32; q.packed_dim() as usize * 256];

        let rounds = 20;
        let t0 = std::time::Instant::now();
        for _ in 0..rounds {
            q.build_position_lut(&table, &mut lut).unwrap();
        }
        let build = t0.elapsed() / rounds;

        let mut acc = 0f32;
        let t0 = std::time::Instant::now();
        for _ in 0..rounds {
            for id in 0..n {
                acc += q.single_ip_distance_from_lut(id, &lut, &packed);
            }
        }
        let score = t0.elapsed() / rounds;
        eprintln!(
            "build_position_lut={build:?} score_n={n}={score:?} per_embedding={:?} acc={acc}",
            score / n as u32
        );
    }

    /// The two speed-ups (one decode per byte value in the build, row-wise LUT
    /// indexing in the walk) may only remove work, never change the arithmetic:
    /// the reference loops are written out here and compared bit for bit.
    ///
    /// Note the LUT itself is *not* bit-identical to `single_ip_distance`: it
    /// sums a byte's keys into `contrib` before adding that to the total, which
    /// is the reference's own grouping (and therefore what the C++ produces).
    #[test]
    fn the_optimised_lut_matches_the_reference_arithmetic() {
        for nbits in [2u32, 4u32] {
            let dim = 16u32;
            let n = 32usize;
            let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
            let residuals: Vec<f32> = (0..n * dim as usize)
                .map(|i| (((i * 7919) % 101) as f32 - 50.0) * 0.037)
                .collect();
            q.train(&residuals, n).unwrap();
            let packed = q.quantize(&residuals, n).unwrap();
            let query: Vec<f32> = (0..dim).map(|i| (i as f32 + 0.25) * 0.5).collect();
            let table = q.ip_distance_table(&query).unwrap();

            let keys_per_byte = (8 / nbits) as usize;
            let n_buckets = q.n_buckets as usize;
            let packed_dim = q.packed_dim as usize;
            let mut expected = vec![0f32; packed_dim * 256];
            for j in 0..packed_dim {
                // The reference stops at the last embedding dimension too: an
                // unaligned width leaves padding keys in the final byte.
                let first = j * keys_per_byte;
                let valid = keys_per_byte.min(dim as usize - first);
                for v in 0..256 {
                    let reversed = q.byte_reversed_bits_map[v] as usize;
                    let mut contrib = 0.0f32;
                    for k in 0..valid {
                        let bucket =
                            q.bucket_weight_indices_lookup[reversed * keys_per_byte + k] as usize;
                        contrib += table[(first + k) * n_buckets + bucket];
                    }
                    expected[j * 256 + v] = contrib;
                }
            }
            let mut lut = vec![0f32; packed_dim * 256];
            q.build_position_lut(&table, &mut lut).unwrap();
            for (got, want) in lut.iter().zip(&expected) {
                assert_eq!(got.to_bits(), want.to_bits(), "nbits={nbits} LUT");
            }

            for id in 0..n {
                let row = &packed[id * packed_dim..(id + 1) * packed_dim];
                let mut reference = 0.0f32;
                for (j, &byte) in row.iter().enumerate() {
                    reference += lut[j * 256 + byte as usize];
                }
                let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
                assert_eq!(
                    reference.to_bits(),
                    fast.to_bits(),
                    "nbits={nbits} id={id}: {reference} vs {fast}"
                );
            }
        }
    }

    /// A dimension that does not fill its last packed byte leaves padding keys
    /// behind. The LUT build has to stop at the last real dimension instead of
    /// reading past `ip_table`, and the resulting score must still agree with
    /// the direct (byte-unpacking) path, which already stops at `dim`.
    #[test]
    fn unaligned_dimensions_stay_inside_the_table() {
        for nbits in [2u32, 4u32] {
            for dim in [3u32, 5, 7, 9, 13] {
                let n = 16usize;
                let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
                let residuals: Vec<f32> = (0..n * dim as usize)
                    .map(|i| (((i * 37) % 23) as f32 - 11.0) * 0.125)
                    .collect();
                q.train(&residuals, n).unwrap();
                let packed = q.quantize(&residuals, n).unwrap();
                assert_eq!(
                    packed.len(),
                    n * q.packed_dim() as usize,
                    "nbits={nbits} dim={dim}"
                );
                let query: Vec<f32> = (0..dim).map(|i| (i as f32 + 0.5) * 0.25).collect();
                let table = q.ip_distance_table(&query).unwrap();
                let mut lut = vec![0f32; q.packed_dim() as usize * 256];
                q.build_position_lut(&table, &mut lut).unwrap();
                for id in 0..n {
                    let direct = q.single_ip_distance(id, &table, &packed);
                    let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
                    assert!(
                        (direct - fast).abs() < 1e-4,
                        "nbits={nbits} dim={dim} id={id}: {direct} vs {fast}"
                    );
                }
            }
        }
    }

    #[test]
    fn ip_table_and_position_lut_agree() {
        let (nbits, dim, n) = (4u32, 8u32, 4usize);
        let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
        let residuals: Vec<f32> = (0..n * dim as usize).map(|i| i as f32 * 0.01).collect();
        q.train(&residuals, n).unwrap();
        let packed = q.quantize(&residuals, n).unwrap();
        let query: Vec<f32> = (0..dim).map(|i| i as f32 + 0.5).collect();
        let table = q.ip_distance_table(&query).unwrap();
        let mut lut = vec![0f32; q.packed_dim() as usize * 256];
        q.build_position_lut(&table, &mut lut).unwrap();
        for id in 0..n {
            let direct = q.single_ip_distance(id, &table, &packed);
            let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
            assert!((direct - fast).abs() < 1e-5, "{direct} vs {fast}");
        }
    }

    #[test]
    fn save_and_load_roundtrip() {
        let mut q = PlaidQuantizer::new(4, 8).unwrap();
        let residuals: Vec<f32> = (0..32).map(|i| (i as f32).sin()).collect();
        q.train(&residuals, 4).unwrap();
        let bytes = q.to_bytes();
        let (loaded, used) = PlaidQuantizer::from_bytes(4, 8, &bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(loaded.avg_residual(), q.avg_residual());
        assert_eq!(loaded.bucket_cutoffs(), q.bucket_cutoffs());
        assert_eq!(loaded.bucket_weights(), q.bucket_weights());
    }
}
