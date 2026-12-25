use super::*;

/// A chunk whose offsets make a *smaller* row count look valid: the reader
/// used to pick `n = 3` here (offset[2] is 3 and the bytes after it happened
/// to look like a tail), so the last row's key never came back and
/// `where c2 = 10` over three matching rows answered two.
#[test]
fn typed_chunk_keeps_every_row_when_an_offset_mimics_the_row_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0_0_4.idx");
    let entries = vec![
        (Key::I32(10), 0u32),
        (Key::I32(10), 1),
        (Key::I32(10), 3),
        (Key::I32(20), 2),
    ];
    write_secondary_segment_typed(&path, KeyKind::I32, &entries).unwrap();
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I32).unwrap();
    assert_eq!(
        reader.row_count(),
        4,
        "the tail header repeats the real count"
    );
    assert_eq!(reader.lookup(Key::I32(10)), vec![0, 1, 3]);
    assert_eq!(reader.lookup(Key::I32(20)), vec![2]);
}

fn u64_lookup(reader: &SecondarySegmentReader, key: u64) -> Vec<u32> {
    reader.lookup(Key::U64(key))
}

fn u64_range(reader: &SecondarySegmentReader, lo: u64, hi: u64) -> Vec<u32> {
    reader.range(Key::U64(lo), Key::U64(hi))
}

#[test]
fn varchar_hash_matches_libstdcxx() {
    // Reference values from g++ `std::hash<std::string_view>`.
    assert_eq!(hash_varchar(""), 6142509188972423790);
    assert_eq!(hash_varchar("a"), 4993892634952068459);
    assert_eq!(hash_varchar("abc"), 3663726644998027833);
    assert_eq!(hash_varchar("hello world"), 5577293430985752569);
    assert_eq!(hash_varchar("default text"), 7918694999526961961);
}

/// PGM tail emitted by `PGMWithExtraFunction<u64>::Save` for the keys
/// `3, 10, 17, ...` (500 keys, one level of segments).
const CPP_LINEAR_TAIL: &[u8] = &[
    244, 1, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 61, 12, 37, 62, 0, 0,
    0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 244, 1, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
];

/// PGM tail emitted by `PGMWithExtraFunction<u64>::Save` for the keys
/// `2, 3, 6, 11, ...` (`i * i + 2`, 1000 keys). Three levels:
/// `levels_offsets = [0, 3, 5]`.
const CPP_QUADRATIC_TAIL: &[u8] = &[
    232, 3, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 59, 64, 0,
    0, 0, 3, 4, 4, 0, 0, 0, 0, 0, 161, 134, 88, 58, 200, 1, 0, 0, 255, 255, 255, 255, 255, 255,
    255, 255, 0, 0, 0, 0, 232, 3, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 120, 96, 159, 55, 0, 0, 0, 0, 255,
    255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    3, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0,
];

fn linear_keys(n: u64) -> Vec<u64> {
    (0..n).map(|i| i * 7 + 3).collect()
}

fn quadratic_keys(n: u64) -> Vec<u64> {
    (0..n).map(|i| i * i + 2).collect()
}

/// The writer must emit the reference's `pgm_index_->Save` bytes verbatim.
#[test]
fn pgm_bytes_match_cpp_reference() {
    let keys = linear_keys(500);
    assert_eq!(Pgm::build(&keys).encode(), CPP_LINEAR_TAIL);

    let keys = quadratic_keys(1000);
    let pgm = Pgm::build(&keys);
    assert_eq!(pgm.levels_offsets, vec![0, 3, 5]);
    assert_eq!(pgm.encode(), CPP_QUADRATIC_TAIL);
}

/// The packed `Segment` array of a floating-point index, i.e. what the
/// reference's `PGMIndex::segments` holds (`#pragma pack(1)`).
fn float_segment_bytes<K: FloatKey>(pgm: &PgmFloat<K>) -> Vec<u8> {
    let mut out = Vec::new();
    for s in &pgm.segments {
        s.key.push_le(&mut out);
        K::push_slope(s.slope, &mut out);
        out.extend_from_slice(&s.intercept.to_le_bytes());
    }
    out
}

/// `0, 10, …, 990` for `FLOAT`, pinned by the reference's
/// `TestPGMModel.LinearFloatKeys` (`src/unit_test/storage/secondary_index/
/// test_pgm_ut.cpp`): the fit is not the ideal line, so the intercept is
/// 31 rather than 0 and the guard key is `nextafter(990, +inf)`.
///
/// `Segment` is `{f32, f32, u32}` = 12 bytes.
const CPP_FLOAT_LINEAR_SEGMENTS: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, 0xe9, 0xa2, 0x8b, 0x3d, 0x1f, 0x00, 0x00, 0x00, //
    0x01, 0x80, 0x77, 0x44, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x80, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00,
];

