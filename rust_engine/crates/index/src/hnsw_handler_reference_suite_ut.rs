//! Ports of `HnswHandlerTest.test_memory` / `test_compress`
//! (`src/unit_test/storage/knnindex/knn_hnsw/test_hnsw_handler_ut.cpp`):
//! 2048 vectors of dim 16, M=8, ef_construction=200, ef_search=10, L2.
//! The C++ fixture prints `GetInfo`/`GetSizeInBytes`; the port asserts
//! them, and checks top-1 self-recall after a chunk save/load round trip.

use super::*;
use crate::vector::{chunk_file, HnswEncoding, HnswIndex};

const DIM: usize = 16;
const M: usize = 8;
const EF_CONSTRUCTION: usize = 200;
const EF_SEARCH: usize = 10;
/// `max_chunk_n * chunk_size` from the fixture.
const N: usize = 16 * 128;

fn data() -> Vec<Vec<f32>> {
    // Uniform [0, 1), like C++'s `uniform_real_distribution<float>`.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..N)
        .map(|_| {
            (0..DIM)
                .map(|_| ((next() >> 40) as f32) / ((1u64 << 24) as f32))
                .collect()
        })
        .collect()
}

async fn handler(data: &[Vec<f32>]) -> HnswHandler {
    let mut handler = HnswHandler::new(DIM, M, EF_CONSTRUCTION, EF_SEARCH);
    assert_eq!(handler.insert_vecs(data.iter().cloned()).await, data.len());
    handler
}

/// C++ `SearchHnswHandler`: top-1 self-recall with `ef_ = 10`.
fn top1_self_recall(handler: &HnswHandler, data: &[Vec<f32>]) -> f32 {
    let mut correct = 0usize;
    for (i, query) in data.iter().enumerate() {
        let hits = handler.search_index(
            query,
            1,
            KnnSearchOption {
                ef: Some(EF_SEARCH),
            },
        );
        if hits.first().is_some_and(|(id, _)| *id == i) {
            correct += 1;
        }
    }
    correct as f32 / data.len() as f32
}

/// The port's `SaveToPtr`/`LoadFromPtr`: rebuild from the chunk's
/// meta/records and graph parts (same layout as
/// `vector::reference_suite::chunk_roundtrip`).
fn roundtrip(handler: &HnswHandler, encoding: HnswEncoding) -> HnswHandler {
    let index = handler.index();
    let n = index.len();
    let levels: Vec<usize> = (0..n).map(|i| index.level_of(i)).collect();
    let max_level = index.max_level();
    let mut links = vec![vec![Vec::new(); n]; max_level + 1];
    for node in 0..n {
        for (layer, nodes) in links.iter_mut().enumerate() {
            nodes[node] = index.neighbors(layer, node).to_vec();
        }
    }
    // Reconstructed from nested lists, which is the builder's shape. Only a
    // real load has a graph region to map; this helper checks that the
    // graph and the store survive a round trip, and `from_store_parts` is
    // the form that takes them.
    let _ = encoding;
    let rebuilt = HnswIndex::from_store_parts(
        DIM,
        M,
        EF_SEARCH,
        index.store_reencoded(),
        None,
        levels,
        links,
        index.entry_point(),
        max_level,
    );
    HnswHandler::from_index(rebuilt)
}

/// The reference's `SaveToPtr`/`LoadFromPtr` over a real file:
/// [`chunk_file`] writes the same meta/records/graph parts into a buffer and
/// reopens it, so the test exercises disk I/O as the C++ fixture does.
fn file_roundtrip(handler: &HnswHandler) -> HnswHandler {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("test_hnsw.bin");
    chunk_file::save(handler.index(), &path);
    assert!(path.metadata().expect("saved file").len() > 0);
    HnswHandler::from_index(chunk_file::load(&path, EF_SEARCH))
}

/// C++: `HnswHandlerTest.test_memory`.
#[tokio::test]
async fn test_memory() {
    let data = data();
    let handler = handler(&data).await;

    let (mem_usage, vec_num) = handler.get_info();
    assert_eq!(vec_num, N);
    assert!(mem_usage > 0, "MemUsage must account the graph");
    assert!(
        handler.size_in_bytes() > 0,
        "GetSizeInBytes must account the serialized graph"
    );
    let recall = top1_self_recall(&handler, &data);
    assert!(recall >= 0.95, "plain top-1 recall {recall}");

    let loaded = roundtrip(&handler, HnswEncoding::Plain);
    assert_eq!(loaded.len(), N);
    assert_eq!(loaded.get_info().1, N);
    assert!(loaded.get_info().0 > 0);
    let recall = top1_self_recall(&loaded, &data);
    assert!(recall >= 0.95, "loaded plain top-1 recall {recall}");

    // C++ writes `hnsw_handler->SaveToPtr(file_handle)` and reopens the
    // file with `LoadFromPtr`: assert the disk round trip as well.
    let loaded = file_roundtrip(&handler);
    assert_eq!(loaded.len(), N);
    assert_eq!(loaded.index().encoding(), HnswEncoding::Plain);
    let recall = top1_self_recall(&loaded, &data);
    assert!(recall >= 0.95, "file-loaded plain top-1 recall {recall}");
}

/// C++: `HnswHandlerTest.test_compress`.
#[tokio::test]
async fn test_compress() {
    let data = data();
    let mut handler = handler(&data).await;
    let plain_size = handler.size_in_bytes();

    handler.compress_to_lvq();
    assert_eq!(handler.index().encoding(), HnswEncoding::Lvq);
    // 64 bytes/vector plain -> 16 + dim = 32 bytes LVQ at dim 16.
    assert!(
        handler.size_in_bytes() < plain_size,
        "LVQ must shrink the serialized vectors: {} !< {plain_size}",
        handler.size_in_bytes()
    );
    let recall = top1_self_recall(&handler, &data);
    assert!(recall >= 0.95, "compressed top-1 recall {recall}");

    let loaded = roundtrip(&handler, HnswEncoding::Lvq);
    assert_eq!(loaded.index().encoding(), HnswEncoding::Lvq);
    assert!(loaded.size_in_bytes() < plain_size);
    let recall = top1_self_recall(&loaded, &data);
    assert!(recall >= 0.95, "loaded LVQ top-1 recall {recall}");

    // `test_compress` saves the compressed handler and loads it through a
    // freshly constructed `MakeIndexHnsw(true)`.
    let loaded = file_roundtrip(&handler);
    assert_eq!(loaded.index().encoding(), HnswEncoding::Lvq);
    assert!(loaded.size_in_bytes() < plain_size);
    let recall = top1_self_recall(&loaded, &data);
    assert!(recall >= 0.95, "file-loaded LVQ top-1 recall {recall}");
}
