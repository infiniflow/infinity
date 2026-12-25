use super::*;
use std::sync::Arc;
use storage::RocksMetaStore;

/// An IVF record has to survive a reload: `index_meta_of` expands the
/// nested `ivf_option` back into the options `index_def_for` reads, so a
/// reopened directory rewrites the same record - and, more to the point,
/// keeps `storage_type`, without which a quantized index was rebuilt with
/// the plain chunk layout.
#[test]
fn ivf_options_survive_a_reload() {
    let table = TableLayout {
        db_name: "default_db".into(),
        db_id: 1,
        table_name: "t".into(),
        table_id: 0,
        columns: vec![ColumnDefValue::new(
            data_type_of_text("EMBEDDING(FLOAT,4)").unwrap(),
            0,
            "v",
        )],
        next_column_id: 1,
    };
    for (storage_type, sq, pqn, pqb) in [
        (value_format::ivf_storage::PLAIN, 0, 0, 0),
        (value_format::ivf_storage::SCALAR_QUANTIZATION, 8, 0, 0),
        (value_format::ivf_storage::PRODUCT_QUANTIZATION, 0, 2, 8),
    ] {
        let plain = if storage_type == value_format::ivf_storage::PLAIN {
            value_format::element::FLOAT32
        } else {
            value_format::element::INVALID
        };
        let mut def = IndexDefValue::ivf(
            "ivf",
            "t",
            "v",
            value_format::metric::L2,
            value_format::IvfCentroid::default(),
            storage_type,
            plain,
            sq,
            pqn,
            pqb,
        );
        def.owner = Some(("1".into(), "0".into()));
        let meta = index_meta_of(&def, std::slice::from_ref(&table)).expect("index meta");
        let back = index_def_for(&meta, &table).expect("index def");
        assert_eq!(
            value_format::index_def_bytes(&back),
            value_format::index_def_bytes(&def),
            "storage_type {storage_type}"
        );
    }
}

#[test]
fn data_type_mapping_covers_the_common_shapes() {
    assert_eq!(
        data_type_of_text("INTEGER").unwrap().compact(),
        r#"{"data_type":3}"#
    );
    assert_eq!(
        data_type_of_text("EMBEDDING(FLOAT,4)").unwrap().compact(),
        r#"{"data_type":23,"type_info":{"dimension":4,"embedding_type":5}}"#
    );
    assert_eq!(
        data_type_of_text("ARRAY(INTEGER)").unwrap().compact(),
        r#"{"data_type":15,"type_info":{"data_type":3}}"#
    );
    assert_eq!(
        data_type_of_text("DECIMAL(18,2)").unwrap().compact(),
        r#"{"data_type":6,"type_info":{"precision":18,"scale":2}}"#
    );
    // Unknown shapes are reported instead of guessed.
    assert!(data_type_of_text("MYSTERY").is_none());
    assert!(data_type_of_text("EMBEDDING(BIT,8)").is_some());
    // SPARSE carries the `SparseInfo` type_info (index type from the bound).
    assert_eq!(
        data_type_of_text("SPARSE(FLOAT,100)").unwrap().compact(),
        r#"{"data_type":30,"type_info":{"data_type":5,"dimension":100,"index_type":1,"sort":0}}"#
    );
    // `WITH (SORTED)` selects the C++ `kSorted` flag; `WITH (sort)` keeps
    // the default.
    assert_eq!(
        data_type_of_text("SPARSE(FLOAT,100) WITH (SORTED)")
            .unwrap()
            .compact(),
        r#"{"data_type":30,"type_info":{"data_type":5,"dimension":100,"index_type":1,"sort":1}}"#
    );
    assert_eq!(
        data_type_of_text("SPARSE(FLOAT,100) WITH (sort)")
            .unwrap()
            .compact(),
        r#"{"data_type":30,"type_info":{"data_type":5,"dimension":100,"index_type":1,"sort":0}}"#
    );
}

#[test]
fn sparse_sorted_hint_round_trips_through_the_cpp_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = Catalog::open(tmp.path()).unwrap();
    cat.create_table_typed_with_sparse_stores(
        "default_db.sp",
        &["id".to_string(), "v".to_string()],
        &[None, None],
        &[false, false],
        &["INTEGER".to_string(), "SPARSE(FLOAT,30000)".to_string()],
        &[None, None],
        &[None, Some(SparseStore::Sorted)],
    )
    .unwrap();

    let out = tempfile::tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(out.path()).unwrap());
    cat.write_layout(store.as_ref()).unwrap();

    let tables = read_layout(store.as_ref()).unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(
        tables[0].columns[1].column_type.compact(),
        r#"{"data_type":30,"type_info":{"data_type":5,"dimension":30000,"index_type":2,"sort":1}}"#
    );
    assert_eq!(
        type_text_of(&tables[0].columns[1].column_type).unwrap(),
        "SPARSE(float,int16,30000) WITH (SORTED)"
    );

    // The read direction restores the bare type text plus the hint field.
    let metas = read_tables_as_meta(store.as_ref()).unwrap();
    assert_eq!(metas[0].types[1], "SPARSE(float,int16,30000)");
    assert_eq!(metas[0].sparse_stores[1], Some(crate::SparseStore::Sorted));
}

