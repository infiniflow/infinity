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

/// Reads one little-endian `u32` from a sectioned buffer, advancing `at`.
pub(crate) fn read_u32_le_at(
    bytes: &[u8],
    at: &mut usize,
    truncated: &str,
) -> ::common::Result<u32> {
    let v = bytes
        .get(*at..*at + 4)
        .ok_or_else(|| ::common::Error::Invalid(truncated.into()))?;
    *at += 4;
    Ok(u32::from_le_bytes(v.try_into().unwrap()))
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