/// The `DOUBLE` twin, pinned by `TestPGMModel.LinearDoubleKeys`. Its fit
/// lands on intercept 32 — the same keys, a different `Floating`.
///
/// `Segment` is `{f64, f64, u32}` = 20 bytes.
const CPP_DOUBLE_LINEAR_SEGMENTS: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x75, 0xd1, 0x45, 0x17, 0x5d, 0x74, 0xb1, 0x3f,
    0x20, 0x00, 0x00, 0x00, //
    0x01, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x8e, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x64, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x64, 0x00, 0x00, 0x00,
];

#[test]
fn float_pgm_bytes_match_cpp_reference() {
    let keys: Vec<f32> = (0..100).map(|i| i as f32 * 10.0).collect();
    let pgm = PgmFloat::build(&keys);
    // One fitted segment, the guard segment and the `+inf` sentinel; the
    // recursive level has a single segment, so there is only one level.
    assert_eq!(pgm.segments.len(), 3);
    assert_eq!(pgm.levels_offsets, vec![0, 3]);
    assert_eq!(float_segment_bytes(&pgm), CPP_FLOAT_LINEAR_SEGMENTS);
    assert_eq!(pgm.first_key.to_bits(), 0f32.to_bits());
    // `n`, `first_key`, the segment count, the segments, the level table.
    assert_eq!(pgm.encode().len(), 4 + 4 + 4 + 3 * 12 + 4 + 2 * 8);
}

#[test]
fn double_pgm_bytes_match_cpp_reference() {
    let keys: Vec<f64> = (0..100).map(|i| i as f64 * 10.0).collect();
    let pgm = PgmFloat::build(&keys);
    assert_eq!(pgm.segments.len(), 3);
    assert_eq!(pgm.levels_offsets, vec![0, 3]);
    assert_eq!(float_segment_bytes(&pgm), CPP_DOUBLE_LINEAR_SEGMENTS);
    assert_eq!(pgm.encode().len(), 4 + 8 + 4 + 3 * 20 + 4 + 2 * 8);
}

/// The same `FLOAT` keys truncated to 65 rows, a length at which the fit is
/// sensitive to the reference's FMA contraction: the shipped `-O3` build
/// (`-ffp-contract=on`) reports intercept 31, a `-ffp-contract=off` build
/// 32. `TestPGMModel` does not cover this shape, so these bytes were taken
/// from the reference build itself.
///
/// `Segment` is `{f32, f32, u32}` = 12 bytes.
const CPP_FLOAT_LINEAR_CONTRACTED_SEGMENTS: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x50, 0x3d, 0x1f, 0x00, 0x00, 0x00, //
    0x01, 0x00, 0x20, 0x44, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x80, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00,
];

#[test]
fn float_intercept_matches_contracted_reference_fit() {
    let keys: Vec<f32> = (0..65).map(|i| i as f32 * 10.0).collect();
    let pgm = PgmFloat::build(&keys);
    assert_eq!(pgm.segments.len(), 3);
    assert_eq!(
        float_segment_bytes(&pgm),
        CPP_FLOAT_LINEAR_CONTRACTED_SEGMENTS
    );
    assert_eq!(pgm.segments[0].intercept, 31);
}

/// Only the intercept is contracted, measured on a second dataset.
///
/// 100 keys of `i * 0.5` (a `FLOAT` secondary key over a two-segment
/// table) put the same first intercept one ulp away from the 65-key case:
/// fusing the cross products of `a`/`b` gives 32 here while the reference
/// writes 31, and the reference's own bytes are stable across runs. With
/// only the intercept fused both datasets match.
#[test]
fn float_intercept_is_not_contracted_in_the_cross_products() {
    let keys: Vec<f32> = (0..100).map(|i| i as f32 * 0.5).collect();
    let pgm = PgmFloat::build(&keys);
    assert_eq!(pgm.segments[0].intercept, 31);
    assert_eq!(
        float_segment_bytes(&pgm),
        [
            0u8, 0, 0, 0, 163, 139, 174, 63, 31, 0, 0, 0, 1, 0, 70, 66, 0, 0, 0, 0, 100, 0, 0, 0,
            0, 0, 128, 127, 0, 0, 0, 0, 100, 0, 0, 0
        ]
    );
}

