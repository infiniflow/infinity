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

//! PLAID multi-vector (tensor) index.
//!
//! C++: `src/storage/knn_index/plaid/*.cppm` — residual quantizer, global
//! centroids, in-memory index, on-disk index and disk merger. Each Rust type
//! keeps the reference's public methods and byte-level persistence format.

pub mod centroids;
pub mod index;
pub mod merger;
pub mod quantizer;

pub use centroids::PlaidGlobalCentroids;
pub use index::{Bitmask, PlaidGatherConfig, PlaidIndex, PlaidQueryResult};
pub use merger::{
    MergeProgress, PlaidIndexDiskMerger, PlaidMergeManifest, PlaidMergeManifestChunk,
    PlaidMergeSizeInfo,
};
pub use quantizer::PlaidQuantizer;

fn read_le_at<const N: usize>(
    bytes: &[u8],
    at: &mut usize,
    truncated: &str,
) -> ::common::Result<[u8; N]> {
    let v = bytes
        .get(*at..*at + N)
        .ok_or_else(|| ::common::Error::Invalid(truncated.into()))?;
    *at += N;
    Ok(v.try_into().unwrap())
}

/// Reads one little-endian `u32` from a sectioned buffer, advancing `at`.
pub(crate) fn read_u32_le_at(
    bytes: &[u8],
    at: &mut usize,
    truncated: &str,
) -> ::common::Result<u32> {
    Ok(u32::from_le_bytes(read_le_at::<4>(bytes, at, truncated)?))
}

/// Reads one little-endian `u64` from a sectioned buffer, advancing `at`.
pub(crate) fn read_u64_le_at(
    bytes: &[u8],
    at: &mut usize,
    truncated: &str,
) -> ::common::Result<u64> {
    Ok(u64::from_le_bytes(read_le_at::<8>(bytes, at, truncated)?))
}

/// Reads one little-endian `f32` from a sectioned buffer, advancing `at`.
pub(crate) fn read_f32_le_at(
    bytes: &[u8],
    at: &mut usize,
    truncated: &str,
) -> ::common::Result<f32> {
    Ok(f32::from_le_bytes(read_le_at::<4>(bytes, at, truncated)?))
}

/// Pushes the shared PLAID centroid header fields.
pub(crate) fn push_plaid_centroid_header(
    out: &mut Vec<u8>,
    embedding_dimension: u32,
    nbits: u32,
    n_centroids: u32,
    has_quantizer: bool,
) {
    out.extend_from_slice(&embedding_dimension.to_le_bytes());
    out.extend_from_slice(&nbits.to_le_bytes());
    out.extend_from_slice(&n_centroids.to_le_bytes());
    out.push(u8::from(has_quantizer));
}

/// Pushes the shared PLAID centroid header, centroids and norm table.
pub(crate) fn push_plaid_centroids(
    out: &mut Vec<u8>,
    embedding_dimension: u32,
    nbits: u32,
    n_centroids: u32,
    has_quantizer: bool,
    centroids: &[f32],
    norms: &[f32],
) {
    push_plaid_centroid_header(out, embedding_dimension, nbits, n_centroids, has_quantizer);
    for value in centroids {
        out.extend_from_slice(&value.to_le_bytes());
    }
    for value in norms {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Serializes the global centroid header, tables and optional quantizer.
pub(crate) fn serialize_plaid_centroids(
    embedding_dimension: u32,
    nbits: u32,
    n_centroids: u32,
    centroids: &[f32],
    norms: &[f32],
    quantizer: Option<&PlaidQuantizer>,
) -> Vec<u8> {
    let mut out = Vec::new();
    push_plaid_centroids(
        &mut out,
        embedding_dimension,
        nbits,
        n_centroids,
        quantizer.is_some(),
        centroids,
        norms,
    );
    if let Some(quantizer) = quantizer {
        quantizer.save(&mut out);
    }
    out
}

/// Worker count for the parallel PLAID k-means.
pub(crate) fn plaid_kmeans_threads() -> usize {
    std::env::var("INF_KMEANS_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
}
