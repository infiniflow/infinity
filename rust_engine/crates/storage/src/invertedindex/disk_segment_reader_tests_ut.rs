use super::*;

/// A cursor that crosses a mini-block boundary naturally - no seek, no skip
/// list hop - must hand out the **new** block's positions. `fill` used to
/// reset the block cursor (`at`) but not the position accounting
/// (`consumed`), so every document of the new block got the previous block's
/// last positions; phrase / `~N` queries read exactly this.
#[tokio::test]
async fn positions_survive_a_natural_block_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let dir_str = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = (0..400u64).map(|row| (row, 5)).collect();
    let postings = BTreeMap::from([(
        "t".to_string(),
        (0..400u64)
            .map(|row| (row, 1, vec![(row % 5) as u32]))
            .collect::<Vec<_>>(),
    )]);
    let flags = crate::invertedindex::format::OPTION_FLAG_ALL;
    write_segment_index(dir_str, "bnd", 0, &docs, &postings, flags)
        .await
        .unwrap();
    let reader = SegmentIndexReader::open(dir_str, "bnd", 0, flags).unwrap();
    let mut cursor = reader.term_doc_cursor("t").unwrap().unwrap();
    while let Some(doc) = cursor.doc() {
        assert_eq!(cursor.positions(), [(doc % 5) as u32], "doc {doc}");
        cursor.skip(1);
    }
}

/// `skip_block_shallow` must agree with `advance` about which block holds a
/// target, must report "did not move" separately from "exhausted", and must
/// leave the cursor able to decode the block it hopped to.
#[tokio::test]
async fn skip_block_shallow_agrees_with_advance() {
    let dir = tempfile::tempdir().unwrap();
    let dir_str = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = (0..2000u64).map(|row| (row, 10)).collect();
    let postings = BTreeMap::from([(
        "t".to_string(),
        (0..2000u64)
            .filter(|row| row % 3 != 0)
            .map(|row| (row, 1, vec![0]))
            .collect::<Vec<_>>(),
    )]);
    let flags = crate::invertedindex::format::OPTION_FLAG_ALL;
    write_segment_index(dir_str, "shal", 0, &docs, &postings, flags)
        .await
        .unwrap();
    let reader = SegmentIndexReader::open(dir_str, "shal", 0, flags).unwrap();

    let mut hops = 0;
    let mut no_move = 0;
    for target in 0..2000u64 {
        // What `advance` finds, and the block that houses it.
        let mut a = reader.term_doc_cursor("t").unwrap().unwrap();
        a.advance(target);
        let want = a.doc();

        let mut b = reader.term_doc_cursor("t").unwrap().unwrap();
        match b.skip_block_shallow(target) {
            Some(true) => hops += 1,
            Some(false) => no_move += 1,
            None => continue,
        }
        let named = b.block_last_only();
        let max_pair = b.block_max_only();
        // Decoding the hopped block must start at or before `want` and end
        // at the row the skip list named.
        let Some(first) = b.doc() else {
            assert!(
                want.is_none(),
                "target={target}: hop exhausted but advance found {want:?}"
            );
            continue;
        };
        let Some(want) = want else {
            continue;
        };
        assert!(
            first <= want,
            "target={target}: hopped block starts at {first}, past {want}"
        );
        if let Some(named) = named {
            assert!(
                want <= named,
                "target={target}: advance found {want}, past the block end {named} the hop named"
            );
        }
        // The bound must exist once a block is positioned.
        if b.block_max().is_some() {
            assert!(
                max_pair.is_some(),
                "target={target}: decoded a block but no skip-list bound"
            );
        }
    }
    assert!(
        hops > 0,
        "every hop was a no-move: hops={hops} no_move={no_move}"
    );

    // A second call on the same cursor, with a target inside the block it
    // already stands on, must report "did not move" (not exhaustion) so the
    // caller runs the in-block walk.
    let mut c = reader.term_doc_cursor("t").unwrap().unwrap();
    assert_eq!(c.skip_block_shallow(1500), Some(true));
    let inside = c.block_last_only().unwrap();
    assert_eq!(
        c.skip_block_shallow(inside.saturating_sub(1)),
        Some(false),
        "a target inside the current block must report no-move"
    );
    // The cursor is untouched by the refusal: it still decodes its block.
    assert!(c.doc().unwrap() <= inside);

    // Sequential `fill()` across a block boundary must keep `skiplist_at`
    // in sync with the decoded block so a subsequent `skip_block_shallow`
    // targeting that block (or the trailing partial block) reports no-move
    // instead of calling `skiplist.skip_to` on an already-advanced list and
    // skipping a whole block (or falsely exhausting).
    let mut seq = reader.term_doc_cursor("t").unwrap().unwrap();
    assert!(seq.doc().is_some());
    let first_block_len = seq.block().unwrap().0.len();
    seq.skip(first_block_len);
    // `doc()` triggers `fill()` for block 2 without `seek_block_of`.
    let block2_first = seq.doc().unwrap();
    let block2_last = seq.block().unwrap().0.last().copied().unwrap();
    assert_eq!(
        seq.skip_block_shallow(block2_first),
        Some(false),
        "target inside sequentially filled block 2 must not skip block 2"
    );
    assert_eq!(seq.doc(), Some(block2_first));
    assert_eq!(seq.block_last_only(), Some(block2_last));

    // Walk to the trailing partial block (no skip-list item) and verify
    // `skip_block_shallow` inside it does not falsely exhaust the cursor.
    while let Some((rows, _, _)) = seq.block() {
        let n = rows.len();
        if n < POSTING_MINI_BLOCK {
            break;
        }
        seq.skip(n);
        if seq.doc().is_none() {
            break;
        }
    }
    if let Some(tail_first) = seq.doc() {
        assert_eq!(
            seq.skip_block_shallow(tail_first),
            Some(false),
            "target inside trailing partial block must not falsely exhaust"
        );
        assert_eq!(seq.doc(), Some(tail_first));
    }
}

