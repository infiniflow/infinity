use super::*;
use tempfile::tempdir;

#[test]
fn insert_lookup() {
    let idx = SecondaryIndex::new();
    idx.insert(b"a", 1);
    idx.insert(b"a", 2);
    idx.insert(b"b", 3);
    assert_eq!(idx.lookup(b"a"), vec![1, 2]);
    assert_eq!(idx.lookup(b"b"), vec![3]);
    assert!(idx.lookup(b"z").is_empty());
    assert_eq!(idx.key_count(), 2);
    assert_eq!(idx.row_count(), 3);
}

#[test]
fn range_scan() {
    let idx = SecondaryIndex::new();
    for (k, id) in [(b"a", 1u64), (b"b", 2), (b"c", 3), (b"d", 4)] {
        idx.insert(k, id);
    }
    let got: Vec<Vec<u8>> = idx
        .range(Some(b"b"), Some(b"c"))
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(got, vec![b"b".to_vec(), b"c".to_vec()]);
    let all = idx.range(None, None);
    assert_eq!(all.len(), 4);
}

#[test]
fn persist_and_load() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    let idx = SecondaryIndex::new();
    idx.insert(b"x", 10);
    idx.insert(b"x", 11);
    idx.insert(b"y", 12);
    idx.flush_to(&path).unwrap();

    let loaded = SecondaryIndex::load(&path).unwrap();
    assert_eq!(loaded.lookup(b"x"), vec![10, 11]);
    assert_eq!(loaded.lookup(b"y"), vec![12]);
    assert_eq!(loaded.key_count(), 2);
}

/// The walk reports every key once, in ascending key order, with all of its
/// row ids (C++ `RcuMultiMap::range` walks an ordered multimap).
#[test]
fn for_each_in_order_walks_keys_and_row_ids_once() {
    let idx = SecondaryIndex::new();
    for (k, id) in [("c", 3u64), ("a", 1), ("b", 2), ("b", 4)] {
        idx.insert(k.as_bytes(), id);
    }
    let mut seen: Vec<(String, Vec<RowID>)> = Vec::new();
    idx.for_each_in_order(|key, ids| {
        seen.push((String::from_utf8(key.to_vec()).unwrap(), ids.to_vec()))
    });
    // No sort: the walk itself is ordered.
    assert_eq!(
        seen,
        vec![
            ("a".to_string(), vec![1]),
            ("b".to_string(), vec![2, 4]),
            ("c".to_string(), vec![3]),
        ]
    );
    assert_eq!(idx.row_count(), 4);
}

/// A restricted build keeps the other segments' live tail entries.
#[test]
fn without_segment_keeps_other_segments_tail_entries() {
    let idx = SecondaryIndex::new();
    let seg1 = 1u64 << 32;
    idx.insert(b"a", 1);
    idx.insert(b"a", seg1);
    idx.insert(b"b", seg1 | 1);

    let kept = idx.without_segment(1);
    assert_eq!(kept.lookup(b"a"), vec![1]);
    assert!(kept.lookup(b"b").is_empty());
    assert_eq!(kept.row_count(), 1);
    assert_eq!(kept.segment_begin_and_count(0), Some((1, 1)));
    assert_eq!(kept.segment_begin_and_count(1), None);
}

/// Keys are order-preserving encodings, so a numeric range is a real
/// `BTreeMap::range` and not a walk that decodes every key: `10 > 9` here,
/// while their *display texts* sort the other way round.
#[test]
fn range_slices_order_preserving_keys() {
    let idx = SecondaryIndex::new();
    for value in [9u64, 10, 11] {
        idx.insert(&value.to_be_bytes(), value);
    }
    let got: Vec<u64> = idx
        .range(Some(&10u64.to_be_bytes()), Some(&11u64.to_be_bytes()))
        .into_iter()
        .map(|(key, _)| u64::from_be_bytes(key.try_into().unwrap()))
        .collect();
    assert_eq!(got, vec![10, 11], "numeric order, not text order");
    // A closed interval on both ends.
    let only_10 = idx.range(Some(&10u64.to_be_bytes()), Some(&10u64.to_be_bytes()));
    assert_eq!(only_10.len(), 1);
}

