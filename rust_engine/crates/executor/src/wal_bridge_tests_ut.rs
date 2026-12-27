use super::*;

// The exact JSON the port writes for `tt(id int, name varchar, v
// vector,4,float, sp sparse,8,float,int, sc float, b bool)`.
const RECORDS: &[&str] = &[
    r#"{"column_id":0,"column_name":"id","column_type":{"data_type":3},"default":{"type":4}}"#,
    r#"{"column_id":1,"column_name":"name","column_type":{"data_type":9},"default":{"type":4}}"#,
    r#"{"column_id":2,"column_name":"v","column_type":{"data_type":23,"type_info":{"dimension":4,"embedding_type":5}},"default":{"type":4}}"#,
    r#"{"column_id":3,"column_name":"sp","column_type":{"data_type":30,"type_info":{"data_type":5,"dimension":8,"index_type":3,"sort":0}},"default":{"type":4}}"#,
    r#"{"column_id":4,"column_name":"sc","column_type":{"data_type":7},"default":{"type":4}}"#,
    r#"{"column_id":5,"column_name":"b","column_type":{"data_type":0},"default":{"type":4}}"#,
];

#[test]
fn maps_the_port_catalog_records_to_a_table_def() {
    let cols: Vec<ColumnRecord> = RECORDS
        .iter()
        .map(|s| ColumnRecord::from_json(s).unwrap())
        .collect();
    let td = table_def_from_columns("default_db", "tt", &cols);
    assert_eq!(td.table_name, "tt");
    let kinds: Vec<_> = td
        .columns
        .iter()
        .map(|c| c.column_type.logical_type)
        .collect();
    assert_eq!(
        kinds,
        vec![
            LogicalType::Integer,
            LogicalType::Varchar,
            LogicalType::Embedding,
            LogicalType::Sparse,
            LogicalType::Float,
            LogicalType::Boolean,
        ]
    );
    assert_eq!(
        td.columns[2].column_type.type_info,
        TypeInfo::Embedding {
            element_type: EmbeddingDataType::Float,
            dimension: 4
        }
    );
    assert_eq!(
        td.columns[3].column_type.type_info,
        TypeInfo::Sparse {
            data_type: EmbeddingDataType::Float,
            index_type: EmbeddingDataType::Int32,
            dimension: 8,
            store_type: SparseStoreType::Sort
        }
    );
}

#[test]
fn array_type_conversion_preserves_nested_and_parameterized_elements() {
    let cases = [
        (
            "ARRAY(INT)",
            DataType {
                logical_type: LogicalType::Array,
                type_info: TypeInfo::Array(Box::new(DataType::new(LogicalType::Integer))),
            },
        ),
        (
            "ARRAY(ARRAY(INT))",
            DataType {
                logical_type: LogicalType::Array,
                type_info: TypeInfo::Array(Box::new(DataType {
                    logical_type: LogicalType::Array,
                    type_info: TypeInfo::Array(Box::new(DataType::new(LogicalType::Integer))),
                })),
            },
        ),
        (
            "ARRAY(DECIMAL(10,2))",
            DataType {
                logical_type: LogicalType::Array,
                type_info: TypeInfo::Array(Box::new(DataType {
                    logical_type: LogicalType::Decimal,
                    type_info: TypeInfo::Decimal {
                        precision: 10,
                        scale: 2,
                    },
                })),
            },
        ),
        (
            "ARRAY(EMBEDDING(FLOAT,4))",
            DataType {
                logical_type: LogicalType::Array,
                type_info: TypeInfo::Array(Box::new(DataType {
                    logical_type: LogicalType::Embedding,
                    type_info: TypeInfo::Embedding {
                        element_type: EmbeddingDataType::Float,
                        dimension: 4,
                    },
                })),
            },
        ),
    ];
    for (text, expected) in cases {
        let dt = data_type_of_text(text).unwrap_or_else(|| panic!("catalog type for {text}"));
        assert_eq!(dt, expected, "catalog -> WAL type for {text}");
    }
}

