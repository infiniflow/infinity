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

//! The reference's HNSW handler: the search/insert entry point over a graph.
//!
//! A sealed chunk loads an [`HnswHandler`] from its `chunk_n.idx`; the memory
//! segment owns one as well (`HnswIndexInMem`). Callers insert a batch of
//! vectors (`InsertVecs`) and query through `SearchIndex`.
//!
//! C++: `src/storage/knn_index/knn_hnsw/hnsw_handler.cppm`.

use crate::vector::HnswIndex;

/// The subset of `KnnSearchOption` the port applies.
/// C++: `KnnSearchOption` (`knn_hnsw/hnsw_common.cppm`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KnnSearchOption {
    /// `ef_`: candidate list size for the bottom layer.
    pub ef: Option<usize>,
}

/// C++: `HnswHandler`.
pub struct HnswHandler {
    index: HnswIndex,
}

impl HnswHandler {
    /// C++: `HnswHandler(index_base, column_def)` / `Make`.
    pub fn new(dims: usize, m: usize, ef_construction: usize, ef_search: usize) -> Self {
        Self {
            index: HnswIndex::new(dims, m, ef_construction, ef_search),
        }
    }

    /// C++: `InitAbstractIndex` / the read path — adopt an already built graph.
    pub fn from_index(index: HnswIndex) -> Self {
        Self { index }
    }

    /// C++: `InsertVecs(Iter, config)`.
    ///
    /// The reference stores the whole batch and then builds it in buckets
    /// in parallel buckets (`kBuildBucketSize`); `add_batch` does the same.
    /// Returns the number of vectors inserted; vectors with the
    /// wrong dimension are skipped.
    pub async fn insert_vecs<I>(&mut self, vectors: I) -> usize
    where
        I: IntoIterator<Item = Vec<f32>>,
        I::IntoIter: Send,
    {
        self.insert_vecs_threaded(vectors, 1).await
    }

    /// `InsertVecs` with the dense-index pool size; `threads <= 1` keeps the
    /// serial path.
    pub async fn insert_vecs_threaded<I>(&mut self, vectors: I, threads: usize) -> usize
    where
        I: IntoIterator,
        I::Item: AsRef<[f32]> + Send + Sync,
        I::IntoIter: Send,
    {
        let dims = self.index.dims();
        let batch: Vec<I::Item> = vectors
            .into_iter()
            .filter(|v| v.as_ref().len() == dims)
            .collect();
        if batch.is_empty() {
            return 0;
        }
        self.index.add_batch(&batch, threads).await
    }
    /// C++: `SearchIndex(q, k, option)` without a filter.
    pub fn search_index(
        &self,
        query: &[f32],
        k: usize,
        option: KnnSearchOption,
    ) -> Vec<(usize, f32)> {
        match option.ef {
            Some(ef) => self.index.search_with_ef(query, k, ef),
            None => self.index.search(query, k),
        }
    }

    /// C++: `SearchIndex(q, k, filter, option)` - the filtered overload.
    ///
    /// `allow` is the reference's `BitmaskFilter`: a rejected vertex is still
    /// traversed (dropping it would break the graph's connectivity) and only
    /// kept out of the result heap. Labels are the caller's, so this takes the
    /// graph's node index; `labels[node]` is the row.
    pub fn search_index_filtered(
        &self,
        query: &[f32],
        k: usize,
        option: KnnSearchOption,
        allow: &dyn Fn(usize) -> bool,
    ) -> Vec<(usize, f32)> {
        let ef = option.ef.unwrap_or_else(|| self.index.ef_search());
        self.index.search_filtered(query, k, ef, allow)
    }

    /// C++: `MemUsage`.
    pub fn mem_usage(&self) -> usize {
        self.index.mem_usage()
    }

    /// C++: `HnswHandler::GetInfo` — `(mem_usage, row_count)`.
    pub fn get_info(&self) -> (usize, usize) {
        (self.mem_usage(), self.len())
    }

    /// C++: `HnswHandler::GetSizeInBytes` — the graph's serialized size.
    pub fn size_in_bytes(&self) -> usize {
        self.index.size_in_bytes()
    }

    /// C++: `HnswHandler::CompressToLVQ` — re-encode the stored vectors,
    /// keeping the graph and labels.
    pub fn compress_to_lvq(&mut self) {
        self.index.compress_to_lvq();
    }

    /// C++: `GetDocNum`.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Vector dimension.
    pub fn dims(&self) -> usize {
        self.index.dims()
    }

    /// The wrapped graph (serialization, graph readers).
    /// The wrapped graph, mutably: the in-memory segment trains the store's
    /// quantizer and the LSG averages from its first batch before inserting it.
    pub fn index_mut(&mut self) -> &mut HnswIndex {
        &mut self.index
    }

    pub fn index(&self) -> &HnswIndex {
        &self.index
    }

    /// Consumes the handler and returns the graph.
    pub fn into_index(self) -> HnswIndex {
        self.index
    }
}

#[cfg(test)]
#[path = "hnsw_handler_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[path = "hnsw_handler_reference_suite_ut.rs"]
mod reference_suite;
