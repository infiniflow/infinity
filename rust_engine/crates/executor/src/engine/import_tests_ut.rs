use super::*;

#[tokio::test]
async fn a_reused_import_id_discards_partial_blocks_before_staging() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let txn = engine.txn.begin();
    let stale = engine
        .import_staging_root(txn.id)
        .join("db_1/tbl_0/seg_0/blk_0");
    tokio::fs::create_dir_all(&stale).await.unwrap();
    tokio::fs::write(stale.join(".0.col.tmp"), b"partial")
        .await
        .unwrap();
    let _staging = engine.stage_import("default_db.t", txn.id).await.unwrap();
    assert!(!tokio::fs::try_exists(stale).await.unwrap());
}

#[tokio::test]
async fn copy_publishes_its_extent_past_an_unstamped_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE copy_checkpoint (id INT);")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO copy_checkpoint VALUES (1);")
        .await
        .unwrap();
    engine.flush().await.unwrap();
    let table = "default_db.copy_checkpoint";
    // A prior append reservation may outlive its request. COPY's fresh
    // segment needs its own versions even when the checkpoint's prefix
    // ends at that unstamped entry.
    engine.reserve_rows(table, 1, false).await.unwrap();
    let txn = engine.txn.begin();
    let mut staging = engine.stage_import(table, txn.id).await.unwrap();
    engine
        .stage_import_batch(
            table,
            &[vec![Literal::Int(2)]],
            &[],
            &["INT".into()],
            &mut staging,
        )
        .await
        .unwrap();

    assert!(engine.mirror_dirty(table));
    engine.flush().await.unwrap();
    assert!(!engine.mirror_dirty(table));

    engine
        .finish_copy_staging(txn, Ok(()), staging)
        .await
        .unwrap();
    assert_eq!(engine.row_count(table).unwrap(), 2);
    assert_eq!(engine.visible_block_ids(table).len(), 2);
}