/// The tail is an `RwLock`ed map: readers do not exclude each other and a
/// writer appending a key cannot lose a concurrent reader's rows.
#[test]
fn concurrent_insert_and_read() {
    use std::sync::Arc;
    let idx = Arc::new(SecondaryIndex::new());
    let mut handles = Vec::new();
    for t in 0..4u64 {
        let idx = Arc::clone(&idx);
        handles.push(std::thread::spawn(move || {
            for i in 0..500u64 {
                idx.insert(&(t * 1000 + i).to_be_bytes(), t * 1000 + i);
            }
        }));
    }
    let reader = {
        let idx = Arc::clone(&idx);
        std::thread::spawn(move || {
            let mut seen = 0usize;
            for _ in 0..200 {
                seen += idx
                    .range(None, None)
                    .iter()
                    .map(|(_, ids)| ids.len())
                    .sum::<usize>();
            }
            seen
        })
    };
    for handle in handles {
        handle.join().unwrap();
    }
    reader.join().unwrap();
    assert_eq!(idx.row_count(), 2000);
}

/// A row written after the last fold must not be hidden by a hit in the
/// published snapshot - the reference drops it (see the type docs), and a
/// secondary index that loses rows answers a query with a wrong result.
#[test]
fn fold_keeps_rows_written_after_the_snapshot() {
    let idx = SecondaryIndex::new();
    idx.insert(b"k", 1);
    idx.fold();
    idx.insert(b"k", 2);
    assert_eq!(idx.lookup(b"k"), vec![1, 2]);
    assert_eq!(
        idx.range(Some(b"k"), Some(b"k")),
        vec![(b"k".to_vec(), vec![1, 2])]
    );
    let mut seen: Vec<(Vec<u8>, Vec<RowID>)> = Vec::new();
    idx.for_each_in_order(|key, ids| seen.push((key.to_vec(), ids.to_vec())));
    assert_eq!(seen, vec![(b"k".to_vec(), vec![1, 2])]);
}

/// The pending map is folded once it is as large as the snapshot, and the
/// fold is invisible to readers: every row stays reachable, and the
/// snapshot actually grew (otherwise the copy is repeated forever).
#[test]
fn fold_fires_once_pending_matches_the_snapshot() {
    let idx = SecondaryIndex::new();
    for i in 0..(FOLD_MIN_KEYS * 2) as u64 {
        idx.insert(&i.to_be_bytes(), i);
    }
    assert_eq!(idx.row_count(), FOLD_MIN_KEYS * 2);
    assert_eq!(idx.range(None, None).len(), FOLD_MIN_KEYS * 2);
    assert_eq!(idx.key_count(), FOLD_MIN_KEYS * 2);
    assert!(
        idx.published_keys.load(AtomicOrdering::Relaxed) >= FOLD_MIN_KEYS,
        "the snapshot should hold the first fold's keys"
    );
    // A key from the snapshot and one from the pending map read alike.
    assert_eq!(idx.lookup(&0u64.to_be_bytes()), vec![0]);
    assert_eq!(
        idx.lookup(&((FOLD_MIN_KEYS * 2 - 1) as u64).to_be_bytes()),
        vec![(FOLD_MIN_KEYS * 2 - 1) as u64]
    );
}

/// `Clone` takes a snapshot; mutating the clone leaves the original alone.
#[test]
fn clone_is_independent() {
    let idx = SecondaryIndex::new();
    idx.insert(b"a", 1);
    let copy = idx.clone();
    copy.insert(b"a", 2);
    assert_eq!(idx.lookup(b"a"), vec![1]);
    assert_eq!(copy.lookup(b"a"), vec![1, 2]);
}

#[test]
fn remove_segment_prefix_keeps_newer_rows_and_updates_bytes() {
    let idx = SecondaryIndex::new();
    let segment = 1u32;
    let base = u64::from(segment) << 32;
    for offset in 0..10u64 {
        idx.insert(b"k", base | offset);
    }
    idx.fold();
    // A row appended to the same segment after the built prefix, plus one
    // from another segment, must both survive the prefix removal.
    idx.insert(b"k", base | 10);
    idx.fold();
    idx.insert(b"k", 2u64 << 32);
    let before = idx.approx_bytes();
    idx.remove_segment_prefix(segment, 10);
    assert_eq!(idx.lookup(b"k"), vec![base | 10, (2u64 << 32)]);
    assert!(idx.approx_bytes() < before);
    idx.remove_segment_prefix(segment, 100);
    assert_eq!(idx.lookup(b"k"), vec![(2u64 << 32)]);
    idx.remove_segment_prefix(2, 100);
    assert!(idx.lookup(b"k").is_empty());
    assert_eq!(idx.row_count(), 0);
    assert_eq!(idx.approx_bytes(), 0);
}
