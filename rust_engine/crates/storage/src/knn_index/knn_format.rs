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

//! C++-compatible on-disk layout for the **HNSW vector index**
//! (RUST_REWRITE_PLAN.md §2.6.1, task #70).
//!
//! Frozen in `rust_engine/docs/CPP_FORMAT_SPEC.md` §9.1 from `file:line`
//! citations into `src/storage/knn_index/hnsw/**`. A `chunk_{chunk_id}.idx`
//! file carries **no magic, no version and no checksum**; the C++ loader
//! asserts it consumed the file exactly (`hnsw_alg.cppm:541-543`), so the bytes
//! written here must match `HnswHandler::SaveToPtr` byte for byte.
//!
//! File order (plain vector store):
//!
//! ```text
//! u64 M                 v
//! u64 ef_construction   v  (= max(M, ef_construction))
//! u64 cur_vec_num          number of vectors in this chunk
//! u64 dim                  VecStoreMeta (plain store)
//! u64 Mmax0             v  GraphStoreMeta
//! u64 Mmax
//! i32 max_layer
//! i32 enterpoint
//! [vector region]          cur_vec_num * dim * element_size
//! [graph region]           u64 layer_sum, level0 region, layerx region
//! u32[cur_vec_num]         labels (SegmentOffset = rowid.segment_offset)
//! ```
//!
//! Everything is native little-endian.

use crate::format::FormatError;

/// `GetMmax(M)` from `hnsw_alg.cppm:69`: returns `(Mmax0, Mmax)`.
pub const fn get_mmax(m: u64) -> (u64, u64) {
    (2 * m, m)
}

/// The fixed-size header of an HNSW chunk file. Its eight fields occupy exactly
/// 56 bytes (6 × u64 + 2 × i32).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HnswHeader {
    /// `M` — the neighbour limit for layers ≥ 1.
    pub m: u64,
    /// `ef_construction` as written (already `max(M, ef_construction)`).
    pub ef_construction: u64,
    /// Number of vectors stored in this chunk.
    pub cur_vec_num: u64,
    /// `VecStoreMeta` for the plain store: the vector dimension.
    pub dim: u64,
    /// `GraphStoreMeta.Mmax0` (always [`get_mmax`]`.0`).
    pub mmax0: u64,
    /// `GraphStoreMeta.Mmax` (always [`get_mmax`]`.1`).
    pub mmax: u64,
    /// `GraphStoreMeta.max_layer_`.
    pub max_layer: i32,
    /// `GraphStoreMeta.enterpoint_`.
    pub enterpoint: i32,
}

/// Bytes the header occupies: `6 * 8 + 2 * 4` = 56.
pub const HNSW_HEADER_LEN: usize = 56;

impl HnswHeader {
    /// Builds a header for a plain store, deriving `Mmax0`/`Mmax` from `M`.
    pub fn plain(m: u64, ef_construction: u64, cur_vec_num: u64, dim: u64) -> Self {
        let (mmax0, mmax) = get_mmax(m);
        Self {
            m,
            ef_construction: ef_construction.max(m),
            cur_vec_num,
            dim,
            mmax0,
            mmax,
            max_layer: 0,
            enterpoint: 0,
        }
    }

    /// Encodes the header exactly as `SaveToPtr` lays it out.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HNSW_HEADER_LEN);
        out.extend_from_slice(&self.m.to_le_bytes());
        out.extend_from_slice(&self.ef_construction.to_le_bytes());
        out.extend_from_slice(&self.cur_vec_num.to_le_bytes());
        out.extend_from_slice(&self.dim.to_le_bytes());
        out.extend_from_slice(&self.mmax0.to_le_bytes());
        out.extend_from_slice(&self.mmax.to_le_bytes());
        out.extend_from_slice(&self.max_layer.to_le_bytes());
        out.extend_from_slice(&self.enterpoint.to_le_bytes());
        out
    }

    /// Decodes the header, returning it plus the bytes consumed (always
    /// [`HNSW_HEADER_LEN`]).
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), FormatError> {
        if buf.len() < HNSW_HEADER_LEN {
            return Err(FormatError::Truncated {
                need: HNSW_HEADER_LEN,
                got: buf.len(),
            });
        }
        let u64_at = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
        let i32_at = |at: usize| i32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        Ok((
            Self {
                m: u64_at(0),
                ef_construction: u64_at(8),
                cur_vec_num: u64_at(16),
                dim: u64_at(24),
                mmax0: u64_at(32),
                mmax: u64_at(40),
                max_layer: i32_at(48),
                enterpoint: i32_at(52),
            },
            HNSW_HEADER_LEN,
        ))
    }

    /// Bytes the vector region occupies for a plain store.
    pub fn vector_region_len(&self, element_size: usize) -> usize {
        self.cur_vec_num as usize * self.dim as usize * element_size
    }
}

/// Encodes the trailing `labels` array (`u32[cur_vec_num]`), one
/// `SegmentOffset` (i.e. `rowid.segment_offset`) per vector.
pub fn encode_labels(labels: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(labels.len() * 4);
    for l in labels {
        out.extend_from_slice(&l.to_le_bytes());
    }
    out
}

