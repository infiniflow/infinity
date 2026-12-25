use super::*;

/// `CreateLowCardinalityData<T>`: `row_count` rows whose key cycles over
/// `unique_values` distinct values; the segment offset is the row index.
fn cyclic_i64(row_count: u32, unique_values: u32) -> Vec<(u64, u32)> {
    (0..row_count)
        .map(|i| (ordered_i64(i64::from(i % unique_values)), i))
        .collect()
}

fn offsets(bitmap: &RoaringBitmap) -> Vec<u32> {
    bitmap.iter().collect()
}

/// C++: `LowCardinalitySecondaryIndexTest.TestIntegerLowCardinality`.
#[test]
fn integer_low_cardinality() {
    const ROWS: u32 = 100;
    const UNIQUE: u32 = 5;
    let data = cyclic_i64(ROWS, UNIQUE);
    let mut index = LowCardinalityIndex::new();
    index.insert_data(data.clone());
    assert_eq!(index.unique_key_count(), UNIQUE);

    let keys = index.unique_keys().unwrap();
    assert_eq!(keys.len(), UNIQUE as usize);
    for pair in keys.windows(2) {
        assert!(pair[0] < pair[1], "unique keys are not ascending");
    }
    for i in 0..UNIQUE {
        let key = ordered_i64(i64::from(i));
        let bitmap = index.offsets_for_key(key).expect("bitmap");
        let expected: Vec<u32> = data
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, off)| *off)
            .collect();
        assert_eq!(offsets(bitmap), expected);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestFloatLowCardinality`.
#[test]
fn float_low_cardinality() {
    const ROWS: u32 = 80;
    let unique_keys = [1.5f64, 2.5, 3.5, 4.5];
    let data: Vec<(u64, u32)> = (0..ROWS)
        .map(|i| (ordered_f64(unique_keys[(i % 4) as usize]), i))
        .collect();
    let mut index = LowCardinalityIndex::new();
    index.insert_data(data.clone());
    assert_eq!(index.unique_key_count(), 4);
    for key in unique_keys {
        let encoded = ordered_f64(key);
        let bitmap = index.offsets_for_key(encoded).expect("bitmap");
        let mut actual = offsets(bitmap);
        let mut expected: Vec<u32> = data
            .iter()
            .filter(|(k, _)| *k == encoded)
            .map(|(_, off)| *off)
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestEmptyIndex`.
#[test]
fn empty_index() {
    let mut index = LowCardinalityIndex::new();
    index.insert_data(std::iter::empty());
    assert_eq!(index.unique_key_count(), 0);
    assert!(index.unique_keys().is_none());
}

/// C++: `LowCardinalitySecondaryIndexTest.TestSingleValueCardinality`.
#[test]
fn single_value_cardinality() {
    const ROWS: u32 = 50;
    let data: Vec<(u64, u32)> = (0..ROWS).map(|i| (ordered_i64(0), i)).collect();
    let mut index = LowCardinalityIndex::new();
    index.insert_data(data);
    assert_eq!(index.unique_key_count(), 1);
    let bitmap = index.offsets_for_key(ordered_i64(0)).expect("bitmap");
    assert_eq!(bitmap.len() as usize, ROWS as usize);
}

