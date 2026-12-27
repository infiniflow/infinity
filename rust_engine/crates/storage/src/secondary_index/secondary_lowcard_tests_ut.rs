use super::*;
use crate::secondary_index_data::{
    ordered_f64, ordered_i64, HighCardinalityIndex, LowCardinalityIndex,
};

/// `CreateLowCardinalityData<T>`: `row_count` rows whose key cycles over
/// `unique_values` distinct values; the segment offset is the row index.
/// The result is stable-sorted by key, matching `std::multimap` iteration.
fn create_low_cardinality_data(
    row_count: u32,
    unique_values: u32,
    encode: impl Fn(u32) -> u64,
) -> Vec<(u64, u32)> {
    let mut data: Vec<(u64, u32)> = (0..row_count)
        .map(|i| (encode(i % unique_values), i))
        .collect();
    data.sort_by_key(|(key, _)| *key);
    data
}

fn bitmap_offsets(bitmap: &RoaringBitmap) -> Vec<u32> {
    bitmap.iter().collect()
}

fn expected_offsets(data: &[(u64, u32)], key: u64) -> Vec<u32> {
    data.iter()
        .filter(|(data_key, _)| *data_key == key)
        .map(|(_, offset)| *offset)
        .collect()
}

#[test]
fn roaring_roundtrip_small_and_dense() {
    let small = vec![1, 5, 9, 70000];
    assert_eq!(decode_bitmap(&encode_bitmap(&small)).unwrap(), small);
    let dense: Vec<u32> = (0..10000).collect();
    assert_eq!(decode_bitmap(&encode_bitmap(&dense)).unwrap(), dense);
}

/// Bytes of `Bitmap::WriteAdv` for the offsets `{3, 7}` with
/// `count_ = 8`, captured from CRoaring 4.7 (`GetSizeInBytes` +
/// `roaring::Roaring::write`): `u32 count_`, `i32 size`, portable image.
const CPP_WRITE_ADV_ARRAY: &[u8] = &[
    8, 0, 0, 0, 20, 0, 0, 0, 0x3a, 0x30, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0x10, 0, 0, 0, 3, 0, 7, 0,
];

/// `Bitmap::WriteAdv` for the offsets `0..10000`, which CRoaring stores as
/// a single run container (`count_ = 10000`, portable size 15).
const CPP_WRITE_ADV_RUN: &[u8] = &[
    0x10, 0x27, 0, 0, 15, 0, 0, 0, 0x3b, 0x30, 0, 0, 1, 0, 0, 0x0f, 0x27, 1, 0, 0, 0, 0x0f, 0x27,
];

/// The writer must emit `SaveIndexInner`'s exact framing and bytes.
#[test]
fn write_adv_framing_matches_cpp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("framing.idx");

    write_lowcard_segment(&path, &[(42u64, vec![3, 7])]).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&1u32.to_le_bytes());
    expected.extend_from_slice(&42u64.to_le_bytes());
    // bitmap_size = GetSizeInBytes() = 4 + 4 + portable, then WriteAdv.
    expected.extend_from_slice(&(28i32).to_le_bytes());
    expected.extend_from_slice(CPP_WRITE_ADV_ARRAY);
    assert_eq!(std::fs::read(&path).unwrap(), expected);

    write_lowcard_segment(&path, &[(7u64, (0..10000).collect())]).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&1u32.to_le_bytes());
    expected.extend_from_slice(&7u64.to_le_bytes());
    expected.extend_from_slice(&(23i32).to_le_bytes());
    expected.extend_from_slice(CPP_WRITE_ADV_RUN);
    assert_eq!(std::fs::read(&path).unwrap(), expected);
}

/// A chunk written by the reference (`SaveIndexInner`) must decode.
#[test]
fn reads_cpp_shaped_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cpp.idx");
    let key = 0x0123_4567_89ab_cdefu64;
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(&key.to_le_bytes());
    chunk.extend_from_slice(&28i32.to_le_bytes());
    chunk.extend_from_slice(CPP_WRITE_ADV_ARRAY);
    std::fs::write(&path, &chunk).unwrap();

    let reader = LowCardReader::open(&path).unwrap();
    assert_eq!(reader.len(), 1);
    assert_eq!(reader.lookup(key), vec![3, 7]);
    assert!(reader.lookup(key + 1).is_empty());

    // A run-optimised image must decode as well; use a fresh path so the
    // mmap cache does not serve the previous fixture's length.
    let run_path = dir.path().join("cpp_run.idx");
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(&key.to_le_bytes());
    chunk.extend_from_slice(&23i32.to_le_bytes());
    chunk.extend_from_slice(CPP_WRITE_ADV_RUN);
    std::fs::write(&run_path, &chunk).unwrap();

    let reader = LowCardReader::open(&run_path).unwrap();
    assert_eq!(reader.lookup(key), (0..10000).collect::<Vec<u32>>());
}