#[test]
fn functional_indexes_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = Catalog::open(tmp.path()).unwrap();
    let cols = ["c1".to_string(), "c2".to_string()];
    let types = ["INTEGER".to_string(), "VARCHAR".to_string()];
    cat.create_table_typed(
        "default_db.t",
        &cols,
        &[None, None],
        &[false, false],
        &types,
        &[None, None],
    )
    .unwrap();
    // A functional index keeps the expression in `IndexMeta::column`.
    cat.create_index_typed("idx1", "default_db.t", "sqrt(c1)", "", &[])
        .unwrap();

    let out = tempfile::tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(out.path()).unwrap());
    cat.write_layout(store.as_ref()).unwrap();

    let defs = read_indexes(store.as_ref()).unwrap();
    assert_eq!(defs.len(), 1, "the functional index must not be dropped");
    assert_eq!(defs[0].base.index_type, "SECONDARYFUNCTIONAL");
    assert_eq!(defs[0].base.column_names, vec!["c1".to_string()]);

    // Reading it back restores the expression the planner matches on.
    let tables = read_layout(store.as_ref()).unwrap();
    let meta = index_meta_of(&defs[0], &tables).unwrap();
    assert_eq!(meta.name, "idx1");
    assert_eq!(meta.table, "default_db.t");
    assert_eq!(meta.column, "sqrt(c1)");
    assert_eq!(meta.index_type, "SECONDARY");
}

/// The coverage digest answers what the chunk records answer, and refuses to
/// answer when it might be stale.
///
/// A restart's `RecoverMemIndex` asks one question of a segment - which
/// offset ranges its chunks cover - and used to pay a `chunk_info` get plus a
/// JSON parse per chunk for it. The digest is one record per segment, written
/// by the same paths that write the records, and **provably** current: chunk
/// ids are never reused, so a removal lowers the count and an append raises
/// the highest id. Either mismatch has to send the reader back to the
/// records: a digest that outlived a chunk file would make an index look
/// complete while the rows it names are unreadable
/// (`docs/checkpoint.md` §7.4).
#[test]
fn the_coverage_digest_matches_the_chunk_records() {
    let out = tempfile::tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(out.path()).unwrap());
    let set = SegmentSet {
        db_id: "1".into(),
        table_id: "0".into(),
        segments: Vec::new(),
    };
    let chunk = |id: u32, base_row_id: u64, row_count: u64, base_name: &str| IndexChunk {
        chunk_id: id,
        base_name: base_name.to_string(),
        base_row_id,
        row_count,
        term_count: 0,
        index_size: 4096,
        commit_ts: 7,
    };
    // Two chunks of one segment, plus one with a `base_name` that carries the
    // digest's own separators (a full-text chunk names its files after it).
    let index = IndexSegment {
        index_id: 1,
        segment_id: 0,
        chunks: vec![chunk(0, 0, 100, ""), chunk(1, 100, 50, "ft,name;0")],
    };
    write_index_segments(store.as_ref(), &set, std::slice::from_ref(&index)).unwrap();

    let records = read_index_chunks(store.as_ref(), "1", "0", "1").unwrap();
    let digest = read_index_coverage(store.as_ref(), "1", "0", "1")
        .unwrap()
        .expect("a publish writes the digest");
    assert_eq!(digest, records, "the digest answers what the records do");

    // A seal extends it in place: the chunk it wrote joins the same segment.
    append_index_chunk(store.as_ref(), &set, &index, &chunk(2, 150, 10, "")).unwrap();
    let digest = read_index_coverage(store.as_ref(), "1", "0", "1")
        .unwrap()
        .expect("the seal kept the digest");
    assert_eq!(
        digest,
        read_index_chunks(store.as_ref(), "1", "0", "1").unwrap()
    );
    assert_eq!(digest[0].1.len(), 3, "the seal joined the digest");

    // A digest that disagrees with the chunk ids is not coverage: this one
    // claims a single chunk while two are listed, the shape a `Cleanup` that
    // dropped a record leaves behind.
    let stale = encode_index_coverage(&[(0, ChunkInfo::default())]);
    store
        .put(
            index_coverage_key("1", "0", "1", 0).as_bytes(),
            stale.as_bytes(),
        )
        .unwrap();
    assert!(
        read_index_coverage(store.as_ref(), "1", "0", "1")
            .unwrap()
            .is_none(),
        "a digest that disagrees with the chunk ids must not be trusted"
    );

    // And a digest whose count matches but whose highest id is behind is
    // refused too - that is the shape an append the digest missed leaves.
    let behind = "v1|3|1|0,0,100,4096,0,0:;1,100,50,4096,0,0:;2,150,10,4096,0,0:;";
    store
        .put(
            index_coverage_key("1", "0", "1", 0).as_bytes(),
            behind.as_bytes(),
        )
        .unwrap();
    assert!(read_index_coverage(store.as_ref(), "1", "0", "1")
        .unwrap()
        .is_none());

    // A cleanup drops the digest rather than rewriting it, so the reader
    // falls back instead of reading a stale one.
    write_index_segments(store.as_ref(), &set, std::slice::from_ref(&index)).unwrap();
    assert!(read_index_coverage(store.as_ref(), "1", "0", "1")
        .unwrap()
        .is_some());
    deprecate_index_chunks(store.as_ref(), "1", "0", "1", 0, &[2], 9).unwrap();
    assert!(
        read_index_coverage(store.as_ref(), "1", "0", "1")
            .unwrap()
            .is_none(),
        "removing a chunk invalidates the digest"
    );
}