/// A hop into a long posting list must land the position stream on the
/// record that holds the target occurrence (the position skip list), not
/// replay every record before it.
///
/// That replay is why `OPTIMIZE` used to make a phrase query slower: merging
/// k chunks into one multiplied the prefix a hop walks by k, so a 300k-row
/// phrase went from 10 s (five chunks) to 40 s (one chunk) with identical
/// scores. Here one hop to the last document of a 2000-document list (46
/// position records) must decode a handful of records, not the list.
#[tokio::test]
async fn a_hop_lands_on_the_position_record_it_needs() {
    let dir = tempfile::tempdir().unwrap();
    let dir_str = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = (0..2000u64).map(|row| (row, 9)).collect();
    let postings = BTreeMap::from([(
        "t".to_string(),
        (0..2000u64)
            .map(|row| (row, 3, vec![0u32, 4, 8]))
            .collect::<Vec<_>>(),
    )]);
    let flags = crate::invertedindex::format::OPTION_FLAG_ALL;
    write_segment_index(dir_str, "hop", 0, &docs, &postings, flags)
        .await
        .unwrap();
    let reader = SegmentIndexReader::open(dir_str, "hop", 0, flags).unwrap();
    let mut cursor = reader.term_doc_cursor("t").unwrap().unwrap();
    cursor.advance(1999);
    assert_eq!(cursor.doc(), Some(1999));
    assert_eq!(cursor.positions(), [0, 4, 8]);
    // Within-block prefix (docs 1920..1999 x 3 occurrences, 128 per record)
    // plus the document's own: a few records, nowhere near the 46 the
    // rewind would walk.
    assert!(
        cursor.pos_records_decoded() <= 8,
        "{} position records decoded for one hop",
        cursor.pos_records_decoded()
    );
}

#[allow(clippy::type_complexity)]
fn sample() -> (Vec<(u64, u32)>, BTreeMap<String, Vec<PostingEntry>>) {
    // 300 documents whose row ids start at 1<<32: a later insert batch, far
    // from 0 but still a contiguous range (`base_row_id + docid_t`).
    let base = 1u64 << 32;
    let docs: Vec<(u64, u32)> = (0..300).map(|i| (base + i, (i % 7 + 2) as u32)).collect();
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert(
        "alpha".into(),
        vec![(base, 1, vec![1]), (base + 2, 2, vec![0, 3])],
    );
    postings.insert("beta".into(), vec![(base + 1, 3, vec![2, 4, 6])]);
    // 300 positions in 300 documents: three 128-position blocks in the
    // position stream, one skip-list item per block.
    postings.insert(
        "gamma".into(),
        (0..300)
            .map(|i| (base + i, 1, vec![(i % 4) as u32]))
            .collect::<Vec<_>>(),
    );
    postings.insert(
        "delta".into(),
        vec![(base + 1, 1, vec![7]), (base + 2, 1, vec![8])],
    );
    (docs, postings)
}

#[tokio::test]
async fn roundtrips_through_disk() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let (docs, postings) = sample();
    let base = 1u64 << 32;
    // `of_term_frequency` on: the fixture carries frequencies other than 1,
    // and without the column the doc list can only report 1 per document.
    write_segment_index(
        index_dir,
        "ft_0000000100000000",
        base,
        &docs,
        &postings,
        tf_flags(),
    )
    .await
    .unwrap();

    let reader =
        SegmentIndexReader::open(index_dir, "ft_0000000100000000", base, tf_flags()).unwrap();
    assert_eq!(reader.doc_count(), 300);
    assert_eq!(reader.doc_len(0), Some(2));
    assert_eq!(reader.doc_len(2), Some(4));
    assert_eq!(reader.doc_len_of_row(base + 2), Some(4));

    assert_eq!(
        reader.postings("alpha").unwrap(),
        vec![(base, 1), (base + 2, 2)]
    );
    assert_eq!(reader.postings("beta").unwrap(), vec![(base + 1, 3)]);
    assert_eq!(reader.postings("missing").unwrap(), Vec::new());

    // More than one 128-row block exercises the per-block field split.
    let gamma = reader.postings("gamma").unwrap();
    assert_eq!(gamma.len(), 300);
    assert_eq!(gamma[0], (base, 1));
    assert_eq!(gamma[127], (base + 127, 1));
    assert_eq!(gamma[128], (base + 128, 1));
    assert_eq!(gamma[299], (base + 299, 1));

    let meta = reader.lookup("gamma").unwrap().unwrap();
    assert_eq!(meta.doc_freq, 300);
    assert_eq!(meta.total_tf, 300);
}

