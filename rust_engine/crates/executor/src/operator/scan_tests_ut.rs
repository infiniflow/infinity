use super::*;
use expression::Value;

async fn engine() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    (dir, engine)
}

#[tokio::test]
async fn a_values_source_hands_out_chunks_and_completes() {
    let (_dir, engine) = engine().await;
    let rows = (0..5).map(|i| vec![Value::Int(i)]).collect();
    let spec = SourceSpec::Values {
        columns: vec!["a".into()],
        rows,
    };
    let mut source = PhysicalSource::new(&engine, spec, 2);
    let mut state = SourceState::default();
    { source.next(&mut state) }.await.unwrap();
    assert_eq!(state.data_blocks.len(), 1);
    assert_eq!(state.data_blocks[0].row_count(), 2);
    assert!(!state.complete);
    { source.next(&mut state) }.await.unwrap();
    { source.next(&mut state) }.await.unwrap();
    assert_eq!(state.data_blocks[0].row_count(), 1);
    assert!(state.complete);
    assert_eq!(source.columns(), &["a".to_string()]);
}

#[tokio::test]
async fn an_empty_values_source_is_remembered_as_empty() {
    let (_dir, engine) = engine().await;
    let spec = SourceSpec::Values {
        columns: vec!["a".into()],
        rows: Vec::new(),
    };
    let mut source = PhysicalSource::new(&engine, spec, 4);
    let mut state = SourceState::default();
    { source.next(&mut state) }.await.unwrap();
    assert!(state.empty_source);
    assert!(state.complete);
    assert!(state.data_blocks.is_empty());
}

#[tokio::test]
async fn a_table_scan_reads_the_table_and_aligns_the_pruned_layout() {
    let (_dir, engine) = engine().await;
    engine
        .execute("CREATE TABLE s (a INT, b INT);")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO s VALUES (1, 10), (2, 20);")
        .await
        .unwrap();
    let scan = TableScan {
        table: "default_db.s".into(),
        columns: vec!["b".into()],
        source_columns: Some(vec!["a".into(), "b".into()]),
        override_rows: None,
        candidate: None,
        index_positions: None,
        index_columns: None,
        fulltext_index_columns: Vec::new(),
        fulltext_substring: false,
        prune: Vec::new(),
        null_probe: Vec::new(),
    };
    let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
    assert_eq!(
        { source.collect() }.await.unwrap(),
        vec![vec![Value::Int(10)], vec![Value::Int(20)]]
    );
}

#[tokio::test]
async fn an_unmatchable_scan_yields_no_row() {
    let (_dir, engine) = engine().await;
    engine.execute("CREATE TABLE s (a INT);").await.unwrap();
    engine.execute("INSERT INTO s VALUES (1);").await.unwrap();
    let scan = TableScan {
        table: "default_db.s".into(),
        columns: vec!["a".into()],
        source_columns: None,
        override_rows: Some(vec![vec![Value::Int(1)]]),
        candidate: None,
        index_positions: None,
        index_columns: None,
        fulltext_index_columns: Vec::new(),
        fulltext_substring: false,
        prune: Vec::new(),
        null_probe: Vec::new(),
    };
    let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
    source.set_unmatchable(true);
    assert!({ source.collect() }.await.unwrap().is_empty());
}

#[tokio::test]
async fn an_override_supplies_the_rows_instead_of_the_table() {
    let (_dir, engine) = engine().await;
    engine.execute("CREATE TABLE s (a INT);").await.unwrap();
    engine.execute("INSERT INTO s VALUES (1);").await.unwrap();
    let scan = TableScan {
        table: "default_db.s".into(),
        columns: vec!["a".into()],
        source_columns: None,
        override_rows: Some(vec![vec![Value::Int(42)]]),
        candidate: None,
        index_positions: None,
        index_columns: None,
        fulltext_index_columns: Vec::new(),
        fulltext_substring: false,
        prune: Vec::new(),
        null_probe: Vec::new(),
    };
    let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
    assert_eq!(
        { source.collect() }.await.unwrap(),
        vec![vec![Value::Int(42)]]
    );
}

#[tokio::test]
async fn table_scan_wanted_schema_columns_excludes_unneeded_columns() {
    let (_dir, engine) = engine().await;
    engine
        .execute("CREATE TABLE s (a INT, b INT, c VARCHAR);")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO s VALUES (1, 10, 'x'), (2, 20, 'y');")
        .await
        .unwrap();
    engine.execute("FLUSH DATA;").await.unwrap();
    let scan = TableScan {
        table: "default_db.s".into(),
        columns: vec!["b".into()],
        source_columns: Some(vec!["a".into(), "b".into(), "c".into()]),
        override_rows: None,
        candidate: None,
        index_positions: None,
        index_columns: None,
        fulltext_index_columns: Vec::new(),
        fulltext_substring: false,
        prune: Vec::new(),
        null_probe: Vec::new(),
    };
    assert_eq!(scan.wanted_schema_columns(&engine), Some(vec![1]));
    let mut source = PhysicalSource::new(&engine, SourceSpec::Table(Box::new(scan)), 8192);
    assert_eq!(
        { source.collect() }.await.unwrap(),
        vec![vec![Value::Int(10)], vec![Value::Int(20)]]
    );

    let res = engine
        .execute("SELECT b FROM s WHERE a > 1 ORDER BY b LIMIT 1;")
        .await
        .unwrap();
    match &res[0] {
        crate::QueryResult::Rows { columns, rows, .. } => {
            assert_eq!(columns, &vec!["b".to_string()]);
            assert_eq!(rows.rows(), vec![vec![Value::Int(20)]]);
        }
        other => panic!("expected rows, got {other:?}"),
    }
}