/// Decodes the trailing `labels` array.
pub fn decode_labels(buf: &[u8]) -> Result<&[u32], FormatError> {
    // Borrowed, not decoded: the file already stores the labels as native
    // little-endian `u32`s, so the bytes *are* the slice. `bytemuck` rejects a
    // length that is not a multiple of 4 and a misaligned buffer, which is what
    // the hand-written check did.
    bytemuck::try_cast_slice(buf).map_err(|_| FormatError::Truncated {
        need: (buf.len() / 4 + 1) * 4,
        got: buf.len(),
    })
}

/// A decoded chunk with an opaque vec-store meta blob (LVQ / RaBitQ).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HnswChunkExt<'a> {
    /// Byte offset of `graph` within the decoded buffer, so a reader can build
    /// a window into the mapping rather than a copy of the region.
    pub graph_at: usize,
    pub m: u64,
    pub ef_construction: u64,
    pub cur_vec_num: u64,
    pub mmax0: u64,
    pub mmax: u64,
    pub max_layer: i32,
    pub enterpoint: i32,
    /// Every region below borrows the chunk buffer: a load maps the file and
    /// these are windows into it, so reading an index costs no copy at all.
    pub store_meta: &'a [u8],
    pub vectors: &'a [u8],
    pub graph: &'a [u8],
    pub labels: &'a [u32],
}

/// Encodes a chunk whose vec-store meta is an opaque blob: the plain `dim u64`
/// for plain stores, the LVQ mean/cache or the RaBitQ rotation/centroid for the
/// quantized stores.
#[allow(clippy::too_many_arguments)]
pub fn encode_hnsw_chunk_ext(
    m: u64,
    ef_construction: u64,
    cur_vec_num: u64,
    mmax0: u64,
    mmax: u64,
    max_layer: i32,
    enterpoint: i32,
    store_meta: &[u8],
    vector_region: &[u8],
    graph_region: &[u8],
    labels: &[u32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        24 + store_meta.len() + 24 + vector_region.len() + graph_region.len() + labels.len() * 4,
    );
    out.extend_from_slice(&m.to_le_bytes());
    out.extend_from_slice(&ef_construction.to_le_bytes());
    out.extend_from_slice(&cur_vec_num.to_le_bytes());
    out.extend_from_slice(store_meta);
    out.extend_from_slice(&mmax0.to_le_bytes());
    out.extend_from_slice(&mmax.to_le_bytes());
    out.extend_from_slice(&max_layer.to_le_bytes());
    out.extend_from_slice(&enterpoint.to_le_bytes());
    out.extend_from_slice(vector_region);
    out.extend_from_slice(graph_region);
    out.extend_from_slice(&encode_labels(labels));
    out
}

/// Decodes a chunk written by [`encode_hnsw_chunk_ext`]. `store_meta_len` and
/// `record_size` come from the index metadata (encoding, dimension, metric).
pub fn decode_hnsw_chunk_ext<'a>(
    buf: &'a [u8],
    store_meta_len: usize,
    record_size: usize,
    vertex_l0_size: usize,
    vertex_lx_size: usize,
) -> Result<HnswChunkExt<'a>, FormatError> {
    if buf.len() < 24 + store_meta_len + 24 {
        return Err(FormatError::Truncated {
            need: 24 + store_meta_len + 24,
            got: buf.len(),
        });
    }
    let u64_at = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
    let i32_at = |at: usize| i32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let m = u64_at(0);
    let ef_construction = u64_at(8);
    let cur_vec_num = u64_at(16);
    let store_meta = &buf[24..24 + store_meta_len];
    let mut at = 24 + store_meta_len;
    let mmax0 = u64_at(at);
    let mmax = u64_at(at + 8);
    let max_layer = i32_at(at + 16);
    let enterpoint = i32_at(at + 20);
    at += 24;
    let vec_len =
        (cur_vec_num as usize)
            .checked_mul(record_size)
            .ok_or(FormatError::Truncated {
                need: usize::MAX,
                got: buf.len(),
            })?;
    if buf.len() < at + vec_len + 8 {
        return Err(FormatError::Truncated {
            need: at + vec_len + 8,
            got: buf.len(),
        });
    }
    let vectors = &buf[at..at + vec_len];
    at += vec_len;
    let layer_sum = u64_at(at);
    let graph_len = graph_region_len(
        layer_sum,
        cur_vec_num,
        level0_stride(vertex_l0_size, mmax0),
        levelx_stride(vertex_lx_size, mmax),
    );
    if buf.len() < at + graph_len {
        return Err(FormatError::Truncated {
            need: at + graph_len,
            got: buf.len(),
        });
    }
    let graph_at = at;
    let graph = &buf[at..at + graph_len];
    at += graph_len;
    let labels = decode_labels(&buf[at..])?;
    Ok(HnswChunkExt {
        graph_at,
        m,
        ef_construction,
        cur_vec_num,
        mmax0,
        mmax,
        max_layer,
        enterpoint,
        store_meta,
        vectors,
        graph,
        labels,
    })
}

/// Assembles a whole plain-store chunk file: header, vector region, graph
/// region, labels.
///
/// `graph_region` is passed through verbatim because its inner stride depends
/// on the C++ `sizeof(VertexL0)`/`sizeof(VertexLX)` padding, which §9.5 marks
/// as **VERIFY**; callers that build it themselves must use
/// `level0_size = sizeof(VertexL0) + 4*Mmax0` and
/// `levelx_size = sizeof(VertexLX) + 4*Mmax`.
pub fn encode_hnsw_chunk(
    header: &HnswHeader,
    vector_region: &[u8],
    graph_region: &[u8],
    labels: &[u32],
) -> Vec<u8> {
    let mut out = header.encode();
    out.extend_from_slice(vector_region);
    out.extend_from_slice(graph_region);
    out.extend_from_slice(&encode_labels(labels));
    out
}