/// Every bitmap in a chunk carries the chunk-wide `max_offset + 1`.
#[test]
fn count_prefix_is_chunk_wide_row_universe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("count.idx");
    write_lowcard_segment(&path, &[(1u64, vec![3, 7]), (5, vec![10, 11, 12])]).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let first = 4 + 2 * 8;
    let second =
        first + 4 + i32::from_le_bytes(bytes[first..first + 4].try_into().unwrap()) as usize;
    for at in [first, second] {
        let count = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap());
        assert_eq!(count, 13, "count_ at {at}");
    }
    let reader = LowCardReader::open(&path).unwrap();
    assert_eq!(reader.lookup(5), vec![10, 11, 12]);
}

#[test]
fn lowcard_segment_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    let entries = vec![
        (1u64, vec![3u32, 7]),
        (5, vec![10, 11, 12]),
        (9, (0..5000).collect::<Vec<u32>>()),
    ];
    write_lowcard_segment(&path, &entries).unwrap();
    let reader = LowCardReader::open(&path).unwrap();
    assert_eq!(reader.len(), 3);
    assert_eq!(reader.lookup(1), vec![3, 7]);
    assert_eq!(reader.lookup(5), vec![10, 11, 12]);
    assert_eq!(reader.lookup(9).len(), 5000);
    assert!(reader.lookup(2).is_empty());
}

/// C++: `LowCardinalitySecondaryIndexTest.TestIntegerLowCardinality`.
#[test]
fn test_integer_low_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 100;
    const UNIQUE_VALUES: u32 = 5;
    let test_data = create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
        ordered_i64(i64::from(v as i32))
    });

    let mut index = LowCardinalityIndex::new();
    index.insert_data(test_data.clone());
    assert_eq!(index.unique_key_count(), UNIQUE_VALUES);

    // `GetUniqueKeysPtr`: ascending unique keys.
    let unique_keys = index.unique_keys().expect("unique keys");
    assert_eq!(unique_keys.len(), UNIQUE_VALUES as usize);
    for pair in unique_keys.windows(2) {
        assert!(pair[0] < pair[1], "unique keys are not ascending");
    }

    // `GetOffsetsForKeyPtr`: one bitmap per key, and the saved chunk
    // preserves both the key array and every bitmap.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("integer_low_cardinality.idx");
    index.save(&path).unwrap();
    let reader = LowCardReader::open(&path).unwrap();
    assert_eq!(reader.unique_keys(), Some(unique_keys.clone()));
    for i in 0..UNIQUE_VALUES {
        let key = ordered_i64(i64::from(i as i32));
        let bitmap = index.offsets_for_key(key).expect("bitmap");
        let expected = expected_offsets(&test_data, key);
        assert_eq!(bitmap.len() as usize, expected.len());
        assert_eq!(bitmap_offsets(bitmap), expected);
        assert_eq!(reader.lookup(key), expected);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestFloatLowCardinality`.
#[test]
fn test_float_low_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 80;
    const UNIQUE_VALUES: u32 = 4;
    let unique_float_keys = [1.5f32, 2.5, 3.5, 4.5];
    let test_data = create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
        ordered_f64(f64::from(unique_float_keys[v as usize]))
    });

    let mut index = LowCardinalityIndex::new();
    index.insert_data(test_data.clone());
    assert_eq!(index.unique_key_count(), UNIQUE_VALUES);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("float_low_cardinality.idx");
    index.save(&path).unwrap();
    let reader = LowCardReader::open(&path).unwrap();
    for key in unique_float_keys {
        let encoded = ordered_f64(f64::from(key));
        let bitmap = index.offsets_for_key(encoded).expect("bitmap");
        let mut actual = bitmap_offsets(bitmap);
        let mut expected = expected_offsets(&test_data, encoded);
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
        assert_eq!(reader.lookup(encoded), expected);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestEmptyIndex`.
#[test]
fn test_empty_low_cardinality_index() {
    // C++: `chunk_row_count = 0` with an empty multimap.
    let mut index = LowCardinalityIndex::new();
    index.insert_data(std::iter::empty());
    assert_eq!(index.unique_key_count(), 0);
    assert!(index.unique_keys().is_none());
}

/// C++: `LowCardinalitySecondaryIndexTest.TestSingleValueCardinality`.
#[test]
fn test_single_value_low_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 50;
    let test_data =
        create_low_cardinality_data(CHUNK_ROW_COUNT, 1, |v| ordered_i64(i64::from(v as i16)));

    let mut index = LowCardinalityIndex::new();
    index.insert_data(test_data);
    assert_eq!(index.unique_key_count(), 1);

    let key = ordered_i64(0);
    let bitmap = index.offsets_for_key(key).expect("bitmap");
    assert_eq!(bitmap.len() as usize, CHUNK_ROW_COUNT as usize);
    assert_eq!(
        bitmap_offsets(bitmap),
        (0..CHUNK_ROW_COUNT).collect::<Vec<_>>()
    );
}