#[test]
fn cpp_layout_roundtrips_a_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = Catalog::open(tmp.path()).unwrap();
    let columns = ["id", "name", "v"].map(String::from).to_vec();
    let types = ["INTEGER", "VARCHAR", "EMBEDDING(FLOAT,3)"]
        .map(String::from)
        .to_vec();
    let t = cat
        .create_table_typed(
            "default_db.t",
            &columns,
            &[None, None, None],
            &[false, false, false],
            &types,
            &[None, None, None],
        )
        .unwrap();

    // Write into a *separate* store so the engine's own catalog is untouched.
    let out = tempfile::tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(out.path()).unwrap());
    let written = cat.write_layout(store.as_ref()).unwrap();
    assert!(written >= 4, "wrote {written} records");

    // The C++ keys are there. The next-table-id counter is a *per
    // database* tag (`db|{db_id}|next_table_id`,
    // `db_meta_impl.cpp:237`), not a system tag - the reference has no
    // top-level `next_table_id`.
    assert_eq!(
        store
            .get(key::catalog_db_tag_key("1", key::NEXT_TABLE_ID).as_bytes())
            .unwrap()
            .map(|v| String::from_utf8_lossy(&v).to_string()),
        Some((t.id + 1).to_string())
    );
    assert!(store.get(key::NEXT_TABLE_ID.as_bytes()).unwrap().is_none());
    // `default_db` is the first database, so its reference id is 1.
    assert!(!store
        .scan_prefix(key::catalog_db_table_prefix("1").as_bytes())
        .unwrap()
        .is_empty());

    let back = read_layout(store.as_ref()).unwrap();
    assert_eq!(back.len(), 1);
    let got = &back[0];
    assert_eq!(got.db_name, "default_db");
    assert_eq!(got.table_name, "t");
    assert_eq!(got.table_id, t.id);
    assert_eq!(
        got.columns
            .iter()
            .map(|c| c.column_name.clone())
            .collect::<Vec<_>>(),
        vec!["id", "name", "v"]
    );
    // The embedding column kept its type_info, byte for byte.
    assert_eq!(
        got.columns[2].column_type.compact(),
        r#"{"data_type":23,"type_info":{"dimension":3,"embedding_type":5}}"#
    );
    assert_eq!(got.next_column_id, 3);
}

#[test]
fn type_text_of_inverts_data_type_of_text() {
    // `type_text_of` emits the **engine's** spellings, so a C++-style source
    // text canonicalises to it (and the canonical form is a fixed point).
    for (text, canonical) in [
        ("INTEGER", "INTEGER"),
        ("VARCHAR", "VARCHAR"),
        ("EMBEDDING(FLOAT32,4)", "EMBEDDING(float,4)"),
        ("TENSOR(FLOAT32,3)", "TENSOR(float,3)"),
        ("ARRAY(INTEGER)", "ARRAY(INTEGER)"),
        ("DECIMAL(18,2)", "DECIMAL(18,2)"),
        ("SPARSE(FLOAT32,100)", "SPARSE(float,int8,100)"),
        (
            "MULTIVECTOR(FLOAT,8) WITH (STORAGE=F16)",
            "MULTIVECTOR(float,8) WITH (STORAGE=F16)",
        ),
        (
            "MULTIVECTOR(FLOAT,8) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)",
            "MULTIVECTOR(float,8) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)",
        ),
        ("SPARSE(DOUBLE,30000)", "SPARSE(double,int16,30000)"),
    ] {
        let j = data_type_of_text(text).unwrap();
        assert_eq!(type_text_of(&j).unwrap(), canonical, "{text}");
        let j2 = data_type_of_text(canonical).unwrap();
        assert_eq!(type_text_of(&j2).unwrap(), canonical, "{canonical}");
    }
}