/// Expected byte length of the graph region: `u64 layer_sum`, then the level-0
/// vertex records, then the level-≥1 records.
pub fn graph_region_len(
    layer_sum: u64,
    cur_vec_num: u64,
    level0_size: usize,
    levelx_size: usize,
) -> usize {
    8 + cur_vec_num as usize * level0_size + layer_sum as usize * levelx_size
}

/// A decoded HNSW chunk file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HnswChunk<'a> {
    pub header: HnswHeader,
    /// Raw vector region (`cur_vec_num * dim * element_size` bytes).
    pub vectors: &'a [u8],
    /// Raw graph region (see [`graph_region_len`]).
    pub graph: &'a [u8],
    /// `SegmentOffset` per vector.
    pub labels: &'a [u32],
}

/// Splits a chunk file into its header, vector region, graph region and labels.
///
/// `element_size` is the width of one vector element (4 for `float`, 1 for
/// `uint8`/`int8`, …); `vertex_l0_size`/`vertex_lx_size` are the C++
/// `sizeof(VertexL0)`/`sizeof(VertexLX)` (24 and 4 on x86_64 SysV — see §9.5).
/// The graph region is checked against `u64 layer_sum` plus the two strides, so
/// a truncated or padded file is reported instead of silently accepted (the C++
/// loader makes the same assertion).
pub fn decode_hnsw_chunk<'a>(
    buf: &'a [u8],
    element_size: usize,
    vertex_l0_size: usize,
    vertex_lx_size: usize,
) -> Result<HnswChunk<'a>, FormatError> {
    let (header, mut at) = HnswHeader::decode(buf)?;
    let vec_len = header.vector_region_len(element_size);
    let labels_len = 4 * header.cur_vec_num as usize;
    if buf.len() < at + vec_len + labels_len + 8 {
        return Err(FormatError::Truncated {
            need: at + vec_len + labels_len + 8,
            got: buf.len(),
        });
    }
    let vectors = &buf[at..at + vec_len];
    at += vec_len;
    let graph = &buf[at..buf.len() - labels_len];

    let layer_sum = u64::from_le_bytes(graph[0..8].try_into().unwrap());
    let expected = graph_region_len(
        layer_sum,
        header.cur_vec_num,
        level0_stride(vertex_l0_size, header.mmax0),
        levelx_stride(vertex_lx_size, header.mmax),
    );
    if graph.len() != expected {
        return Err(FormatError::Truncated {
            need: graph.len().max(expected),
            got: graph.len().min(expected),
        });
    }
    let labels = decode_labels(&buf[buf.len() - labels_len..])?;
    Ok(HnswChunk {
        header,
        vectors,
        graph,
        labels,
    })
}

/// Stride of one level-0 vertex record: `sizeof(VertexL0) + 4 * Mmax0`.
///
/// `vertex_l0_size` must be the C++ `sizeof(VertexL0)` (24 on x86_64 SysV), which
/// §9.5 flags as needing verification against a real file.
pub const fn level0_stride(vertex_l0_size: usize, mmax0: u64) -> usize {
    vertex_l0_size + 4 * mmax0 as usize
}

/// Stride of one level-≥1 vertex record: `sizeof(VertexLX) + 4 * Mmax`.
pub const fn levelx_stride(vertex_lx_size: usize, mmax: u64) -> usize {
    vertex_lx_size + 4 * mmax as usize
}

/// `sizeof(VertexL0)` on the x86_64 SysV ABI.
///
/// Measured with g++ 13 (`offsetof`: layer_n_=0, layers_p_=8, neighbor_n_=16,
/// neighbors_=20, sizeof=24), which settles the §9.5 VERIFY item: the 4 bytes
/// after `layer_n_` are alignment padding and the struct rounds up to 24 for the
/// 8-byte pointer.
pub const VERTEX_L0_SIZE: usize = 24;
/// `sizeof(VertexLX)`: a single `i32` followed by the flexible array.
pub const VERTEX_LX_SIZE: usize = 4;

/// A vertex in the serialized HNSW graph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HnswGraphVertex {
    /// `layer_n_` — how many layers above level 0 this vertex appears in.
    pub layer_count: i32,
    /// Level-0 neighbours (vertex ids), at most `Mmax0`.
    pub neighbors_l0: Vec<u32>,
    /// Upper-layer neighbours, one entry per layer (at most `Mmax` each).
    pub upper: Vec<Vec<u32>>,
}

