use super::*;
use std::sync::Mutex;

/// The slot is process-wide, so a test that installs a backend has to put
/// the local one back - and tests must not overlap.
static LOCK: Mutex<()> = Mutex::new(());

fn manager(root: &Path) -> Arc<PersistenceManager> {
    let workspace = root.join("persistence");
    Arc::new(
        PersistenceManager::new(&workspace, root.join("data"), 1 << 20)
            .expect("persistence manager"),
    )
}

/// A persisted chunk is readable through the object even after the local
/// copy is gone - that is what makes an object-storage profile work at all.
#[test]
fn a_persisted_chunk_is_readable_without_its_local_copy() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let store = PersistentChunkStore::new(manager(root), root);
    let path = root.join("fulltext/db_tbl_idx/ft_0000000000000000.dic");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    store.write(&path, b"dictionary bytes").unwrap();
    // The object exists and the mapping names it.
    assert!(store
        .manager
        .lookup_key("fulltext/db_tbl_idx/ft_0000000000000000.dic")
        .is_some());

    std::fs::remove_file(&path).unwrap();
    assert_eq!(store.read(&path).unwrap(), b"dictionary bytes");
    let mapped = store.open(&path).unwrap();
    assert_eq!(&mapped[..], b"dictionary bytes");
}

/// The streamed form publishes exactly like the buffered one: one object of
/// its own, readable after the cache is gone, byte for byte.
///
/// This is the path a spann chunk takes (`writer::write_to`): the producer
/// streams because the chunk is tens of MB, and the object has to come out
/// the same anyway.
#[test]
fn a_streamed_write_is_published_and_readable_without_its_local_copy() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let store = PersistentChunkStore::new(manager(root), root);
    let path = root.join("data/db_1/tbl_2/idx_3/seg_0/chunk_0.idx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let len = store
        .write_streaming(&path, true, &mut |sink| {
            sink.write_all(&bytes[..2048])?;
            sink.write_all(&bytes[2048..])
        })
        .unwrap();
    assert_eq!(len as usize, bytes.len());
    // The cache holds it, and the object is a dedicated one (offset 0).
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let addr = store
        .manager
        .lookup_key("db_1/tbl_2/idx_3/seg_0/chunk_0.idx")
        .expect("streamed write must publish an object");
    assert_eq!(addr.part_offset, 0);
    assert_eq!(addr.part_size, bytes.len());

    std::fs::remove_file(&path).unwrap();
    assert_eq!(store.read(&path).unwrap(), bytes);
}

/// A spann chunk written by `writer::write_to` is an object: the mapped
/// reader answers from it after the cache is gone.
///
/// The chunk writer used to `File::create` straight into the cache, so on a
/// persistence profile the file a catalog record names was never published
/// and a wiped cache lost the index.
#[test]
fn a_spann_chunk_written_through_the_store_survives_a_wiped_cache() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install_chunk_store(Arc::new(PersistentChunkStore::new(manager(root), root)));
    let rows: Vec<(u64, Vec<f32>)> = (0..120u64)
        .map(|i| {
            (
                i,
                (0..8)
                    .map(|d| ((i * 7 + d * 3) % 23) as f32 - 11.0)
                    .collect(),
            )
        })
        .collect();
    let opts = index::spann::Options {
        max_partition_size: 32,
        ..Default::default()
    };
    let index = index::spann::SpannIndex::build(rows, opts.clone()).unwrap();
    let path = root.join("data/db_1/tbl_2/idx_3/seg_0/chunk_0.idx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let len = crate::knn_index::spann::write_to(&index, &path, 0).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    assert!(
        chunk_store().read(&path).is_ok(),
        "the chunk must be published as an object"
    );

    // Wipe the cache exactly as a fresh container would.
    std::fs::remove_file(&path).unwrap();
    let reopened = crate::knn_index::spann::FileIndex::open(&path, &opts).unwrap();
    assert_eq!(reopened.len(), index.len());
    let header = crate::knn_index::spann::read_header(&path).unwrap();
    assert_eq!(header.segment, 0);
    // The shared slot is process-wide; put the local backend back so this
    // test cannot redirect another one's writes.
    install_chunk_store(Arc::new(LocalChunkStore));
}

