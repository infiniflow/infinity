use super::*;

#[tokio::test]
async fn cleanup_resumes_after_a_deleted_page_without_skipping_keys() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/cleanup-pages");
    tokio::fs::create_dir_all(&root).await.unwrap();
    let dir = tempfile::tempdir_in(root).unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(storage::RocksMetaStore::open(dir.path()).unwrap());
    let records: Vec<_> = (0..CleanupScan::LIMIT * 2 + 1)
        .map(|i| (format!("test|1|{i:04}").into_bytes(), vec![1]))
        .collect();
    store.atomic_write(&records).unwrap();
    store.put(b"test|10|keep", b"keep").unwrap();
    let mut scan = CleanupScan::new(&store, "test|1|");
    let page = scan.next_page().await.unwrap();
    assert_eq!(page.len(), CleanupScan::LIMIT);
    delete_keys(&store, page.into_iter().map(|(key, _)| key).collect())
        .await
        .unwrap();
    assert_eq!(
        scan.next().await.unwrap().unwrap(),
        records[CleanupScan::LIMIT]
    );
    // A retry starts at the beginning of the surviving prefix.
    purge_prefix(&store, "test|1|").await.unwrap();
    assert!(store.scan_prefix(b"test|1|").unwrap().is_empty());
    assert_eq!(store.get(b"test|10|keep").unwrap().unwrap(), b"keep");
}