/// Encodes the `GraphStoreInner` region: `u64 layer_sum`, the level-0 vertex
/// records, then the upper-layer records.
///
/// Byte layout per `graph_store.cppm:31-46,172-219` — level-0 records are
/// `VERTEX_L0_SIZE + 4*Mmax0` bytes with `layers_p_` rewritten from a pointer to
/// a `u64` byte offset into the upper-layer region; upper-layer records are
/// `VERTEX_LX_SIZE + 4*Mmax` bytes (neighbour count, then the neighbour ids,
/// zero-padded to `Mmax`).
pub fn encode_graph_region(vertices: &[HnswGraphVertex], mmax0: u64, mmax: u64) -> Vec<u8> {
    let l0 = level0_stride(VERTEX_L0_SIZE, mmax0);
    let lx = levelx_stride(VERTEX_LX_SIZE, mmax);
    let layer_sum: u64 = vertices.iter().map(|v| v.layer_count.max(0) as u64).sum();

    let mut upper = Vec::with_capacity(layer_sum as usize * lx);
    // `layers_p_` for each vertex: the offset of its upper-layer block.
    let mut layers_p = Vec::with_capacity(vertices.len());
    for v in vertices {
        layers_p.push(upper.len() as u64);
        for nbrs in v.upper.iter().take(v.layer_count.max(0) as usize) {
            let mut rec = Vec::with_capacity(lx);
            rec.extend_from_slice(&(nbrs.len() as i32).to_le_bytes());
            for k in 0..mmax as usize {
                rec.extend_from_slice(&nbrs.get(k).copied().unwrap_or(0).to_le_bytes());
            }
            rec.resize(lx, 0);
            upper.extend_from_slice(&rec);
        }
    }

    let mut out = Vec::with_capacity(8 + vertices.len() * l0 + upper.len());
    out.extend_from_slice(&layer_sum.to_le_bytes());
    for (v, layer_p) in vertices.iter().zip(&layers_p) {
        let mut rec = Vec::with_capacity(l0);
        rec.extend_from_slice(&v.layer_count.to_le_bytes()); // layer_n_
        rec.resize(16, 0); // 4 bytes of padding, then the 8-byte layers_p_
        rec[8..16].copy_from_slice(&layer_p.to_le_bytes());
        rec.extend_from_slice(&(v.neighbors_l0.len() as i32).to_le_bytes());
        for k in 0..mmax0 as usize {
            rec.extend_from_slice(&v.neighbors_l0.get(k).copied().unwrap_or(0).to_le_bytes());
        }
        rec.resize(l0, 0);
        out.extend_from_slice(&rec);
    }
    out.extend_from_slice(&upper);
    out
}

/// Decodes a `GraphStoreInner` region produced by [`encode_graph_region`].
pub fn decode_graph_region(
    bytes: &[u8],
    vertex_count: usize,
    mmax0: u64,
    mmax: u64,
) -> Result<Vec<HnswGraphVertex>, FormatError> {
    let l0 = level0_stride(VERTEX_L0_SIZE, mmax0);
    let lx = levelx_stride(VERTEX_LX_SIZE, mmax);
    if bytes.len() < 8 {
        return Err(FormatError::Truncated {
            need: 8,
            got: bytes.len(),
        });
    }
    let layer_sum = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let upper_at = 8 + vertex_count * l0;
    if bytes.len() != upper_at + layer_sum as usize * lx {
        return Err(FormatError::Truncated {
            need: upper_at + layer_sum as usize * lx,
            got: bytes.len(),
        });
    }

    let mut out = Vec::with_capacity(vertex_count);
    for v in 0..vertex_count {
        let at = 8 + v * l0;
        let layer_count = i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let layers_p = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap()) as usize;
        let neighbor_n = i32::from_le_bytes(bytes[at + 16..at + 20].try_into().unwrap());
        let mut neighbors_l0 = Vec::with_capacity(neighbor_n.max(0) as usize);
        for k in 0..neighbor_n.max(0) as usize {
            let s = at + 20 + k * 4;
            neighbors_l0.push(u32::from_le_bytes(bytes[s..s + 4].try_into().unwrap()));
        }
        let mut upper = Vec::with_capacity(layer_count.max(0) as usize);
        for l in 0..layer_count.max(0) as usize {
            let s = upper_at + layers_p + l * lx;
            let n = i32::from_le_bytes(bytes[s..s + 4].try_into().unwrap());
            let mut nbrs = Vec::with_capacity(n.max(0) as usize);
            for k in 0..n.max(0) as usize {
                let e = s + 4 + k * 4;
                nbrs.push(u32::from_le_bytes(bytes[e..e + 4].try_into().unwrap()));
            }
            upper.push(nbrs);
        }
        out.push(HnswGraphVertex {
            layer_count,
            neighbors_l0,
            upper,
        });
    }
    Ok(out)
}

/// Where a graph region's parts are, without reading them.
///
/// The region is `layer_sum(u64) | vertex records | upper-layer records`, and
/// every record's shape follows from the strides `mmax0`/`mmax` imply. So a
/// reader can compute any vertex's neighbour range from these numbers alone and
/// cast it out of the mapping - no `Vec` of offsets, no `Vec` of neighbours, and
/// nothing to copy. That matters: on the L scenario the adjacency is 534 MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphGeometry {
    pub vertex_count: usize,
    /// `sizeof(VertexL0) + 4 * mmax0`.
    pub l0_stride: usize,
    /// `sizeof(VertexLX) + 4 * mmax`.
    pub lx_stride: usize,
    /// Offset of the first upper-layer record.
    pub upper_at: usize,
    /// Highest layer any vertex appears in (0 when every vertex is level 0).
    pub max_layer: usize,
    /// Total length of the region, so a caller can bounds-check the mapping.
    pub len: usize,
}

impl GraphGeometry {
    /// Byte offset of `node`'s level-0 record within the region.
    pub fn level0_record(&self, node: usize) -> Option<usize> {
        (node < self.vertex_count).then(|| 8 + node * self.l0_stride)
    }

