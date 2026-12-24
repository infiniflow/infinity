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

//! Block files and index chunks in the reference byte layout.
//!
//! Was a single blocks/; the files follow what they touch: the block
//! itself (column encoding), the index chunks published next to it, and the
//! Engine methods that write and read them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::*;
use ::common::{Error, Result};
use storage::wal::wal_entry::WalCmd;
use txn::{OptimizeEntry, TxnOp};

/// One chunk a merge wrote, and the chunks of its segment it supersedes -
/// the data of one `OptimizeIndexStoreEntry` (`new_chunk_infos_` /
/// `deprecate_chunks_`).
pub(crate) struct ChunkRewrite {
    pub segment: u32,
    pub chunk_id: u32,
    pub base_row_id: u64,
    pub row_count: u32,
    pub deprecate_ids: Vec<u32>,
}

/// `(row id, vector)` pairs read back from a vector index mirror.
type VectorRows = Vec<(u32, Vec<f32>)>;
use expression::Expr;
use parser::{CmpOp, Literal};
use storage::definition::format::*;

/// Per-column trained multivector codebooks, aligned with a block's column
/// list (`None` for every non-PQ column).
pub(crate) type ColumnCodebooks =
    Vec<Option<Arc<storage::definition::multivector::MultiVectorCodebook>>>;

pub(crate) use self::engine::BoundedPage;
pub(crate) use crate::engine::Engine;
pub(crate) use crate::{ColumnData, Value};
pub(crate) use catalog::layout::IndexChunk;
pub(crate) use catalog::layout::{
    BlockRecord, IndexSegment, SegmentRecord, SegmentSet, CPP_MIRROR_TS, UNCOMMIT_TS,
};
pub(crate) use index::hnsw_handler::HnswHandler;
pub use index::plaid::PlaidIndex;
pub(crate) use index::vector::HnswIndex;
use storage::buffer::mapped_block::MappedBlock;
use storage::knn_index::knn_format;

/// that is on disk (plan #70). `labels[i]` is the row id of node `i`.
/// Decoded parts of one HNSW chunk.
pub(crate) struct HnswChunkParts<'a> {
    pub(crate) m: u64,
    pub(crate) ef: u64,
    pub(crate) n: usize,
    pub(crate) dims: usize,
    pub(crate) max_layer: usize,
    pub(crate) enterpoint: Option<usize>,
    /// Windows into the chunk mapping, not copies of it: a loaded index reads
    /// its vectors, graph and labels where the publisher left them.
    pub(crate) store_meta: &'a [u8],
    pub(crate) records: &'a [u8],
    /// Where the graph region's records are, and where the region starts in the
    /// mapping. The adjacency is read out of the mapping by offset; nothing is
    /// copied.
    pub(crate) graph: knn_format::GraphGeometry,
    pub(crate) graph_at: usize,
    pub(crate) labels: &'a [u32],
    pub(crate) options: HnswOptions,
}

pub(crate) mod chunk;
pub(crate) mod column;
pub(crate) mod engine;
pub(crate) mod index_chunk;
pub(crate) mod misc;
pub(crate) mod patch;
pub(crate) mod value_shape;
pub(crate) mod vector_column;

pub use chunk::encode_fulltext_chunk;
pub(crate) use chunk::*;
pub(crate) use column::*;
pub(crate) use engine::{RowCells, StagedImportBlock};
pub(crate) use index_chunk::*;
pub(crate) use misc::*;
pub(crate) use patch::{PatchHandle, PatchRead};
pub(crate) use value_shape::*;
