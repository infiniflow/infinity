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

//! RaBitQ: randomized binary quantization for HNSW.
//!
//! Port of `src/storage/knn_index/knn_hnsw/data_store/rabitq_vec_store.cppm`
//! and the RaBitQ distance kernels in `dist_func_{l2,cos,ip}.cppm`.
//!
//! A vector is rotated by a random orthogonal matrix, centered on the rotated
//! centroid, normalized and stored as a 1-bit sign code plus four scalars
//! (`raw_norm`, `norm`, `sum`, `error`). The query is quantized to u8 per
//! dimension (mean scalar quantization); both sides recover the inner product
//! with the RaBitQ estimators before the metric is recomputed.

/// The metric decides the recovery formula.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    L2,
    Ip,
    Cos,
}

/// One compressed vector: C++ `RabitqStoreData<f32, u8>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RabitqData {
    /// `||o||^2` of the raw (padded) vector.
    pub raw_norm: f32,
    /// `||o_r - c||` after the rotation.
    pub norm: f32,
    /// Number of set bits in the code.
    pub sum: f32,
    /// `<bar{o}, o>`: the quantization error factor.
    pub error: f32,
    /// One sign bit per dimension, LSB first. A window into the chunk mapping
    /// once loaded; owned while building.
    pub code: crate::lvq::CodeBytes,
}

/// One quantized query: C++ `RabitqQueryData<f32, u8>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RabitqQuery {
    pub raw_norm: f32,
    pub norm: f32,
    pub sum: f32,
    pub lower_bound: f32,
    pub delta: f32,
    pub code: Vec<u8>,
}

const TOLERANCE: f32 = 1e-5;
const COMPRESS_BUCKET_SIZE: f32 = 255.0;

fn is_approx_zero(x: f32) -> bool {
    x.abs() < TOLERANCE
}

/// C++ `AlignUp(origin_dim, 8)`.
fn align_up(n: usize, a: usize) -> usize {
    n.div_ceil(a) * a
}

/// C++ `GenerateRandomOrthogonalMatrix`: identity composed with random Givens
/// rotations. The reference seeds from `std::random_device`; the seed here is
/// explicit so a built index is reproducible (the matrix is then persisted).
pub fn random_orthogonal_matrix(dim: usize, seed: u64) -> Vec<f32> {
    let mut rom = vec![0.0f32; dim * dim];
    for i in 0..dim {
        rom[i * dim + i] = 1.0;
    }
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f32 / (1u64 << 53) as f32
    };
    for i in 0..dim {
        for j in (i + 1)..dim {
            let angle = 2.0 * std::f32::consts::PI * (next() * 2.0 - 1.0);
            let (s, c) = angle.sin_cos();
            for k in 0..dim {
                let q_ik = rom[k * dim + i] * c - rom[k * dim + j] * s;
                let q_jk = rom[k * dim + i] * s + rom[k * dim + j] * c;
                rom[k * dim + i] = q_ik;
                rom[k * dim + j] = q_jk;
            }
        }
    }
    rom
}

/// `row_vector * matrix` (C++ `matrixA_multiply_matrixB_output_to_C` with
/// `1 x dim` by `dim x dim`, row-major).
fn rotate(v: &[f32], rot: &[f32], dim: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; dim];
    for (j, o) in out.iter_mut().enumerate() {
        let mut sum = 0.0f32;
        for (i, x) in v.iter().enumerate().take(dim) {
            sum += x * rot[i * dim + j];
        }
        *o = sum;
    }
    out
}

/// `row_vector * matrix^T` (the inverse rotation).
fn inverse_rotate(v: &[f32], rot: &[f32], dim: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; dim];
    for (j, o) in out.iter_mut().enumerate() {
        let mut sum = 0.0f32;
        for (i, x) in v.iter().enumerate().take(dim) {
            sum += x * rot[j * dim + i];
        }
        *o = sum;
    }
    out
}

/// The RaBitQ store of one chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct RabitqStore {
    origin_dim: usize,
    dim: usize,
    /// The rotation matrix (`dim x dim` `f32`, 4 MB at dims=1024). `Mapped`
    /// when loaded from a chunk, where the bytes already are those floats.
    rom: LvqVec,
    rot_centroid: LvqVec,
    metric: Metric,
    data: Records,
}