    /// Byte offset of `node`'s record for `layer` (1-based), or `None` when the
    /// vertex does not reach that layer.
    pub fn upper_record(&self, node: usize, layer: usize, bytes: &[u8]) -> Option<usize> {
        let at = self.level0_record(node)?;
        let layer_count =
            i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?).max(0) as usize;
        if layer == 0 || layer > layer_count {
            return None;
        }
        let layers_p = u64::from_le_bytes(bytes.get(at + 8..at + 16)?.try_into().ok()?) as usize;
        Some(self.upper_at + layers_p + (layer - 1) * self.lx_stride)
    }
}

/// Reads the geometry of a graph region, checking its length.
pub fn graph_geometry(
    bytes: &[u8],
    vertex_count: usize,
    mmax0: u64,
    mmax: u64,
) -> Result<GraphGeometry, FormatError> {
    let l0_stride = level0_stride(VERTEX_L0_SIZE, mmax0);
    let lx_stride = levelx_stride(VERTEX_LX_SIZE, mmax);
    if bytes.len() < 8 {
        return Err(FormatError::Truncated {
            need: 8,
            got: bytes.len(),
        });
    }
    let layer_sum = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let upper_at = 8 + vertex_count * l0_stride;
    if bytes.len() != upper_at + layer_sum as usize * lx_stride {
        return Err(FormatError::Truncated {
            need: upper_at + layer_sum as usize * lx_stride,
            got: bytes.len(),
        });
    }
    let max_layer = (0..vertex_count)
        .map(|v| {
            let at = 8 + v * l0_stride;
            i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()).max(0) as usize
        })
        .max()
        .unwrap_or(0);
    Ok(GraphGeometry {
        vertex_count,
        l0_stride,
        lx_stride,
        upper_at,
        max_layer,
        len: bytes.len(),
    })
}

// ---------------------------------------------------------------------------
// IVF chunk (plain storage) — spec §9.2
// ---------------------------------------------------------------------------

/// The fixed prefix of an IVF `chunk_{id}.idx` file (spec §9.2): four `u32`s
/// followed by `centroid_count * dimension` `f32` centroids.
///
/// The file is **not self-describing**: the logical column type, the embedding
/// element type and the IVF options (metric, storage kind, SQ/PQ parameters)
/// live in the catalog's IndexBase JSON, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IvfChunkHeader {
    pub row_count: u32,
    pub embedding_count: u32,
    pub dimension: u32,
    pub centroid_count: u32,
}

/// One plain-storage part: the vectors assigned to one centroid.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IvfPlainPart {
    /// `SegmentOffset` (rowid.segment_offset) of each vector in this part.
    pub segment_offsets: Vec<u32>,
    /// The vectors' raw element bytes (`segment_offsets.len() * dimension *
    /// element_size`).
    pub vectors: Vec<u8>,
}

/// Encodes an IVF chunk in the **plain** storage layout (`kPlain`).
///
/// `row_count`, `embedding_count`, `dimension` and `centroid_count` come first,
/// then the `f32` centroids, then each part as `u32 embedding_num`,
/// `u32[embedding_num]` segment offsets and the raw vectors
/// (`ivf_index_storage.cpp:100-104`;
/// `ivf_index_storage_parts_impl.cpp:96-107,162-163,560-571`).
pub fn encode_ivf_plain_chunk(
    header: &IvfChunkHeader,
    centroids: &[f32],
    parts: &[IvfPlainPart],
) -> Result<Vec<u8>, FormatError> {
    if centroids.len() != header.centroid_count as usize * header.dimension as usize {
        return Err(FormatError::Truncated {
            need: header.centroid_count as usize * header.dimension as usize,
            got: centroids.len(),
        });
    }
    let mut out = Vec::new();
    out.extend_from_slice(&header.row_count.to_le_bytes());
    out.extend_from_slice(&header.embedding_count.to_le_bytes());
    out.extend_from_slice(&header.dimension.to_le_bytes());
    out.extend_from_slice(&header.centroid_count.to_le_bytes());
    for c in centroids {
        out.extend_from_slice(&c.to_le_bytes());
    }
    for part in parts {
        out.extend_from_slice(&(part.segment_offsets.len() as u32).to_le_bytes());
        for s in &part.segment_offsets {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out.extend_from_slice(&part.vectors);
    }
    Ok(out)
}

/// Decodes an IVF chunk in the plain storage layout.
///
/// `element_size` is the element width in bytes (4 for `float`); it is not
/// stored in the file, so the caller must know the column's element type.
pub fn decode_ivf_plain_chunk(
    bytes: &[u8],
    element_size: usize,
) -> Result<(IvfChunkHeader, Vec<f32>, Vec<IvfPlainPart>), FormatError> {
    let short = |need: usize| FormatError::Truncated {
        need,
        got: bytes.len(),
    };
    if bytes.len() < 16 {
        return Err(short(16));
    }
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let header = IvfChunkHeader {
        row_count: u32_at(0),
        embedding_count: u32_at(4),
        dimension: u32_at(8),
        centroid_count: u32_at(12),
    };
    let centroid_floats = header.centroid_count as usize * header.dimension as usize;
    let mut at = 16;
    if bytes.len() < at + centroid_floats * 4 {
        return Err(short(at + centroid_floats * 4));
    }
    let centroids: Vec<f32> = (0..centroid_floats)
        .map(|i| f32::from_le_bytes(bytes[at + i * 4..at + i * 4 + 4].try_into().unwrap()))
        .collect();
    at += centroid_floats * 4;

    let mut parts = Vec::with_capacity(header.centroid_count as usize);
    for _ in 0..header.centroid_count {
        if bytes.len() < at + 4 {
            return Err(short(at + 4));
        }
        let n = u32_at(at) as usize;
        at += 4;
        if bytes.len() < at + n * 4 {
            return Err(short(at + n * 4));
        }
        let segment_offsets: Vec<u32> = (0..n).map(|i| u32_at(at + i * 4)).collect();
        at += n * 4;
        let vec_len = n * header.dimension as usize * element_size;
        if bytes.len() < at + vec_len {
            return Err(short(at + vec_len));
        }
        let vectors = bytes[at..at + vec_len].to_vec();
        at += vec_len;
        parts.push(IvfPlainPart {
            segment_offsets,
            vectors,
        });
    }
    Ok((header, centroids, parts))
}

/// One part of a plain IVF chunk, as **byte ranges** instead of copies.
///
/// The on-disk form is `[count u32][offsets u32 × n][dims × f32 × n]`, each
/// region contiguous and 4-byte aligned, so a reader can point at them - which
/// is what a mapped chunk should do. `decode_ivf_plain_chunk` copies for the
/// build path; this reports where the data already is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IvfPlainPartRange {
    /// Window of the part's `segment_offsets`.
    pub offsets: std::ops::Range<usize>,
    /// Window of the part's vector bytes.
    pub vectors: std::ops::Range<usize>,
}

