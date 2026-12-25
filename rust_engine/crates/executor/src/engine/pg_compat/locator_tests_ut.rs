use super::*;

#[tokio::test]
async fn a_located_update_bypasses_in_place_patch_and_stales_the_locator() {
    let dir = tempfile::tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let meta = e.table_meta("t").unwrap();
    let table_oid = relation_oid(&e, "t", &meta).unwrap();
    let read_ts = e.current_ts() + 1;
    let locator = RowLocator {
        table_oid,
        tid: tuple_id(0).unwrap(),
        xmin: RowVersions::new(&e, "t", meta.id, read_ts).xmin(0).unwrap(),
    };
    let values = || async {
        let mut out: Vec<String> = e
            .fetch_rows("t")
            .await
            .unwrap()
            .into_iter()
            .map(|row| format!("{}|{}", row[0].to_slt_string(), row[1].to_slt_string()))
            .collect();
        out.sort();
        out
    };

    scope(locator, async {
        e.execute("UPDATE t SET a = 99 WHERE id = 1;")
            .await
            .unwrap();
    })
    .await;
    assert_eq!(e.patch_cell_count("t"), 0, "located UPDATE must not patch");
    assert_eq!(values().await, vec!["1|99", "2|20"]);

    // The old locator pointed at the old sequence; delete+append changed
    // it, so repeating the write with the stale locator matches no rows.
    scope(locator, async {
        e.execute("UPDATE t SET a = 111 WHERE id = 1;")
            .await
            .unwrap();
    })
    .await;
    assert_eq!(values().await, vec!["1|99", "2|20"]);

    // An ordinary sparse UPDATE must also stale a locator issued before
    // its patch, even though the row id and block version stay put.
    // The located UPDATE used delete+append; flush so its new row is a
    // patchable block row before issuing a fresh locator.
    e.flush().await.unwrap();
    let seq = e
        .fetch_rows_with_ids("t")
        .await
        .unwrap()
        .into_iter()
        .find(|(_, row)| row[0] == Value::Int(1))
        .map(|(seq, _)| seq)
        .unwrap();
    let tid = tuple_id(seq).unwrap();
    let fresh_ts = e.current_ts() + 1;
    let pre_patch_xmin = RowVersions::new(&e, "t", meta.id, fresh_ts)
        .xmin(seq)
        .unwrap();
    let pre_patch_locator = RowLocator {
        table_oid,
        tid,
        xmin: pre_patch_xmin,
    };
    e.execute("UPDATE t SET a = 100 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    scope(pre_patch_locator, async {
        e.execute("UPDATE t SET a = 111 WHERE id = 1;")
            .await
            .unwrap();
    })
    .await;
    assert_eq!(values().await, vec!["1|100", "2|20"]);

    // A locator issued after the patch is valid while its row id and
    // revision stay put, but a pre-patch locator must remain stale after
    // the journal cell is folded into the block file and the engine is
    // reopened (the revision is persisted with the table).
    let post_patch_locator = RowLocator {
        table_oid,
        tid,
        xmin: RowVersions::new(&e, "t", meta.id, e.current_ts() + 1)
            .xmin(seq)
            .unwrap(),
    };
    assert_ne!(post_patch_locator.xmin, pre_patch_locator.xmin);
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    drop(e);

    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    let values = || async {
        let mut out: Vec<String> = e
            .fetch_rows("t")
            .await
            .unwrap()
            .into_iter()
            .map(|row| format!("{}|{}", row[0].to_slt_string(), row[1].to_slt_string()))
            .collect();
        out.sort();
        out
    };
    scope(pre_patch_locator, async {
        e.execute("UPDATE t SET a = 222 WHERE id = 1;")
            .await
            .unwrap();
    })
    .await;
    assert_eq!(
        values().await,
        vec!["1|100", "2|20"],
        "a pre-patch locator must stay stale after folding and reopen"
    );
    scope(post_patch_locator, async {
        e.execute("UPDATE t SET a = 105 WHERE id = 1;")
            .await
            .unwrap();
    })
    .await;
    assert_eq!(values().await, vec!["1|105", "2|20"]);
}
