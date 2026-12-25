use super::*;
use std::collections::BTreeMap;

/// A concatenation must not treat "this source's block starts past `until`"
/// as "this source is exhausted".
///
/// The merged block's `until` is the **smallest** block end among the
/// sources, so a source whose own block begins after that end returns `0`
/// postings - it has nothing in *this* block, but plenty in the next ones.
/// The concatenation used to advance past such a source for good, which is
/// how a term disappeared from a document's BM25 score: enwiki's
/// `friedman stroke directorate` scored one document 15.15 at `topn=100`
/// and 10.92 at `topn=10`.
///
/// Two sealed chunks whose row ranges do not touch is exactly that shape:
/// chunk 0 spans rows 0..=9, chunk 1 spans 1000..=1009, and the merged first
/// block ends at row 9 (chunk 0's last row). Chunk 1 must not be dropped.
#[tokio::test]
async fn a_source_whose_block_starts_after_until_is_not_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap().to_string();
    let write = |base: u64| {
        let index_dir = index_dir.clone();
        async move {
            let docs: Vec<(u64, u32)> = (base..base + 10).map(|row| (row, 1)).collect();
            let postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::from([(
                "alpha".to_string(),
                docs.iter().map(|(row, _)| (*row, 1, vec![0])).collect(),
            )]);
            // A chunk lives in its segment's directory - `seg_{n}` - which
            // is where a seal writes and `load_sealed` looks.
            let dir = storage::invertedindex::format::segment_chunk_dir(&index_dir, base >> 32);
            storage::invertedindex::disk_segment_reader::write_segment_index(
                &dir,
                &format!("ft_{base:016x}"),
                base,
                &docs,
                &postings,
                storage::invertedindex::format::OPTION_FLAG_ALL,
            )
            .await
            .unwrap();
        }
    };
    write(0).await;
    write(1000).await;

    let mut index = TextIndex::new(index_dir.clone(), TextTokenizer::default());
    index.load_sealed().await;
    assert_eq!(index.reader.segments.len(), 2, "both chunks are loaded");

    let (sources, _) = index.term_sources("alpha");
    assert_eq!(sources.len(), 2, "one source per chunk");
    let mut merge = MergeCursor::new(sources, 2, None);
    assert!(merge.concat, "disjoint ascending ranges concatenate");

    // The first merged block ends at row 9: chunk 1 contributes nothing to
    // it, but must stay reachable for the next block.
    let (mut docs, mut tfs, mut lens) = (Vec::new(), Vec::new(), Vec::new());
    merge.extend_block(&mut docs, &mut tfs, &mut lens, 128, 9);
    assert_eq!(docs, (0..10).collect::<Vec<u64>>(), "first block");

    docs.clear();
    tfs.clear();
    lens.clear();
    merge.extend_block(&mut docs, &mut tfs, &mut lens, 128, 1009);
    assert_eq!(
        docs,
        (1000..1010).collect::<Vec<u64>>(),
        "the second chunk's postings must still be reachable"
    );
}

