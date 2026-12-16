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

//! The shape of the WAL frames the bulk paths write.
//!
//! The reference logs a compaction as one `CompactV2` command carrying the
//! merged segment and the deprecated segment ids (`CompactTxnStore::ToWalEntry`,
//! `base_txn_store_impl.cpp:489`) and an import as `ImportV2` with the new
//! segment's info (`ImportTxnStore::ToWalEntry`, `:378`). Neither carries any
//! row: the rows live in the blocks the transaction wrote. The byte fixtures
//! below were taken from the reference's own `wal.log` for the same statements.
use crate::Engine;
use std::path::{Path, PathBuf};
use storage::wal_entry::{WalCmd, WalEntry, WalEntryIterator, WalRowId};
use tempfile::tempdir;
fn write_csv(dir: &Path, name: &str, rows: usize) -> PathBuf {
    let path = dir.join(name);
    let mut text = String::new();
    for i in 0..rows {
        text.push_str(&format!("{i},abcdefghijklmnopqrstuvwxyz\n"));
    }
    std::fs::write(&path, text).unwrap();
    path
}
/// Every WAL entry the directory holds, in log order (a checkpoint rotates the
/// file, so all of them are read).
async fn wal_entries(dir: &Path) -> Vec<WalEntry> {
    let wal_dir = dir.join("wal");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&wal_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("wal.log"))
                .unwrap_or(false)
        })
        .collect();
    files.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit('.').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    });
    let mut out = Vec::new();
    for file in files {
        let Ok(mut it) = WalEntryIterator::make(&file, false).await else {
            continue;
        };
        while it.has_next() {
            let Some(entry) = it.next() else { break };
            out.push(entry);
        }
    }
    out
}
/// The frames that carry a command matching `predicate`.
async fn frames_with(dir: &Path, predicate: impl Fn(&WalCmd) -> bool) -> Vec<Vec<WalCmd>> {
    wal_entries(dir)
        .await
        .into_iter()
        .filter(|e| e.cmds.iter().any(&predicate))
        .map(|e| e.cmds)
        .collect()
}
/// The command as it goes on the wire: an entry is `[24-byte header][cmds]
/// [i32 trailing size]`, so the command is everything between them.
fn command_bytes(cmd: &WalCmd) -> String {
    let entry = WalEntry::new(0, 0, vec![cmd.clone()]);
    let mut buf = Vec::new();
    entry.write_adv(&mut buf);
    buf[28..buf.len() - 4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
#[tokio::test]
async fn a_compaction_logs_one_compact_command() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    for (i, rows) in [100usize, 60, 40, 30].iter().enumerate() {
        let csv = write_csv(dir.path(), &format!("s{i}.csv"), *rows);
        e.execute(&format!(
            "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
            csv.display()
        ))
        .await
        .unwrap();
    }
    assert_eq!(e.segment_ids("default_db.t").await, vec![0, 1, 2, 3]);
    e.compact_all_segments("default_db.t").await.unwrap();
    let frames = frames_with(dir.path(), |c| matches!(c, WalCmd::Compact { .. })).await;
    assert_eq!(frames.len(), 1, "one compaction, one frame");
    let cmds = &frames[0];
    assert_eq!(cmds.len(), 1, "the frame carries only the compact command");
    let WalCmd::Compact {
        db_name,
        table_name,
        index_names,
        index_ids,
        new_segment_infos,
        deprecated_segment_ids,
        ..
    } = &cmds[0]
    else {
        panic!("expected CompactV2, got {:?}", cmds[0].command_type());
    };
    assert_eq!(db_name, "default_db");
    assert_eq!(table_name, "t");
    assert!(index_names.is_empty() && index_ids.is_empty());
    assert_eq!(deprecated_segment_ids, &vec![0, 1, 2, 3]);
    assert_eq!(new_segment_infos.len(), 1);
    let merged = &new_segment_infos[0];
    assert_eq!(merged.segment_id, 4);
    assert_eq!(merged.column_count, 2);
    assert_eq!(merged.row_capacity, 8_388_608);
    assert_eq!(merged.block_infos.len(), 1);
    assert_eq!(merged.block_infos[0].block_id, 0);
    assert_eq!(merged.block_infos[0].row_capacity, 8192);
    assert_eq!(merged.block_infos[0].outline_infos, vec![(1, 0), (1, 0)]);
    assert_eq!(merged.row_count, 0);
    assert_eq!(merged.block_infos[0].row_count, 0);
    assert_eq!(
        command_bytes(& cmds[0]),
        "690a00000064656661756c745f646201000000310100000074010000003000000000000000000100000004000000020000000000000000000000000000000000000000000000000080000000000001000000000000000020020000000100000000000000000000000100000000000000000000000400000000000000010000000200000003000000",
        "the compact command must stay byte-identical to the reference's"
    );
    let rows_in_wal = wal_entries(dir.path())
        .await
        .iter()
        .flat_map(|e| e.cmds.iter())
        .filter(|c| matches!(c, WalCmd::Append { .. } | WalCmd::Delete { .. }))
        .count();
    assert_eq!(rows_in_wal, 0, "no AppendV2/DeleteV2 frames");
    assert_eq!(e.row_count("default_db.t").unwrap(), 230);
}
#[tokio::test]
async fn an_import_logs_import_commands() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    let csv = write_csv(dir.path(), "only.csv", 100);
    e.execute(&format!(
        "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
        csv.display()
    ))
    .await
    .unwrap();
    let frames = frames_with(dir.path(), |c| matches!(c, WalCmd::Import { .. })).await;
    assert_eq!(frames.len(), 1, "a 100-row import is one transaction");
    let cmds = &frames[0];
    assert_eq!(cmds.len(), 1);
    let WalCmd::Import {
        db_name,
        table_name,
        segment_info,
        ..
    } = &cmds[0]
    else {
        panic!("expected ImportV2");
    };
    assert_eq!(db_name, "default_db");
    assert_eq!(table_name, "t");
    assert_eq!(segment_info.segment_id, 0);
    assert_eq!(segment_info.column_count, 2);
    assert_eq!(segment_info.row_count, 100);
    assert_eq!(segment_info.row_capacity, 8_388_608);
    assert_eq!(segment_info.block_infos.len(), 1);
    assert_eq!(segment_info.block_infos[0].row_count, 100);
    assert_eq!(segment_info.block_infos[0].row_capacity, 8192);
    assert_eq!(
        command_bytes(& cmds[0]),
        "170a00000064656661756c745f64620100000031010000007401000000300000000002000000000000006400000000000000000000000000000000008000000000000100000000006400002002000000010000000000000000000000010000000000000000000000",
        "the import command must stay byte-identical to the reference's"
    );
    assert_eq!(e.row_count("default_db.t").unwrap(), 100);
}
/// A `COPY` that spans several parse batches is still **one** transaction and
/// therefore one frame, as in the reference (`NewTxn::Import`).
#[tokio::test]
async fn a_long_import_is_still_one_frame() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    let csv = write_csv(dir.path(), "big.csv", 20_000);
    e.execute(&format!(
        "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
        csv.display()
    ))
    .await
    .unwrap();
    let frames = frames_with(dir.path(), |c| matches!(c, WalCmd::Import { .. })).await;
    assert_eq!(frames.len(), 1, "one import, one transaction");
    let cmds = &frames[0];
    assert_eq!(cmds.len(), 1);
    let WalCmd::Import { segment_info, .. } = &cmds[0] else {
        panic!("expected ImportV2");
    };
    assert_eq!(segment_info.segment_id, 0);
    assert_eq!(segment_info.row_count, 20_000);
    assert_eq!(
        segment_info
            .block_infos
            .iter()
            .map(|b| b.row_count)
            .collect::<Vec<_>>(),
        vec![8192, 8192, 3616]
    );
    assert_eq!(e.row_count("default_db.t").unwrap(), 20_000);
}
/// The dump that runs inside an import puts its `DumpIndexV2` in the **same**
/// frame (`ImportTxnStore::ToWalEntry`, `base_txn_store_impl.cpp:387`), one per
/// index, after the `ImportV2`.
#[tokio::test]
async fn an_indexed_import_logs_its_published_chunks_after_the_import() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE INDEX idx ON t(id);").await.unwrap();
    e.execute("CREATE INDEX ft ON t(name) USING fulltext;")
        .await
        .unwrap();
    let csv = write_csv(dir.path(), "idx.csv", 100);
    e.execute(&format!(
        "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
        csv.display()
    ))
    .await
    .unwrap();
    let entries = wal_entries(dir.path()).await;
    let import = entries
        .iter()
        .position(|entry| {
            entry
                .cmds
                .iter()
                .any(|cmd| matches!(cmd, WalCmd::Import { .. }))
        })
        .unwrap();
    assert!(matches!(
        entries[import].cmds.as_slice(),
        [WalCmd::Import { .. }]
    ));
    let cmds = &entries[import + 1].cmds;
    assert_eq!(cmds.len(), 2);
    let key = e.table_catalog_key("default_db.t").unwrap();
    let dumps: Vec<_> = cmds
        .iter()
        .filter_map(|c| match c {
            WalCmd::DumpIndex {
                index_name,
                segment_id,
                chunk_infos,
                deprecate_ids,
                table_key,
                ..
            } => Some((
                index_name.clone(),
                *segment_id,
                chunk_infos.clone(),
                deprecate_ids.clone(),
                table_key.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(dumps.len(), 2);
    assert_eq!(dumps[0].0, "idx");
    assert_eq!(dumps[0].1, 0);
    assert_eq!(dumps[0].4, key);
    let chunk = &dumps[0].2[0];
    assert_eq!(chunk.chunk_id, 0);
    assert_eq!(chunk.base_name, "");
    assert_eq!(chunk.row_count, 100);
    assert_eq!(chunk.term_count, 0);
    assert_eq!(chunk.deprecate_ts, u64::MAX);
    assert!(dumps[0].3.is_empty());
    assert_eq!(dumps[1].0, "ft");
    let chunk = &dumps[1].2[0];
    assert_eq!(chunk.base_name, "ft_0000000000000000");
    assert_eq!(chunk.row_count, 100);
    assert_eq!(chunk.term_count, 100);
    assert_eq!(e.row_count("default_db.t").unwrap(), 100);
}
/// A compaction appends the merged segment's dump to its own frame, with an
/// empty `table_key` (`CompactTxnStore` never sets it).
#[tokio::test]
async fn an_indexed_compaction_logs_the_dump_in_the_same_frame() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE INDEX idxc ON t(id);").await.unwrap();
    for (i, rows) in [100usize, 60, 40, 30].iter().enumerate() {
        let csv = write_csv(dir.path(), &format!("c{i}.csv"), *rows);
        e.execute(&format!(
            "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
            csv.display()
        ))
        .await
        .unwrap();
    }
    e.compact_all_segments("default_db.t").await.unwrap();
    let frames = frames_with(dir.path(), |c| matches!(c, WalCmd::Compact { .. })).await;
    assert_eq!(frames.len(), 1);
    let cmds = &frames[0];
    assert_eq!(cmds.len(), 2);
    let WalCmd::DumpIndex {
        index_name,
        segment_id,
        chunk_infos,
        table_key,
        ..
    } = &cmds[1]
    else {
        panic!("expected a DumpIndexV2 after the CompactV2");
    };
    assert_eq!(index_name, "idxc");
    assert_eq!(*segment_id, 4);
    assert_eq!(table_key, "");
    assert_eq!(chunk_infos.len(), 1);
    assert_eq!(chunk_infos[0].base_row_id, WalRowId::new(4, 0));
    assert_eq!(chunk_infos[0].row_count, 230);
    assert_eq!(chunk_infos[0].deprecate_ts, u64::MAX);
}
/// `CREATE TABLE … WITH (bloom_filter_columns = '…')` puts the flag into the
/// `CreateTableV2` command's column defs (`TableDef::WriteAdv` ->
/// `ColumnDef::WriteAdv`), which is the only place the reference records it:
/// `ColumnDef::ToJson` omits it, so the catalog's `tbl|col|…` record does not
/// carry it and a reader of that key space sees every flag as false.
#[tokio::test]
async fn a_create_table_logs_the_bloom_flag() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE bf (b BOOLEAN, i INT) WITH (bloom_filter_columns = 'b');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    for entry in wal_entries(dir.path()).await {
        eprintln!(
            "ENTRY {} ts={} cmds={:?}",
            entry.txn_id,
            entry.commit_ts,
            entry
                .cmds
                .iter()
                .map(|c| format!("{:?}", c.command_type()))
                .collect::<Vec<_>>()
        );
    }
    let table_def = wal_entries(dir.path())
        .await
        .iter()
        .flat_map(|entry| entry.cmds.iter())
        .find_map(|cmd| match cmd {
            WalCmd::CreateTable { table_def, .. } if table_def.table_name == "bf" => {
                Some(table_def.clone())
            }
            _ => None,
        })
        .expect("the CREATE TABLE frame");
    assert_eq!(
        table_def
            .columns
            .iter()
            .map(|c| c.build_bloom_filter)
            .collect::<Vec<_>>(),
        vec![true, false]
    );
}
/// A DDL frame names the target **the statement created**, not whatever else
/// the batch holds. The batch carries the whole C++ layout (the DDL mirrors it
/// inside `Catalog::capture`), so "the last table/index record" stops being the
/// new one as soon as the catalog has more than one - which is how a second
/// `CREATE INDEX` used to be logged as a copy of the first.
#[tokio::test]
async fn a_ddl_frame_names_the_target_the_statement_created() {
    use storage::wal::index_def::IndexDef;
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t1 (a INT, b VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE TABLE t2 (id INT);").await.unwrap();
    e.execute("CREATE INDEX i1 ON t1 (a);").await.unwrap();
    e.execute("CREATE INDEX i2 ON t2 (id);").await.unwrap();
    let mut tables: Vec<(String, Vec<String>)> = Vec::new();
    let mut indexes: Vec<(String, String)> = Vec::new();
    for entry in wal_entries(dir.path()).await {
        for cmd in &entry.cmds {
            match cmd {
                WalCmd::CreateTable { table_def, .. } => tables.push((
                    table_def.table_name.clone(),
                    table_def
                        .columns
                        .iter()
                        .map(|c| c.name.clone())
                        .collect::<Vec<_>>(),
                )),
                WalCmd::CreateIndex {
                    table_name,
                    index_base,
                    ..
                } => {
                    let IndexDef::Secondary { base, .. } = index_base else {
                        panic!("expected a secondary index, got {index_base:?}");
                    };
                    indexes.push((table_name.clone(), base.index_name.clone()));
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        tables,
        vec![
            ("t1".to_string(), vec!["a".to_string(), "b".to_string()]),
            ("t2".to_string(), vec!["id".to_string()]),
        ],
        "each table frame carries its own columns"
    );
    assert_eq!(
        indexes,
        vec![
            ("t1".to_string(), "i1".to_string()),
            ("t2".to_string(), "i2".to_string()),
        ],
        "each index frame carries its own name"
    );
}

/// An `UPDATE` that changes only a text column of a table with an
/// `EMBEDDING(FLOAT, …)` column rewrites the whole row. The rewritten row
/// must reach the WAL as the typed `AppendV2` beside the `DeleteV2` in the
/// same frame, because the block mirror is only written by the next
/// checkpoint. Sync the WAL, drop without another checkpoint and reopen: the
/// row's updated text, untouched vector and full-text/vector queries all have
/// to survive.
#[tokio::test]
async fn embedding_update_keeps_the_rewritten_row_in_wal_without_checkpoint() {
    use crate::new_catalog_ut as h;
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, content VARCHAR, v EMBEDDING(FLOAT, 4));")
        .await
        .unwrap();
    e.execute("CREATE INDEX ft ON t(content) USING FULLTEXT;")
        .await
        .unwrap();
    e.execute(
        "INSERT INTO t VALUES \
         (1, 'alpha one', [1, 0, 0, 0]), \
         (2, 'beta two', [0.1, -0.2, 1.234567, 0.3]), \
         (3, 'gamma three', [-1, 0.5, 0, 0]);",
    )
    .await
    .unwrap();
    // Checkpoint the initial rows so only the UPDATE is left in the WAL tail.
    e.flush().await.unwrap();

    e.execute("UPDATE t SET content = 'omega' WHERE id = 2;")
        .await
        .unwrap();
    // The kill point: WAL synced, block mirror not written since the last
    // checkpoint (the next checkpoint would write the rewritten row).
    e.txn.sync_wal().await.unwrap();

    let entries = wal_entries(dir.path()).await;
    let update = entries
        .iter()
        .find(|entry| {
            entry
                .cmds
                .iter()
                .any(|cmd| matches!(cmd, WalCmd::Delete { .. }))
        })
        .expect("the UPDATE has a WAL entry");
    assert_eq!(
        update.cmds.len(),
        2,
        "the UPDATE frame holds DeleteV2 + AppendV2: {:?}",
        update
            .cmds
            .iter()
            .map(|cmd| cmd.command_type())
            .collect::<Vec<_>>()
    );
    assert!(
        matches!(&update.cmds[0], WalCmd::Delete { row_ids, .. } if row_ids.len() == 1),
        "the frame deletes the old row"
    );
    let WalCmd::Append {
        table_name,
        row_ranges,
        block,
        ..
    } = &update.cmds[1]
    else {
        panic!("the second command is the rewritten row's AppendV2");
    };
    assert_eq!(table_name, "t");
    assert_eq!(row_ranges.iter().map(|(_, count)| *count).sum::<u64>(), 1);
    assert_eq!(block.len(), 3, "the appended row carries every column");

    // Simulate the kill: drop without another checkpoint, then reopen.
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(h::count(&e, "t").await, 3);
    assert_eq!(
        h::rows(&e, "SELECT id, content FROM t ORDER BY id;").await,
        vec![
            vec!["1".to_string(), "alpha one".to_string()],
            vec!["2".to_string(), "omega".to_string()],
            vec!["3".to_string(), "gamma three".to_string()],
        ]
    );
    assert_eq!(
        h::rows(&e, "SELECT v FROM t WHERE id = 2;").await,
        vec![vec!["[0.1,-0.2,1.234567,0.3]".to_string()]]
    );
    assert_eq!(
        h::rows(
            &e,
            "SELECT id FROM t SEARCH MATCH TEXT ('content', 'omega', 'topn=10');",
        )
        .await,
        vec![vec!["2".to_string()]]
    );
    assert_eq!(
        h::rows(
            &e,
            "SELECT id FROM t SEARCH MATCH VECTOR (v, [0.1,-0.2,1.234567,0.3], 'float', 'l2', 3) WITH (ef = 10);",
        )
        .await
        .first()
        .cloned(),
        Some(vec!["2".to_string()])
    );
}

/// The stored-text `Literal::Str` path added for a rewritten embedding row
/// (an `UPDATE` turns the stored `Value::Str` back into a literal) is
/// lossless only for `EMBEDDING(FLOAT, …)`, the type whose values are f32.
/// Other declared element types must fail the typed encoder instead of
/// silently rounding to f32.
#[test]
fn embedding_text_update_encoding_is_limited_to_declared_float() {
    use crate::engine::state::literal_to_block_value;
    use ::common::LogicalType;
    use parser::Literal;
    let text = Literal::Str("[0.1,-0.2,1.234567,0.3]".to_string());
    let float_decl = crate::wal_bridge::data_type_of_text("EMBEDDING(FLOAT, 4)").unwrap();
    let double_decl = crate::wal_bridge::data_type_of_text("EMBEDDING(DOUBLE, 4)").unwrap();
    match literal_to_block_value(&text, &LogicalType::Embedding(4), &float_decl) {
        Some(storage::data_block::BlockValue::Embedding(vector)) => {
            assert_eq!(vector, vec![0.1f32, -0.2f32, 1.234567f32, 0.3f32])
        }
        other => panic!("EMBEDDING(FLOAT) stored text must encode exactly, got {other:?}"),
    }
    assert!(
        literal_to_block_value(&text, &LogicalType::Embedding(4), &double_decl).is_none(),
        "EMBEDDING(DOUBLE) must not round through f32"
    );
}