/// A `f32` array that is either owned or a window into a chunk mapping.
///
/// `Deref<Target = [f32]>`, so every reader is unchanged.
#[derive(Clone, Debug)]
pub enum LvqVec {
    Owned(Vec<f32>),
    Mapped(crate::lvq::MappedF32s),
}

impl Default for LvqVec {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl PartialEq for LvqVec {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl std::ops::Deref for LvqVec {
    type Target = [f32];

    fn deref(&self) -> &[f32] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(m) => m,
        }
    }
}

/// The compressed records of a store: owned while building, addressed by offset
/// once loaded.
///
/// Every record is `16 + dim / 8` bytes, so record `i` starts at
/// `i * record_size`. Holding a `Vec<RabitqData>` instead meant a heap `Vec<u8>`
/// per vector for codes that are already in the file.
#[derive(Clone, Debug, PartialEq)]
pub enum Records {
    Owned(Vec<RabitqData>),
    Mapped(MappedRecords),
}

#[derive(Clone)]
pub struct MappedRecords {
    owner: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
    at: usize,
    record_size: usize,
    code_len: usize,
    n: usize,
}

impl std::fmt::Debug for MappedRecords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedRecords")
            .field("n", &self.n)
            .field("record_size", &self.record_size)
            .finish_non_exhaustive()
    }
}

impl PartialEq for MappedRecords {
    fn eq(&self, other: &Self) -> bool {
        self.n == other.n
            && self.record_size == other.record_size
            && self.code_len == other.code_len
    }
}

impl MappedRecords {
    fn record(&self, index: usize) -> Option<RabitqData> {
        if index >= self.n {
            return None;
        }
        let bytes = self.owner.as_ref().as_ref();
        let start = self.at + index * self.record_size;
        let head = bytes.get(start..start + 16)?;
        let code_at = start + 16;
        let code_bytes = bytes.get(code_at..code_at + self.code_len)?;
        let read = |o: usize| f32::from_le_bytes(head[o..o + 4].try_into().unwrap());
        Some(RabitqData {
            raw_norm: read(0),
            norm: read(4),
            sum: read(8),
            error: read(12),
            code: crate::lvq::CodeBytes::mapped(std::sync::Arc::clone(&self.owner), code_bytes),
        })
    }
}

impl Records {
    fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Mapped(m) => m.n,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, index: usize) -> Option<RabitqData> {
        match self {
            Self::Owned(v) => v.get(index).cloned(),
            Self::Mapped(m) => m.record(index),
        }
    }

    fn as_owned(&self) -> Option<&[RabitqData]> {
        match self {
            Self::Owned(v) => Some(v),
            Self::Mapped(_) => None,
        }
    }
}

impl RabitqStore {
    /// C++ `RabitqVecStoreMeta::Make(origin_dim)`.
    pub fn new(origin_dim: usize, metric: Metric, seed: u64) -> Self {
        let dim = align_up(origin_dim, 8);
        Self {
            origin_dim,
            dim,
            rom: LvqVec::Owned(random_orthogonal_matrix(dim, seed)),
            rot_centroid: LvqVec::Owned(vec![0.0f32; dim]),
            metric,
            data: Records::Owned(Vec::new()),
        }
    }