#[test]
fn array_create_table_wal_roundtrips_element_types() {
    let records = [
        r#"{"column_id":0,"column_name":"a0","column_type":{"data_type":15,"type_info":{"data_type":3}},"default":{"type":4}}"#,
        r#"{"column_id":1,"column_name":"a1","column_type":{"data_type":15,"type_info":{"data_type":15,"type_info":{"data_type":3}}},"default":{"type":4}}"#,
        r#"{"column_id":2,"column_name":"a2","column_type":{"data_type":15,"type_info":{"data_type":6,"type_info":{"precision":10,"scale":2}}},"default":{"type":4}}"#,
        r#"{"column_id":3,"column_name":"a3","column_type":{"data_type":15,"type_info":{"data_type":23,"type_info":{"dimension":4,"embedding_type":5}}},"default":{"type":4}}"#,
    ];
    let cols: Vec<ColumnRecord> = records
        .iter()
        .map(|s| ColumnRecord::from_json(s).unwrap())
        .collect();
    let td = table_def_from_columns("default_db", "arr", &cols);
    let cmd = WalCmd::CreateTable {
        db_name: "default_db".into(),
        db_id: "1".into(),
        table_id: "0".into(),
        table_def: td,
    };
    let entry = storage::WalEntry::new(1, 8, vec![cmd]);
    let mut bytes = Vec::new();
    entry.write_adv(&mut bytes);
    let (decoded, used) =
        storage::WalEntry::read_adv(&bytes).expect("ARRAY CreateTable WAL decodes");
    assert_eq!(used, bytes.len());
    assert_eq!(decoded, entry);
}

#[test]
fn array_type_with_missing_or_invalid_element_is_not_defaulted() {
    for text in [
        r#"{"data_type":15}"#,
        r#"{"data_type":15,"type_info":{"data_type":999}}"#,
    ] {
        let doc = parse(text).unwrap();
        let dt = data_type_from_json(Some(&doc));
        assert_eq!(dt.logical_type, LogicalType::Array);
        assert_eq!(
            dt.type_info,
            TypeInfo::Array(Box::new(DataType::new(LogicalType::Invalid))),
            "missing/invalid element type must stay Invalid: {text}"
        );
    }
}

#[test]
fn maps_the_port_index_record_to_an_index_base() {
    use storage::wal::index_def::IndexType;
    let text = r#"{"cardinality":"high","column_names":["name"],"file_name":"ix_sec","index_comment":"","index_name":"sec","index_type":"SECONDARY","is_json_index":false}"#;
    let d = index_def_from_json(text).unwrap();
    match d {
        storage::wal::index_def::IndexDef::Secondary { base, .. } => {
            assert_eq!(base.index_type, IndexType::Secondary);
            assert_eq!(base.index_name, "sec");
            assert_eq!(base.file_name, "ix_sec");
            assert_eq!(base.column_names, vec!["name".to_string()]);
        }
        other => panic!("expected Secondary, got {other:?}"),
    }
}

