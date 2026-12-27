use super::*;
use storage::{WalCmd, WalManager};

#[tokio::test]
async fn postgres_update_refuses_a_stale_column_layout_before_wal_submission() {
    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let directory = tempfile::Builder::new()
        .prefix("pg-stale-update-")
        .tempdir_in(scratch)
        .unwrap();
    let engine = Arc::new(
        Engine::open_async(directory.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE shape (unused INT, id INT, src INT, dst INT); INSERT INTO shape VALUES (9, 1, 10, 100)").await.unwrap();
    let session = engine.open_session("default_db");
    let sql = "UPDATE shape SET dst = src + 1 WHERE id = 1";
    let connection = ConnectionInfo::new(
        "127.0.0.1:5432".parse().unwrap(),
        1,
        String::new(),
        "postgres".into(),
    )
    .with_autocommit_writes(true);
    let prepared = engine
        .prepare_postgres(session, sql.to_owned(), &[], Some(&connection))
        .await
        .unwrap();
    let relations = engine
        .postgres_relations(
            session,
            prepared.statement.as_deref().unwrap(),
            Some(&connection),
        )
        .await
        .unwrap();

    engine
        .execute("ALTER TABLE shape DROP COLUMN unused")
        .await
        .unwrap();
    let wal = directory.path().join("wal/wal.log");
    let entries = WalManager::read_all(&wal).await.unwrap().len();
    let stale = UpdateExpressions {
        assignments: Vec::new(),
        relations,
        database: "default_db".into(),
        connection: Some(connection.clone()),
        parameter_types: Vec::new(),
        parameters: Vec::new(),
        materialization: RefCell::new(Materialization::new(EXECUTION_BYTES)),
    };
    let result = PG_UPDATE_EXPRESSIONS
        .scope(stale, engine.execute(sql))
        .await;
    assert!(matches!(result, Err(common::Error::TxnConflictNoRetry(_))));
    assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), entries);
    assert_eq!(
        engine.execute("SELECT dst FROM shape").await.unwrap()[0].rows_text(),
        [["100"]]
    );

    engine
        .execute_postgres_write(session, &prepared, &[], Some(&connection))
        .await
        .unwrap();
    assert_eq!(
        engine.execute("SELECT dst FROM shape").await.unwrap()[0].rows_text(),
        [["11"]]
    );
}

#[tokio::test]
async fn each_postgres_write_statement_has_its_own_wal_entry() {
    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("pg-statement-wal-")
        .tempdir_in(scratch)
        .unwrap();
    let wal = dir.path().join("wal/wal.log");

    {
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE sample (id INT, note VARCHAR NOT NULL)")
            .await
            .unwrap();
        let session = engine.open_session("default_db");
        let connection = ConnectionInfo::new(
            "127.0.0.1:5432".parse().unwrap(),
            1,
            String::new(),
            "postgres".into(),
        )
        .with_autocommit_writes(true);
        let write = async |sql: &str| {
            let prepared = engine
                .prepare_postgres(session, sql.to_owned(), &[], Some(&connection))
                .await?;
            engine
                .execute_postgres_write(session, &prepared, &[], Some(&connection))
                .await
        };

        let start = WalManager::read_all(&wal).await.unwrap().len();
        assert!(matches!(
            write("INSERT INTO sample VALUES (1, 'a'), (2, 'b')")
                .await
                .unwrap(),
            QueryResult::Inserted { count: 2 }
        ));
        let after_insert = WalManager::read_all(&wal).await.unwrap();
        let [insert] = &after_insert[start..] else {
            panic!("expected one INSERT WAL entry");
        };
        assert!(
            matches!(insert.cmds.as_slice(), [WalCmd::Append { row_ranges, .. }] if row_ranges.iter().map(|(_, n)| n).sum::<u64>() == 2)
        );

        let overflow = write("UPDATE sample SET id = id + 2147483646 WHERE id <= 2")
            .await
            .unwrap_err();
        assert_eq!(overflow.code, "22003");
        assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), start + 1);

        assert!(matches!(
            write("UPDATE sample SET id = id + 10 WHERE id <= 2")
                .await
                .unwrap(),
            QueryResult::Updated { count: 2 }
        ));
        let after_update = WalManager::read_all(&wal).await.unwrap();
        let [insert, update] = &after_update[start..] else {
            panic!("expected separate INSERT and UPDATE WAL entries");
        };
        assert_ne!(insert.txn_id, update.txn_id);
        assert!(insert.commit_ts < update.commit_ts);
        assert!(
            matches!(update.cmds.as_slice(), [WalCmd::Delete { row_ids, .. }, WalCmd::Append { row_ranges, .. }]
                if row_ids.len() == 2 && row_ranges.iter().map(|(_, n)| n).sum::<u64>() == 2)
        );

        assert!(write("INSERT INTO sample VALUES (90, 'c'), (91, NULL)")
            .await
            .is_err());
        assert_eq!(WalManager::read_all(&wal).await.unwrap().len(), start + 2);
        assert_eq!(engine.row_count("sample").unwrap(), 2);
    }

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let result = reopened
        .execute("SELECT id FROM sample ORDER BY id")
        .await
        .unwrap();
    let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
        panic!("expected rows after reopening");
    };
    assert_eq!(
        rows.rows(),
        vec![vec![Value::Int(11)], vec![Value::Int(12)]]
    );
}