/// Keys at a magnitude where `last + 1` would round back to `last`: the
/// guard segment's key must be the next *representable* key, otherwise it
/// is unreachable and the model carries a dead entry
/// (`TestPGMModel.GuardKeyFollowsLastKey`).
#[test]
fn float_guard_key_follows_last_key() {
    let f32_keys: Vec<f32> = (0..100).map(|i| 1e30f32 + i as f32 * 1e24f32).collect();
    let pgm = PgmFloat::build(&f32_keys);
    assert!(pgm.segments.len() >= 3);
    for pair in pgm.segments.windows(2) {
        assert!(pair[0].key < pair[1].key);
    }
    assert_eq!(
        pgm.segments[pgm.segments.len() - 2].key,
        next_up_f32(1e30f32 + 99.0 * 1e24f32)
    );

    let f64_keys: Vec<f64> = (0..100).map(|i| 1e300f64 + i as f64 * 1e285f64).collect();
    let pgm = PgmFloat::build(&f64_keys);
    assert!(pgm.segments.len() >= 3);
    for pair in pgm.segments.windows(2) {
        assert!(pair[0].key < pair[1].key);
    }
    assert_eq!(
        pgm.segments[pgm.segments.len() - 2].key,
        next_up_f64(1e300f64 + 99.0 * 1e285f64)
    );
}

#[test]
fn pgm_lookup_matches_binary_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    let entries: Vec<(u64, u32)> = (0..500u64).map(|i| (i * 7 + 3, i as u32)).collect();
    write_secondary_segment(&path, &entries).unwrap();
    let reader = SecondarySegmentReader::open(&path).unwrap();
    assert_eq!(reader.len(), 500);
    for i in [0usize, 1, 63, 64, 250, 499] {
        let key = entries[i].0;
        let hits = u64_lookup(&reader, key);
        assert_eq!(hits, vec![entries[i].1], "key {key}");
    }
    assert!(u64_lookup(&reader, 1).is_empty());
    assert!(u64_lookup(&reader, u64::MAX).is_empty());
}

#[test]
fn duplicate_keys_return_every_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_1.idx");
    let entries = vec![(1u64, 10u32), (1, 11), (2, 12), (3, 13)];
    write_secondary_segment(&path, &entries).unwrap();
    let reader = SecondarySegmentReader::open(&path).unwrap();
    assert_eq!(u64_lookup(&reader, 1), vec![10, 11]);
    assert_eq!(u64_lookup(&reader, 3), vec![13]);
}

/// A chunk laid out by the reference (`keys`, `offsets`, then the PGM tail
/// above) must open and answer lookups.
#[test]
fn opens_cpp_shaped_multi_level_chunk() {
    let keys = quadratic_keys(1000);
    let mut chunk = Vec::with_capacity(keys.len() * 12 + CPP_QUADRATIC_TAIL.len());
    for key in &keys {
        chunk.extend_from_slice(&key.to_le_bytes());
    }
    for i in 0..keys.len() as u32 {
        chunk.extend_from_slice(&i.to_le_bytes());
    }
    chunk.extend_from_slice(CPP_QUADRATIC_TAIL);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp.idx");
    std::fs::write(&path, &chunk).unwrap();

    let reader = SecondarySegmentReader::open(&path).unwrap();
    assert_eq!(reader.len(), 1000);
    assert_eq!(reader.first_key(), Key::U64(2));
    assert_eq!(u64_lookup(&reader, 2), vec![0]);
    assert_eq!(u64_lookup(&reader, 250_002), vec![500]);
    assert_eq!(u64_lookup(&reader, 998_003), vec![999]);
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(u64_lookup(&reader, *key), vec![i as u32], "key {key}");
    }
    assert!(u64_lookup(&reader, 4).is_empty());
    assert!(u64_lookup(&reader, 0).is_empty());
}

/// An empty index writes only the empty PGM header; the reference's
/// `build()` returns before pushing any segment or level.
#[test]
fn empty_chunk_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.idx");
    write_secondary_segment(&path, &[]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap().len(), 20);
    let reader = SecondarySegmentReader::open(&path).unwrap();
    assert_eq!(reader.len(), 0);
    assert!(reader.is_empty());
    assert!(u64_lookup(&reader, 7).is_empty());
    assert!(u64_range(&reader, 0, u64::MAX).is_empty());
}