/// A plain IVF chunk as ranges, plus the header and the centroid region.
///
/// Same layout as [`decode_ivf_plain_chunk`], no copy. `bytes` must be the
/// chunk's own bytes; the caller keeps the mapping alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IvfPlainChunkRanges {
    pub header: IvfChunkHeader,
    /// Window of `centroid_count * dimension` `f32`s.
    pub centroids: std::ops::Range<usize>,
    pub parts: Vec<IvfPlainPartRange>,
}

/// Locates the regions [`decode_ivf_plain_chunk`] would copy out of, rejecting
/// a truncated chunk the same way it does.
pub fn ivf_plain_chunk_ranges(
    bytes: &[u8],
    element_size: usize,
) -> Result<IvfPlainChunkRanges, FormatError> {
    let short = |need: usize| FormatError::Truncated {
        need,
        got: bytes.len(),
    };
    if bytes.len() < 16 {
        return Err(short(16));
    }
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let header = IvfChunkHeader {
        row_count: u32_at(0),
        embedding_count: u32_at(4),
        dimension: u32_at(8),
        centroid_count: u32_at(12),
    };
    let centroid_floats = header.centroid_count as usize * header.dimension as usize;
    let mut at = 16;
    if bytes.len() < at + centroid_floats * 4 {
        return Err(short(at + centroid_floats * 4));
    }
    let centroids = at..at + centroid_floats * 4;
    at += centroid_floats * 4;

    let mut parts = Vec::with_capacity(header.centroid_count as usize);
    for _ in 0..header.centroid_count {
        if bytes.len() < at + 4 {
            return Err(short(at + 4));
        }
        let n = u32_at(at) as usize;
        at += 4;
        if bytes.len() < at + n * 4 {
            return Err(short(at + n * 4));
        }
        let offsets = at..at + n * 4;
        at += n * 4;
        let vec_len = n * header.dimension as usize * element_size;
        if bytes.len() < at + vec_len {
            return Err(short(at + vec_len));
        }
        let vectors = at..at + vec_len;
        at += vec_len;
        parts.push(IvfPlainPartRange { offsets, vectors });
    }
    Ok(IvfPlainChunkRanges {
        header,
        centroids,
        parts,
    })
}

/// One scalar-quantized part (spec §9.2 `kScalarQuantization`): the shared
/// `common_vec_a`/`common_vec_b` live in the chunk base, each part carries its
/// quantized codes plus their dot product with the query vector.
#[derive(Debug, Clone, PartialEq)]
pub struct IvfSqPart {
    /// `SegmentOffset` (rowid.segment_offset) of each vector in this part.
    pub segment_offsets: Vec<u32>,
    /// Quantized codes, `segment_offsets.len() * sq_bytes` (8-bit: `dim`,
    /// 4-bit: `(dim + 1) / 2` per vector).
    pub codes: Vec<u8>,
    /// `dot_v_e`, one `f32` per vector.
    pub dot_v_e: Vec<f32>,
}

/// Bytes each scalar-quantized vector occupies for `dimension` and `sq_bits`
/// (8 or 4 bits per component).
pub fn sq_bytes_per_vector(dimension: u32, sq_bits: u8) -> usize {
    if sq_bits == 4 {
        (dimension as usize).div_ceil(2)
    } else {
        dimension as usize
    }
}

/// A decoded scalar-quantized IVF chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct IvfSqChunk {
    pub header: IvfChunkHeader,
    pub centroids: Vec<f32>,
    pub common_vec_a: Vec<f32>,
    pub common_vec_b: Vec<f32>,
    pub parts: Vec<IvfSqPart>,
}

