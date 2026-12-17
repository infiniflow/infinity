// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The snapshot storage layout: `<snapshot_dir>/<name>/<name>.json` in the
//! reference's schema, the data files beside it, `SHOW SNAPSHOTS` reading the
//! directory and `DROP SNAPSHOT` staging through `deleted_<name>`.

use crate::Engine;

fn scratch_tempdir(prefix: &str) -> tempfile::TempDir {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/snapshot-ut");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(root)
        .unwrap()
}

async fn engine() -> (tempfile::TempDir, Engine) {
    let dir = scratch_tempdir("snapshot-");
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    (dir, e)
}

async fn result(e: &Engine, sql: &str) -> Vec<Vec<String>> {
    let r = e.execute(sql).await.unwrap().into_iter().next().unwrap();
    match &r {
        crate::QueryResult::Rows { .. } => r.rows_text(),
        other => panic!("expected rows, got {other:?}"),
    }
}

async fn columns(e: &Engine, sql: &str) -> Vec<String> {
    match e.execute(sql).await.unwrap().into_iter().next().unwrap() {
        crate::QueryResult::Rows { columns, .. } => columns,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// `TableSnapshotInfo::CreateSnapshotMetadataJSON`
/// (`snapshot_info_impl.cpp:443`) for a two-column table. `nlohmann::json`
/// dumps object keys sorted, so the text is comparable byte for byte.
#[tokio::test]
async fn a_table_snapshot_writes_the_reference_metadata() {
    let (dir, e) = engine().await;
    e.execute("CREATE TABLE snap_t (a INT, b VARCHAR);")
        .await
        .unwrap();
    e.execute("INSERT INTO snap_t VALUES (1, 'x'), (2, 'y');")
        .await
        .unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE snap_t;")
        .await
        .unwrap();

    let root = e.snapshot_dir();
    assert_eq!(root, dir.path().join("snapshot"));
    let meta = root.join("s1").join("s1.json");
    assert!(meta.exists(), "{} is missing", meta.display());

    let text = std::fs::read_to_string(&meta).unwrap();
    let table_id = e
        .catalog()
        .get_table_by_name("default_db.snap_t")
        .unwrap()
        .expect("table")
        .id
        .to_string();
    // `SHOW SNAPSHOTS` reports the ts the metadata carries, so read it first
    // and pin the JSON to it (the reference never fills this field and prints
    // an uninitialized value instead).
    let shown = result(&e, "SHOW SNAPSHOTS;").await;
    let commit = shown[0][3].clone();
    assert_ne!(commit, "0", "the snapshot's ts must be a real value");
    assert!(
        !e.snapshot_dir().join("s1").join("s1.rows").exists()
            && std::fs::read_dir(e.snapshot_dir().join("s1"))
                .unwrap()
                .flatten()
                .all(|f| !f.file_name().to_string_lossy().ends_with(".rows")),
        "the snapshot must not carry a row payload beside the metadata"
    );

    // The reference's layout for the same table: keys sorted, `segments`
    // describing the block the checkpoint-before-snapshot produced, the
    // snapshot's own ts, and the `u64::MAX` sentinel printed in full.
    let expected = format!(
        concat!(
            "{{\"column_definition\":[",
            "{{\"column_id\":0,\"column_name\":\"a\",",
            "\"column_type\":{{\"data_type\":3}},\"default\":{{\"type\":4}}}},",
            "{{\"column_id\":1,\"column_name\":\"b\",",
            "\"column_type\":{{\"data_type\":9}},\"default\":{{\"type\":4}}}}],",
            "\"create_ts\":0,\"database_name\":\"default_db\",\"db_id_str\":\"1\",",
            "\"max_commit_ts\":{1},\"next_column_id\":2,\"next_segment_id\":0,",
            "\"row_count\":0,\"segments\":[{{\"actual_row_count\":0,\"blocks\":[",
            "{{\"block_dir\":\"db_1/tbl_{0}/seg_0/blk_0\",\"block_id\":0,\"columns\":[",
            "{{\"column_id\":0,\"filepath\":\"db_1/tbl_{0}/seg_0/blk_0/0.col\"}},",
            "{{\"column_id\":1,\"filepath\":\"db_1/tbl_{0}/seg_0/blk_0/1.col\",",
            "\"outlines\":[\"db_1/tbl_{0}/seg_0/blk_0/col_1_out\"]}}]}}],",
            "\"deprecate_ts\":0,\"first_delete_ts\":18446744073709551615,",
            "\"row_count\":2,\"segment_dir\":\"\",\"segment_id\":0,",
            "\"segment_status\":0}}],\"snapshot_name\":\"s1\",",
            "\"snapshot_scope\":0,\"table_comment\":\"\",\"table_id_str\":\"{0}\",",
            "\"table_name\":\"snap_t\",\"txn_id\":0,\"unsealed_id\":0,\"version\":1}}"
        ),
        table_id, commit
    );
    assert_eq!(text, expected);

    // `SHOW SNAPSHOTS` reads that directory (`physical_show_list_snapshots_impl`).
    assert_eq!(
        columns(&e, "SHOW SNAPSHOTS;").await,
        vec!["name", "scope", "time", "commit", "size"]
    );
    let rows = result(&e, "SHOW SNAPSHOTS;").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "s1");
    assert_eq!(rows[0][1], "Table");
    assert_eq!(rows[0][3], commit);

    // `SHOW SNAPSHOT <name>` describes it (`physical_show_snapshot_impl`) and
    // reports the same ts.
    let rows = result(&e, "SHOW SNAPSHOT s1;").await;
    assert_eq!(rows[0], vec!["snapshot_name", "s1"]);
    assert_eq!(rows[1], vec!["snapshot_scope", "Table"]);
    assert_eq!(rows[3], vec!["commit_timestamp".to_string(), commit]);
}

/// `table_indexes[].segment_indexes` is read from the catalog's
/// `idx_chunk|…|chunk_info` records, which is where the reference keeps a
/// chunk's row range and index size (`ChunkIndexMeta::MapMetaToSnapShotInfo`,
/// `chunk_index_meta_impl.cpp:810`). Deriving them from the file names used to
/// force `base_row_id`/`row_cnt` to 0 and the segment id to 0.
#[tokio::test]
async fn a_table_snapshot_records_the_index_chunks_the_catalog_holds() {
    let (_d, e) = engine().await;
    e.execute("CREATE TABLE snap_i (a INT, b VARCHAR);")
        .await
        .unwrap();
    let block: Vec<Vec<parser::Literal>> = (0..8192)
        .map(|_| vec![parser::Literal::Int(1), parser::Literal::Str("x".into())])
        .collect();
    e.execute("CREATE INDEX idx_a ON snap_i (a);")
        .await
        .unwrap();
    e.import_literals("default_db.snap_i", None, block)
        .await
        .unwrap();
    e.dump_index("default_db.snap_i", "idx_a").await.unwrap();
    // The mirror publishes the `idx_chunk|…` records the snapshot reads (the
    // reference writes them inside the dump transaction; the port's mirror
    // writes them at checkpoint time).
    e.flush().await.unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE snap_i;")
        .await
        .unwrap();

    let text = std::fs::read_to_string(e.snapshot_dir().join("s1").join("s1.json")).unwrap();
    let json = expression::json::parse(&text).unwrap();
    let field = |object: &expression::json::Json, name: &str| {
        let expression::json::Json::Obj(entries) = object else {
            panic!("expected an object, got {object:?}");
        };
        entries
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{name} is missing in {object:?}"))
    };
    let expression::json::Json::Arr(indexes) = field(&json, "table_indexes") else {
        panic!("table_indexes must be an array");
    };
    assert_eq!(indexes.len(), 1);
    let index = &indexes[0];
    assert!(matches!(
        field(index, "index_dir"),
        expression::json::Json::Str(ref s)
            if s.starts_with("db_1/tbl_") && s.ends_with("/idx_1")
    ));

    let expression::json::Json::Arr(segment_indexes) = field(index, "segment_indexes") else {
        panic!("segment_indexes must be an array");
    };
    assert_eq!(segment_indexes.len(), 1);
    let segment = &segment_indexes[0];
    assert_eq!(field(segment, "segment_id"), expression::json::Json::Int(0));
    let expression::json::Json::Arr(chunks) = field(segment, "chunk_indexes") else {
        panic!("chunk_indexes must be an array");
    };
    assert_eq!(chunks.len(), 1);
    let chunk = &chunks[0];
    // `chunk_{id}.idx`, the row range the chunk covers and its on-disk size;
    // a secondary chunk has no `base_name` and no `full_text_files`.
    assert_eq!(
        field(chunk, "index_filename"),
        expression::json::Json::Str("chunk_0.idx".into())
    );
    assert_eq!(
        field(chunk, "base_name"),
        expression::json::Json::Str(String::new())
    );
    assert_eq!(
        field(chunk, "base_row_id"),
        expression::json::Json::Str("0".into())
    );
    let record_row_count = 8192;
    assert_eq!(
        field(chunk, "row_cnt"),
        expression::json::Json::Int(record_row_count)
    );
    // `ChunkIndexMetaInfo::term_cnt_` is carried through so a restored table's
    // BM25 still has a document-term total; a secondary chunk reports 0.
    assert_eq!(field(chunk, "term_count"), expression::json::Json::Int(0));
    // `SecondaryIndexInMem::GetChunkIndexMetaInfo` records 0 for a secondary
    // chunk; the types whose memory index reports its own footprint (HNSW,
    // BMP) are not covered here.
    assert_eq!(field(chunk, "index_size"), expression::json::Json::Int(0));
    assert!(
        !matches!(chunk, expression::json::Json::Obj(entries)
            if entries.iter().any(|(k, _)| k == "full_text_files")),
        "only a full-text chunk lists its files"
    );

    // The whole `table_indexes` entry, as the reference wrote it for the same
    // table (`CREATE TABLE si (a INT, b VARCHAR)` + `CREATE INDEX idx_a ON si
    // (a)` + one 100-row `COPY`): only the table id and the row count differ.
    assert_eq!(
        field(&json, "table_indexes").compact(),
        format!(
            concat!(
                "[{{\"index_base\":{{\"cardinality\":\"high\",",
                "\"column_names\":[\"a\"],\"file_name\":\"snap_i_idx_a\",",
                "\"index_comment\":\"\",\"index_name\":\"idx_a\",",
                "\"index_type\":\"SECONDARY\",\"is_json_index\":false}},",
                "\"index_dir\":\"{}\",\"index_id_str\":\"1\",",
                "\"segment_indexes\":[{{\"chunk_indexes\":[{{\"base_name\":\"\",",
                "\"base_row_id\":\"0\",\"chunk_id\":0,",
                "\"index_filename\":\"chunk_0.idx\",\"index_size\":0,",
                "\"row_cnt\":{},\"term_count\":0}}],\"segment_id\":0}}]}}]"
            ),
            // `index_dir` is `db_1/tbl_{table}/idx_1`; the assertion above
            // already pinned its shape, so take it from the record.
            match field(index, "index_dir") {
                expression::json::Json::Str(s) => s.clone(),
                other => panic!("index_dir must be a string, got {other:?}"),
            },
            record_row_count
        )
    );
}

/// Database and system snapshots use the same directory, with the
/// `snapshot_scope` of their metadata and one ts for the whole snapshot.
#[tokio::test]
async fn database_and_system_snapshots_nest_their_tables() {
    let (_d, e) = engine().await;
    e.execute("CREATE DATABASE db1;").await.unwrap();
    e.execute("CREATE TABLE db1.t1 (a INT);").await.unwrap();
    e.execute("INSERT INTO db1.t1 VALUES (1), (2);")
        .await
        .unwrap();

    e.execute("CREATE SNAPSHOT sdb ON DATABASE db1;")
        .await
        .unwrap();
    e.execute("CREATE SNAPSHOT ssys ON SYSTEM;").await.unwrap();

    let root = e.snapshot_dir();
    let db_json = std::fs::read_to_string(root.join("sdb").join("sdb.json")).unwrap();
    assert!(db_json.contains("\"snapshot_scope\":1"), "{db_json}");
    assert!(db_json.contains("\"table_snapshots\":[{"), "{db_json}");
    assert!(db_json.contains("\"database_name\":\"db1\""), "{db_json}");

    let sys_json = std::fs::read_to_string(root.join("ssys").join("ssys.json")).unwrap();
    assert!(sys_json.contains("\"snapshot_scope\":2"), "{sys_json}");
    assert!(sys_json.contains("\"database_snapshots\":[{"), "{sys_json}");

    // Every record of one snapshot carries the same ts, and `SHOW SNAPSHOTS`
    // reports it for all three scopes.
    let shown = result(&e, "SHOW SNAPSHOTS;").await;
    let scopes: Vec<String> = shown.iter().map(|r| r[1].clone()).collect();
    assert_eq!(scopes, vec!["Database", "System"]);
    let ts = [json_ts(&db_json), json_ts(&sys_json)];
    assert_eq!(ts[0], shown[0][3].parse::<u64>().unwrap());
    assert_eq!(ts[1], shown[1][3].parse::<u64>().unwrap());
    assert!(ts.iter().all(|t| *t > 0));
    // The nested records use the same number as the record that holds them.
    for nested in nested_ts(&db_json) {
        assert_eq!(nested, ts[0]);
    }
    for nested in nested_ts(&sys_json) {
        assert_eq!(nested, ts[1]);
    }
}

/// The `max_commit_ts` a snapshot record carries.
fn json_ts(text: &str) -> u64 {
    let key = "\"max_commit_ts\":";
    let start = text.find(key).expect("max_commit_ts") + key.len();
    let rest = &text[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().expect("ts")
}

/// Every nested record's `max_commit_ts`.
fn nested_ts(text: &str) -> Vec<u64> {
    text.match_indices("\"max_commit_ts\":")
        .skip(1)
        .map(|(i, _)| {
            let rest = &text[i + "\"max_commit_ts\":".len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..end].parse().expect("ts")
        })
        .collect()
}

/// `TableSnapshotInfo` + `Snapshot::DropSnapshot`: the directory disappears,
/// and a name can be used again afterwards.
#[tokio::test]
async fn drop_snapshot_removes_the_directory() {
    let (_d, e) = engine().await;
    e.execute("CREATE TABLE t (a INT);").await.unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE t;").await.unwrap();
    let path = e.snapshot_dir().join("s1");
    assert!(path.exists());

    let pending = e.begin_restore_table_snapshot("s1").unwrap();
    assert!(e.drop_snapshot("s1").is_err());
    pending.rollback();
    e.execute("DROP SNAPSHOT s1;").await.unwrap();
    assert!(!path.exists());
    assert!(e.snapshot_names().unwrap().is_empty());
    assert!(!e.snapshot_dir().join("deleted_s1").exists());

    e.execute("CREATE SNAPSHOT s1 ON TABLE t;").await.unwrap();
    assert!(e.snapshot_names().unwrap().iter().any(|n| n == "s1"));

    let err = e.execute("DROP SNAPSHOT missing;").await.unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

/// The reference refuses a name that is already taken
/// (`Status::SnapshotAlreadyExists`, `query_context_impl.cpp:633`) and reports
/// a missing table with its own wording.
#[tokio::test]
async fn snapshot_creation_reports_the_reference_errors() {
    let (_d, e) = engine().await;
    e.execute("CREATE TABLE t (a INT);").await.unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE t;").await.unwrap();

    let err = e
        .execute("CREATE SNAPSHOT s1 ON TABLE t;")
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Snapshot: s1 already exists");

    let err = e
        .execute("CREATE SNAPSHOT s2 ON TABLE nope;")
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 3022);
    assert!(err.to_string().contains("nope"), "{err}");

    let err = e.execute("SHOW SNAPSHOT nope;").await.unwrap_err();
    assert!(err.to_string().contains("can't find snapshot"), "{err}");
}

/// The snapshot carries the rows: restoring into a dropped table brings them
/// back, and a second restore rewrites the same content.
#[tokio::test]
async fn a_restored_table_keeps_its_rows() {
    let (_d, e) = engine().await;
    e.execute("CREATE TABLE t (a INT, b VARCHAR);")
        .await
        .unwrap();
    e.execute("INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z');")
        .await
        .unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE t;").await.unwrap();
    e.execute("DROP TABLE t;").await.unwrap();

    e.execute("RESTORE TABLE SNAPSHOT s1;").await.unwrap();
    assert_eq!(
        result(&e, "SELECT a, b FROM t ORDER BY a;").await,
        vec![
            vec!["1".to_string(), "x".to_string()],
            vec!["2".to_string(), "y".to_string()],
            vec!["3".to_string(), "z".to_string()],
        ]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_restore_pin_protects_a_shared_snapshot_through_a_symlink() {
    let (_dir, owner) = engine().await;
    owner
        .execute("CREATE TABLE t (id INT); CREATE SNAPSHOT pinned ON TABLE t;")
        .await
        .unwrap();
    let other = scratch_tempdir("snapshot-alias-");
    let alias = other.path().join("alias");
    tokio::fs::symlink(owner.snapshot_dir(), &alias)
        .await
        .unwrap();
    let options = crate::engine::EngineOptions {
        snapshot_dir: Some(alias),
        ..Default::default()
    };
    let peer = Engine::open_async(other.path(), options).await.unwrap();
    let pending = owner.begin_restore_table_snapshot("pinned").unwrap();
    assert!(peer.drop_snapshot("pinned").is_err());
    pending.rollback();
    peer.drop_snapshot("pinned").unwrap();
}

#[tokio::test]
async fn restore_waits_for_a_checkpoint_before_publishing_its_table() {
    let (_dir, e) = engine().await;
    e.execute("CREATE TABLE restore_gate (id INT);")
        .await
        .unwrap();
    e.execute("INSERT INTO restore_gate VALUES (42);")
        .await
        .unwrap();
    e.execute("CREATE SNAPSHOT gated ON TABLE restore_gate;")
        .await
        .unwrap();
    e.execute("DROP TABLE restore_gate;").await.unwrap();

    let checkpoint = e.bottom_gate("restore_gate").lock_owned().await;
    let restore = e.restore_table_snapshot("gated");
    tokio::pin!(restore);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut restore)
            .await
            .is_err()
    );
    assert!(!e.table_exists("restore_gate"));
    assert!(e.drop_snapshot("gated").is_err());
    drop(checkpoint);

    restore.await.unwrap();
    assert_eq!(
        result(&e, "SELECT id FROM restore_gate;").await,
        vec![vec!["42"]]
    );
}

#[tokio::test]
async fn restore_file_error_leaves_the_table_available_for_retry() {
    let (_dir, e) = engine().await;
    e.execute("CREATE TABLE broken (id INT);").await.unwrap();
    e.execute("INSERT INTO broken VALUES (42);").await.unwrap();
    let qualified = e.qualified_table("broken");
    let table = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap();
    e.execute("CREATE SNAPSHOT restore_retry ON TABLE broken;")
        .await
        .unwrap();
    e.execute("DROP TABLE broken;").await.unwrap();

    let block = storage::format::block_dir(e.database_id_of(&qualified), table.id, 0, 0);
    let path = e
        .snapshot_dir()
        .join("restore_retry")
        .join(block)
        .join("0.col");
    let data = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(e
        .execute("RESTORE TABLE SNAPSHOT restore_retry;")
        .await
        .is_err());
    assert!(!e.table_exists(&qualified));

    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, data).unwrap();
    e.execute("RESTORE TABLE SNAPSHOT restore_retry;")
        .await
        .unwrap();
    assert_eq!(result(&e, "SELECT id FROM broken;").await, vec![vec!["42"]]);
}

#[tokio::test]
async fn failed_database_restore_rolls_back_tables_already_copied() {
    let (_dir, e) = engine().await;
    e.execute("CREATE DATABASE restore_db;").await.unwrap();
    e.execute("CREATE TABLE restore_db.a (id INT);")
        .await
        .unwrap();
    e.execute("CREATE TABLE restore_db.b (id INT);")
        .await
        .unwrap();
    e.execute("INSERT INTO restore_db.a VALUES (1);")
        .await
        .unwrap();
    e.execute("INSERT INTO restore_db.b VALUES (2);")
        .await
        .unwrap();
    let meta = e
        .storage
        .catalog
        .get_table_by_name("restore_db.b")
        .unwrap()
        .unwrap();
    e.create_database_snapshot("restore_db_test", "restore_db")
        .await
        .unwrap();
    e.execute("DROP TABLE restore_db.a;").await.unwrap();
    e.execute("DROP TABLE restore_db.b;").await.unwrap();

    let block = storage::format::block_dir(e.database_id_of("restore_db.b"), meta.id, 0, 0);
    let path = e
        .snapshot_dir()
        .join("restore_db_test")
        .join(block)
        .join("0.col");
    let data = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(e
        .restore_database_snapshot("restore_db_test")
        .await
        .is_err());
    assert!(!e.table_exists("restore_db.a"));
    assert!(!e.table_exists("restore_db.b"));

    std::fs::write(path, data).unwrap();
    e.restore_database_snapshot("restore_db_test")
        .await
        .unwrap();
    assert_eq!(
        result(&e, "SELECT id FROM restore_db.a;").await,
        vec![vec!["1"]]
    );
    assert_eq!(
        result(&e, "SELECT id FROM restore_db.b;").await,
        vec![vec!["2"]]
    );
}

#[tokio::test]
async fn acknowledged_writes_are_visible_on_the_restored_table() {
    let (_dir, e) = engine().await;
    e.execute("CREATE TABLE t (id INT);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1);").await.unwrap();
    e.execute("CREATE SNAPSHOT s ON TABLE t;").await.unwrap();
    e.execute("DROP TABLE t;").await.unwrap();
    e.execute("RESTORE TABLE SNAPSHOT s;").await.unwrap();

    for (statement, journal, probe, expected_rows) in [
        (
            "INSERT INTO t VALUES (999999)",
            Engine::append_ts as fn(&Engine, &str) -> Vec<u64>,
            "SELECT id FROM t WHERE id = 999999",
            1,
        ),
        (
            "DELETE FROM t WHERE id = 999999",
            Engine::delete_ts,
            "SELECT id FROM t WHERE id = 999999",
            0,
        ),
        // An UPDATE is a delete plus an append, so it leaves the append
        // journal; it has to acknowledge the commit the same way the other two
        // do, or the client is told the row changed before a reader sees it.
        (
            "UPDATE t SET id = 999998 WHERE id = 1",
            Engine::append_ts as fn(&Engine, &str) -> Vec<u64>,
            "SELECT id FROM t WHERE id = 999998",
            1,
        ),
    ] {
        // The writer can stamp its journal, but readers still see the snapshot
        // before it until an earlier commit finishes its bottom half.
        let (earlier, durability) = e.txn.commit_deferred(e.txn.begin()).await.unwrap();
        durability.unwrap();
        let mut write = std::pin::pin!(e.execute(statement));
        tokio::select! {
            biased;
            result = &mut write => panic!("{statement} returned before becoming visible: {result:?}"),
            () = async {
                while !journal(&e, "t").iter().any(|ts| *ts > earlier) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        e.txn.finish_bottom(earlier);
        write.await.unwrap();
        assert_eq!(result(&e, probe).await.len(), expected_rows);
    }
}

/// A snapshot taken before a write must restore **only** the rows it held, and
/// the restored table must still hold exactly those rows after a restart.
///
/// The rows written after the snapshot go into the same block as the ones
/// before it (the block is append-only, and no checkpoint ran in between), so
/// the dropped table's block directory still names five rows when the restore
/// begins. The restore hands the new table a *different* id - ids never run
/// backwards, or a recreated table would inherit the dropped one's blocks -
/// which is why replay has to name the id the restore actually handed out: a
/// stale one points the reopened table at those five-row blocks and the
/// post-snapshot rows come back.
#[tokio::test]
async fn a_restore_does_not_bring_back_rows_written_after_the_snapshot() {
    let dir = scratch_tempdir("snapshot-restore-");
    let snaps = scratch_tempdir("snapshot-restore-snaps-");
    let opts = || crate::engine::EngineOptions {
        snapshot_dir: Some(snaps.path().to_path_buf()),
        ..Default::default()
    };
    let e = Engine::open_async(dir.path(), opts()).await.unwrap();
    e.execute("CREATE TABLE t (a INT, b VARCHAR);")
        .await
        .unwrap();
    e.execute("INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z');")
        .await
        .unwrap();
    e.execute("CREATE SNAPSHOT s1 ON TABLE t;").await.unwrap();
    // Written after the snapshot but before any checkpoint, so it lands in the
    // same block the snapshot copied.
    e.execute("INSERT INTO t VALUES (4, 'w'), (5, 'v');")
        .await
        .unwrap();
    assert_eq!(
        result(&e, "SELECT count(*) FROM t;").await,
        vec![vec!["5".to_string()]]
    );
    e.flush().await.unwrap();

    e.execute("DROP TABLE t;").await.unwrap();
    e.execute("RESTORE TABLE SNAPSHOT s1;").await.unwrap();
    assert_eq!(
        result(&e, "SELECT a FROM t ORDER BY a;").await,
        vec![
            vec!["1".to_string()],
            vec!["2".to_string()],
            vec!["3".to_string()],
        ],
        "the restore must not bring back the rows written after the snapshot"
    );

    // The whole point of the test: reopen from the same directory, which
    // replays the restore's WAL command.
    drop(e);
    let e = Engine::open_async(dir.path(), opts()).await.unwrap();
    assert_eq!(
        result(&e, "SELECT a FROM t ORDER BY a;").await,
        vec![
            vec!["1".to_string()],
            vec!["2".to_string()],
            vec!["3".to_string()],
        ],
        "replay must not resolve the restored table to the dropped one's id"
    );
}
/// A create that stops after its directory exists must give the name back.
///
/// The directory *is* the reservation, and `execute_stmt_retrying` re-runs a
/// statement that lost its commit: without the guard the retry is answered with
/// "Snapshot: <name> already exists" for a snapshot nobody ever wrote - the
/// shape of the `test_snapshot_naming_conventions` failure in CI, where the
/// first attempt of the loop's third name left the directory behind and every
/// attempt after it was refused.
#[tokio::test]
async fn a_failed_create_does_not_reserve_the_name() {
    let (_dir, e) = engine().await;
    e.execute("CREATE TABLE snap_f (a INT);").await.unwrap();
    {
        // What a failing copy / metadata write / commit leaves: the directory,
        // and nothing else.
        let staged = e.prepare_snapshot_dir("snap_failed").await.unwrap();
        assert!(staged.exists(), "the reservation is the directory");
        assert!(staged
            .finish(Err(common::Error::Storage("copy failed".into())), false,)
            .await
            .is_err());
    }
    assert!(
        !e.snapshot_dir().join("snap_failed").exists(),
        "the name has to be free again once the statement is gone"
    );
    // The same name now goes through, which is what the retry needs.
    e.execute("CREATE SNAPSHOT snap_failed ON TABLE snap_f;")
        .await
        .unwrap();
    assert!(
        e.snapshot_dir()
            .join("snap_failed")
            .join("snap_failed.json")
            .exists(),
        "the retried create has to write its metadata"
    );
}

#[tokio::test]
async fn a_cancelled_snapshot_keeps_its_name_until_cleanup_finishes() {
    let (_dir, e) = engine().await;
    let staged = e.prepare_snapshot_dir("cancelled").await.unwrap();
    std::fs::write(staged.join("partial"), b"incomplete").unwrap();
    let writer = std::sync::Arc::clone(&staged);
    drop(staged);
    assert!(e.prepare_snapshot_dir("cancelled").await.is_err());
    drop(writer);
    let retried = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match e.prepare_snapshot_dir("cancelled").await {
                Ok(dir) => break dir,
                Err(common::Error::SnapshotAlreadyExists(_)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                Err(error) => panic!("snapshot reservation failed: {error}"),
            }
        }
    })
    .await
    .expect("cleanup did not release the snapshot name");
    retried.finish(Ok(()), false).await.unwrap();
}

#[tokio::test]
async fn applied_but_uncertain_snapshot_commit_keeps_its_directory() {
    let (_dir, e) = engine().await;
    let staged = e.prepare_snapshot_dir("uncertain").await.unwrap();
    assert!(staged
        .finish(
            Err(common::Error::Storage("post-append sync failed".into())),
            true,
        )
        .await
        .is_err());
    assert!(
        e.snapshot_dir().join("uncertain").exists(),
        "an applied commit with uncertain durability must keep the snapshot files"
    );
}

#[allow(clippy::disallowed_methods)] // the test aborts the caller task to cancel the statement
#[tokio::test]
async fn cancelling_a_snapshot_create_after_admission_still_finishes_its_directory() {
    let dir = scratch_tempdir("snapshot-cancel-");
    let e = std::sync::Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    e.execute("CREATE TABLE snap_cancel (a INT);")
        .await
        .unwrap();
    // Keep the smallest turn held so the snapshot reserves its timestamp and
    // blocks before committing; aborting the caller there must not drop the
    // directory guard while the owned create continues.
    let held = e.txn.reserve_commit_ts();
    let before = e.txn.prepare_commit_ts();
    let worker = std::sync::Arc::clone(&e);
    let task = tokio::spawn(async move {
        worker
            .execute("CREATE SNAPSHOT owned_snap ON TABLE snap_cancel;")
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while e.txn.prepare_commit_ts() == before {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("snapshot create must reserve a commit timestamp");
    task.abort();
    let _ = task.await;
    tokio::select! {
        biased;
        _ = e.table_ddl_lock("default_db.snap_cancel") => panic!("cancel released the source table"),
        _ = std::future::ready(()) => {}
    }
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(10), e.close())
        .await
        .expect("close must drain the owned snapshot create")
        .unwrap();
    assert!(
        e.snapshot_dir()
            .join("owned_snap")
            .join("owned_snap.json")
            .exists(),
        "the cancelled snapshot create must finish and keep its directory"
    );
}