/// `range` is inclusive at both ends and reports the offsets in stored
/// order.
#[test]
fn range_is_inclusive_at_both_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_range.idx");
    let entries = vec![(1u64, 10u32), (2, 11), (3, 12), (5, 13), (8, 14)];
    write_secondary_segment(&path, &entries).unwrap();
    let reader = SecondarySegmentReader::open(&path).unwrap();

    assert_eq!(u64_range(&reader, 2, 5), vec![11, 12, 13]);
    assert_eq!(u64_range(&reader, 2, 2), vec![11]);
    assert_eq!(u64_range(&reader, 1, 8), vec![10, 11, 12, 13, 14]);
    // Bounds that fall between two keys still cover the keys between them.
    assert_eq!(u64_range(&reader, 3, 4), vec![12]);
    assert_eq!(u64_range(&reader, 4, 7), vec![13]);
    // Both ends outside the key domain.
    assert!(u64_range(&reader, 0, 0).is_empty());
    assert!(u64_range(&reader, 9, 100).is_empty());
    // An unbounded upper end.
    assert_eq!(u64_range(&reader, 5, u64::MAX), vec![13, 14]);
    // An inverted range is empty, not the whole chunk.
    assert!(u64_range(&reader, 5, 2).is_empty());
}

/// Every offset of a duplicated key is reported by `range`, as by
/// `lookup`.
#[test]
fn range_returns_every_offset_of_a_duplicated_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_range_dup.idx");
    let entries = vec![(1u64, 10u32), (2, 11), (2, 12), (2, 13), (3, 14)];
    write_secondary_segment(&path, &entries).unwrap();
    let reader = SecondarySegmentReader::open(&path).unwrap();
    assert_eq!(u64_range(&reader, 2, 2), vec![11, 12, 13]);
    assert_eq!(u64_range(&reader, 2, 3), vec![11, 12, 13, 14]);
    assert_eq!(u64_range(&reader, 1, 3), vec![10, 11, 12, 13, 14]);
}

/// The binary searches must also answer over a multi-level PGM chunk
/// written by the reference.
#[test]
fn range_walks_a_cpp_shaped_multi_level_chunk() {
    let keys = quadratic_keys(1000);
    let mut chunk = Vec::with_capacity(keys.len() * 12 + CPP_QUADRATIC_TAIL.len());
    for key in &keys {
        chunk.extend_from_slice(&key.to_le_bytes());
    }
    for i in 0..keys.len() as u32 {
        chunk.extend_from_slice(&i.to_le_bytes());
    }
    chunk.extend_from_slice(CPP_QUADRATIC_TAIL);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp_range.idx");
    std::fs::write(&path, &chunk).unwrap();
    let reader = SecondarySegmentReader::open(&path).unwrap();

    // `i * i + 2` for i in 3..=5 is 11, 18, 27.
    assert_eq!(u64_range(&reader, 11, 27), vec![3, 4, 5]);
    assert_eq!(u64_range(&reader, 2, 2), vec![0]);
    // Keys 3 (i = 1) and 6 (i = 2) both fall inside.
    assert_eq!(u64_range(&reader, 3, 6), vec![1, 2]);
    // Everything, and nothing.
    assert_eq!(u64_range(&reader, 0, u64::MAX).len(), 1000);
    assert!(u64_range(&reader, 999_000, u64::MAX).is_empty());
}

fn f32_entries() -> Vec<(Key, u32)> {
    vec![
        (Key::F32(-3.5), 10),
        (Key::F32(-1.0), 11),
        (Key::F32(1.5), 12),
        (Key::F32(2.5), 13),
    ]
}