/// Encodes an IVF chunk in the scalar-quantized storage layout.
///
/// Layout (`ivf_index_storage_parts_impl.cpp:256-263,672-688`): the plain header
/// and centroids, then the shared `f32[dim] common_vec_a` and
/// `f32[dim] common_vec_b`, then each part as `u32 embedding_num` +
/// `u32[embedding_num]` offsets + the codes + `embedding_num` `f32` dot products.
pub fn encode_ivf_sq_chunk(
    header: &IvfChunkHeader,
    centroids: &[f32],
    common_vec_a: &[f32],
    common_vec_b: &[f32],
    parts: &[IvfSqPart],
    sq_bits: u8,
) -> Result<Vec<u8>, FormatError> {
    let dim = header.dimension as usize;
    let bad = |need: usize, got: usize| FormatError::Truncated { need, got };
    if centroids.len() != header.centroid_count as usize * dim {
        return Err(bad(header.centroid_count as usize * dim, centroids.len()));
    }
    if common_vec_a.len() != dim || common_vec_b.len() != dim {
        return Err(bad(dim, common_vec_a.len().min(common_vec_b.len())));
    }
    let per_vector = sq_bytes_per_vector(header.dimension, sq_bits);
    let mut out = Vec::new();
    out.extend_from_slice(&header.row_count.to_le_bytes());
    out.extend_from_slice(&header.embedding_count.to_le_bytes());
    out.extend_from_slice(&header.dimension.to_le_bytes());
    out.extend_from_slice(&header.centroid_count.to_le_bytes());
    for v in centroids.iter().chain(common_vec_a).chain(common_vec_b) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for part in parts {
        let n = part.segment_offsets.len();
        if part.codes.len() != n * per_vector || part.dot_v_e.len() != n {
            return Err(bad(n * per_vector, part.codes.len()));
        }
        out.extend_from_slice(&(n as u32).to_le_bytes());
        for s in &part.segment_offsets {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out.extend_from_slice(&part.codes);
        for d in &part.dot_v_e {
            out.extend_from_slice(&d.to_le_bytes());
        }
    }
    Ok(out)
}

/// Decodes an IVF chunk in the scalar-quantized storage layout, returning the
/// header, centroids, the two shared vectors and the parts.
pub fn decode_ivf_sq_chunk(bytes: &[u8], sq_bits: u8) -> Result<IvfSqChunk, FormatError> {
    let short = |need: usize| FormatError::Truncated {
        need,
        got: bytes.len(),
    };
    if bytes.len() < 16 {
        return Err(short(16));
    }
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let header = IvfChunkHeader {
        row_count: u32_at(0),
        embedding_count: u32_at(4),
        dimension: u32_at(8),
        centroid_count: u32_at(12),
    };
    let dim = header.dimension as usize;
    let floats = header.centroid_count as usize * dim + 2 * dim;
    let mut at = 16;
    if bytes.len() < at + floats * 4 {
        return Err(short(at + floats * 4));
    }
    let read_f32 = |from: &mut usize, n: usize| -> Vec<f32> {
        let out = (0..n)
            .map(|i| {
                f32::from_le_bytes(bytes[*from + i * 4..*from + i * 4 + 4].try_into().unwrap())
            })
            .collect();
        *from += n * 4;
        out
    };
    let centroids = read_f32(&mut at, header.centroid_count as usize * dim);
    let common_vec_a = read_f32(&mut at, dim);
    let common_vec_b = read_f32(&mut at, dim);

    let per_vector = sq_bytes_per_vector(header.dimension, sq_bits);
    let mut parts = Vec::with_capacity(header.centroid_count as usize);
    for _ in 0..header.centroid_count {
        if bytes.len() < at + 4 {
            return Err(short(at + 4));
        }
        let n = u32_at(at) as usize;
        at += 4;
        if bytes.len() < at + n * 4 {
            return Err(short(at + n * 4));
        }
        let segment_offsets: Vec<u32> = (0..n).map(|i| u32_at(at + i * 4)).collect();
        at += n * 4;
        if bytes.len() < at + n * per_vector + n * 4 {
            return Err(short(at + n * per_vector + n * 4));
        }
        let codes = bytes[at..at + n * per_vector].to_vec();
        at += n * per_vector;
        let dot_v_e = read_f32(&mut at, n);
        parts.push(IvfSqPart {
            segment_offsets,
            codes,
            dot_v_e,
        });
    }
    Ok(IvfSqChunk {
        header,
        centroids,
        common_vec_a,
        common_vec_b,
        parts,
    })
}

/// One product-quantized part (spec §9.2 `kProductQuantization`): the per-chunk
/// codebook lives in the chunk base, each part carries its code words.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IvfPqPart {
    /// `SegmentOffset` (rowid.segment_offset) of each vector in this part.
    pub segment_offsets: Vec<u32>,
    /// `PQ_Code_Storage::last_code_id_` - the code count in this part.
    pub last_code_id: u64,
    /// Raw code words: `storage_size * word_size` bytes, `word_size` 1 for
    /// 4/8/12-bit codes or 2 for 16-bit codes.
    pub codes: Vec<u8>,
    /// Width of one code word (1 or 2 bytes).
    pub word_size: usize,
}

/// The per-chunk product-quantization codebook.
#[derive(Debug, Clone, PartialEq)]
pub struct IvfPqCodebook {
    /// `real_subspace_centroid_num`.
    pub real_subspace_centroid_num: u32,
    /// `f32[dim * real_subspace_centroid_num]`.
    pub codewords: Vec<f32>,
    /// `f32[real_subspace_centroid_num * subspace_num]`.
    pub subspace_weights: Vec<f32>,
}

