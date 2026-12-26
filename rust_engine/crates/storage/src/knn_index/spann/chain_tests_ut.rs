use super::super::write_to;
use super::super::writer::write_partition_chunk;
use super::*;
use index::spann::source::{row_source, Memory};
use index::spann::{Encode, SpannIndex};

fn noise(i: usize, d: usize) -> f32 {
    let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (d as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    ((x >> 40) as f32 / 16_777_216.0) * 2.0 - 1.0
}

fn rows(range: std::ops::Range<u64>, dim: usize) -> Vec<(u64, Vec<f32>)> {
    range
        .map(|id| {
            let v: Vec<f32> = (0..dim).map(|d| noise(id as usize, d)).collect();
            (id, v)
        })
        .collect()
}

fn opts() -> Options {
    Options {
        max_partition_size: 32,
        min_partition_size: 8,
        encode: Encode::Rabitq,
        kmeans_iterations: 4,
        ..Options::default()
    }
}

/// §5.2-b: rows are assigned into the **published** tree - the leaf a
/// descent picks, not a fresh tree over the new rows - and §5.3/§5.4: a
/// checkpoint writes only the pages it touched, and the chain still answers
/// for every row with each row exactly once.
#[test]
fn a_delta_over_a_published_tree_keeps_every_row() {
    let dim = 64;
    let all = rows(0..400, dim);
    let base = SpannIndex::build(all[..300].to_vec(), opts()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("chunk_0.idx");
    write_to(&base, &base_path, 0).unwrap();
    let opened = FileIndex::open(&base_path, &opts()).unwrap();

    // The write path's view: pages on demand, the directory never
    // materialised. The base chunk is the page source.
    let base_chain = ChunkChain::from_layers(vec![std::sync::Arc::new(opened)], &opts());
    let mut tree = index::spann::page_tree::PageTree::new(
        dim,
        opts(),
        index::spann::quantize::Rotation::new(dim, opts().seed),
        &base_chain,
        u64::from(base_chain.root()),
        base_chain.max_key() + 1,
        64 << 20,
        512 << 20,
    )
    .unwrap();

    // The split path reads a row's raw vector, so the source has to be
    // wired exactly as the engine wires it.
    let source = Memory::new(all.clone());
    let lookup = row_source(&source);
    for (id, v) in &all[300..] {
        tree.insert(*id, v).unwrap();
        if *id % 8 == 0 {
            tree.run_fixups(Some(&lookup), 4);
        }
    }
    tree.run_fixups(Some(&lookup), usize::MAX);

    let dirty_keys: Vec<PartitionKey> = tree
        .dirty_keys()
        .iter()
        .map(|key| *key as PartitionKey)
        .collect();
    assert!(!dirty_keys.is_empty(), "the 100 rows touched some leaves");

    let delta = tree.to_spann_delta().expect("a dirty set publishes");
    assert_eq!(delta.partitions().len(), dirty_keys.len());
    let delta_path = dir.path().join("chunk_1.idx");
    let bytes = write_partition_chunk(&delta, 0, &dirty_keys, false).unwrap();
    std::fs::write(&delta_path, &bytes).unwrap();

    // Newest first: the delta shadows the pages it rewrote.
    let chain = ChunkChain::open(&[delta_path, base_path.clone()], &opts()).unwrap();
    assert_eq!(chain.layers(), 2);
    assert!(chain.partitions() > 0);

    let mut ids = chain.row_ids();
    ids.sort_unstable();
    assert_eq!(
        ids,
        (0..400).collect::<Vec<u64>>(),
        "the chain answers for every row exactly once"
    );
    let live_set: HashSet<u64> = (0..400).collect();
    let coverage = chain.covers(&live_set);
    assert!(
        coverage.is_complete(),
        "coverage {coverage:?} after a delta publish"
    );
    assert_eq!(coverage.rows, 400);

    // A row inserted a moment ago is answered by the chain, and the tree the
    // rows were assigned into is the one the chain reports.
    for id in [0u64, 150, 300, 399] {
        let q = &all[id as usize].1;
        let hits = chain.search(q, 5, Some(64));
        assert!(
            hits.iter().any(|(got, _)| *got == id),
            "row {id} missing from the chain answer: {hits:?}"
        );
    }
    assert_eq!(chain.height(), tree.height());
}

/// A delta that rewrites only an interior node keeps its children, and the
/// coverage check reports a row the chain does not hold instead of letting a
/// query answer a shorter list in silence - §5.4's last step.
#[test]
fn coverage_names_the_rows_the_chain_does_not_hold() {
    let dim = 32;
    let all = rows(0..200, dim);
    let base = SpannIndex::build(all, opts()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("chunk_0.idx");
    write_to(&base, &base_path, 0).unwrap();
    let opened = FileIndex::open(&base_path, &opts()).unwrap();

    let meta = opened
        .tree_meta()
        .into_iter()
        .find(|meta| !meta.children.is_empty())
        .expect("a 200-row tree has a branch");
    let rot = index::spann::quantize::Rotation::new(dim, opts().seed);
    let branch = index::spann::partition::Partition::from_decoded(
        meta.key,
        meta.level,
        dim,
        meta.centroid.clone(),
        meta.radius,
        rot.apply(&meta.centroid),
        Vec::new(),
        meta.children.clone(),
    );
    let delta = SpannIndex::from_parts(opts(), dim, rot, vec![branch], meta.level, meta.key);
    let delta_path = dir.path().join("chunk_1.idx");
    std::fs::write(
        &delta_path,
        write_partition_chunk(&delta, 0, &[meta.key], false).unwrap(),
    )
    .unwrap();

    let chain = ChunkChain::open(&[delta_path, base_path], &opts()).unwrap();
    let mut live_set: HashSet<u64> = (0..200).collect();
    let coverage = chain.covers(&live_set);
    assert!(
        coverage.is_complete(),
        "a rewritten branch that keeps its children loses nothing: {coverage:?}"
    );

    // A row the segment has and the chain does not: exactly what a dropped
    // leaf page looks like from the outside.
    live_set.insert(9999);
    let coverage = chain.covers(&live_set);
    assert_eq!(coverage.missing, vec![9999]);
    assert!(!coverage.is_complete());
}