/// A `FLOAT` chunk stores 4-byte raw IEEE keys, not the 8-byte order-mapped
/// key the integer path uses: this is the layout the reference's
/// `ConvertToOrderedType<FloatT>` = `float` produces, and what the old
/// reader could not parse.
#[test]
fn float_chunk_keeps_raw_ordered_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_f32.idx");
    let entries = f32_entries();
    write_secondary_segment_typed(&path, KeyKind::F32, &entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();

    let n = entries.len();
    // Key region: n * 4 bytes of raw f32.
    let keys: Vec<u8> = entries
        .iter()
        .flat_map(|(key, _)| match key {
            Key::F32(v) => v.to_bits().to_le_bytes(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(&bytes[..n * 4], &keys[..]);
    assert_eq!(
        &bytes[..4],
        &(-3.5f32).to_bits().to_le_bytes()[..],
        "raw f32 LE"
    );
    // Offsets follow, 4 bytes each.
    for (i, (_, off)) in entries.iter().enumerate() {
        let at = n * 4 + i * 4;
        assert_eq!(&bytes[at..at + 4], &off.to_le_bytes()[..]);
    }
    // The tail starts with `n`, then a 4-byte `first_key`.
    let tail_at = n * 4 + n * 4;
    assert_eq!(&bytes[tail_at..tail_at + 4], &(n as u32).to_le_bytes()[..]);
    assert_eq!(
        &bytes[tail_at + 4..tail_at + 8],
        &(-3.5f32).to_bits().to_le_bytes()[..]
    );
    // `fitted segments, a guard segment for keys after the last one, then
    // the +inf sentinel`, 12 bytes each.
    let seg_count =
        u32::from_le_bytes(bytes[tail_at + 8..tail_at + 12].try_into().unwrap()) as usize;
    assert_eq!(
        bytes.len(),
        tail_at + 4 + 4 + 4 + seg_count * 12 + 4 + 2 * 8
    );
    assert!(seg_count >= 2);

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F32).unwrap();
    assert_eq!(reader.len(), n);
    assert_eq!(reader.kind(), KeyKind::F32);
    assert_eq!(reader.first_key(), Key::F32(-3.5));
}

/// Same for `DOUBLE`, whose key is 8 bytes but *raw* (not order-mapped) and
/// whose `Segment` is 24 bytes because `double slope` pads the struct.
#[test]
fn double_chunk_keeps_raw_ordered_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_f64.idx");
    let entries = vec![
        (Key::F64(-3.5), 10u32),
        (Key::F64(1.5), 11),
        (Key::F64(2.5), 12),
    ];
    write_secondary_segment_typed(&path, KeyKind::F64, &entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let n = entries.len();

    let keys: Vec<u8> = entries
        .iter()
        .flat_map(|(key, _)| match key {
            Key::F64(v) => v.to_bits().to_le_bytes(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(&bytes[..n * 8], &keys[..]);
    let tail_at = n * 8 + n * 4;
    assert_eq!(&bytes[tail_at..tail_at + 4], &(n as u32).to_le_bytes()[..]);
    // 20 bytes each (`#pragma pack(1)`: no padding).
    let seg_count =
        u32::from_le_bytes(bytes[tail_at + 12..tail_at + 16].try_into().unwrap()) as usize;
    assert_eq!(
        bytes.len(),
        tail_at + 4 + 8 + 4 + seg_count * 20 + 4 + 2 * 8
    );
    assert!(seg_count >= 2);

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F64).unwrap();
    assert_eq!(reader.len(), n);
    assert_eq!(reader.first_key(), Key::F64(-3.5));
}

/// Typed keys compare as floats: negatives sort before positives (a raw
/// `to_bits` integer comparison would invert them), both range bounds are
/// inclusive, and a duplicated key yields every offset.
#[test]
fn float_lookup_and_range_compare_as_floats() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_f32_range.idx");
    let entries = vec![
        (Key::F32(-3.5), 10u32),
        (Key::F32(-1.0), 11),
        (Key::F32(1.0), 12),
        (Key::F32(1.0), 13),
        (Key::F32(2.0), 14),
        (Key::F32(3.5), 15),
    ];
    write_secondary_segment_typed(&path, KeyKind::F32, &entries).unwrap();
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F32).unwrap();
    let range = |lo: f32, hi: f32| reader.range(Key::F32(lo), Key::F32(hi));

    // The sign-bit trap: -3.5 must come before -1.0, and both before 1.0.
    assert_eq!(range(-4.0, -1.0), vec![10, 11]);
    assert_eq!(range(-3.5, -3.5), vec![10]);
    // Inclusive at both ends, and a duplicated key reports every offset.
    assert_eq!(range(1.0, 2.0), vec![12, 13, 14]);
    assert_eq!(reader.lookup(Key::F32(1.0)), vec![12, 13]);
    assert_eq!(reader.lookup(Key::F32(1.5)), Vec::<u32>::new());
    // Across zero, and past the last key.
    assert_eq!(range(-1.0, 1.0), vec![11, 12, 13]);
    assert!(range(4.0, 10.0).is_empty());
    assert!(range(2.0, 1.0).is_empty(), "inverted range");
}

/// A chunk laid out the way `PGMWithExtraFunction<float>::Save` writes it
/// (`secondary_index_pgm.cppm:129`): `f32` keys, then offsets, then `n`,
/// `first_key`, `{f32 key, f32 slope, u32 intercept}` segments and the
/// level table. Opens and answers lookups and ranges.
///
/// The model's slope/intercept are synthetic (0), not what
/// `PGMIndex<float, 64, 4, float>` would fit: producing genuine reference
/// output needs the C++ toolchain. The reader binary-searches a typed
/// chunk, so what this fixture proves is that the *layout* (key width,
/// segment width, level table) is the reference's.
#[test]
fn cpp_shaped_float_chunk_opens() {
    let keys = [-3.5f32, 1.5, 2.5];
    let mut chunk = Vec::new();
    for key in keys {
        chunk.extend_from_slice(&key.to_bits().to_le_bytes());
    }
    for off in 0..keys.len() as u32 {
        chunk.extend_from_slice(&off.to_le_bytes());
    }
    chunk.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_bits().to_le_bytes());
    chunk.extend_from_slice(&1u32.to_le_bytes()); // one segment
    chunk.extend_from_slice(&keys[0].to_bits().to_le_bytes());
    chunk.extend_from_slice(&0.0f32.to_bits().to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    chunk.extend_from_slice(&2u32.to_le_bytes()); // level table
    chunk.extend_from_slice(&0u64.to_le_bytes());
    chunk.extend_from_slice(&1u64.to_le_bytes());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp_f32.idx");
    std::fs::write(&path, &chunk).unwrap();

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F32).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(Key::F32(1.5)), vec![1]);
    assert_eq!(reader.range(Key::F32(-4.0), Key::F32(2.0)), vec![0, 1]);
    assert_eq!(reader.range(Key::F32(-4.0), Key::F32(3.0)), vec![0, 1, 2]);

    // The kind is not in the file: reading the same bytes as u64 keys must
    // not silently succeed with garbage.
    assert!(SecondarySegmentReader::open(&path).is_err());
}