/// C++: `LowCardinalitySecondaryIndexTest.TestComparisonWithHighCardinality`.
#[test]
fn comparison_with_high_cardinality() {
    const ROWS: u32 = 100;
    const UNIQUE: u32 = 5;
    let data = cyclic_i64(ROWS, UNIQUE);
    let mut high = HighCardinalityIndex::new();
    high.insert_data(data.clone());
    let mut low = LowCardinalityIndex::new();
    low.insert_data(data);

    assert_eq!(high.unique_key_count(), 0);
    assert!(high.unique_keys().is_none());
    assert_eq!(low.unique_key_count(), UNIQUE);
    assert!(low.unique_keys().is_some());
    for i in 0..UNIQUE {
        let bitmap = low.offsets_for_key(ordered_i64(i64::from(i))).unwrap();
        assert_eq!(bitmap.len() as usize, (ROWS / UNIQUE) as usize);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestSaveLoadLowCardinality`.
#[test]
fn save_load_low_cardinality() {
    const ROWS: u32 = 1000;
    const UNIQUE: u32 = 5;
    let data = cyclic_i64(ROWS, UNIQUE);
    let mut index = LowCardinalityIndex::new();
    index.insert_data(data.clone());
    let key_count = index.unique_key_count();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test001.idx");
    index.save(&path).unwrap();
    let loaded = LowCardinalityIndex::load(&path).unwrap();
    assert_eq!(key_count, loaded.unique_key_count());
    assert_eq!(loaded.unique_key_count(), UNIQUE);
    for i in 0..UNIQUE {
        let key = ordered_i64(i64::from(i));
        let expected: Vec<u32> = data
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, off)| *off)
            .collect();
        assert_eq!(loaded.offsets_for_key(key), expected);
    }
}

/// C++: `LowCardinalitySecondaryIndexTest.TestAllDataType`.
#[test]
fn all_data_types() {
    const ROWS: u32 = 500;
    const UNIQUE: u32 = 10;
    // kBigInt.
    let mut index = LowCardinalityIndex::new();
    index.insert_data(cyclic_i64(ROWS, UNIQUE));
    assert_eq!(index.unique_key_count(), 10);
    // kDouble.
    let mut index = LowCardinalityIndex::new();
    index.insert_data((0..ROWS).map(|i| (ordered_f64(f64::from(i % UNIQUE)), i)));
    assert_eq!(index.unique_key_count(), 10);
    // kDate / kTime (i32) and kDateTime / kTimestamp (i64).
    for _ in 0..4 {
        let mut index = LowCardinalityIndex::new();
        index.insert_data(cyclic_i64(ROWS, UNIQUE));
        assert_eq!(index.unique_key_count(), 10);
    }
}

/// C++: `HighCardinalitySecondaryIndexTest.TestSaveLoadHighCardinality`.
#[test]
fn save_load_high_cardinality() {
    const ROWS: u32 = 10;
    const UNIQUE: u32 = 5;
    let data = cyclic_i64(ROWS, UNIQUE);
    let mut index = HighCardinalityIndex::new();
    index.insert_data(data.clone());
    let key_count = index.unique_key_count();
    assert_eq!(key_count, 0);
    assert_eq!(index.row_count(), ROWS as usize);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test001.idx");
    index.save(&path).unwrap();
    let loaded = HighCardinalityIndex::load(&path).unwrap();
    // `EXPECT_EQ(key_count, index2->GetUniqueKeyCount())`.
    assert_eq!(key_count, loaded.unique_key_count());
    assert_eq!(loaded.unique_key_count(), 0);
    assert_eq!(loaded.row_count(), ROWS as usize);
    // Every key/offset pair survives the save/load round trip in order.
    let mut expected = data.clone();
    expected.sort_unstable_by_key(|(key, _)| *key);
    for i in 0..UNIQUE {
        let key = ordered_i64(i64::from(i));
        let want: Vec<u32> = expected
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, off)| *off)
            .collect();
        let got = loaded.lookup(key);
        assert_eq!(got, want, "key {i}");
        assert!(got.windows(2).all(|w| w[0] < w[1]), "offsets ascend");
    }
    assert_eq!(loaded.lookup(ordered_i64(1)), vec![1, 6]);
}

/// C++: `HighCardinalitySecondaryIndexTest.TestTxn` — the index half: the
/// reference creates the table/index through a transaction (covered by the
/// catalog tests) and then only exercises `InsertData`.
#[test]
fn txn_insert_data() {
    const ROWS: u32 = 10;
    const UNIQUE: u32 = 5;
    let mut index = HighCardinalityIndex::new();
    index.insert_data(cyclic_i64(ROWS, UNIQUE));
    assert_eq!(index.row_count(), ROWS as usize);
    assert_eq!(index.unique_key_count(), 0);
}