/// C++: `LowCardinalitySecondaryIndexTest.TestComparisonWithHighCardinality`.
#[test]
fn test_low_cardinality_vs_high_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 100;
    const UNIQUE_VALUES: u32 = 5;
    let test_data = create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
        ordered_i64(i64::from(v as i32))
    });

    let mut high_card_index = HighCardinalityIndex::new();
    let mut low_card_index = LowCardinalityIndex::new();
    high_card_index.insert_data(test_data.clone());
    low_card_index.insert_data(test_data.clone());

    // High cardinality keeps no unique-key view (base-class defaults).
    assert_eq!(high_card_index.unique_key_count(), 0);
    assert!(high_card_index.unique_keys().is_none());

    // Low cardinality exposes the expected unique keys.
    assert_eq!(low_card_index.unique_key_count(), UNIQUE_VALUES);
    assert!(low_card_index.unique_keys().is_some());

    for i in 0..UNIQUE_VALUES {
        let key = ordered_i64(i64::from(i as i32));
        let bitmap = low_card_index.offsets_for_key(key).expect("bitmap");
        let expected_count = (CHUNK_ROW_COUNT / UNIQUE_VALUES) as usize;
        assert_eq!(bitmap.len() as usize, expected_count);
        assert_eq!(expected_offsets(&test_data, key).len(), expected_count);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestSaveLoadLowCardinality`.
#[test]
fn test_save_load_low_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 1000;
    const UNIQUE_VALUES: u32 = 5;
    let test_data = create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
        ordered_i64(i64::from(v as i32))
    });

    let mut index = LowCardinalityIndex::new();
    index.insert_data(test_data.clone());
    let key_count = index.unique_key_count();

    // `SaveIndexInner` then `ReadIndexInner`.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test001.idx");
    index.save(&path).unwrap();
    let loaded = LowCardinalityIndex::load(&path).unwrap();
    assert_eq!(key_count, loaded.unique_key_count());
    assert_eq!(loaded.unique_key_count(), UNIQUE_VALUES);

    // The reloaded per-key bitmaps still contain exactly the original
    // segment offsets.
    for i in 0..UNIQUE_VALUES {
        let key = ordered_i64(i64::from(i as i32));
        assert_eq!(
            loaded.offsets_for_key(key),
            expected_offsets(&test_data, key)
        );
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestAllDataType`.
#[test]
fn test_all_data_types_low_cardinality() {
    const CHUNK_ROW_COUNT: u32 = 500;
    const UNIQUE_VALUES: u32 = 10;
    // The reference maps BigIntT to i64, DoubleT to double, DateT/TimeT
    // to i32 and DateTimeT/TimestampT to i64.
    let cases: [(&str, Vec<(u64, u32)>); 6] = [
        (
            "kBigInt/BigIntT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_i64(i64::from(v))
            }),
        ),
        (
            "kDouble/DoubleT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_f64(f64::from(v))
            }),
        ),
        (
            "kDate/DateT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_i64(i64::from(v as i32))
            }),
        ),
        (
            "kTime/TimeT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_i64(i64::from(v as i32))
            }),
        ),
        (
            "kDateTime/DateTimeT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_i64(i64::from(v))
            }),
        ),
        (
            "kTimestamp/TimestampT",
            create_low_cardinality_data(CHUNK_ROW_COUNT, UNIQUE_VALUES, |v| {
                ordered_i64(i64::from(v))
            }),
        ),
    ];

    for (data_type, test_data) in cases {
        let mut index = LowCardinalityIndex::new();
        index.insert_data(test_data);
        assert_eq!(
            index.unique_key_count(),
            UNIQUE_VALUES,
            "unexpected unique key count for {data_type}"
        );
        let keys = index.unique_keys().expect("unique keys");
        assert_eq!(keys.len(), UNIQUE_VALUES as usize, "{data_type}");
        for pair in keys.windows(2) {
            assert!(pair[0] < pair[1], "keys are not ascending for {data_type}");
        }
    }
}