/// A SPARSE record always carries `data_type`, `index_type` and
/// `dimension`; a record from another writer may not. `SparseInfo::
/// Deserialize` casts each missing field straight to its enum, i.e. 0
/// (`kElemBit` / dimension 0), so the text keeps a value instead of
/// collapsing to the empty string (`SHOW COLUMNS` would print `Invalid`).
#[test]
fn a_sparse_record_without_its_optional_fields_still_renders() {
    for (json, text) in [
        (
            r#"{"data_type":30,"type_info":{"data_type":5,"dimension":8,"index_type":3,"sort":0}}"#,
            "SPARSE(float,int32,8)",
        ),
        (
            r#"{"data_type":30,"type_info":{"data_type":5,"dimension":8}}"#,
            "SPARSE(float,bit,8)",
        ),
        (
            r#"{"data_type":30,"type_info":{"data_type":5,"index_type":1}}"#,
            "SPARSE(float,int8,0)",
        ),
        (r#"{"data_type":30,"type_info":{}}"#, "SPARSE(bit,bit,0)"),
    ] {
        let j = expression::json::parse(json).unwrap();
        assert_eq!(type_text_of(&j).unwrap(), text, "{json}");
    }
}

/// A column type the C++ encoding cannot express is refused **when the
/// table is created**, not later at the checkpoint: `catalog_only` writes
/// the C++ layout inside the DDL, so the error surfaces where the user can
/// still fix the statement.
#[test]
fn unsupported_column_type_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = Catalog::open(tmp.path()).unwrap();
    let err = cat
        .create_table_typed(
            "default_db.t",
            &["x".to_string()],
            &[None],
            &[false],
            &["MYSTERY".to_string()],
            &[None],
        )
        .unwrap_err();
    assert!(err.to_string().contains("does not cover"), "{err}");
}

#[test]
fn index_records_are_written_in_the_cpp_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = Catalog::open(tmp.path()).unwrap();
    let columns = ["id", "v", "body"].map(String::from).to_vec();
    let types = ["INTEGER", "EMBEDDING(FLOAT,4)", "VARCHAR"]
        .map(String::from)
        .to_vec();
    cat.create_table_typed(
        "default_db.t",
        &columns,
        &[None, None, None],
        &[false, false, false],
        &types,
        &[None, None, None],
    )
    .unwrap();
    cat.create_index_typed(
        "idx_vec",
        "default_db.t",
        "v",
        "HNSW",
        &[("METRIC".to_string(), "l2".to_string())],
    )
    .unwrap();
    cat.create_index_typed(
        "idx_ft",
        "default_db.t",
        "body",
        "FULLTEXT",
        &[("ANALYZER".to_string(), "standard".to_string())],
    )
    .unwrap();

    let out = tempfile::tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(out.path()).unwrap());
    cat.write_layout(store.as_ref()).unwrap();

    // The `next_index_id` tag counts both indexes.
    let db = cat.list_databases().unwrap();
    let db_id = (db.iter().position(|d| d == "default_db").unwrap() + 1).to_string();
    let tables = cat.list_tables().unwrap();
    let tbl_id = tables[0].id.to_string();
    assert_eq!(
        store
            .get(key::catalog_table_tag_key(&db_id, &tbl_id, "next_index_id").as_bytes())
            .unwrap()
            .map(|v| String::from_utf8_lossy(&v).to_string()),
        Some("2".to_string())
    );

    let defs = read_indexes(store.as_ref()).unwrap();
    assert_eq!(defs.len(), 2);
    let hnsw = defs
        .iter()
        .find(|d| d.base.index_name == "idx_vec")
        .unwrap();
    assert_eq!(hnsw.base.index_type, "HNSW");
    assert_eq!(hnsw.base.file_name, "t_idx_vec");
    assert_eq!(hnsw.base.column_names, vec!["v".to_string()]);
    let ft = defs.iter().find(|d| d.base.index_name == "idx_ft").unwrap();
    assert_eq!(ft.base.index_type, "FULLTEXT");
    assert_eq!(ft.base.file_name, "t_idx_ft");
    assert_eq!(ft.base.column_names, vec!["body".to_string()]);
}
