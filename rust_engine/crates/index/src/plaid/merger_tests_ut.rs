use super::*;

fn small_index() -> PlaidIndex {
    let mut rng = 42u64;
    let mut data = Vec::new();
    for _ in 0..512 * 8 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        data.push(((rng >> 40) as f32 / (1u64 << 24) as f32) - 0.5);
    }
    let mut index = PlaidIndex::new(0, 8, 4, 8, false).unwrap();
    index.train(8, &data, 512, 2).unwrap();
    let mut docs = Vec::new();
    for _ in 0..4 {
        for _ in 0..32 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            docs.push(((rng >> 40) as f32 / (1u64 << 24) as f32) - 0.5);
        }
    }
    index
        .add_multiple_docs_embeddings(&docs, &[4u32; 4])
        .unwrap();
    index
}

#[test]
fn streams_chunks_into_the_output_index() {
    let index = small_index();
    let size = PlaidIndexDiskMerger::calculate_merge_size(&[&index, &index], 8, 4);
    assert_eq!(size.total_docs, 8);
    assert_eq!(size.total_embeddings, 32);
    let mut merger = PlaidIndexDiskMerger::new("/tmp", "out", 8, 8, 4);
    merger.initialize(&size);
    merger.merge_chunk(&index, 0).unwrap();
    merger.merge_chunk(&index, 4).unwrap();
    assert_eq!(merger.progress().chunks_merged, 2);
    let mut merged = PlaidIndex::new(0, 8, 4, 8, false).unwrap();
    merged
        .copy_centroids_from(
            index.centroids_data(),
            index.centroid_norms_neg_half(),
            8,
            index.quantizer(),
            false,
        )
        .unwrap();
    merger.finalize(&mut merged).unwrap();
    assert_eq!(merged.doc_num(), 8);
    assert_eq!(merged.total_embedding_num(), 32);
    assert_eq!(merged.doc_lens(), &[4, 4, 4, 4, 4, 4, 4, 4]);
    assert_eq!(merged.ivf_lists().len(), 8);
}

#[test]
fn manifest_roundtrips_through_json() {
    let mut manifest = PlaidMergeManifest {
        total_docs: 10,
        total_embeddings: 40,
        embedding_dimension: 8,
        nbits: 4,
        n_centroids: 8,
        ..Default::default()
    };
    manifest.update_chunk(PlaidMergeManifestChunk {
        chunk_id: 3,
        doc_count: 4,
        embedding_count: 16,
        file_size: 1234,
        last_modified: 77,
        checksum: "ab\"c".to_string(),
    });
    let json = manifest.to_json();
    let parsed = PlaidMergeManifest::from_json(&json).unwrap();
    assert_eq!(parsed, manifest);
    assert!(parsed.needs_merge(&PlaidMergeManifestChunk {
        chunk_id: 4,
        ..Default::default()
    }));
    assert!(!parsed.needs_merge(&manifest.chunks[0]));
}

#[test]
fn incremental_merge_skips_unchanged_chunks() {
    let index = small_index();
    let meta = PlaidMergeManifestChunk {
        chunk_id: 0,
        doc_count: index.doc_num(),
        embedding_count: index.total_embedding_num() as u64,
        ..Default::default()
    };
    let mut manifest = PlaidMergeManifest::default();
    manifest.update_chunk(meta.clone());
    let mut merger = PlaidIndexDiskMerger::new("", "", 8, 8, 4);
    merger.initialize(&PlaidMergeSizeInfo::default());
    merger
        .merge_incremental(&manifest, &[(meta.clone(), &index)])
        .unwrap();
    assert_eq!(merger.progress().chunks_merged, 0);
    let changed = PlaidMergeManifestChunk {
        chunk_id: 0,
        doc_count: 1,
        ..meta
    };
    let mut merger = PlaidIndexDiskMerger::new("", "", 8, 8, 4);
    merger.initialize(&PlaidMergeSizeInfo::default());
    merger
        .merge_incremental(&manifest, &[(changed, &index)])
        .unwrap();
    assert_eq!(merger.progress().chunks_merged, 1);
}