/// A segment is exactly the reference's three files (`.dic`, `.pos`, `.len`),
/// with this port's publish marker kept **out** of the chunk directory.
///
/// The port used to add a `.row` sidecar (a `u64[]` row-id table); the row
/// of a document is `base_row_id + docid_t`, so no fourth *data* file may be
/// written. The `.ok` marker is this port's own bookkeeping - it names the
/// three files' lengths and the chunk's live statistics - and it lives in a
/// sibling tree (`ChunkManifest::path`), because `data/` has to list exactly
/// what the reference writes.
#[tokio::test]
async fn a_segment_is_exactly_the_reference_file_family() {
    let dir = tempfile::tempdir().unwrap();
    // An engine's chunk directory sits under `data/`, which is the tree that
    // must list exactly the reference's files.
    let chunk_dir = dir.path().join("data/db_1/tbl_0/idx_1/seg_0");
    std::fs::create_dir_all(&chunk_dir).unwrap();
    let index_dir = chunk_dir.to_str().unwrap();
    let docs = vec![(0u64, 7u32), (1, 9)];
    let postings: BTreeMap<String, Vec<PostingEntry>> =
        BTreeMap::from([("t".to_string(), vec![(0u64, 1u32, vec![0u32])])]);
    write_segment_index(
        index_dir,
        "ft_0000000000000000",
        0,
        &docs,
        &postings,
        TermMetaFlags::default(),
    )
    .await
    .unwrap();
    let mut names: Vec<String> = std::fs::read_dir(index_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "ft_0000000000000000.dic".to_string(),
            "ft_0000000000000000.len".to_string(),
            "ft_0000000000000000.pos".to_string(),
        ]
    );
    // The marker lives in the sibling `fulltext/manifests/` tree, with the
    // chunk's relative layout below it.
    let marker =
        crate::invertedindex::chunk_manifest::ChunkManifest::path(index_dir, "ft_0000000000000000");
    assert_eq!(
        marker,
        dir.path()
            .join("fulltext/manifests/db_1/tbl_0/idx_1/seg_0/ft_0000000000000000.ok")
    );
    assert!(
        marker.exists(),
        "the marker is not under fulltext/manifests"
    );
    // The marker describes the files that were just written, and every
    // document of a fresh chunk is live.
    let manifest =
        crate::invertedindex::chunk_manifest::ChunkManifest::read(index_dir, "ft_0000000000000000")
            .expect("the chunk is published with a marker")
            .expect("the marker is well formed");
    let size = |suffix: &str| -> u64 {
        std::fs::metadata(crate::invertedindex::format::fulltext_chunk_file(
            index_dir,
            "ft_0000000000000000",
            suffix,
        ))
        .unwrap()
        .len()
    };
    assert!(manifest.matches_files(
        size(FULLTEXT_DICT_SUFFIX),
        size(FULLTEXT_POSTING_SUFFIX),
        size(FULLTEXT_LENGTH_SUFFIX)
    ));
    assert_eq!(manifest.span_docs, 2);
    assert_eq!(manifest.live_docs, 2);
    assert_eq!(manifest.total_len, 16);
}

/// A row with no text (the reference's `InsertGap`) keeps its `docid_t`: the
/// segment covers `base_row_id..base_row_id + doc_count`, the hole has no
/// posting and length 0, and every later row keeps `row - base_row_id`.
#[tokio::test]
async fn a_gap_row_is_a_zero_length_document() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    // Rows 0 and 2 carry text, row 1 is a gap.
    let docs = vec![(0u64, 5u32), (2u64, 7u32)];
    let postings: BTreeMap<String, Vec<PostingEntry>> =
        BTreeMap::from([("t".to_string(), vec![(2u64, 1u32, vec![0u32])])]);
    write_segment_index(
        index_dir,
        "ft_0000000000000000",
        0,
        &docs,
        &postings,
        TermMetaFlags::default(),
    )
    .await
    .unwrap();
    let reader = SegmentIndexReader::open(
        index_dir,
        "ft_0000000000000000",
        0,
        TermMetaFlags::default(),
    )
    .unwrap();
    assert_eq!(reader.doc_count(), 3, "the span, not the document count");
    assert_eq!(reader.row_range(), Some((0, 2)));
    assert_eq!(reader.doc_len(0), Some(5));
    assert_eq!(reader.doc_len(1), Some(0), "the gap has no text");
    assert_eq!(reader.doc_len(2), Some(7));
    assert_eq!(reader.ordinal(2), Some(2), "row - base_row_id");
    assert_eq!(reader.row_at(2), Some(2));
    assert_eq!(reader.postings("t").unwrap(), vec![(2, 1)]);
}

/// The block bound the WAND reads is the writer's own `block_max_tf` /
/// `block_max_percentage` (`DocListEncoder::add_skip_list_item`), carried in
/// the doc skip list - not a value recomputed from the decoded postings.
#[tokio::test]
async fn block_max_comes_from_the_doc_skip_list() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = (0..300u64).map(|row| (row, 10)).collect();
    let postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::from([(
        "t".to_string(),
        (0..300u64)
            .map(|row| (row, (row % 5 + 1) as u32, Vec::new()))
            .collect::<Vec<_>>(),
    )]);
    let flags = crate::invertedindex::format::OPTION_FLAG_ALL;
    write_segment_index(index_dir, "ft_0000000000000000", 0, &docs, &postings, flags)
        .await
        .unwrap();
    let reader = SegmentIndexReader::open(index_dir, "ft_0000000000000000", 0, flags).unwrap();
    let mut cursor = reader.term_doc_cursor("t").unwrap().unwrap();
    let mut blocks = 0;
    loop {
        if cursor.doc().is_none() {
            break;
        }
        let Some((rows, tfs, _)) = cursor.block() else {
            break;
        };
        let count = rows.len();
        let max_tf = tfs.iter().copied().max().expect("a block has postings");
        let (stored_tf, stored_pct) = cursor.block_max().expect("a skip-list item per block");
        assert_eq!(stored_tf, max_tf, "block {blocks}: the writer's max tf");
        // Every document is 10 tokens long here, so the ratio bound is
        // `ceil(max_tf / 10 * u16::MAX)` - the value the writer stored.
        let expected = (max_tf as f32 / 10.0 * f32::from(u16::MAX)).ceil() as u16;
        assert_eq!(stored_pct, expected, "block {blocks}: stored percentage");
        blocks += 1;
        cursor.skip(count);
    }
    assert_eq!(blocks, 3, "300 postings are three 128-document blocks");
}

#[tokio::test]
async fn lengths_file_is_bare_u32() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let docs = vec![(0u64, 7u32), (1, 9)];
    let postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    write_segment_index(
        index_dir,
        "ft_0000000000000000",
        0,
        &docs,
        &postings,
        TermMetaFlags::default(),
    )
    .await
    .unwrap();
    let bytes = std::fs::read(format!("{index_dir}/ft_0000000000000000.len")).unwrap();
    assert_eq!(bytes, vec![7, 0, 0, 0, 9, 0, 0, 0]);
    let path = std::path::Path::new(index_dir).join("ft_0000000000000000.dic");
    assert!(path.exists());
}