/// A BOOL chunk's key array is one `bool` per unique value
/// (`KeepOrderedSelf<BooleanT>`), not a widened `u64`.
#[test]
fn bool_keys_are_one_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bool.idx");
    let entries = vec![
        (LowCardKey::Fixed(Key::Bool(false)), vec![0u32, 2]),
        (LowCardKey::Fixed(Key::Bool(true)), vec![1u32]),
    ];
    write_lowcard_segment_typed(&path, &entries).unwrap();

    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[0..4], &2u32.to_le_bytes());
    // `unique_key_count_` then the keys themselves: `false`, `true`.
    assert_eq!(bytes[4], 0);
    assert_eq!(bytes[5], 1);

    let reader = LowCardReader::open_with_kind(&path, KeyKind::Bool).unwrap();
    assert_eq!(reader.kind(), KeyKind::Bool);
    assert_eq!(reader.lookup(Key::Bool(false)), vec![0, 2]);
    assert_eq!(reader.lookup(Key::Bool(true)), vec![1]);
    assert!(reader.lookup(Key::Bool(false)).contains(&2));
    assert_eq!(
        reader.unique_keys_typed().unwrap(),
        vec![
            LowCardKey::Fixed(Key::Bool(false)),
            LowCardKey::Fixed(Key::Bool(true)),
        ]
    );
}

/// A JSON chunk's keys are `u32 len` + term bytes, and their byte order is
/// the term order - which is what makes a path prefix a range.
#[test]
fn json_term_keys_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("json.idx");
    let entries = vec![
        (LowCardKey::bytes("$.a:i:8000000000000001"), vec![0u32]),
        (
            LowCardKey::bytes("$.a[0]:i:8000000000000001"),
            vec![1u32, 2],
        ),
        (LowCardKey::bytes("$.b:s:x"), vec![3u32]),
    ];
    write_lowcard_segment_typed(&path, &entries).unwrap();

    let reader = LowCardReader::open_with_kind(&path, KeyKind::Bytes).unwrap();
    assert_eq!(
        reader.lookup(LowCardKey::bytes("$.a:i:8000000000000001")),
        vec![0]
    );
    assert_eq!(
        reader.lookup(LowCardKey::bytes("$.a[0]:i:8000000000000001")),
        vec![1, 2]
    );
    assert!(reader
        .lookup(LowCardKey::bytes("$.a:i:8000000000000002"))
        .is_empty());
    // `':'` sorts before `'['`, so `$.a:i:…` precedes `$.a[0]:…`; a prefix
    // range over `$.a` covers both and stops short of `$.b`.
    assert_eq!(
        reader.range(LowCardKey::bytes("$.a"), LowCardKey::bytes("$.a~")),
        vec![0, 1, 2]
    );
    assert_eq!(
        reader.range(LowCardKey::bytes("$.b"), LowCardKey::bytes("$.b~")),
        vec![3]
    );
}

/// A TINYINT chunk's key array is one byte per key, as the reference's
/// `int8_t` key is - the width comes from the kind, not a constant.
#[test]
fn tinyint_low_cardinality_uses_one_byte_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("i8.idx");
    let entries = vec![
        (LowCardKey::Fixed(Key::I8(-3)), vec![0u32, 1]),
        (LowCardKey::Fixed(Key::I8(7)), vec![2u32]),
    ];
    write_lowcard_segment_typed(&path, &entries).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes[4] as i8, -3);
    assert_eq!(bytes[5] as i8, 7);

    let reader = LowCardReader::open_with_kind(&path, KeyKind::I8).unwrap();
    assert_eq!(reader.lookup(Key::I8(-3)), vec![0, 1]);
    assert_eq!(reader.lookup(Key::I8(7)), vec![2]);
    assert_eq!(reader.range(Key::I8(-10), Key::I8(0)), vec![0, 1]);
}