/// The `DOUBLE` twin of `cpp_shaped_float_chunk_opens`: 8-byte keys and
/// 20-byte packed `{f64, f64, u32}` segments (`pgm_index.hpp:225`).
#[test]
fn cpp_shaped_double_chunk_opens() {
    let keys = [-3.5f64, 1.5, 2.5];
    let mut chunk = Vec::new();
    for key in keys {
        chunk.extend_from_slice(&key.to_bits().to_le_bytes());
    }
    for off in 0..keys.len() as u32 {
        chunk.extend_from_slice(&off.to_le_bytes());
    }
    chunk.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_bits().to_le_bytes());
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_bits().to_le_bytes());
    chunk.extend_from_slice(&0.0f64.to_bits().to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    chunk.extend_from_slice(&2u32.to_le_bytes());
    chunk.extend_from_slice(&0u64.to_le_bytes());
    chunk.extend_from_slice(&1u64.to_le_bytes());
    assert_eq!(chunk.len(), 3 * 8 + 3 * 4 + 4 + 8 + 4 + 20 + 4 + 16);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp_f64.idx");
    std::fs::write(&path, &chunk).unwrap();

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F64).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(Key::F64(2.5)), vec![2]);
    assert_eq!(reader.range(Key::F64(-4.0), Key::F64(2.0)), vec![0, 1]);
}