/// `of_term_frequency`: `total_tf` is stored in the `.dic` record instead of
/// falling back to `doc_freq` (`term_meta_impl.cpp:55-76`).
fn tf_flags() -> TermMetaFlags {
    TermMetaFlags {
        has_term_frequency: true,
        has_term_payload: false,
        has_doc_payload: false,
        has_block_max: false,
    }
}

/// (a) Seal and reopen: the occurrence offsets a `PostingWriter` recorded
/// come back unchanged, including a document whose positions straddle the
/// 128-position block boundary and a document that repeats the term.
#[tokio::test]
async fn positions_survive_seal_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let base = 1u64 << 32;
    let docs: Vec<(u64, u32)> = (0..3).map(|i| (base + i, 400)).collect();

    // doc 0: 200 occurrences at every other offset (spans two blocks),
    // doc 1: 3 occurrences, doc 2: none.
    let doc0: Vec<u32> = (0..200).map(|i| i * 2).collect();
    let doc1: Vec<u32> = vec![5, 5, 399];
    let mut writer = DecodedPostingList::new();
    for p in &doc0 {
        writer.add_position(*p);
    }
    writer.end_document(base);
    for p in &doc1 {
        writer.add_position(*p);
    }
    writer.end_document(base + 1);

    assert_eq!(writer.doc_freq(), 2);
    assert_eq!(writer.total_tf(), 203);
    assert_eq!(writer.document_positions(0).unwrap(), doc0.as_slice());
    assert_eq!(writer.document_positions(1).unwrap(), doc1.as_slice());
    assert_eq!(writer.document_positions(2), None);

    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert(
        "repeat".into(),
        writer
            .postings()
            .iter()
            .enumerate()
            .map(|(i, (row, tf))| (*row, *tf, writer.document_positions(i).unwrap().to_vec()))
            .collect(),
    );
    write_segment_index(
        index_dir,
        "ft_0000000100000000",
        base,
        &docs,
        &postings,
        tf_flags(),
    )
    .await
    .unwrap();

    let reader =
        SegmentIndexReader::open(index_dir, "ft_0000000100000000", base, tf_flags()).unwrap();
    let meta = reader.lookup("repeat").unwrap().unwrap();
    assert_eq!(meta.total_tf, 203);
    // The position half is a real section of the slice.
    assert!(meta.pos_start > meta.doc_start && meta.pos_end > meta.pos_start);
    assert_eq!(
        reader.positions("repeat").unwrap(),
        Some(vec![(base, doc0.clone()), (base + 1, doc1.clone())])
    );
    // The (row, tf) API is unaffected.
    assert_eq!(
        reader.postings("repeat").unwrap(),
        vec![(base, 200), (base + 1, 3)]
    );
    // The lazy cursor serves the same positions document by document;
    // seeking past a document consumes its share of the position stream.
    let mut cursor = reader.term_doc_cursor("repeat").unwrap().unwrap();
    assert_eq!(cursor.doc(), Some(base));
    assert_eq!(cursor.positions(), doc0.as_slice());
    assert_eq!(cursor.positions(), doc0.as_slice(), "idempotent");
    cursor.advance(base + 1);
    assert_eq!(cursor.doc(), Some(base + 1));
    assert_eq!(cursor.positions(), doc1.as_slice());
    cursor.advance(base + 2);
    assert_eq!(cursor.doc(), None);
}

/// (b) A phrase must match on consecutive occurrences only.
#[tokio::test]
async fn phrase_matches_only_consecutive_positions() {
    fn phrase_rows(reader: &SegmentIndexReader, terms: &[&str]) -> Vec<u64> {
        let lists: Vec<TermPositions> = terms
            .iter()
            .map(|t| reader.positions(t).unwrap().unwrap_or_default())
            .collect();
        lists[0]
            .iter()
            .filter(|(row, positions)| {
                lists[1..].iter().all(|list| {
                    list.iter().any(|(r, ps)| {
                        r == row
                            && ps.len() == positions.len()
                            && ps.iter().zip(positions).all(|(a, b)| *a == b + 1)
                    })
                })
            })
            .map(|(row, _)| *row)
            .collect()
    }

    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = (0..3).map(|i| (i, 10)).collect();
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    // Row 0: "quick brown" adjacent. Row 1: adjacent but reversed. Row 2:
    // both terms present, two apart.
    postings.insert(
        "quick".into(),
        vec![(0, 1, vec![1]), (1, 1, vec![2]), (2, 1, vec![4])],
    );
    postings.insert(
        "brown".into(),
        vec![(0, 1, vec![2]), (1, 1, vec![1]), (2, 1, vec![6])],
    );
    write_segment_index(
        index_dir,
        "ft_phrase",
        0,
        &docs,
        &postings,
        TermMetaFlags::default(),
    )
    .await
    .unwrap();
    let reader =
        SegmentIndexReader::open(index_dir, "ft_phrase", 0, TermMetaFlags::default()).unwrap();

    assert_eq!(
        reader.positions("quick").unwrap().unwrap(),
        vec![(0, vec![1]), (1, vec![2]), (2, vec![4])]
    );
    assert_eq!(
        reader.positions("brown").unwrap().unwrap(),
        vec![(0, vec![2]), (1, vec![1]), (2, vec![6])]
    );
    assert_eq!(phrase_rows(&reader, &["quick", "brown"]), vec![0]);
    assert_eq!(phrase_rows(&reader, &["brown", "quick"]), vec![1]);
    // "quick" alone matches all of its rows.
    assert_eq!(phrase_rows(&reader, &["quick"]), vec![0, 1, 2]);
    // A term without a position list cannot be part of a phrase.
    assert_eq!(reader.positions("absent").unwrap(), None);
}