    pub fn origin_dim(&self) -> usize {
        self.origin_dim
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn metric(&self) -> Metric {
        self.metric
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn rom(&self) -> &[f32] {
        &self.rom
    }

    pub fn rot_centroid(&self) -> &[f32] {
        &self.rot_centroid
    }

    /// The record at `index`, from wherever it lives.
    pub fn record(&self, index: usize) -> Option<RabitqData> {
        self.data.get(index)
    }

    pub fn data(&self) -> Option<&[RabitqData]> {
        self.data.as_owned()
    }

    /// Bytes one compressed vector occupies (C++ `compress_data_size`).
    pub fn record_size(&self) -> usize {
        16 + self.dim / 8
    }

    fn padded(&self, v: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; self.dim];
        out[..v.len().min(self.origin_dim)].copy_from_slice(&v[..v.len().min(self.origin_dim)]);
        out
    }

    /// Sets the rotated centroid without storing any code (`Optimize`'s
    /// training half).
    pub fn train<V: AsRef<[f32]>>(&mut self, vectors: &[V]) {
        if vectors.is_empty() {
            return;
        }
        let mut centroid = vec![0.0f32; self.dim];
        for v in vectors {
            let p = self.padded(v.as_ref());
            for (j, x) in p.iter().enumerate() {
                centroid[j] += x;
            }
        }
        let n = vectors.len() as f32;
        for c in &mut centroid {
            *c /= n;
        }
        self.rot_centroid = LvqVec::Owned(rotate(&centroid, &self.rom, self.dim));
    }

    /// C++ `RabitqVecStoreMeta::Optimize`: the rotated centroid is the mean of
    /// the raw vectors, rotated; then the store is (re)compressed.
    pub fn build(&mut self, vectors: &[Vec<f32>]) {
        self.train(vectors);
        self.data = Records::Owned(Vec::new());
        for v in vectors {
            self.compress(v);
        }
    }

    /// C++ `CompressToCode`.
    pub fn compress(&mut self, v: &[f32]) -> RabitqData {
        let src = self.padded(v);
        let raw_norm: f32 = src.iter().map(|x| x * x).sum();
        let mut rot = rotate(&src, &self.rom, self.dim);
        let mut norm: f32 = rot
            .iter()
            .zip(self.rot_centroid.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        norm = if is_approx_zero(norm) {
            1.0
        } else {
            norm.sqrt()
        };
        for (r, c) in rot.iter_mut().zip(self.rot_centroid.iter()) {
            *r = (*r - *c) / norm;
        }
        let mut code = vec![0u8; self.dim / 8];
        let mut sum = 0.0f32;
        for (d, x) in rot.iter().enumerate() {
            if *x >= 0.0 {
                sum += 1.0;
                code[d / 8] |= 1 << (d % 8);
            }
        }
        let inv_sqrt_d = 1.0 / (self.dim as f32).sqrt();
        let mut error = 0.0f32;
        for (d, x) in rot.iter().enumerate() {
            let bit = (code[d / 8] >> (d % 8)) & 1;
            let x_i = if bit == 1 { inv_sqrt_d } else { -inv_sqrt_d };
            error += x_i * *x;
        }
        error = if is_approx_zero(error) { 0.8 } else { error };
        let record = RabitqData {
            raw_norm,
            norm,
            sum,
            error,
            code: crate::lvq::CodeBytes::owned(code),
        };
        match &mut self.data {
            Records::Owned(v) => {
                v.push(record);
                v.last().unwrap().clone()
            }
            Records::Mapped(_) => unreachable!("compress into a mapped Rabitq store"),
        }
    }

    /// C++ `CompressToQuery`.
    pub fn make_query(&self, v: &[f32]) -> RabitqQuery {
        let src = self.padded(v);
        let raw_norm: f32 = src.iter().map(|x| x * x).sum();
        let mut rot = rotate(&src, &self.rom, self.dim);
        let mut norm: f32 = rot
            .iter()
            .zip(self.rot_centroid.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        norm = if is_approx_zero(norm) {
            1.0
        } else {
            norm.sqrt()
        };
        for (r, c) in rot.iter_mut().zip(self.rot_centroid.iter()) {
            *r = (*r - *c) / norm;
        }
        let mut lower_bound = f32::MAX;
        let mut upper_bound = f32::MIN;
        for x in &rot {
            lower_bound = lower_bound.min(*x);
            upper_bound = upper_bound.max(*x);
        }
        let delta = (upper_bound - lower_bound) / COMPRESS_BUCKET_SIZE;
        let inv_delta = if is_approx_zero(delta) {
            0.0
        } else {
            1.0 / delta
        };
        let mut code = vec![0u8; self.dim];
        let mut sum = 0.0f32;
        for (d, x) in rot.iter().enumerate() {
            let val = ((*x - lower_bound) * inv_delta).round();
            sum += val;
            code[d] = val.clamp(0.0, 255.0) as u8;
        }
        RabitqQuery {
            raw_norm,
            norm,
            sum,
            lower_bound,
            delta,
            code,
        }
    }

    fn ip_estimate(query: &RabitqQuery, base: &RabitqData, dim: usize) -> f32 {
        let mut estimate = 0.0f32;
        for d in 0..dim {
            if (base.code[d / 8] >> (d % 8)) & 1 == 1 {
                estimate += f32::from(query.code[d]);
            }
        }
        estimate
    }

    fn recover_ip(
        ip: f32,
        dim: usize,
        base_sum: f32,
        query_sum: f32,
        lower: f32,
        delta: f32,
    ) -> f32 {
        let inv_sqrt_d = 1.0 / (dim as f32).sqrt();
        let d = dim as f32;
        let p1 = inv_sqrt_d * 2.0 * delta * ip;
        let p2 = inv_sqrt_d * 2.0 * lower * base_sum;
        let p3 = inv_sqrt_d * delta * query_sum;
        let p4 = d * inv_sqrt_d * lower;
        p1 + p2 - p3 - p4
    }

    fn recover_l2(ip: f32, base_norm: f32, query_norm: f32) -> f32 {
        let p1 = base_norm * base_norm;
        let p2 = query_norm * query_norm;
        let p3 = 2.0 * base_norm * query_norm * ip;
        p1 + p2 - p3
    }

    /// The RaBitQ distance used by the HNSW graph (smaller is closer).
    pub fn distance(&self, query: &RabitqQuery, index: usize) -> Option<f32> {
        let base = self.data.get(index)?;
        let estimate = Self::ip_estimate(query, &base, self.dim);
        let ip = Self::recover_ip(
            estimate,
            self.dim,
            base.sum,
            query.sum,
            query.lower_bound,
            query.delta,
        );
        let res = Self::recover_l2(ip / base.error, base.norm, query.norm);
        Some(match self.metric {
            Metric::L2 => res,
            Metric::Ip => {
                if is_approx_zero(base.raw_norm) || is_approx_zero(query.raw_norm) {
                    1.0
                } else {
                    1.0 - (query.raw_norm * query.raw_norm + base.raw_norm * base.raw_norm - res)
                        * 0.5
                }
            }
            Metric::Cos => {
                if is_approx_zero(base.raw_norm) || is_approx_zero(query.raw_norm) {
                    1.0
                } else {
                    1.0 - (query.raw_norm * query.raw_norm + base.raw_norm * base.raw_norm - res)
                        * 0.5
                        / (query.raw_norm * base.raw_norm)
                }
            }
        })
    }

    /// C++ `DecompressCode`: 1-bit code -> rotated vector -> inverse rotation.
    pub fn decompress(&self, index: usize) -> Option<Vec<f32>> {
        let d = self.data.get(index)?;
        let inv_sqrt_d = 1.0 / (self.dim as f32).sqrt();
        let mut rot = vec![0.0f32; self.dim];
        for (j, r) in rot.iter_mut().enumerate() {
            let bit = (d.code[j / 8] >> (j % 8)) & 1;
            *r = if bit == 1 { inv_sqrt_d } else { -inv_sqrt_d };
        }
        for (r, c) in rot.iter_mut().zip(self.rot_centroid.iter()) {
            *r = *r * d.norm + *c;
        }
        Some(inverse_rotate(&rot, &self.rom, self.dim))
    }

    /// C++ `Meta::Save`: origin dim, rotation matrix and rotated centroid.
    pub fn meta_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 4 * self.dim * self.dim + 4 * self.dim);
        out.extend_from_slice(&(self.origin_dim as u64).to_le_bytes());
        for x in self.rom.iter() {
            out.extend_from_slice(&x.to_le_bytes());
        }
        for x in self.rot_centroid.iter() {
            out.extend_from_slice(&x.to_le_bytes());
        }
        out
    }

    /// C++ `Inner::Save`: the per-vector records.
    pub fn records_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len() * self.record_size());
        for d in self.data.as_owned().unwrap_or(&[]) {
            out.extend_from_slice(&d.raw_norm.to_le_bytes());
            out.extend_from_slice(&d.norm.to_le_bytes());
            out.extend_from_slice(&d.sum.to_le_bytes());
            out.extend_from_slice(&d.error.to_le_bytes());
            out.extend_from_slice(d.code.as_slice());
        }
        out
    }

    /// C++ `Meta::Save` + `Inner::Save`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.meta_bytes();
        out.extend_from_slice(&self.records_bytes());
        out
    }

    /// Loads the meta blob (C++ `LoadFromPtr`).
    pub fn from_meta(metric: Metric, bytes: &[u8]) -> Option<(Self, usize)> {
        Self::from_meta_with(metric, bytes, None)
    }

    /// [`Self::from_meta`] borrowing the matrix and centroid from `backing`
    /// instead of decoding them.
    ///
    /// `rom` is `dim * dim` `f32` (4 MB at dims=1024) and the chunk stores it as
    /// those floats, so a load has nothing to decode. Without a backing (the
    /// builder, the tests) the same bytes are copied out.
    pub fn from_meta_with(
        metric: Metric,
        bytes: &[u8],
        backing: Option<std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    ) -> Option<(Self, usize)> {
        if bytes.len() < 8 {
            return None;
        }
        let origin_dim = u64::from_le_bytes(bytes[0..8].try_into().ok()?) as usize;
        let dim = align_up(origin_dim, 8);
        let mut at = 8;
        if bytes.len() < at + 4 * dim * dim + 4 * dim {
            return None;
        }
        let rom_bytes = bytes.get(at..at + 4 * dim * dim)?;
        at += 4 * dim * dim;
        let centroid_bytes = bytes.get(at..at + 4 * dim)?;
        at += 4 * dim;
        let (rom, rot_centroid) = match backing {
            Some(owner) => (
                LvqVec::Mapped(crate::lvq::MappedF32s::new(
                    std::sync::Arc::clone(&owner),
                    rom_bytes,
                )?),
                LvqVec::Mapped(crate::lvq::MappedF32s::new(owner, centroid_bytes)?),
            ),
            None => {
                let decode = |b: &[u8]| -> Vec<f32> {
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect()
                };
                (
                    LvqVec::Owned(decode(rom_bytes)),
                    LvqVec::Owned(decode(centroid_bytes)),
                )
            }
        };
        Some((
            Self {
                origin_dim,
                dim,
                rom,
                rot_centroid,
                metric,
                data: Records::Owned(Vec::new()),
            },
            at,
        ))
    }

    /// Loads the per-vector records into an existing meta.
    ///
    /// With `backing`, nothing is read here: `Records::Mapped` keeps the offset
    /// and the stride, and `record(i)` builds the window when one is asked for.
    /// That is what a loaded store holds - five numbers instead of a heap
    /// `Vec<u8>` per vector.
    pub fn load_records(
        &mut self,
        records: &[u8],
        backing: Option<std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
        n: usize,
    ) -> Option<()> {
        let record = self.record_size();
        if records.len() < n * record {
            return None;
        }
        if let Some(owner) = backing {
            let base = owner.as_ref().as_ref().as_ptr() as usize;
            let at = records.as_ptr() as usize - base;
            self.data = Records::Mapped(MappedRecords {
                owner,
                at,
                record_size: record,
                code_len: self.dim / 8,
                n,
            });
            return Some(());
        }
        self.data = Records::Owned(Vec::with_capacity(n));
        let mut at = 0;
        for _ in 0..n {
            let read =
                |o: usize| f32::from_le_bytes(records[at + o..at + o + 4].try_into().unwrap());
            let record_val = RabitqData {
                raw_norm: read(0),
                norm: read(4),
                sum: read(8),
                error: read(12),
                code: crate::lvq::CodeBytes::owned(
                    records[at + 16..at + 16 + self.dim / 8].to_vec(),
                ),
            };
            at += record;
            match &mut self.data {
                Records::Owned(v) => v.push(record_val),
                Records::Mapped(_) => unreachable!("just assigned"),
            }
        }
        Some(())
    }

    /// Loads a complete store from the meta and record blobs.
    pub fn from_parts(metric: Metric, meta: &[u8], records: &[u8], n: usize) -> Option<Self> {
        Self::from_parts_with(metric, meta, records, None, n)
    }

    /// [`Self::from_parts`] borrowing both the meta and the records from
    /// `backing`.
    pub fn from_parts_with(
        metric: Metric,
        meta: &[u8],
        records: &[u8],
        backing: Option<std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
        n: usize,
    ) -> Option<Self> {
        let (mut store, _) = Self::from_meta_with(metric, meta, backing.clone())?;
        store.load_records(records, backing, n)?;
        Some(store)
    }

    /// Loads a meta-and-records blob (the standalone unit-test layout).
    pub fn from_bytes(metric: Metric, bytes: &[u8], n: usize) -> Option<(Self, usize)> {
        let (mut store, at) = Self::from_meta(metric, bytes)?;
        let record = store.record_size();
        store.load_records(&bytes[at..], None, n)?;
        Some((store, at + n * record))
    }
}

#[cfg(test)]
#[path = "rabitq_tests_ut.rs"]
mod tests;