/// `DATE`/`TIME` (`ConvertToOrderedI32`) is a raw signed 4-byte key and
/// `DATETIME`/`TIMESTAMP` (`ConvertToOrderedI64`) a raw signed 8-byte one.
/// Negative keys — dates before 1970 — must sort first, and both bounds of
/// a range are inclusive.
#[test]
fn i32_chunk_keeps_raw_signed_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_i32.idx");
    let entries = vec![
        (Key::I32(-20), 10u32),
        (Key::I32(0), 11),
        (Key::I32(19_000), 12),
    ];
    write_secondary_segment_typed(&path, KeyKind::I32, &entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let n = entries.len();
    let keys: Vec<u8> = entries
        .iter()
        .flat_map(|(key, _)| match key {
            Key::I32(v) => v.to_le_bytes(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(&bytes[..n * 4], &keys[..], "raw i32 LE, 4 bytes each");
    let tail_at = n * 4 + n * 4;
    assert_eq!(&bytes[tail_at..tail_at + 4], &(n as u32).to_le_bytes()[..]);
    assert_eq!(
        &bytes[tail_at + 4..tail_at + 8],
        &(-20i32).to_le_bytes()[..]
    );
    // 1 segment + sentinel, 12 bytes each (`{i32, f32, u32}`).
    assert_eq!(bytes.len(), tail_at + 4 + 4 + 4 + 2 * 12 + 4 + 2 * 8);

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I32).unwrap();
    assert_eq!(reader.len(), n);
    assert_eq!(reader.first_key(), Key::I32(-20));
    assert_eq!(reader.lookup(Key::I32(-20)), vec![10]);
    // The sign-bit trap again: -20 sorts before 0 and 19000.
    assert_eq!(reader.range(Key::I32(-20), Key::I32(0)), vec![10, 11]);
    assert_eq!(reader.range(Key::I32(0), Key::I32(19_000)), vec![11, 12]);
    // Nothing between 1 and 18999.
    assert!(reader.range(Key::I32(1), Key::I32(18_999)).is_empty());
    assert!(
        SecondarySegmentReader::open(&path).is_err(),
        "kind is required"
    );
}

/// The `DATETIME`/`TIMESTAMP` twin: 8-byte signed keys, 16-byte
/// `{i64, f32, u32}` segments.
#[test]
fn i64_chunk_keeps_raw_signed_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_i64.idx");
    let entries = vec![
        (Key::I64(-86_400), 10u32),
        (Key::I64(0), 11),
        (Key::I64(1_700_000_000), 12),
    ];
    write_secondary_segment_typed(&path, KeyKind::I64, &entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let n = entries.len();
    let keys: Vec<u8> = entries
        .iter()
        .flat_map(|(key, _)| match key {
            Key::I64(v) => v.to_le_bytes(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(&bytes[..n * 8], &keys[..], "raw i64 LE, 8 bytes each");
    let tail_at = n * 8 + n * 4;
    // 1 segment + sentinel, 16 bytes each (`{i64, f32, u32}`).
    assert_eq!(bytes.len(), tail_at + 4 + 8 + 4 + 2 * 16 + 4 + 2 * 8);

    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I64).unwrap();
    assert_eq!(reader.first_key(), Key::I64(-86_400));
    assert_eq!(reader.range(Key::I64(-86_400), Key::I64(0)), vec![10, 11]);
    assert_eq!(reader.lookup(Key::I64(1_700_000_000)), vec![12]);
}

/// C++-shaped `DATE`/`TIME` chunk (`PGMWithExtraFunction<i32>::Save`):
/// 4-byte keys, 12-byte packed segments.
#[test]
fn cpp_shaped_i32_chunk_opens() {
    let keys = [-20i32, 0, 19_000];
    let mut chunk = Vec::new();
    for key in keys {
        chunk.extend_from_slice(&key.to_le_bytes());
    }
    for off in 0..keys.len() as u32 {
        chunk.extend_from_slice(&off.to_le_bytes());
    }
    chunk.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_le_bytes());
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_le_bytes());
    chunk.extend_from_slice(&0.0f32.to_bits().to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    chunk.extend_from_slice(&2u32.to_le_bytes());
    chunk.extend_from_slice(&0u64.to_le_bytes());
    chunk.extend_from_slice(&1u64.to_le_bytes());
    assert_eq!(chunk.len(), 3 * 4 + 3 * 4 + 4 + 4 + 4 + 12 + 4 + 16);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp_i32.idx");
    std::fs::write(&path, &chunk).unwrap();
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I32).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(Key::I32(0)), vec![1]);
    assert_eq!(reader.range(Key::I32(-20), Key::I32(0)), vec![0, 1]);
}

/// C++-shaped `DATETIME`/`TIMESTAMP` chunk: 8-byte keys, 16-byte segments.
#[test]
fn cpp_shaped_i64_chunk_opens() {
    let keys = [-86_400i64, 0, 1_700_000_000];
    let mut chunk = Vec::new();
    for key in keys {
        chunk.extend_from_slice(&key.to_le_bytes());
    }
    for off in 0..keys.len() as u32 {
        chunk.extend_from_slice(&off.to_le_bytes());
    }
    chunk.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_le_bytes());
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(&keys[0].to_le_bytes());
    chunk.extend_from_slice(&0.0f32.to_bits().to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    chunk.extend_from_slice(&2u32.to_le_bytes());
    chunk.extend_from_slice(&0u64.to_le_bytes());
    chunk.extend_from_slice(&1u64.to_le_bytes());
    assert_eq!(chunk.len(), 3 * 8 + 3 * 4 + 4 + 8 + 4 + 16 + 4 + 16);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_cpp_i64.idx");
    std::fs::write(&path, &chunk).unwrap();
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I64).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(Key::I64(1_700_000_000)), vec![2]);
    assert_eq!(reader.range(Key::I64(-86_400), Key::I64(0)), vec![0, 1]);
}