/// The block-max WAND over a **sealed** segment must return exactly what the
/// in-memory path returns, for a query long enough that a skip list has many
/// items.
///
/// The unit tests in `blockmax_wand_iterator` materialise their lists in
/// memory, so they never exercise a segment's skip list - and the skip list
/// is where a block-level optimisation can silently drop documents: a range
/// is crossed on the strength of its block bounds alone, so a bound that
/// disagrees with the decoded block prunes a real hit without an error.
#[tokio::test]
async fn a_long_query_over_a_sealed_segment_matches_the_in_memory_scan() {
    use crate::invertedindex::search::blockmax_wand_iterator::{BlockMaxWandIterator, WandMode};

    const DOCS: u64 = 20000;
    const TERMS: usize = 131;
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap().to_string();

    let mut rng = 0x5eed_1234_abcd_0001u64;
    let mut next = move || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        rng >> 33
    };
    let docs: Vec<(u64, u32)> = (0..DOCS)
        .map(|row| (row, 20 + (next() % 80) as u32))
        .collect();
    let mut postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
    for t in 0..TERMS {
        let mut list = Vec::new();
        // Wildly uneven densities: a real query mixes terms that hit a
        // third of the table with terms that hit a handful of rows, and the
        // rare ones are what decide where the pivot and the block skip land.
        // A few very long lists (hundreds of blocks) next to very short
        // ones: the long list is what makes the hop repeat, and a repeated
        // hop is where a stale `left` or a wrongly cached block end shows.
        let density = match t % 11 {
            0 => 95,
            1 => 88,
            2 => 60,
            3 => 25,
            4 => 8,
            5 => 2,
            6 => 1,
            7 => 0,
            8 => 45,
            9 => 70,
            _ => 30,
        };
        for (row, len) in &docs {
            if next() % 100 < density {
                let tf = 1 + (next() % u64::from(*len)) as u32;
                let pos: Vec<u32> = (0..tf).collect();
                list.push((*row, tf, pos));
            }
        }
        postings.insert(format!("term{t}"), list);
    }
    // Two chunks over disjoint, ascending row ranges, so every term's
    // sources concatenate (`MergeCursor::concat`) instead of a single
    // pass-through - the shape a table reaches after one seal and a second
    // import, and the one `skip_block_shallow` reaches through `next`.
    let (lo, mid) = docs.split_at((DOCS / 2) as usize);
    let mut lo_postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
    let mut hi_postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
    for t in 0..TERMS {
        let name = format!("term{t}");
        let (low, high): (Vec<_>, Vec<_>) = postings[&name]
            .iter()
            .cloned()
            .partition(|(row, _, _)| *row < DOCS / 2);
        lo_postings.insert(name.clone(), low);
        hi_postings.insert(name, high);
    }
    for (base, part_docs, part_postings) in [(0u64, lo, lo_postings), (DOCS / 2, mid, hi_postings)]
    {
        let dir_seg = storage::invertedindex::format::segment_chunk_dir(&index_dir, base >> 32);
        storage::invertedindex::disk_segment_reader::write_segment_index(
            &dir_seg,
            &format!("ft_{base:016x}"),
            base,
            part_docs,
            &part_postings,
            storage::invertedindex::format::OPTION_FLAG_ALL,
        )
        .await
        .unwrap();
    }

    let mut index = TextIndex::new(index_dir.clone(), TextTokenizer::default());
    index.load_sealed().await;
    assert_eq!(index.reader.segments.len(), 2, "both chunks are loaded");

    // A memory tail above the sealed chunks: the shape a live table always
    // has, and the one where the merge is neither a pass-through nor a
    // concatenation. Every term appears in every tail row, so each query
    // reaches the k-way path.
    const TAIL: u64 = 300;
    let tokenizer = TextTokenizer::default();
    for row in DOCS..DOCS + TAIL {
        let mut text = String::new();
        for t in 0..TERMS {
            text.push_str(&format!("term{t} "));
        }
        assert!(index.mem.insert(row, &text, &tokenizer, usize::MAX));
    }

    for t in 0..TERMS {
        let (sources, _) = index.term_sources(&format!("term{t}"));
        let sealed_df: usize = sources.iter().map(|s| s.df()).sum();
        let written = postings[&format!("term{t}")].len() + TAIL as usize;
        assert_eq!(
            sealed_df, written,
            "term{t}: the index holds {sealed_df} postings, the writer was given {written}"
        );
    }
    let mut all_docs: Vec<(u64, u32)> = docs.clone();
    all_docs.extend((DOCS..DOCS + TAIL).map(|row| (row, 131)));
    let total_len: u64 = all_docs.iter().map(|(_, l)| u64::from(*l)).sum();
    let owned_flats: Vec<Vec<(u64, u32, u32)>> = (0..TERMS)
        .map(|t| {
            let mut list: Vec<(u64, u32, u32)> = postings[&format!("term{t}")]
                .iter()
                .map(|(row, tf, _)| (*row, *tf, all_docs[*row as usize].1))
                .collect();
            // The tail hits every term once per row.
            list.extend((DOCS..DOCS + TAIL).map(|row| (row, 1, 131)));
            list
        })
        .collect();
    let dead = common::RowBitmap::new();
    for k in [1usize, 3, 10, 25, 50, 100] {
        let sealed_units: Vec<crate::WandUnit<'_>> = (0..TERMS)
            .map(|t| {
                let (sources, from) = index.term_sources(&format!("term{t}"));
                assert!(!sources.is_empty(), "term{t} has a sealed source");
                let merge = MergeCursor::new(sources, from, None);
                crate::WandUnit {
                    stream: crate::WandStream::Term(crate::TermStream::new(merge)),
                    weight: 1.0,
                    idf: 1.0,
                    delta: None,
                }
            })
            .collect();
        let sealed = BlockMaxWandIterator::new(
            vec![crate::WandField {
                n_docs: (DOCS + TAIL) as usize,
                total_len,
                units: sealed_units,
            }],
            k,
            &dead,
            0.0,
            1,
            WandMode::Bm25,
        )
        .run();

        let mem_units: Vec<crate::WandUnit<'_>> = owned_flats
            .iter()
            .map(|list| crate::WandUnit {
                stream: crate::WandStream::Term(crate::TermStream::from_owned(list.clone())),
                weight: 1.0,
                idf: 1.0,
                delta: None,
            })
            .collect();
        let in_memory = BlockMaxWandIterator::new(
            vec![crate::WandField {
                n_docs: (DOCS + TAIL) as usize,
                total_len,
                units: mem_units,
            }],
            k,
            &dead,
            0.0,
            1,
            WandMode::Bm25,
        )
        .run();

        let ids = |r: &[(u64, f64)]| r.iter().map(|(d, _)| *d).collect::<Vec<u64>>();
        eprintln!("k={k} sealed={:?}", sealed);
        eprintln!("k={k} memory={:?}", in_memory);
        assert_eq!(
            ids(&sealed),
            ids(&in_memory),
            "k={k}: the sealed segment's block skip dropped or added a document"
        );
    }
}
