use super::*;
use common::RowBitmap;
use index::spann::SpannIndex;

/// A chunk of another format version is **not** corruption: the bytes are
/// readable, the layout is the same, and the repair is a rebuild from the
/// column. The errors are distinct so the checkpoint can defer that rebuild
/// instead of treating a readable index as damaged.
#[test]
fn a_chunk_of_another_version_asks_for_a_rebuild() {
    let index = SpannIndex::build(rows(60, 8), opts()).unwrap();
    let dir = std::env::temp_dir().join(format!("spann_version_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("old.idx");
    write_to(&index, &path, 0).unwrap();

    let mut bytes = std::fs::read(&path).unwrap();
    // The version is the u16 at offset 8 (`Layout::open`).
    let bumped = (VERSION + 1).to_le_bytes();
    bytes[8] = bumped[0];
    bytes[9] = bumped[1];
    std::fs::write(&path, &bytes).unwrap();

    match read_header(&path) {
        Err(SpannError::NeedsRebuild { found, expected }) => {
            assert_eq!(found, VERSION + 1, "the header names the version it found");
            assert_eq!(expected, VERSION, "and the one this build reads");
        }
        _ => panic!("a version bump must ask for a rebuild, not report corruption"),
    }
    match Layout::open(&bytes) {
        Err(SpannError::NeedsRebuild { found, .. }) => assert_eq!(found, VERSION + 1),
        _ => panic!("the full layout must report the same thing"),
    }
}

/// Cosine chunks written by this build carry the unit-space version. A
/// legacy version-1 cosine chunk has unnormalized centroids/radii and must
/// be refused for rebuild instead of entering unit-space pruning (which
/// would prune a true best row), while L2/IP keep version 1.
#[test]
fn legacy_cosine_chunk_asks_for_a_rebuild() {
    let mut cos = opts();
    cos.metric = Metric::Cos;
    let index = SpannIndex::build(rows(48, 8), cos.clone()).unwrap();
    let bytes = write(&index, 0).unwrap();
    assert_eq!(
        u16::from_le_bytes([bytes[8], bytes[9]]),
        COSINE_UNIT_VERSION,
        "new cosine chunks use the unit-space version"
    );
    let l2 = SpannIndex::build(rows(48, 8), opts()).unwrap();
    let l2_bytes = write(&l2, 0).unwrap();
    assert_eq!(
        u16::from_le_bytes([l2_bytes[8], l2_bytes[9]]),
        VERSION,
        "L2 keeps the existing representation version"
    );

    let mut legacy = bytes.clone();
    legacy[8..10].copy_from_slice(&VERSION.to_le_bytes());
    match Layout::open(&legacy) {
        Err(SpannError::NeedsRebuild { found, expected }) => {
            assert_eq!(found, VERSION);
            assert_eq!(expected, COSINE_UNIT_VERSION);
        }
        _ => panic!("legacy cosine chunk must ask for a rebuild"),
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy_cos.idx");
    std::fs::write(&path, &legacy).unwrap();
    match read_header(&path) {
        Err(SpannError::NeedsRebuild { found, expected }) => {
            assert_eq!(found, VERSION);
            assert_eq!(expected, COSINE_UNIT_VERSION);
        }
        _ => panic!("header read must distinguish legacy cosine"),
    }
    match FileIndex::open(&path, &cos) {
        Err(SpannError::NeedsRebuild { found, expected }) => {
            assert_eq!(found, VERSION);
            assert_eq!(expected, COSINE_UNIT_VERSION);
        }
        _ => panic!("file-backed legacy cosine chunk must be refused"),
    }
}

/// Giving an idle chunk's pages back does not close it: the mapping stays
/// valid and the next read faults the same immutable bytes back in from the
/// file. That is what lets a long-lived engine keep every chain addressable
/// while its RSS tracks the working set.
#[test]
fn releasing_the_pages_keeps_the_chunk_readable() {
    let index = SpannIndex::build(rows(150, 8), opts()).unwrap();
    let dir = std::env::temp_dir().join(format!("spann_release_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("release.idx");
    write_to(&index, &path, 0).unwrap();

    let opened = FileIndex::open(&path, &opts()).unwrap();
    let before = opened.len();
    let released = opened.release_pages();
    assert!(released > 0, "a mapped chunk has pages to give back");
    assert_eq!(opened.len(), before);
    // The directory still answers, and every partition keeps its members:
    // the read goes back to the file, not to a copy that was dropped.
    let meta = opened.tree_meta();
    assert_eq!(meta.len(), index.partitions().len());
    for (at, part) in index.partitions().iter().enumerate() {
        assert_eq!(meta[at].members, part.members.len());
        assert_eq!(meta[at].key, part.key);
    }
}

fn rows(n: usize, dim: usize) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            let v: Vec<f32> = (0..dim)
                .map(|d| ((i * 31 + d * 17 + d * d) % 53) as f32 - 26.0)
                .collect();
            (i as u64, v)
        })
        .collect()
}

fn opts() -> Options {
    Options {
        max_partition_size: 32,
        min_partition_size: 8,
        ..Options::default()
    }
}

/// A filtered probe may not spend its beam on leaves the mask rejects.
///
/// 400 rows in ~13 leaves, `beam = 2`: with a mask that admits only the
/// rows of the **last** few leaves, charging every probed leaf to the beam
/// spent the budget on the first two rejected partitions and answered
/// nothing. Only a leaf that admits a row may count.
#[test]
fn a_filtered_beam_skips_leaves_the_mask_rejects() {
    let data = rows(400, 8);
    let index = SpannIndex::build(data.clone(), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    std::fs::write(&path, &bytes).unwrap();
    let file = FileIndex::open(&path, &opts()).unwrap();

    // Admit only the rows of the **last** leaves in the tree's own order,
    // so a best-first walk reaches them last: a `beam = 2` walk that charges
    // rejected leaves stops far short of them.
    let mut leaf_order: Vec<u64> = index
        .partitions()
        .iter()
        .filter(|p| p.level <= 1)
        .flat_map(|p| p.members.iter().map(|m| m.id))
        .collect();
    leaf_order.dedup();
    let admitted: RowMask = RowMask::from_rows(
        leaf_order
            .iter()
            .rev()
            .take(6)
            .copied()
            .collect::<RowBitmap>(),
    );
    assert!(!admitted.is_empty(), "the mask admits the tail leaves");

    for query in data.iter().take(8) {
        let filtered: Vec<u64> = index
            .search_filtered(&query.1, 4, Some(2), &admitted)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(
            !filtered.is_empty(),
            "a rejected leaf must not consume the beam (row {}): {filtered:?}",
            query.0
        );
        assert!(
            filtered.iter().all(|id| admitted.contains(*id)),
            "row {}: the probe returned a filtered-out row",
            query.0
        );
        // `beam = 2` is approximate, so the ids need not equal the
        // exhaustive answer - but the exhaustive fallback the handle uses
        // must be full.
        let exact: Vec<u64> = index
            .search_admitted_exact(&query.1, 4, &admitted)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(exact.len(), 4, "row {}: the fallback is short", query.0);

        // The mapped form walks the same code.
        let mapped: Vec<u64> = file
            .search_filtered(&query.1, 4, Some(2), &admitted)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(mapped, filtered, "row {}: chunk file disagrees", query.0);
    }
}

#[test]
fn a_range_chunk_renumbers_its_keys_and_names_its_base() {
    let index = SpannIndex::build(rows(120, 8), opts()).unwrap();
    let n = index.partitions().len();
    let dir = std::env::temp_dir().join(format!("spann_range_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let header_of = |bytes: &[u8], name: &str| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        read_header(&path).unwrap()
    };

    // A whole range is byte-identical to the whole tree: renumbering by 0 and
    // a base of 0 must be a no-op.
    let whole = write_range(&index, 0, 0, n).unwrap();
    assert_eq!(
        whole,
        write(&index, 0).unwrap(),
        "range 0..n must be identical"
    );
    assert_eq!(header_of(&whole, "whole.idx").first_key, 0);

    // A leaf is a closed subtree of one partition: its keys renumber to 0 and
    // the header names where it sits in the segment's key space.
    let leaf = (0..n)
        .find(|at| index.partitions()[*at].children.is_empty())
        .expect("a tree has a leaf");
    let single = write_range(&index, 0, leaf, leaf + 1).unwrap();
    let header = header_of(&single, "leaf.idx");
    assert_eq!(header.partitions, 1);
    assert_eq!(header.first_key, leaf as u32);
    // ... and it opens as a one-partition tree of its own.
    let opened = FileIndex::open(dir.join("leaf.idx"), &opts()).expect("open leaf chunk");
    assert_eq!(opened.partitions(), 1);
    assert_eq!(opened.len(), index.partitions()[leaf].members.len());
}

#[test]
fn tree_meta_round_trips_the_directory() {
    let index = SpannIndex::build(rows(150, 8), opts()).unwrap();
    let dir = std::env::temp_dir().join(format!("spann_meta_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("meta.idx");
    write_to(&index, &path, 0).unwrap();
    let opened = FileIndex::open(&path, &opts()).unwrap();

    let meta = opened.tree_meta();
    assert_eq!(meta.len(), index.partitions().len());
    for (at, part) in index.partitions().iter().enumerate() {
        let got = &meta[at];
        assert_eq!(got.key, part.key);
        assert_eq!(got.level, part.level);
        assert_eq!(got.members, part.members.len());
        assert_eq!(got.radius.to_bits(), part.radius.to_bits());
        assert_eq!(got.children, part.children);
        assert_eq!(got.centroid.len(), part.centroid.len());
        for (a, b) in got.centroid.iter().zip(&part.centroid) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }
}

#[test]
fn a_keyed_chunk_keeps_its_keys_and_needs_no_renumbering() {
    let index = SpannIndex::build(rows(120, 8), opts()).unwrap();
    let all: Vec<PartitionKey> = index.partitions().iter().map(|part| part.key).collect();
    // Every key, dense: byte-identical to the whole-tree write.
    assert_eq!(
        write_keys(&index, 0, &all).unwrap(),
        write(&index, 0).unwrap()
    );

    // A single leaf, keyed by its own key: section A still names that key,
    // the header names it as the base, and it opens on its own.
    let leaf = (0..all.len())
        .find(|at| index.partitions()[*at].children.is_empty())
        .expect("a leaf");
    let key = all[leaf];
    let dir = std::env::temp_dir().join(format!("spann_keys_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("leaf.idx");
    let bytes = write_keys(&index, 0, &[key]).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let chunk = FileIndex::open(&path, &opts()).unwrap();
    assert_eq!(chunk.partitions(), 1);
    assert_eq!(
        chunk.first_key(),
        key,
        "the key is kept, not renumbered to 0"
    );
    // The reader resolves it by key, not by position.
    assert_eq!(chunk.tree_meta()[0].key, key);

    // A set that cuts a child edge is refused.
    let parent = (0..all.len()).find(|at| !index.partitions()[*at].children.is_empty());
    if let Some(parent) = parent {
        assert!(write_keys(&index, 0, &[all[parent]]).is_err());
    }
}

#[test]
fn crc32c_matches_the_reference_vector() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

/// The table-driven form must equal the bit-at-a-time definition for every
/// length, including each `as_chunks::<4>` remainder, and the incremental
/// form must equal the one-shot form across an arbitrary split.
#[test]
fn crc32c_slicing_matches_the_bitwise_definition() {
    let data: Vec<u8> = (0..300usize).map(|i| (i as u8).wrapping_mul(37)).collect();
    for len in 0..=300 {
        let slice = &data[..len];
        let mut slow = 0xFFFF_FFFFu32;
        for &byte in slice {
            slow ^= u32::from(byte);
            for _ in 0..8 {
                slow = if slow & 1 != 0 {
                    (slow >> 1) ^ 0x82F6_3B78
                } else {
                    slow >> 1
                };
            }
        }
        assert_eq!(crc32c(slice), !slow, "len {len}");
    }
    let expected = crc32c(&data);
    for split in [0, 1, 7, 8, 9, 64, 299, 300] {
        let mut hasher = Crc32c::new();
        hasher.update(&data[..split]);
        hasher.update(&data[split..]);
        assert_eq!(hasher.finish(), expected, "split at {split}");
    }
}

/// The streaming writer and the in-memory one are the same bytes: a dump
/// that goes straight to a file must be readable by everything that reads
/// `write`'s output, including the CRC trailers.
#[test]
fn streaming_and_in_memory_writes_agree() {
    let index = SpannIndex::build(rows(300, 16), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let path = std::env::temp_dir().join(format!(
        "spann-writer-{}-{:?}.idx",
        std::process::id(),
        std::thread::current().id()
    ));
    let len = write_to(&index, &path, 0).unwrap();
    let streamed = std::fs::read(&path).unwrap();
    let opened = FileIndex::open(&path, &opts()).unwrap();
    let _ = std::fs::remove_file(&path);

    assert_eq!(len as usize, bytes.len());
    assert_eq!(streamed, bytes);
    assert_eq!(opened.len(), index.len());
    assert_eq!(opened.height(), index.height());
}

#[test]
fn round_trip_preserves_the_tree_and_the_answers() {
    let data = rows(300, 16);
    let index = SpannIndex::build(data.clone(), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let chunk = Chunk::parse(&bytes).unwrap();

    assert_eq!(chunk.header().dims, 16);
    assert_eq!(chunk.header().metric, Metric::L2);
    assert_eq!(chunk.header().encode, Encode::Rabitq);
    assert_eq!(chunk.header().seed, index.opts().seed);
    assert_eq!(chunk.header().partitions, index.partitions().len());
    // A whole-tree chunk starts at key 0; a subtree chunk names its base so
    // the segment can map a global key onto `(chunk, local)`.
    assert_eq!(chunk.header().first_key, 0);
    assert_eq!(chunk.height(), index.height());
    assert_eq!(chunk.row_ids().len(), 300);

    let restored = chunk.to_index(opts()).unwrap();
    assert_eq!(restored.len(), index.len());
    assert_eq!(restored.height(), index.height());
    for (a, b) in index.partitions().iter().zip(restored.partitions()) {
        assert_eq!(a.key, b.key);
        assert_eq!(a.level, b.level);
        assert_eq!(a.centroid, b.centroid);
        assert!((a.radius - b.radius).abs() < 1e-6);
        assert_eq!(a.members.len(), b.members.len());
        for (x, y) in a.members.iter().zip(&b.members) {
            assert_eq!(x.id, y.id);
            assert_eq!(x.code.bits, y.code.bits);
            assert!((x.code.norm - y.code.norm).abs() < 1e-6);
        }
    }

    // Same query, same answers.
    for q in data.iter().take(5) {
        let a: Vec<u64> = index
            .search(&q.1, 10, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let b: Vec<u64> = restored
            .search(&q.1, 10, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(a, b);
    }
}

/// The mmap reader must answer exactly like the in-memory tree — same
/// descent, same scores, same rows.
#[test]
fn file_index_matches_the_in_memory_tree() {
    let data = rows(400, 16);
    let index = SpannIndex::build(data.clone(), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    std::fs::write(&path, &bytes).unwrap();

    let options = opts();
    let file = FileIndex::open(&path, &options).unwrap();
    assert_eq!(file.dims(), 16);
    assert_eq!(file.len(), 400);
    assert_eq!(file.height(), index.height());
    assert_eq!(file.metric(), Metric::L2);

    for q in data.iter().take(10) {
        let in_memory: Vec<u64> = index
            .search(&q.1, 10, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mapped: Vec<u64> = file
            .search(&q.1, 10, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(in_memory, mapped, "row {}", q.0);
    }

    // A catalog whose seed/metric disagrees must be refused, never misread.
    let mut other = opts();
    other.seed ^= 0x55;
    assert!(FileIndex::open(&path, &other).is_err());
    let mut cos = opts();
    cos.metric = Metric::Cos;
    assert!(FileIndex::open(&path, &cos).is_err());
}

/// §17.2's conformance: the same operations must answer identically on the
/// in-memory tree (`MemStore`) and on the mapped chunk (`MmapStore`). The
/// single-shape case above is the happy path; this is the matrix - every
/// metric, both encodings, a range of `k` (including `k > n`), a narrow and a
/// wide beam, and the filtered probe.
#[test]
fn every_operation_matches_between_the_memory_tree_and_the_mapped_chunk() {
    let data = rows(300, 8);
    let dir = tempfile::tempdir().unwrap();
    for metric in [Metric::L2, Metric::Cos, Metric::Ip] {
        for encode in [Encode::Rabitq, Encode::None] {
            let mut options = opts();
            options.metric = metric;
            options.encode = encode;
            let index = SpannIndex::build(data.clone(), options.clone()).unwrap();
            let bytes = write(&index, 0);
            if encode == Encode::None {
                // A chunk stores rabitq codes only, so a `none` index has
                // no mapped counterpart - and writing one must be refused
                // rather than silently re-encoded (the build path keeps
                // working, which is what the `encode = none` tests cover).
                assert!(
                    bytes.is_err(),
                    "a `none` index must not be serialised into a chunk"
                );
                continue;
            }
            let path = dir.path().join(format!("chunk_{metric:?}_{encode:?}.idx"));
            std::fs::write(&path, bytes.unwrap()).unwrap();
            let file = FileIndex::open(&path, &options).unwrap();
            assert_eq!(file.len(), index.len(), "{metric:?}/{encode:?}");
            assert_eq!(file.height(), index.height(), "{metric:?}/{encode:?}");

            let queries: Vec<&Vec<f32>> = data.iter().take(6).map(|row| &row.1).collect();
            for (k, beam) in [
                (1usize, None),
                (10, None),
                (10, Some(1)),
                (10, Some(64)),
                // `k` above the row count: both paths have to return every
                // row rather than a short or a padded answer.
                (data.len(), Some(4)),
            ] {
                for query in &queries {
                    let memory: Vec<(u64, f32)> = index.search(query, k, beam);
                    let mapped: Vec<(u64, f32)> = file.search(query, k, beam);
                    assert_eq!(
                        memory.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                        mapped.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                        "{metric:?}/{encode:?} k={k} beam={beam:?}"
                    );
                    for ((_, a), (_, b)) in memory.iter().zip(&mapped) {
                        assert!(
                            (a - b).abs() <= 1e-3 * a.abs().max(1.0),
                            "{metric:?}/{encode:?} k={k} beam={beam:?}: {a} vs {b}"
                        );
                    }
                }
            }

            // The filtered probe is the path the statement takes whenever a
            // predicate was pushed down, so it has to agree too.
            let allowed: RowMask =
                RowMask::from_rows((0..data.len() as u64).filter(|i| i % 3 == 0).collect());
            for query in &queries {
                let memory: Vec<u64> = index
                    .search_filtered(query, 10, Some(8), &allowed)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let mapped: Vec<u64> = file
                    .search_filtered(query, 10, Some(8), &allowed)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                assert_eq!(memory, mapped, "{metric:?}/{encode:?} filtered");
                assert!(
                    mapped.iter().all(|id| allowed.contains(*id)),
                    "{metric:?}/{encode:?}: the probe returned a filtered-out row"
                );
            }
        }
    }
}

/// The incremental tree publishes through the same chunk format: what the
/// live index answered and what a restart reads back are the same rows.
#[test]
fn an_incremental_tree_round_trips_through_a_chunk() {
    use index::spann::incr::IncIndex;
    use index::spann::source::{row_source, Memory};

    // 128d, not the 8d the format tests use: a 1-bit code cannot rank rows
    // at 8 dimensions (the estimate noise is the inter-row distance), and
    // this test is about the publish/read-back path, not the quantizer.
    let dim = 128;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let rows: Vec<(u64, Vec<f32>)> = (0..200u64)
        .map(|i| {
            let v: Vec<f32> = (0..dim).map(|_| next() + next() - 1.0).collect();
            (i, v)
        })
        .collect();

    let options = opts();
    let source = Memory::new(rows.clone());
    let lookup = row_source(&source);
    let mut inc = IncIndex::new(dim, options.clone()).unwrap();
    for (id, v) in &rows {
        inc.insert(*id, v).unwrap();
        if inc.pending_fixups() > 0 {
            inc.run_fixups(Some(&lookup));
        }
    }
    inc.run_fixups(Some(&lookup));
    assert!(inc.splits() > 0, "the fixture has to split");

    let published = inc.to_spann().expect("a built index publishes");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    write_to(&published, &path, 0).unwrap();
    let file = FileIndex::open(&path, &options).unwrap();

    // Every row survives the fixups. A merge that picks an interior node as
    // its target appends to that node's `members`/`pending`, where no
    // descent, scan or publish ever looks, so this is the assertion that
    // catches a row going missing without any counter moving.
    let mut want = inc.row_ids();
    want.sort_unstable();
    want.dedup();
    assert_eq!(
        want,
        (0..rows.len() as u64).collect::<Vec<_>>(),
        "the incremental tree keeps every row it was given"
    );
    assert_eq!(published.len(), inc.len(), "publishing keeps every row");
    assert_eq!(file.len(), inc.len());
    let mut got = file.row_ids();
    got.sort_unstable();
    assert_eq!(got, want, "the chunk covers the same rows");

    // The heap tree and its chunk agree (same descent, same scores).
    for q in rows.iter().take(10) {
        let heap: Vec<u64> = published
            .search(&q.1, 5, Some(64))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let reopened: Vec<u64> = file
            .search(&q.1, 5, Some(64))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(heap, reopened, "row {}", q.0);
    }

    // And every row still finds itself through the restart.
    let mut hit = 0usize;
    for (id, v) in &rows {
        let got = file.search(v, 1, Some(64)).first().map(|(g, _)| *g);
        if got != Some(*id) {
            let live = inc.search(v, 1, 64).first().map(|(g, _)| *g);
            eprintln!("miss id {id}: chunk got {got:?}, live got {live:?}");
        }
        if got == Some(*id) {
            hit += 1;
        }
    }
    assert_eq!(hit, rows.len(), "self-query after a restart: {hit}/200");
}

#[test]
fn slot_pages_are_page_aligned_and_complete() {
    let index = SpannIndex::build(rows(200, 8), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let chunk = Chunk::parse(&bytes).unwrap();
    let slots_offset = chunk.sections[Section::Slots as usize].0;
    assert_eq!(slots_offset % SLOT_ALIGN, 0);
    for key in 0..chunk.header().partitions as PartitionKey {
        let meta = chunk.meta(key).unwrap();
        let view = chunk.slots(key).unwrap();
        assert_eq!(view.len(), meta.count as usize);
        assert!(view.row_id(view.len()).is_none());
        for i in 0..view.len() {
            assert_eq!(view.code(i).unwrap().bits.len(), 1, "8d -> 1 byte code");
        }
    }
}

#[test]
fn a_flipped_byte_is_rejected_by_the_checksum() {
    let index = SpannIndex::build(rows(120, 8), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let (offset, len) = Chunk::parse(&bytes).unwrap().sections[Section::Centroids as usize];
    assert!(len > 0);
    let mut corrupt = bytes.clone();
    corrupt[offset + 3] ^= 0x40;
    let err = Chunk::parse(&corrupt).unwrap_err();
    assert!(
        matches!(&err, SpannError::Corrupt(msg) if msg.contains("checksum")),
        "{err}"
    );
}

#[test]
fn truncated_or_foreign_files_are_rejected() {
    let index = SpannIndex::build(rows(120, 8), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();

    let err = Chunk::parse(&bytes[..HEADER_LEN]).unwrap_err();
    assert!(matches!(err, SpannError::Corrupt(_)));

    let mut wrong_magic = bytes.clone();
    wrong_magic[0] = b'X';
    assert!(matches!(
        Chunk::parse(&wrong_magic).unwrap_err(),
        SpannError::Corrupt(_)
    ));

    // A valid header that claims a section beyond EOF.
    let mut bad_table = bytes.clone();
    bad_table[SECTION_TABLE_AT..SECTION_TABLE_AT + 8]
        .copy_from_slice(&(u64::MAX / 2).to_le_bytes());
    assert!(matches!(
        Chunk::parse(&bad_table).unwrap_err(),
        SpannError::Corrupt(_)
    ));
}

#[test]
fn catalog_mismatch_is_rejected() {
    let index = SpannIndex::build(rows(50, 8), opts()).unwrap();
    let bytes = write(&index, 0).unwrap();
    let chunk = Chunk::parse(&bytes).unwrap();

    let mut other = opts();
    other.seed ^= 1;
    assert!(matches!(
        chunk.to_index(other).unwrap_err(),
        SpannError::Corrupt(_)
    ));

    let mut cos = opts();
    cos.metric = Metric::Cos;
    assert!(matches!(
        chunk.to_index(cos).unwrap_err(),
        SpannError::Corrupt(_)
    ));
}

#[test]
fn encode_none_is_not_persisted_yet() {
    let index = SpannIndex::build(
        rows(20, 8),
        Options {
            encode: Encode::None,
            ..opts()
        },
    )
    .unwrap();
    assert!(matches!(
        write(&index, 0).unwrap_err(),
        SpannError::InvalidOption("encode", _)
    ));
}