/// An empty typed chunk round-trips. `PGMIndex::build` returns before it
/// pushes a segment or a level (`pgm_index.hpp:97-99`), so the tail is
/// `n = 0`, `first_key = 0`, no segments and no levels: 16 bytes for an
/// `f32` key, the reference's own empty model.
#[test]
fn empty_typed_chunk_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty_f32.idx");
    write_secondary_segment_typed(&path, KeyKind::F32, &[]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap().len(), 4 + 4 + 4 + 4);
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::F32).unwrap();
    assert_eq!(reader.len(), 0);
    assert!(reader.lookup(Key::F32(1.0)).is_empty());
    assert!(reader.range(Key::F32(-1.0), Key::F32(1.0)).is_empty());
}

/// TINYINT/SMALLINT chunks store `int8_t`/`int16_t` keys - one and two bytes,
/// the reference's `KeepOrderedSelf` width - and the PGM tail's stride
/// follows it.
#[test]
fn narrow_integer_chunks_use_their_own_width() {
    let dir = tempfile::tempdir().unwrap();

    let i8_entries: Vec<(Key, u32)> = [(-128i8, 0u32), (-1, 1), (0, 2), (127, 3)]
        .into_iter()
        .map(|(key, offset)| (Key::I8(key), offset))
        .collect();
    let path = dir.path().join("i8.idx");
    write_secondary_segment_typed(&path, KeyKind::I8, &i8_entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes[0] as i8, -128);
    assert_eq!(bytes[1] as i8, -1);
    assert_eq!(bytes[3] as i8, 127);
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I8).unwrap();
    assert_eq!(reader.len(), 4);
    assert_eq!(reader.lookup(Key::I8(-1)), vec![1]);
    assert_eq!(reader.range(Key::I8(0), Key::I8(127)), vec![2, 3]);

    let i16_entries: Vec<(Key, u32)> = [(-32768i16, 0u32), (7, 1), (32767, 2)]
        .into_iter()
        .map(|(key, offset)| (Key::I16(key), offset))
        .collect();
    let path = dir.path().join("i16.idx");
    write_secondary_segment_typed(&path, KeyKind::I16, &i16_entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), -32768);
    assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), 7);
    let reader = SecondarySegmentReader::open_with_kind(&path, KeyKind::I16).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(Key::I16(7)), vec![1]);
    assert_eq!(reader.range(Key::I16(-32768), Key::I16(0)), vec![0]);
}

/// BOOL and JSON chunks are low-cardinality only; the high-cardinality
/// writer refuses them instead of writing a chunk the reference cannot read.
#[test]
fn bool_and_json_chunks_are_refused_by_the_pgm_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bool.idx");
    assert!(write_secondary_segment_typed(&path, KeyKind::Bool, &[(Key::Bool(true), 0)]).is_err());
    let path = dir.path().join("json.idx");
    assert!(write_secondary_segment_typed(&path, KeyKind::Bytes, &[]).is_err());
}

/// `ordered_bytes` is the order of the memory tail and of every bitmap
/// build, so two keys of one kind compare byte-wise as `Key::order`
/// compares them, and decode back to themselves. An `i64` once took the
/// float mapping, which flips a negative value's other bits: `-2` sorted
/// after `-1`.
#[test]
fn ordered_bytes_sort_as_keys_compare() {
    let kinds: [Vec<Key>; 8] = [
        [
            i64::MIN,
            i64::MIN + 1,
            -(1 << 53) - 1,
            -(1 << 53),
            -2,
            -1,
            0,
            1,
            1 << 53,
            i64::MAX,
        ]
        .map(Key::I64)
        .to_vec(),
        [i32::MIN, i32::MIN + 1, -2, -1, 0, 1, i32::MAX]
            .map(Key::I32)
            .to_vec(),
        [i16::MIN, -2, -1, 0, 1, i16::MAX].map(Key::I16).to_vec(),
        [i8::MIN, -2, -1, 0, 1, i8::MAX].map(Key::I8).to_vec(),
        [0, 1, 1 << 63, u64::MAX].map(Key::U64).to_vec(),
        [f64::MIN, -2.5, -1.0, 0.0, 1.0, f64::MAX]
            .map(Key::F64)
            .to_vec(),
        [f32::MIN, -2.5, -1.0, 0.0, 1.0, f32::MAX]
            .map(Key::F32)
            .to_vec(),
        [false, true].map(Key::Bool).to_vec(),
    ];
    for keys in kinds {
        for a in &keys {
            for b in &keys {
                assert_eq!(
                    a.ordered_bytes().cmp(&b.ordered_bytes()),
                    a.order(b),
                    "{a:?} against {b:?}"
                );
            }
            assert_eq!(
                Key::from_ordered_bytes(a.kind(), &a.ordered_bytes()),
                Some(*a)
            );
        }
    }
}