/// (c) The `.pos` bytes match the reference writer's layout byte for byte.
///
/// The fixture is one term in two documents, at offsets `[1, 3]` and `[2]`.
/// Derivation, following `DocListEncoder::Dump`
/// (`doc_list_encoder_impl.cpp:95-112`) and `PositionListEncoder::Dump`
/// (`position_list_encoder_impl.cpp:66-92`):
///
/// * doc half: `VInt(27)` skip list, `VInt(18)` body. `Dump` flushes the
///   encoder (`doc_list_encoder_impl.cpp:96`), so the tail block still gets
///   one skip item `(last_doc_id = 1, total_tf = 3, block bytes = 18)`; the
///   doc skip list's three `u32` rows hold the deltas `1`, `3` and the
///   offset `18`, each as its own `IntEncoder<u32>` frame. The body is the
///   document-id deltas `[0, 1]` and the term frequencies `[2, 1]`, again
///   through `IntEncoder<u32>` (`int_encoder.cppm:92-99`): the `u8` word
///   count `2`, then `encode_u32_block`'s `00 00 00 00` (WordAligned header)
///   and the variable-byte values with the high bit on the last byte, padded
///   to a 32-bit boundary. Positions 47.. are the position half: the doc
///   half is `2 + 27 + 18` bytes.
/// * position half: `VInt(18)` skip list, `VInt(9)` list. One 128-position
///   block holds the deltas `[1, 2, 2]` — `1` and `2` in document 0 (the
///   second is relative to `1`), `2` in document 1 (`EndDocument` resets the
///   base). The block is the `IntEncoder<u32>` frame: the `u8` word count
///   `2`, then `00 00 00 00 81 82 82 00`.
/// * position skip list: one item `(total_pos = 3, block bytes = 9)`, i.e.
///   keys `[3]` and offsets `[9]`, each as its own `IntEncoder<u32>` frame.
#[tokio::test]
async fn pos_file_matches_the_reference_layout() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = vec![(0, 4), (1, 3)];
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert("a".into(), vec![(0, 2, vec![1, 3]), (1, 1, vec![2])]);
    write_segment_index(index_dir, "ft_bytes", 0, &docs, &postings, tf_flags())
        .await
        .unwrap();

    #[rustfmt::skip]
        let want: Vec<u8> = vec![
            // --- doc half: VInt doc_skip_len = 27, VInt doc_len = 18
            0x1b, 0x12,
            // doc skip list, item 0: last_doc_id 1, total_tf 3, block bytes 18
            0x02, 0x00, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x00, 0x83, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x00, 0x92, 0x00, 0x00, 0x00,
            // doc-id deltas [0, 1]: IntEncoder<u32> word count 2
            0x02, 0x00, 0x00, 0x00, 0x00, 0x80, 0x81, 0x00, 0x00,
            // term frequencies [2, 1]: IntEncoder<u32> word count 2
            0x02, 0x00, 0x00, 0x00, 0x00, 0x82, 0x81, 0x00, 0x00,
            // --- position half: VInt pos_skip_len = 18, VInt pos_len = 9
            0x12, 0x09,
            // position skip list, item 0: total_pos_count delta 3, offset 9
            0x02, 0x00, 0x00, 0x00, 0x00, 0x83, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x00, 0x89, 0x00, 0x00, 0x00,
            // position list: one block, deltas [1, 2, 2]
            0x02, 0x00, 0x00, 0x00, 0x00, 0x81, 0x82, 0x82, 0x00,
        ];
    let got = std::fs::read(format!("{index_dir}/ft_bytes.pos")).unwrap();
    assert_eq!(got, want);

    let reader = SegmentIndexReader::open(index_dir, "ft_bytes", 0, tf_flags()).unwrap();
    let meta = reader.lookup("a").unwrap().unwrap();
    assert_eq!(meta.doc_start, 0);
    assert_eq!(meta.pos_start, 47);
    assert_eq!(meta.pos_end, want.len() as u64);
    assert_eq!(meta.doc_freq, 2);
    assert_eq!(meta.total_tf, 3);
    assert_eq!(
        reader.positions("a").unwrap(),
        Some(vec![(0, vec![1, 3]), (1, vec![2])])
    );
}

/// A segment written without position lists keeps the reference's
/// `of_position_list`-less slice: framing present, both streams empty, and
/// `positions` reports the absence.
///
/// The segment has no frequency column either (`TermMetaFlags::default`),
/// so the reference's contract applies: one occurrence per document, i.e.
/// every recorded frequency is 1 (`DocListEncoder::AddDocument` only writes
/// the column when `of_term_frequency` is set).
#[tokio::test]
async fn segment_without_positions_has_empty_streams() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let docs: Vec<(u64, u32)> = vec![(0, 3), (1, 3)];
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert("a".into(), vec![(0, 1, Vec::new()), (1, 1, Vec::new())]);
    write_segment_index(
        index_dir,
        "ft_nopos",
        0,
        &docs,
        &postings,
        TermMetaFlags::default(),
    )
    .await
    .unwrap();
    let reader =
        SegmentIndexReader::open(index_dir, "ft_nopos", 0, TermMetaFlags::default()).unwrap();
    let meta = reader.lookup("a").unwrap().unwrap();
    assert_eq!(meta.pos_end - meta.pos_start, 2); // the two zero-length VInts
    assert_eq!(reader.positions("a").unwrap(), None);
    assert_eq!(reader.postings("a").unwrap(), vec![(0, 1), (1, 1)]);
}