/// `IndexHnsw::Serialize`'s record carries `encode_type`, `build_type` and
/// the optional `lsg_config` text, and `index_options` has to turn all
/// three back into the catalogue options a replayed `CREATE INDEX` would
/// have written - otherwise the recovered index comes back as
/// `plain + plain` with no LSG config.
#[test]
fn round_trips_the_hnsw_options_through_a_wal_replay() {
    use storage::wal::index_def::{HnswBuildType, HnswEncodeType, IndexDef, MetricType};
    // The exact text the port's catalogue writes for
    // `USING HNSW WITH (M=16, ef_construction=200, encode=lvq,
    //  build_type='lsg', lsg_config='sample_raito=0.25,ls_k=7,alpha=0.5')`.
    let text = r#"{"M":16,"block_size":8192,"build_type":"lsg","column_names":["v"],"ef_construction":200,"encode_type":"lvq","file_name":"t_i","index_comment":"","index_name":"i","index_type":"HNSW","lsg_config":"sample_raito=0.25,ls_k=7,alpha=0.5","metric_type":"l2"}"#;
    let def = index_def_from_json(text).expect("hnsw record");
    match &def {
        IndexDef::Hnsw {
            encode_type,
            build_type,
            lsg,
            ..
        } => {
            assert_eq!(*encode_type, HnswEncodeType::Lvq);
            assert_eq!(*build_type, HnswBuildType::Lsg);
            assert_eq!(
                *lsg,
                Some(index::lsg::LsgConfig {
                    sample_ratio: 0.25,
                    ls_k: 7,
                    alpha: 0.5
                })
            );
        }
        other => panic!("expected Hnsw, got {other:?}"),
    }
    let value = wal_index_def_value(&def);
    let text = |key: &str| {
        value.extra.iter().find_map(|(k, v)| match (k.as_str(), v) {
            (k, Json::Str(s)) if k == key => Some(s.clone()),
            _ => None,
        })
    };
    assert_eq!(text("encode_type").as_deref(), Some("lvq"));
    assert_eq!(text("build_type").as_deref(), Some("lsg"));
    assert_eq!(text("metric_type").as_deref(), Some("l2"));
    // The spelling the reference re-reads is `sample_raito`.
    assert_eq!(
        text("lsg_config").as_deref(),
        Some("sample_raito = 0.25, ls_k = 7, alpha = 0.5")
    );

    // A plain index has no `lsg_config` field at all, and the replay must
    // not invent one.
    let plain = r#"{"M":16,"block_size":8192,"build_type":"plain","column_names":["v"],"ef_construction":20,"encode_type":"plain","file_name":"t_p","index_comment":"","index_name":"p","index_type":"HNSW","metric_type":"cosine"}"#;
    let def = index_def_from_json(plain).expect("plain hnsw record");
    assert!(matches!(
        def,
        IndexDef::Hnsw {
            metric_type: MetricType::Cosine,
            lsg: None,
            ..
        }
    ));
    let value = wal_index_def_value(&def);
    let text = |key: &str| {
        value.extra.iter().find_map(|(k, v)| match (k.as_str(), v) {
            (k, Json::Str(s)) if k == key => Some(s.clone()),
            _ => None,
        })
    };
    assert_eq!(text("encode_type").as_deref(), Some("plain"));
    assert!(value.extra.iter().all(|(k, _)| k != "lsg_config"));
}

/// Replaying `a -> b`, `DROP b`, `CREATE a` must use each frame's recorded ids
/// and create ts: an old rename marker must not hide the recreated table and an
/// old `CREATE INDEX` must not attach its index to it.
#[tokio::test]
async fn replay_rename_and_drop_do_not_hide_a_recreated_table() {
    use crate::engine::{Engine, EngineOptions};
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = Engine::open_async(dir.path(), EngineOptions::default())
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE a (id INT, name VARCHAR);",
            "CREATE INDEX idx_a ON a (id) USING SECONDARY;",
            "ALTER TABLE a RENAME TO b;",
            "DROP TABLE b;",
            "CREATE TABLE a (id INT);",
        ] {
            engine.execute(sql).await.unwrap();
        }
    }
    let engine = Engine::open_async(dir.path(), EngineOptions::default())
        .await
        .unwrap();
    let meta = engine
        .catalog()
        .get_table_by_name("default_db.a")
        .unwrap()
        .expect("recreated table survives replay");
    assert_eq!(meta.columns, vec!["id"]);
    assert!(engine
        .catalog()
        .index_by_name("default_db.a", "idx_a")
        .unwrap()
        .is_none());
}