/// A decoded product-quantized IVF chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct IvfPqChunk {
    pub header: IvfChunkHeader,
    pub centroids: Vec<f32>,
    pub codebook: IvfPqCodebook,
    pub parts: Vec<IvfPqPart>,
}

/// Encodes an IVF chunk in the product-quantized storage layout.
///
/// `ivf_index_storage_parts_impl.cpp:355-367,904-916,1057-1064`: the plain header
/// and centroids, then the codebook (`u32 real_subspace_centroid_num`, the
/// codewords, the subspace weights), then each part as `u32 embedding_num` +
/// `u32[embedding_num]` offsets + `u64 last_code_id` + `u32 storage_size` + the
/// code words.
pub fn encode_ivf_pq_chunk(
    header: &IvfChunkHeader,
    centroids: &[f32],
    codebook: &IvfPqCodebook,
    parts: &[IvfPqPart],
) -> Result<Vec<u8>, FormatError> {
    let dim = header.dimension as usize;
    let bad = |need: usize, got: usize| FormatError::Truncated { need, got };
    if centroids.len() != header.centroid_count as usize * dim {
        return Err(bad(header.centroid_count as usize * dim, centroids.len()));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&header.row_count.to_le_bytes());
    out.extend_from_slice(&header.embedding_count.to_le_bytes());
    out.extend_from_slice(&header.dimension.to_le_bytes());
    out.extend_from_slice(&header.centroid_count.to_le_bytes());
    for c in centroids {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&codebook.real_subspace_centroid_num.to_le_bytes());
    for f in &codebook.codewords {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for f in &codebook.subspace_weights {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for part in parts {
        let n = part.segment_offsets.len();
        if part.word_size == 0 || !part.codes.len().is_multiple_of(part.word_size) {
            return Err(bad(part.word_size, part.codes.len()));
        }
        out.extend_from_slice(&(n as u32).to_le_bytes());
        for s in &part.segment_offsets {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out.extend_from_slice(&part.last_code_id.to_le_bytes());
        out.extend_from_slice(&((part.codes.len() / part.word_size) as u32).to_le_bytes());
        out.extend_from_slice(&part.codes);
    }
    Ok(out)
}

/// Decodes an IVF chunk in the product-quantized storage layout.
///
/// `word_size` is the code word width (1 or 2 bytes), which the file does not
/// record - it follows from the code bit width in the IVF options.
pub fn decode_ivf_pq_chunk(
    bytes: &[u8],
    word_size: usize,
    codeword_floats: usize,
    subspace_weight_floats: usize,
) -> Result<IvfPqChunk, FormatError> {
    let short = |need: usize| FormatError::Truncated {
        need,
        got: bytes.len(),
    };
    if bytes.len() < 16 || word_size == 0 {
        return Err(short(16));
    }
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let header = IvfChunkHeader {
        row_count: u32_at(0),
        embedding_count: u32_at(4),
        dimension: u32_at(8),
        centroid_count: u32_at(12),
    };
    let dim = header.dimension as usize;
    let centroid_floats = header.centroid_count as usize * dim;
    let mut at = 16;
    let read_f32 = |from: &mut usize, n: usize| -> Vec<f32> {
        let out = (0..n)
            .map(|i| {
                f32::from_le_bytes(bytes[*from + i * 4..*from + i * 4 + 4].try_into().unwrap())
            })
            .collect();
        *from += n * 4;
        out
    };
    if bytes.len() < at + centroid_floats * 4 {
        return Err(short(at + centroid_floats * 4));
    }
    let centroids = read_f32(&mut at, centroid_floats);
    if bytes.len() < at + 4 {
        return Err(short(at + 4));
    }
    let real_subspace_centroid_num = u32_at(at);
    at += 4;
    let need = at + (codeword_floats + subspace_weight_floats) * 4;
    if bytes.len() < need {
        return Err(short(need));
    }
    let codewords = read_f32(&mut at, codeword_floats);
    let subspace_weights = read_f32(&mut at, subspace_weight_floats);

    let mut parts = Vec::with_capacity(header.centroid_count as usize);
    for _ in 0..header.centroid_count {
        if bytes.len() < at + 4 {
            return Err(short(at + 4));
        }
        let n = u32_at(at) as usize;
        at += 4;
        if bytes.len() < at + n * 4 {
            return Err(short(at + n * 4));
        }
        let segment_offsets: Vec<u32> = (0..n).map(|i| u32_at(at + i * 4)).collect();
        at += n * 4;
        if bytes.len() < at + 12 {
            return Err(short(at + 12));
        }
        let last_code_id = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let storage_size = u32_at(at + 8) as usize;
        at += 12;
        let code_bytes = storage_size * word_size;
        if bytes.len() < at + code_bytes {
            return Err(short(at + code_bytes));
        }
        let codes = bytes[at..at + code_bytes].to_vec();
        at += code_bytes;
        parts.push(IvfPqPart {
            segment_offsets,
            last_code_id,
            codes,
            word_size,
        });
    }
    Ok(IvfPqChunk {
        header,
        centroids,
        codebook: IvfPqCodebook {
            real_subspace_centroid_num,
            codewords,
            subspace_weights,
        },
        parts,
    })
}

#[cfg(test)]
#[path = "knn_format_tests_ut.rs"]
mod tests;