/// A chunk is one `base_row_id` plus one `.len` for `base_row_id..=last_row`.
/// A set that mixes two `ROW_ID` segments would therefore pad ~4 G entries of
/// a hole that holds no row: the caller has to split at the boundary, and the
/// writer refuses instead of allocating it.
#[tokio::test]
async fn a_writer_refuses_rows_from_two_row_id_segments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let docs = vec![(0u64, 1u32), ((1u64 << 32) + 5, 1u32)];
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert(
        "alpha".into(),
        vec![(0, 1, vec![0]), ((1 << 32) + 5, 1, vec![0])],
    );
    let error = write_segment_index(
        path,
        "ft_mixed",
        0,
        &docs,
        &postings,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .await
    .unwrap_err();
    let message = format!("{error}");
    assert!(
        message.contains("ROW_ID"),
        "the error must name the segment boundary: {message}"
    );
    // Nothing was written: a refused chunk must not leave files behind.
    assert!(!std::path::Path::new(&format!("{path}/ft_mixed.dic")).exists());
}

// -----------------------------------------------------------------------
// The doc skip list on the seek path (`SkipListReader::SkipTo`)
// -----------------------------------------------------------------------

/// A term that occurs once in each of `n` documents, at offset `i % 5`.
///
/// Written with the flags a production full-text index uses
/// (`OPTION_FLAG_ALL`, i.e. block max included), so the doc list carries one
/// skip-list item per `POSTING_MINI_BLOCK` documents.
#[allow(clippy::type_complexity)]
fn every_document(base: u64, n: u64) -> (Vec<(u64, u32)>, BTreeMap<String, Vec<PostingEntry>>) {
    let docs: Vec<(u64, u32)> = (0..n).map(|i| (base + i, 8)).collect();
    let list: Vec<PostingEntry> = (0..n)
        .map(|i| (base + i, 1, vec![(i % 5) as u32]))
        .collect();
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert("alpha".into(), list);
    (docs, postings)
}