/// A drop replayed again (a crash after the replay, before the checkpoint
/// that moves the floor past it) still drops only the table it names, here
/// under a new id after a restore: each replay takes `t2`'s re-created
/// index and leaves `t1`'s.
#[tokio::test]
async fn an_index_drop_replayed_again_drops_from_its_table_only() {
    use crate::engine::{Engine, EngineOptions};
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), EngineOptions::default())
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
        "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
        "CREATE INDEX ft ON t1 (doc) USING FULLTEXT;",
        "CREATE INDEX ft ON t2 (doc) USING FULLTEXT;",
        "DROP INDEX ft ON t2;",
    ] {
        engine.execute(sql).await.unwrap();
    }
    let marker = engine.catalog().store().scan_prefix(b"drop|idx|").unwrap();
    let [(key, ts)] = marker.as_slice() else {
        panic!("one index drop marker: {marker:?}");
    };
    let commit_ts: u64 = String::from_utf8_lossy(ts).parse().unwrap();
    let cmd = Engine::drop_index_command("default_db.t2", "ft", &[(key.clone(), Some(ts.clone()))])
        .unwrap();
    for sql in [
        "CREATE SNAPSHOT s ON TABLE default_db.t2;",
        "DROP TABLE t2;",
        "RESTORE TABLE SNAPSHOT s;",
    ] {
        engine.execute(sql).await.unwrap();
    }
    for replay in 1..=2 {
        // What the replayed `CREATE INDEX` does before each replayed drop.
        engine
            .execute("CREATE INDEX ft ON t2 (doc) USING FULLTEXT;")
            .await
            .unwrap();
        replay_async(&engine, &cmd, commit_ts).await.unwrap();
        let index = |table: &str| engine.catalog().index_by_name(table, "ft").unwrap();
        assert!(index("default_db.t2").is_none(), "t2.ft, replay {replay}");
        assert!(index("default_db.t1").is_some(), "t1.ft, replay {replay}");
    }
}

/// `ALTER INDEX … WITH (compress_to_rabitq)` rewrites the record's
/// `encode_type`; that is what makes a re-optimised index come back
/// compressed after a restart.
#[tokio::test]
async fn alter_index_replay_rewrites_the_encode_type() {
    use crate::engine::{Engine, EngineOptions};
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), EngineOptions::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t1(c1 INT, c2 EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    engine
        .execute(
            "CREATE INDEX idx1 ON t1 (c2) USING HNSW WITH (M=16, ef_construction=200, metric=l2);",
        )
        .await
        .unwrap();
    let before = engine
        .catalog()
        .index_by_name("default_db.t1", "idx1")
        .unwrap()
        .expect("index exists");
    let encode = |opts: &[(String, String)]| -> String {
        opts.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ENCODE"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(encode(&before.options), "plain");

    let cmd = storage::WalCmd::AlterIndex {
        db_name: "default_db".into(),
        db_id: engine.database_id_of("default_db.t1").to_string(),
        table_name: "t1".into(),
        table_id: before.id.to_string(),
        index_name: "idx1".into(),
        index_id: before.id.to_string(),
        params: vec![("compress_to_rabitq".into(), String::new())],
    };
    replay_async(&engine, &cmd, 100).await.unwrap();

    let after = engine
        .catalog()
        .index_by_name("default_db.t1", "idx1")
        .unwrap()
        .expect("index still exists");
    assert_eq!(
        encode(&after.options),
        "rabitq",
        "the replayed ALTER INDEX did not reach the record: {:?}",
        after.options
    );

    // `lvq_avg` alone does not change the record, and an already
    // compressed index is left alone (the reference logs "Not
    // implemented" and keeps the record).
    replay_async(
        &engine,
        &storage::WalCmd::AlterIndex {
            db_name: "default_db".into(),
            db_id: engine.database_id_of("default_db.t1").to_string(),
            table_name: "t1".into(),
            table_id: before.id.to_string(),
            index_name: "idx1".into(),
            index_id: before.id.to_string(),
            params: vec![("lvq_avg".into(), String::new())],
        },
        101,
    )
    .await
    .unwrap();
    let unchanged = engine
        .catalog()
        .index_by_name("default_db.t1", "idx1")
        .unwrap()
        .expect("index still exists");
    assert_eq!(encode(&unchanged.options), "rabitq");
}
