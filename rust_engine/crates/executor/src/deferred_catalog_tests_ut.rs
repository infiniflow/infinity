use super::*;
use storage::RocksMetaStore;
use tempfile::tempdir;

fn open() -> (tempfile::TempDir, Arc<RocksMetaStore>) {
    let dir = tempdir().unwrap();
    let store = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    (dir, store)
}

/// A DDL that removes rows and adds rows is one batch, and the undo journal
/// must cover every key in it: without the `atomic_batch` forwarder the
/// wrapper fell back to the trait's per-operation default, which journals
/// the same keys but is not atomic. This asserts the observable part — the
/// whole batch is undone when the process exits before a checkpoint.
#[test]
fn atomic_batch_is_undone_by_the_journal() {
    let (dir, inner) = open();
    inner.put(b"tbl:keep", b"old").unwrap();
    inner.put(b"tbl:drop", b"gone").unwrap();
    let store = DeferredCatalogStore::new(inner.clone(), dir.path());
    store
        .atomic_batch(&[
            (b"tbl:keep".to_vec(), Some(b"new".to_vec())),
            (b"tbl:drop".to_vec(), None),
            (b"tbl:added".to_vec(), Some(b"1".to_vec())),
        ])
        .unwrap();
    assert_eq!(store.get(b"tbl:keep").unwrap(), Some(b"new".to_vec()));
    assert_eq!(store.get(b"tbl:drop").unwrap(), None);

    rollback_pending(inner.as_ref(), dir.path()).unwrap();
    assert_eq!(inner.get(b"tbl:keep").unwrap(), Some(b"old".to_vec()));
    assert_eq!(inner.get(b"tbl:drop").unwrap(), Some(b"gone".to_vec()));
    assert_eq!(inner.get(b"tbl:added").unwrap(), None);
}

/// The checkpoint is the durability point: a flush makes the batch survive
/// the next open, because it removes the undo journal.
#[test]
fn a_checkpoint_keeps_the_batch() {
    let (dir, inner) = open();
    inner.put(b"tbl:keep", b"old").unwrap();
    let store = DeferredCatalogStore::new(inner.clone(), dir.path());
    store
        .atomic_batch(&[(b"tbl:keep".to_vec(), Some(b"new".to_vec()))])
        .unwrap();
    store.flush().unwrap();
    assert!(!dir.path().join(JOURNAL_FILE).exists());

    rollback_pending(inner.as_ref(), dir.path()).unwrap();
    assert_eq!(inner.get(b"tbl:keep").unwrap(), Some(b"new".to_vec()));
}