async fn open_every_document(index_dir: &str, base: u64, n: u64) -> SegmentIndexReader {
    let (docs, postings) = every_document(base, n);
    write_segment_index(
        index_dir,
        "ft_skip",
        base,
        &docs,
        &postings,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .await
    .unwrap();
    SegmentIndexReader::open(
        index_dir,
        "ft_skip",
        base,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .unwrap()
}

/// A term that occurs once in every `stride`-th row of `n` stored rows, so
/// the segment covers `base..base + (n - 1) * stride` while its postings
/// only name some of those row ids.
#[allow(clippy::type_complexity)]
fn every_strided_document(
    base: u64,
    n: u64,
    stride: u64,
) -> (Vec<(u64, u32)>, BTreeMap<String, Vec<PostingEntry>>) {
    let docs: Vec<(u64, u32)> = (0..n).map(|i| (base + i * stride, 8)).collect();
    let list: Vec<PostingEntry> = (0..n)
        .map(|i| (base + i * stride, 1, vec![(i % 5) as u32]))
        .collect();
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    postings.insert("alpha".into(), list);
    (docs, postings)
}

async fn open_strided_document(
    index_dir: &str,
    base: u64,
    n: u64,
    stride: u64,
) -> SegmentIndexReader {
    let (docs, postings) = every_strided_document(base, n, stride);
    write_segment_index(
        index_dir,
        "ft_gap",
        base,
        &docs,
        &postings,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .await
    .unwrap();
    SegmentIndexReader::open(
        index_dir,
        "ft_gap",
        base,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .unwrap()
}

/// `advance` past the loaded block hops through the skip list instead of
/// decoding every block in between: five blocks, two decodes.
#[tokio::test]
async fn advance_hops_blocks_with_the_skip_list() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open_every_document(dir.path().to_str().unwrap(), 0, 600).await;
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    assert_eq!(cursor.doc(), Some(0));
    assert_eq!(cursor.blocks_decoded, 1, "the first block");
    cursor.advance(599);
    assert_eq!(cursor.doc(), Some(599));
    assert_eq!(
        cursor.blocks_decoded, 2,
        "the seek decoded the blocks it jumped over"
    );
}

/// A segment whose postings name only every other row id (a document that
/// carries no text is a hole, not a posting) still has to land a seek on the
/// **first stored row at or after** the target, across block boundaries.
///
/// The ordinal the skip list is keyed by is not `row - base_row_id` in
/// general; deriving it from the stored rows is what keeps the cursor from
/// hopping past a posting that the target precedes.
#[tokio::test]
async fn advance_lands_on_the_next_stored_row_in_a_gapped_segment() {
    let dir = tempfile::tempdir().unwrap();
    let base = 1000u64;
    // 600 stored rows, every second row id: 1000, 1002, ... 2198.
    let reader = open_strided_document(dir.path().to_str().unwrap(), base, 600, 2).await;
    assert_eq!(reader.doc_count(), 1199, "the span, holes included");
    assert_eq!(reader.ordinal_at_or_after(base), Some(0));
    // Inside a hole the ordinal is the hole's own offset - the cursor then
    // steps to the stored row that follows.
    assert_eq!(reader.ordinal_at_or_after(base + 999), Some(999));
    assert_eq!(reader.ordinal_at_or_after(base + 1199), None);
    assert_eq!(reader.ordinal_at_or_after(0), Some(0), "before the segment");

    // Seek across several blocks, landing inside a hole.
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    assert_eq!(cursor.doc(), Some(base));
    cursor.advance(base + 999);
    assert_eq!(
        cursor.doc(),
        Some(base + 1000),
        "a target inside a hole lands on the next stored row"
    );
    // The posting the seek landed on is the one a linear walk reaches too:
    // nothing between the old position and the target was skipped.
    let mut stepwise = reader.term_doc_cursor("alpha").unwrap().unwrap();
    while let Some(doc) = stepwise.doc() {
        if doc >= base + 999 {
            break;
        }
        stepwise.skip(1);
    }
    assert_eq!(stepwise.doc(), Some(base + 1000));

    // An exact stored row is not skipped either.
    cursor.advance(base + 1000);
    assert_eq!(cursor.doc(), Some(base + 1000));
    cursor.advance(base + 1100);
    assert_eq!(cursor.doc(), Some(base + 1100));
    // Past the segment's last row the cursor is exhausted, not clamped onto
    // the last posting.
    cursor.advance(base + 5000);
    assert_eq!(cursor.doc(), None);
}

/// The skip list is keyed by the segment's own doc id, so a segment whose
/// rows start above 0 has to rebase the target before seeking.
#[tokio::test]
async fn advance_rebases_the_target_on_a_sparse_segment() {
    let dir = tempfile::tempdir().unwrap();
    let base = 1u64 << 32;
    let reader = open_every_document(dir.path().to_str().unwrap(), base, 400).await;
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    cursor.advance(base + 300);
    assert_eq!(cursor.doc(), Some(base + 300));
    assert_eq!(cursor.blocks_decoded, 2);
}

/// Every target lands on the same document a linear walk would, and costs at
/// most the initial block plus the one the skip list hopped to.
#[tokio::test]
async fn advance_lands_where_a_linear_walk_does() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open_every_document(dir.path().to_str().unwrap(), 0, 700).await;
    for target in 0..700u64 {
        let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
        cursor.advance(target);
        assert_eq!(cursor.doc(), Some(target), "target {target}");
        assert!(
            cursor.blocks_decoded <= 2,
            "target {target} decoded {} blocks",
            cursor.blocks_decoded
        );
    }
    // Past the last document the cursor is exhausted.
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    cursor.advance(700);
    assert_eq!(cursor.doc(), None);
    // A target before the segment seeks to its first block.
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    cursor.advance(0);
    assert_eq!(cursor.doc(), Some(0));
}

/// A seek has to land on the first posting at or after the target even when
/// the segment's rows are not all present. The chunk's `docid_t` is the dense
/// span (`row - base_row_id`, the holes padded with length 0), so the target's
/// ordinal is exactly that subtraction - and hopping over the blocks in
/// between must not drop a posting that sits between the cursor and the
/// target. The skip list is keyed by those ordinals, so this is also what
/// makes a gapped chunk seekable at all.
#[tokio::test]
async fn advance_over_a_gapped_segment_keeps_every_posting_between() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    // Every third row carries text: 300 documents over the 898-row span
    // `0..=897`, i.e. seven blocks with holes in them.
    let rows: Vec<u64> = (0..300u64).map(|i| i * 3).collect();
    let docs: Vec<(u64, u32)> = rows.iter().map(|row| (*row, 8)).collect();
    let list: Vec<PostingEntry> = rows.iter().map(|row| (*row, 1u32, vec![0u32])).collect();
    let postings = BTreeMap::from([("alpha".to_string(), list)]);
    write_segment_index(
        index_dir,
        "ft_gap",
        0,
        &docs,
        &postings,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .await
    .unwrap();
    let reader = SegmentIndexReader::open(
        index_dir,
        "ft_gap",
        0,
        crate::invertedindex::format::OPTION_FLAG_ALL,
    )
    .unwrap();
    assert_eq!(reader.doc_count(), 898, "the span, not the 300 documents");

    // A linear pass over the whole list: what every seek has to reproduce.
    let mut expected: Vec<u64> = Vec::new();
    let mut walk = reader.term_doc_cursor("alpha").unwrap().unwrap();
    while let Some(doc) = walk.doc() {
        expected.push(doc);
        walk.advance(doc + 1);
    }
    assert_eq!(expected, rows);

    // Every row of the span, gap or not: the cursor lands on the first
    // posting at or after it, and a target past the last one exhausts.
    for target in 0..900u64 {
        let want = rows.iter().copied().find(|row| *row >= target);
        let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
        cursor.advance(target);
        assert_eq!(cursor.doc(), want, "target {target}");
    }

    // A cursor that already walked into a block and then seeks further must
    // land on the target, not past it.
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    assert_eq!(cursor.doc(), Some(0));
    cursor.advance(301);
    assert_eq!(cursor.doc(), Some(303));
    cursor.advance(447);
    assert_eq!(cursor.doc(), Some(447));
    cursor.advance(897);
    assert_eq!(cursor.doc(), Some(897));
}

/// The position stream is sequential, so a hop has to drop the occurrences of
/// the blocks it skipped: `positions()` after a seek must still be the
/// document's own offsets.
#[tokio::test]
async fn positions_survive_a_block_hop() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open_every_document(dir.path().to_str().unwrap(), 0, 500).await;
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    cursor.advance(301);
    assert_eq!(cursor.doc(), Some(301));
    assert_eq!(cursor.positions(), &[301 % 5]);
    cursor.advance(399);
    assert_eq!(cursor.doc(), Some(399));
    assert_eq!(cursor.positions(), &[399 % 5]);
    // Back inside the same block: linear steps keep the stream aligned.
    cursor.advance(400);
    assert_eq!(cursor.positions(), &[0]);
}

/// A list shorter than one block still gets a single skip-list item (the
/// encoder flushes its partial block at `Dump`), and a seek inside that one
/// block never hops.
#[tokio::test]
async fn a_short_list_still_advances() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open_every_document(dir.path().to_str().unwrap(), 0, 50).await;
    let mut cursor = reader.term_doc_cursor("alpha").unwrap().unwrap();
    assert!(cursor.skiplist.is_some(), "the partial block is flushed");
    cursor.advance(49);
    assert_eq!(cursor.doc(), Some(49));
    assert_eq!(cursor.blocks_decoded, 1);
    assert_eq!(cursor.positions(), &[49 % 5]);
}