/// A file below `data/` uses the reference's key (`RemovePrefix`), so a
/// directory the port persisted is the directory the reference expects.
#[test]
fn a_data_file_uses_the_reference_key() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let store = PersistentChunkStore::new(manager(root), root);
    let path = root.join("data/db_1/tbl_2/idx_3/seg_0/ft_0000000000000000.len");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    store.write(&path, &8u32.to_le_bytes()).unwrap();
    assert!(store
        .manager
        .lookup_key("db_1/tbl_2/idx_3/seg_0/ft_0000000000000000.len")
        .is_some());
}

/// `write_dedicated` is the reference's `try_compose = false` (one object per
/// chunk file); `write` is its default (parts of one bounded object).
#[test]
fn a_dedicated_write_gets_an_object_of_its_own() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let store = PersistentChunkStore::new(manager(root), root);
    let dir = root.join("fulltext/db_tbl_idx");
    std::fs::create_dir_all(&dir).unwrap();
    store.write_dedicated(&dir.join("a.dic"), b"chunk").unwrap();
    store.write_dedicated(&dir.join("a.pos"), b"chunk").unwrap();
    let first = store
        .manager
        .lookup_key("fulltext/db_tbl_idx/a.dic")
        .unwrap();
    let second = store
        .manager
        .lookup_key("fulltext/db_tbl_idx/a.pos")
        .unwrap();
    assert_ne!(first.obj_key, second.obj_key, "one object per chunk file");
    assert_eq!(first.part_offset, 0);
    assert_eq!(second.part_offset, 0);

    // The composed path shares the current object.
    store.write(&dir.join("b.col"), b"block").unwrap();
    store.write(&dir.join("c.col"), b"block").unwrap();
    let b = store
        .manager
        .lookup_key("fulltext/db_tbl_idx/b.col")
        .unwrap();
    let c = store
        .manager
        .lookup_key("fulltext/db_tbl_idx/c.col")
        .unwrap();
    assert_eq!(b.obj_key, c.obj_key, "composed into the current object");
    assert!(c.part_offset >= b.part_offset + b.part_size);
}

/// Removing a tree forgets the parts, so the objects do not keep bytes
/// alive that nothing names any more.
#[test]
fn removing_a_tree_forgets_its_parts() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let store = PersistentChunkStore::new(manager(root), root);
    let dir = root.join("fulltext/db_tbl_idx");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["a.dic", "a.pos", "a.len"] {
        store.write(&dir.join(name), b"x").unwrap();
    }
    assert_eq!(store.manager.keys_under("fulltext/db_tbl_idx/").len(), 3);
    assert!(store.remove_persisted_page(&dir, 2).unwrap());
    assert_eq!(store.manager.keys_under("fulltext/db_tbl_idx/").len(), 1);
    store.remove_tree(&dir).unwrap();
    assert!(store.manager.keys_under("fulltext/db_tbl_idx/").is_empty());
    assert!(!dir.exists());
}

/// The installed store is what `format::write_synced` and
/// `MappedFile::open` go through; the local backend keeps the old
/// behaviour, and installing a persistent one routes both.
#[test]
fn the_installed_store_owns_writes_and_mappings() {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install_chunk_store(Arc::new(PersistentChunkStore::new(manager(root), root)));
    let path = root.join("data/db_1/tbl_2/idx_3/seg_0/blob");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    crate::format::write_synced(&path, b"through the store").unwrap();
    let mapped = MappedFile::open(&path).unwrap();
    assert_eq!(&mapped[..], b"through the store");
    install_local_chunk_store();
    // And the local backend forgets nothing it never recorded.
    crate::format::write_synced(&path, b"local").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"local");
}
