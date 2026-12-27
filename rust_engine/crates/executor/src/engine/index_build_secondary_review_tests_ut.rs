use super::*;

async fn engine(low: bool) -> (tempfile::TempDir, Engine, u64) {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.scratch/secondary-review");
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::tempdir_in(root).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    let options = if low { " WITH (cardinality='low')" } else { "" };
    engine
        .execute(&format!(
            "CREATE INDEX ix ON t (id) USING SECONDARY{options};"
        ))
        .await
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1), (2);")
        .await
        .unwrap();
    let id = engine.secondary_index_ids_on_column("t", "id")[0];
    (dir, engine, id)
}

#[tokio::test]
async fn catalog_enumeration_failure_keeps_secondary_incomplete() {
    for low in [false, true] {
        let (_dir, engine, id) = engine(low).await;
        engine
            .build_index_of_segment("t", "id", id, Some(0))
            .unwrap();
        let key = engine.table_key("t");
        FAIL_SECONDARY_IDENTITY.with(|flag| flag.set(true));
        let identity_complete =
            engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
        assert!(!identity_complete);
        assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
        FAIL_SECONDARY_ENUMERATION.with(|flag| flag.set(true));
        let complete = engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
        assert!(!complete);
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
        assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
        // The next successful reload restores index use, including the
        // reload shared with the optimize merge path.
        let complete = engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), low);
        assert!(complete);
        assert!(!engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
        assert_eq!(
            engine
                .index_lookup("t", "id", &Literal::Int(1))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn secondary_probe_rejects_a_completed_overlapping_build() {
    overlapping_probe(false).await;
}

#[tokio::test]
async fn secondary_probe_rejects_an_overlapping_ordinary_seal() {
    overlapping_probe(true).await;
}

async fn overlapping_probe(seal: bool) {
    for probe in 0..3 {
        let (_dir, engine, mut id) = engine(probe == 2).await;
        if probe == 2 {
            engine.execute("CREATE TABLE j (id JSON);").await.unwrap();
            engine
                .execute("CREATE INDEX jx ON j (id) USING SECONDARY;")
                .await
                .unwrap();
            engine
                .execute(r#"INSERT INTO j VALUES ('{"x":1}');"#)
                .await
                .unwrap();
            id = engine.secondary_index_ids_on_column("j", "id")[0];
        }
        let table = if probe == 2 { "j" } else { "t" };
        SECONDARY_PROBE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |engine| {
                if seal {
                    engine.seal_secondary_indexes_of(table, id);
                    assert_eq!(
                        engine.tables.lock().unwrap()[&engine.table_key(table)]
                            .secondary
                            .indexes[&id]
                            .row_count(),
                        0
                    );
                } else {
                    engine
                        .build_index_of_segment(table, "id", id, Some(0))
                        .unwrap();
                }
                let key = engine.table_key(table);
                assert!(!engine.tables.lock().unwrap()[&key]
                    .secondary
                    .incomplete
                    .contains(&id));
            }));
        });
        let result = match probe {
            0 => engine.index_lookup_one("t", "id", &Literal::Int(1)),
            1 => engine.index_range_lookup_one("t", "id", &[(Value::Int(1), Value::Int(2))]),
            _ => engine.low_card_term_range(
                table,
                &engine.table_key(table),
                "id",
                &[(Value::Str("a".into()), Value::Str("z".into()))],
            ),
        };
        assert!(
            result.is_none(),
            "an old reader snapshot must fall back even after incomplete was cleared"
        );
        assert_eq!(
            engine
                .index_lookup("t", "id", &Literal::Int(1))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn reader_reload_cannot_certify_a_failed_full_secondary_build() {
    for low in [false, true] {
        let (_dir, engine, id) = engine(low).await;
        // Two readable chunks exist, but a newer row lives only in the tail.
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (4);").await.unwrap();
        assert_eq!(
            engine
                .index_lookup("t", "id", &Literal::Int(4))
                .unwrap()
                .len(),
            1
        );
        FAIL_SECONDARY_BUILD_SEGMENT.with(|flag| flag.set(true));
        assert!(engine.build_index_of_segment("t", "id", id, None).is_err());
        let key = engine.table_key("t");
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .coverage_incomplete
            .contains(&id));
        assert_eq!(
            engine.tables.lock().unwrap()[&key].secondary.indexes[&id].row_count(),
            0
        );

        if low {
            // Exercise the real merge -> reader reload call chain.
            let files_before = engine.catalog_index_files("t", id);
            assert_eq!(files_before.len(), 2);
            assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
        } else {
            assert!(engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
        }
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
        assert!(engine.index_lookup("t", "id", &Literal::Int(4)).is_none());
        let rows = engine
            .execute("SELECT id FROM t WHERE id=4;")
            .await
            .unwrap();
        let [QueryResult::Rows { rows, .. }] = rows.as_slice() else {
            panic!("expected query rows");
        };
        assert_eq!(rows.len(), 1, "fallback must still find the uncovered row");

        // Rebuilding a subset cannot restore lost coverage of the whole index.
        engine
            .build_index_of_segment("t", "id", id, Some(0))
            .unwrap();
        assert!(engine.index_lookup("t", "id", &Literal::Int(4)).is_none());
        // Only a completed full build can certify the index again.
        engine.build_index_of_segment("t", "id", id, None).unwrap();
        assert!(!engine.tables.lock().unwrap()[&key]
            .secondary
            .coverage_incomplete
            .contains(&id));
        assert_eq!(
            engine
                .index_lookup("t", "id", &Literal::Int(4))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn optimize_retiring_a_missing_tail_chunk_keeps_incomplete() {
    let (_dir, engine, id) = engine(false).await;
    engine.seal_secondary_indexes_of("t", id);
    engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
    engine.seal_secondary_indexes_of("t", id);
    let files = engine.catalog_index_files("t", id);
    assert!(files.len() >= 2, "expected multiple chunks: {files:?}");
    let (_, _, missing) = files
        .iter()
        .max_by_key(|(_, chunk_id, _)| *chunk_id)
        .unwrap();
    std::fs::remove_file(missing).unwrap();
    assert!(!engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
    let key = engine.table_key("t");
    assert!(engine.tables.lock().unwrap()[&key]
        .secondary
        .incomplete
        .contains(&id));

    assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
    assert!(engine.tables.lock().unwrap()[&key]
        .secondary
        .incomplete
        .contains(&id));
    assert!(engine.index_lookup("t", "id", &Literal::Int(3)).is_none());
    let result = engine
        .execute("SELECT id FROM t WHERE id=3;")
        .await
        .unwrap();
    let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
        panic!("expected query rows");
    };
    assert_eq!(rows.len(), 1, "scan fallback must still find the row");
}

#[tokio::test]
async fn optimize_keeps_fallback_while_rebuilding_another_segment() {
    let (dir, engine, _) = engine(false).await;
    let id = engine.secondary_index_ids_on_column("t", "id")[0];
    // Segment 0: two chunks, the trailing one later removed -> gap suffix.
    engine.seal_secondary_indexes_of("t", id);
    engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
    engine.seal_secondary_indexes_of("t", id);
    // Segment 1: one chunk from an import, then continue the segment after
    // a reopen and seal a second chunk -> leading chunk later removed.
    engine
        .import_literals("default_db.t", None, vec![vec![Literal::Int(4)]])
        .await
        .unwrap();
    engine.seal_secondary_indexes_of("t", id);
    drop(engine);
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let id = engine.secondary_index_ids_on_column("t", "id")[0];
    engine.execute("INSERT INTO t VALUES (5);").await.unwrap();
    engine.seal_secondary_indexes_of("t", id);

    let files = engine.catalog_index_files("t", id);
    let seg0: Vec<_> = files
        .iter()
        .filter(|(segment, _, _)| *segment == 0)
        .collect();
    let seg1: Vec<_> = files
        .iter()
        .filter(|(segment, _, _)| *segment == 1)
        .collect();
    assert_eq!(seg0.len(), 2, "segment 0 chunks: {files:?}");
    assert_eq!(seg1.len(), 2, "segment 1 chunks: {files:?}");
    let tail_missing = seg0
        .iter()
        .max_by_key(|(_, chunk_id, _)| *chunk_id)
        .unwrap()
        .2
        .clone();
    let leading_missing = seg1
        .iter()
        .min_by_key(|(_, chunk_id, _)| *chunk_id)
        .unwrap()
        .2
        .clone();
    std::fs::remove_file(&tail_missing).unwrap();
    std::fs::remove_file(&leading_missing).unwrap();
    assert!(!engine.reload_secondary_chunks("t", id, secondary_key_kind("INT"), false));
    let key = engine.table_key("t");
    assert!(engine.tables.lock().unwrap()[&key]
        .secondary
        .incomplete
        .contains(&id));

    let rebuilt = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = std::rc::Rc::clone(&rebuilt);
    let removed_tail = tail_missing.clone();
    set_secondary_merge_rebuild_hook(Box::new(move |engine| {
        observed.set(true);
        let key = engine.table_key("t");
        {
            let tables = engine.tables.lock().unwrap();
            let secondary = &tables[&key].secondary;
            assert!(
                secondary.coverage_incomplete.contains(&id),
                "segment 0's gap must be published before its record is removed"
            );
            assert!(
                secondary.incomplete.contains(&id),
                "rebuilding segment 1 must not certify segment 0's uncovered suffix"
            );
        }
        let files = engine.catalog_index_files("t", id);
        assert_eq!(
            files.iter().filter(|(segment, _, _)| *segment == 0).count(),
            1,
            "segment 0's missing record must already be retired: {files:?}"
        );
        assert!(
            files.iter().all(|(_, _, path)| path != &removed_tail),
            "segment 0's missing record must already be retired: {files:?}"
        );
        assert!(
            engine.index_lookup("t", "id", &Literal::Int(3)).is_none(),
            "queries must stay on scan fallback while segment 0 has a gap"
        );
    }));
    assert!(engine.merge_secondary_chunks_of("t", "id", id).unwrap());
    assert!(rebuilt.get(), "segment 1 rebuild hook did not run");
    assert!(engine.tables.lock().unwrap()[&key]
        .secondary
        .incomplete
        .contains(&id));
}

#[tokio::test]
async fn copy_after_withheld_recovery_keeps_scan_fallback() {
    let (dir, engine, id) = engine(true).await;
    engine.seal_secondary_indexes_of("t", id);
    let qualified = engine.qualified_table("t");
    let db = engine.database_id_of(&qualified);
    let table_id = engine
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let chunks = catalog::layout::read_index_chunks(
        engine.storage.catalog.store().as_ref(),
        &db.to_string(),
        &table_id.to_string(),
        &id.to_string(),
    )
    .unwrap();
    let (segment, entries) = chunks
        .into_iter()
        .find(|(segment, _)| *segment == 0)
        .unwrap();
    let (chunk_id, info) = entries.into_iter().next().unwrap();
    // Recovery refuses a chunk whose physical range lies outside the
    // segment, leaving the index unpublished.
    let bad = catalog::layout::IndexChunk {
        chunk_id: chunk_id as u32,
        base_name: info.base_name,
        base_row_id: 99,
        row_count: info.row_count,
        term_count: info.term_count,
        index_size: info.index_size,
        commit_ts: chunk_commit_ts(&engine),
    };
    let set = engine.index_segment_set("t");
    engine
        .storage
        .catalog
        .replace_segment_chunks(&set, id, segment, &[bad])
        .unwrap();
    drop(engine);

    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let id = engine.secondary_index_ids_on_column("t", "id")[0];
    let key = engine.table_key("t");
    {
        let tables = engine.tables.lock().unwrap();
        let secondary = &tables[&key].secondary;
        assert!(secondary.coverage_incomplete.contains(&id));
        assert!(secondary.incomplete.contains(&id));
        assert!(!secondary.low.contains_key(&id));
        assert!(!secondary.disk.contains_key(&id));
    }

    let csv = dir.path().join("after-withheld.csv");
    std::fs::write(&csv, "3\n4\n").unwrap();
    engine
        .execute(&format!(
            "COPY t FROM '{}' WITH (FORMAT CSV, DELIMITER ',');",
            csv.display()
        ))
        .await
        .unwrap();
    assert!(engine.index_lookup("t", "id", &Literal::Int(1)).is_none());
    assert!(engine.index_lookup("t", "id", &Literal::Int(3)).is_none());
    let result = engine
        .execute("SELECT id FROM t WHERE id >= 1 ORDER BY id;")
        .await
        .unwrap();
    let [QueryResult::Rows { rows, .. }] = result.as_slice() else {
        panic!("expected query rows");
    };
    assert_eq!(
        rows.len(),
        4,
        "old and copied rows must all be found by scan"
    );
}

#[tokio::test]
async fn secondary_reload_uses_authoritative_nondefault_namespace() {
    let (_dir, engine, _) = engine(false).await;
    engine.execute("CREATE DATABASE discarded;").await.unwrap();
    engine.execute("DROP DATABASE discarded;").await.unwrap();
    engine.execute("CREATE DATABASE actual;").await.unwrap();
    engine
        .execute("CREATE TABLE actual.t (id INT);")
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX ix ON actual.t (id) USING SECONDARY;")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO actual.t VALUES (7);")
        .await
        .unwrap();
    let id = engine.secondary_index_ids_on_column("actual.t", "id")[0];
    engine
        .build_index_of_segment("actual.t", "id", id, Some(0))
        .unwrap();
    let (db, _, _) = engine
        .storage
        .catalog
        .table_record_cached("actual.t")
        .unwrap()
        .unwrap();
    assert!(db > 2);
    let files = engine.try_catalog_index_files("actual.t", id).unwrap();
    assert_eq!(files.len(), 1);
    assert!(files[0].2.to_string_lossy().contains(&format!("/db_{db}/")));
    assert_eq!(
        engine
            .index_lookup("actual.t", "id", &Literal::Int(7))
            .unwrap()
            .len(),
        1
    );
    assert!(engine.try_catalog_index_files("absent.t", id).is_err());
}

#[tokio::test]
async fn failed_copy_with_short_default_row_stays_incomplete_after_merge() {
    let (dir, engine, _) = engine(false).await;
    engine
        .execute("CREATE TABLE c (id INT, k BOOLEAN DEFAULT true);")
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX ck ON c (k) USING SECONDARY;")
        .await
        .unwrap();
    let id = engine.secondary_index_ids_on_column("c", "k")[0];
    engine
        .execute("INSERT INTO c VALUES (1,true), (2,false);")
        .await
        .unwrap();
    engine.seal_secondary_indexes_of("c", id);
    engine
        .execute("INSERT INTO c VALUES (3,false);")
        .await
        .unwrap();
    engine.seal_secondary_indexes_of("c", id);
    assert_eq!(engine.catalog_index_files("c", id).len(), 2);

    // A directory at the final filename deterministically rejects chunk
    // publication without changing the import's raw Block persistence.
    let blocked = engine.index_segment_dir("c", id, 1).join("chunk_0.idx");
    std::fs::create_dir_all(&blocked).unwrap();
    let csv = dir.path().join("short.csv");
    std::fs::write(&csv, "4\n").unwrap();
    engine
        .execute(&format!(
            "COPY c FROM '{}' WITH (FORMAT CSV, DELIMITER ',');",
            csv.display()
        ))
        .await
        .unwrap();
    let key = engine.table_key("c");
    assert!(engine.tables.lock().unwrap()[&key]
        .secondary
        .coverage_incomplete
        .contains(&id));
    assert!(engine
        .index_lookup("c", "k", &Literal::Str("true".into()))
        .is_none());
    assert!(
        engine.tables.lock().unwrap()[&key].secondary.indexes[&id]
            .segment_begin_and_count(1)
            .is_none(),
        "the omitted default column was not staged in the tail"
    );
    std::fs::remove_dir(&blocked).unwrap();
    assert!(engine.merge_secondary_chunks_of("c", "k", id).unwrap());
    assert!(engine
        .index_lookup("c", "k", &Literal::Str("true".into()))
        .is_none());
    let results = engine
        .execute("SELECT id FROM c WHERE k=true ORDER BY id;")
        .await
        .unwrap();
    let [QueryResult::Rows { rows, .. }] = results.as_slice() else {
        panic!("expected rows");
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.data[0].value_at(1), Value::Int(4));
    engine.build_index_of_segment("c", "k", id, None).unwrap();
    assert_eq!(
        engine
            .index_lookup("c", "k", &Literal::Str("true".into()))
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn optimize_cannot_replace_readers_or_certify_while_copy_owns_bottom() {
    for low in [false, true] {
        let (_dir, engine, id) = engine(low).await;
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);
        let before = engine.catalog_index_files("t", id);
        assert_eq!(before.len(), 2, "there must be a real merge opportunity");
        let key = engine.table_key("t");
        let bottom = engine.bottom_gate("t").lock_owned().await;
        engine
            .tables
            .lock()
            .unwrap()
            .get_mut(&key)
            .unwrap()
            .secondary
            .incomplete
            .insert(id);
        // Represents COPY's unfinished publication: optimize must neither
        // merge/reload old readers nor clear the temporary fallback.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            engine.optimize_all_secondary_indexes(),
        )
        .await
        .expect("optimize must skip, not wait under flush_lock")
        .unwrap();
        assert_eq!(engine.catalog_index_files("t", id), before);
        assert!(engine.tables.lock().unwrap()[&key]
            .secondary
            .incomplete
            .contains(&id));
        engine
            .tables
            .lock()
            .unwrap()
            .get_mut(&key)
            .unwrap()
            .secondary
            .incomplete
            .remove(&id);
        drop(bottom);
        engine.optimize_all_secondary_indexes().await.unwrap();
        assert_eq!(
            engine.catalog_index_files("t", id).len(),
            1,
            "idle tables must still merge"
        );
        assert_eq!(
            engine
                .index_lookup("t", "id", &Literal::Int(1))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_and_optimize_keep_all_secondary_rows() {
    for low in [false, true] {
        let (dir, engine, id) = engine(low).await;
        let engine = Arc::new(engine);
        engine.seal_secondary_indexes_of("t", id);
        engine.execute("INSERT INTO t VALUES (3);").await.unwrap();
        engine.seal_secondary_indexes_of("t", id);
        let mut files = Vec::new();
        for batch in 0..3 {
            let path = dir.path().join(format!("batch{batch}.csv"));
            let data: String = (4 + batch * 100..104 + batch * 100)
                .map(|value| format!("{value}\n"))
                .collect();
            std::fs::write(&path, data).unwrap();
            files.push(path);
        }
        let copy_engine = Arc::clone(&engine);
        let copy = async move {
            for path in files {
                copy_engine
                    .execute(&format!(
                        "COPY t FROM '{}' WITH (FORMAT CSV);",
                        path.display()
                    ))
                    .await
                    .unwrap();
            }
        };
        let optimize = async {
            for _ in 0..10 {
                engine.optimize_all_secondary_indexes().await.unwrap();
                tokio::task::yield_now().await;
            }
        };
        tokio::join!(copy, optimize);
        let candidates = engine
            .index_range_lookup_one("t", "id", &[(Value::Int(1), Value::Int(303))])
            .expect("successful COPY and optimize must leave the index usable");
        assert_eq!(candidates.len(), 303);
        for value in [1, 3, 4, 103, 104, 203, 204, 303] {
            assert_eq!(
                engine
                    .index_lookup("t", "id", &Literal::Int(value))
                    .unwrap()
                    .len(),
                1
            );
        }
        assert!(!engine.tables.lock().unwrap()[&engine.table_key("t")]
            .secondary
            .incomplete
            .contains(&id));
    }
}