/// Terms are encoded in batches as tokio tasks (plan 6.13.3), and the
/// batch size only decides who encodes what: the three files must be the
/// same bytes for one term per batch, the production batch, and one batch
/// for the whole segment.
///
/// This is the guarantee the byte gates rely on - a parallel encoder that
/// reordered or mis-offset the `.pos` slices would show up here first.
#[tokio::test]
async fn batching_does_not_change_the_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let (docs, postings) = many_term_sample();
    let flags = tf_flags();

    // A helper rather than a closure: `write_segment_index_streaming_with`
    // now awaits its encode fan-out, and a closure returning `async move`
    // needs the borrows spelled out.
    async fn write_one(
        index_dir: &str,
        base_name: &str,
        docs: &[(u64, u32)],
        postings: &BTreeMap<String, Vec<PostingEntry>>,
        flags: TermMetaFlags,
        batch_terms: usize,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        write_segment_index_streaming_with(
            index_dir,
            base_name,
            0,
            docs,
            flags,
            batch_terms,
            &mut |emit| {
                for (term, list) in postings {
                    let payload = |_row: u64| 0u16;
                    emit(term, list, &payload);
                }
            },
        )
        .await
        .unwrap();
        let read =
            |suffix: &str| std::fs::read(format!("{index_dir}/{base_name}{suffix}")).unwrap();
        (
            read(FULLTEXT_DICT_SUFFIX),
            read(FULLTEXT_POSTING_SUFFIX),
            read(FULLTEXT_LENGTH_SUFFIX),
        )
    }

    let one_at_a_time = write_one(index_dir, "ft_one", &docs, &postings, flags, 1).await;
    let production = write_one(
        index_dir,
        "ft_batch",
        &docs,
        &postings,
        flags,
        SEAL_BATCH_TERMS,
    )
    .await;
    let all_at_once = write_one(index_dir, "ft_all", &docs, &postings, flags, postings.len()).await;
    assert_eq!(one_at_a_time.0, production.0, "the dictionary moved");
    assert_eq!(one_at_a_time.1, production.1, "the postings moved");
    assert_eq!(one_at_a_time.2, production.2, "the lengths moved");
    assert_eq!(all_at_once.0, production.0);
    assert_eq!(all_at_once.1, production.1);
    assert_eq!(all_at_once.2, production.2);

    // And the segment still reads back what went in.
    let reader = SegmentIndexReader::open(index_dir, "ft_batch", 0, flags).unwrap();
    assert_eq!(reader.doc_count(), docs.len());
    for (term, list) in &postings {
        let got = reader.postings(term).unwrap();
        let want: Vec<(u64, u32)> = list.iter().map(|(row, tf, _)| (*row, *tf)).collect();
        assert_eq!(got, want, "term '{term}'");
    }
}

/// Enough terms to cross several encode batches, several postings each.
/// The startup recovery encodes one contiguous shard per worker; the
/// online path keeps one task per term. Both must write the same three
/// files: the shards are contiguous slices of the same sorted term list,
/// so appending them in shard order keeps the dictionary order, and a
/// shard shorter than the others must not move an offset.
#[tokio::test]
async fn sharded_encode_matches_the_per_term_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().to_str().unwrap();
    let (docs, postings) = many_term_sample();
    let flags = tf_flags();

    async fn write_one(
        index_dir: &str,
        base_name: &str,
        docs: &[(u64, u32)],
        postings: &BTreeMap<String, Vec<PostingEntry>>,
        flags: TermMetaFlags,
        batch_terms: usize,
        encode_workers: Option<usize>,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        write_segment_index_streaming_with_live(
            index_dir,
            base_name,
            0,
            docs,
            flags,
            batch_terms,
            None,
            encode_workers,
            &mut |emit| {
                for (term, list) in postings {
                    let payload = |_row: u64| 0u16;
                    emit(term, list, &payload);
                }
            },
        )
        .await
        .unwrap();
        let read = |suffix: &str| tokio::fs::read(format!("{index_dir}/{base_name}{suffix}"));
        (
            read(FULLTEXT_DICT_SUFFIX).await.unwrap(),
            read(FULLTEXT_POSTING_SUFFIX).await.unwrap(),
            read(FULLTEXT_LENGTH_SUFFIX).await.unwrap(),
        )
    }

    // 600 terms: 256/4 crosses several batches and splits evenly, 7/4
    // leaves a short shard, 5/3 is uneven and not a power of two, and
    // 600/7 has one batch whose shard count does not divide the terms.
    for (batch_terms, workers) in [(256usize, 4usize), (7, 4), (5, 3), (600, 7)] {
        let tag = format!("ft_{batch_terms}_{workers}");
        let online = write_one(
            index_dir,
            &format!("{tag}_online"),
            &docs,
            &postings,
            flags,
            batch_terms,
            None,
        )
        .await;
        let recovery = write_one(
            index_dir,
            &format!("{tag}_sharded"),
            &docs,
            &postings,
            flags,
            batch_terms,
            Some(workers),
        )
        .await;
        assert_eq!(
            online, recovery,
            "batch_terms={batch_terms} workers={workers}: the sharded encoder changed the bytes"
        );
    }
}

#[allow(clippy::type_complexity)]
fn many_term_sample() -> (Vec<(u64, u32)>, BTreeMap<String, Vec<PostingEntry>>) {
    let rows = 200u64;
    let docs: Vec<(u64, u32)> = (0..rows).map(|row| (row, 4)).collect();
    let mut postings: BTreeMap<String, Vec<PostingEntry>> = BTreeMap::new();
    // 600 terms, each on every third row, so the batch boundary falls inside
    // a term's list rather than only between single-posting terms.
    for t in 0..600u32 {
        let list: Vec<PostingEntry> = (t as u64..rows)
            .step_by(3)
            .map(|row| (row, 1u32, vec![(row % 4) as u32]))
            .collect();
        postings.insert(format!("term{t:04}"), list);
    }
    (docs, postings)
}
