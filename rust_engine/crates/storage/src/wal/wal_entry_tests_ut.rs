use super::*;
use tempfile::tempdir;

const DEFAULT_VECTOR_SIZE: usize = 8192;

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:48` (`MockTableDesc2`).
fn mock_table_desc2() -> crate::wal::ddl_def::TableDef {
    use crate::wal::ddl_def::{
        ColumnDef, ConstantExpr, ConstraintType as RefConstraint, DataType,
        LogicalType as RefLogical, TableDef, TypeInfo,
    };
    let col = |id, lt, name: &str, cons: Vec<RefConstraint>| ColumnDef {
        id,
        column_type: DataType {
            logical_type: lt,
            type_info: TypeInfo::None,
        },
        name: name.to_string(),
        constraints: cons,
        comment: String::new(),
        default_expr: ConstantExpr::Null,
        build_bloom_filter: false,
    };
    TableDef {
        schema_name: "default_db".to_string(),
        table_name: "tbl1".to_string(),
        table_comment: String::new(),
        columns: vec![
            col(
                0,
                RefLogical::TinyInt,
                "tiny_int_col",
                vec![RefConstraint::Unique, RefConstraint::NotNull],
            ),
            col(
                1,
                RefLogical::BigInt,
                "big_int_col",
                vec![RefConstraint::PrimaryKey],
            ),
            col(
                2,
                RefLogical::Double,
                "double_col",
                vec![RefConstraint::NotNull],
            ),
        ],
    }
}

/// C++: `wal_entry_ut.cpp:83` (`MakeSegmentInfo`). Note the reference
/// builds a local `block_infos_` vector and never assigns it, so the
/// returned `block_infos_` stays empty; mirror that.
fn make_segment_info(
    row_count: usize,
    _commit_ts: TxnTimeStamp,
    column_count: usize,
) -> WalSegmentInfo {
    WalSegmentInfo {
        segment_id: 0,
        column_count: column_count as u64,
        row_count: row_count as u64,
        actual_row_count: row_count as u64,
        row_capacity: (row_count * 2) as u64,
        block_infos: Vec::new(),
    }
}

fn mock_block_columns(row_count: usize) -> Vec<crate::wal::block::BlockColumn> {
    use crate::wal::block::{BlockColumn, ColumnValues};
    use crate::wal::ddl_def::{DataType, LogicalType, TypeInfo};
    let bools: Vec<bool> = (0..row_count).map(|i| i % 2 == 0).collect();
    let tinies: Vec<i8> = (0..row_count).map(|i| i as i8).collect();
    vec![
        BlockColumn::new(
            DataType {
                logical_type: LogicalType::Boolean,
                type_info: TypeInfo::None,
            },
            ColumnValues::Bools(bools),
        ),
        BlockColumn::new(
            DataType {
                logical_type: LogicalType::TinyInt,
                type_info: TypeInfo::None,
            },
            ColumnValues::TinyInts(tinies),
        ),
    ]
}

fn data_entry(commit_ts: TxnTimeStamp) -> WalEntry {
    let row_count = DEFAULT_VECTOR_SIZE;
    WalEntry::new(
        0,
        commit_ts,
        vec![
            WalCmd::CreateDatabase {
                db_name: "default2".to_string(),
                db_id: "1".to_string(),
                db_comment: "default2_comment".to_string(),
            },
            WalCmd::CreateTable {
                db_name: "default_db".to_string(),
                db_id: "0".to_string(),
                table_id: "1".to_string(),
                table_def: mock_table_desc2(),
            },
            WalCmd::Import {
                db_name: "default_db".to_string(),
                db_id: "0".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "1".to_string(),
                segment_info: make_segment_info(row_count, commit_ts, 2),
            },
            WalCmd::Append {
                db_name: "db1".to_string(),
                db_id: "2".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "1".to_string(),
                row_ranges: vec![(WalRowId::new(0, 0), 8192)],
                block: mock_block_columns(row_count),
            },
        ],
    )
}

/// C++: `wal_entry_ut.cpp:103` (`MockWalFile`).
fn mock_wal_file(path: &Path) {
    for commit_ts in 0..3u64 {
        append_entries(path, &[data_entry(commit_ts)]).unwrap();
    }
    append_entries(
        path,
        &[WalEntry::new(
            0,
            5,
            vec![WalCmd::Compact {
                db_name: "db1".to_string(),
                db_id: "2".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "1".to_string(),
                index_names: Vec::new(),
                index_ids: Vec::new(),
                new_segment_infos: (0..3).map(|_| make_segment_info(1, 0, 2)).collect(),
                deprecated_segment_ids: vec![0, 1, 2],
            }],
        )],
    )
    .unwrap();
    append_entries(
        path,
        &[WalEntry::new(
            0,
            3,
            vec![WalCmd::Checkpoint { max_commit_ts: 123 }],
        )],
    )
    .unwrap();
    append_entries(
        path,
        &[WalEntry::new(
            0,
            4,
            vec![WalCmd::DropTable {
                db_name: "db1".to_string(),
                db_id: "2".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "1".to_string(),
                create_ts: 1,
                table_key: "table_key".to_string(),
            }],
        )],
    )
    .unwrap();
}

async fn wal_entry_offsets(path: &Path) -> Vec<usize> {
    let mut offsets = Vec::new();
    let mut iter = WalEntryIterator::make(path, false).await.unwrap();
    while iter.has_next() {
        offsets.push(iter.get_offset());
        if iter.next().is_none() {
            break;
        }
    }
    offsets
}

fn corrupt_entry(path: &Path, entry_offset: usize) {
    let offset = entry_offset + WAL_ENTRY_HEADER_LEN;
    let mut buf = std::fs::read(path).unwrap();
    buf[offset] ^= 0xFF;
    std::fs::write(path, buf).unwrap();
}

async fn mock_wal_file_without_checkpoint(path: &Path) -> Vec<usize> {
    mock_wal_file(path);
    let offsets = wal_entry_offsets(path).await;
    assert!(
        offsets.len() >= 5,
        "mock WAL produced {} entries",
        offsets.len()
    );
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(offsets[4] as u64).unwrap();
    offsets[..4].to_vec()
}

async fn mock_wal_pair(newer: &Path, older: &Path) -> Vec<usize> {
    mock_wal_file(older);
    mock_wal_file_without_checkpoint(newer).await
}

async fn replay_to_first_checkpoint(iterator: &mut WalListIterator) -> TxnTimeStamp {
    let mut max_commit_ts = 0;
    while iterator.has_next().await {
        let Some(entry) = iterator.next() else {
            break;
        };
        if let Some(ts) = entry.checkpoint_ts() {
            max_commit_ts = ts;
            break;
        }
    }
    max_commit_ts
}

async fn drain_wal_list(iterator: &mut WalListIterator) -> Vec<TxnTimeStamp> {
    let mut commit_tss = Vec::new();
    while iterator.has_next().await {
        let Some(entry) = iterator.next() else {
            break;
        };
        commit_tss.push(entry.commit_ts);
    }
    commit_tss
}

/// The command encoding is byte-for-byte the reference's writer
/// (`WalEntry::WriteAdv` at `wal_entry_impl.cpp:2193` +
/// `WalCmdDeleteV2::WriteAdv` at `:1345`). The expected frame is spelled
/// out field by field — `[size][checksum][txn_id][commit_ts][cmd_count]`
/// `[type][db_name][db_id][table_name][table_id][row_count]`
/// `[segment_id][segment_offset][size]` — and the checksum is filled in
/// with the shared CRC-32/IEEE (`crc32_ieee`), which is what
/// `CRC32IEEE::makeCRC` computes with the checksum field zeroed.
#[tokio::test]
async fn delete_entry_matches_the_cpp_writer_byte_for_byte() {
    let entry = WalEntry::new(
        3,
        7,
        vec![WalCmd::Delete {
            db_name: "db1".to_string(),
            db_id: "1".to_string(),
            table_name: "tbl1".to_string(),
            table_id: "2".to_string(),
            row_ids: vec![WalRowId::new(1, 3)],
        }],
    );

    let size = 70i32;
    let mut expected = Vec::new();
    expected.extend_from_slice(&size.to_le_bytes()); // size_
    expected.extend_from_slice(&0u32.to_le_bytes()); // checksum_, patched below
    expected.extend_from_slice(&3i64.to_le_bytes()); // txn_id_
    expected.extend_from_slice(&7u64.to_le_bytes()); // commit_ts_
    expected.extend_from_slice(&1i32.to_le_bytes()); // cmd count
    expected.push(25); // WalCommandType::DELETE_V2
    for text in ["db1", "1", "tbl1", "2"] {
        expected.extend_from_slice(&(text.len() as i32).to_le_bytes());
        expected.extend_from_slice(text.as_bytes());
    }
    expected.extend_from_slice(&1i32.to_le_bytes()); // row id count
                                                     // `RowID` is a union over `u64` whose little-endian members are
                                                     // `{segment_offset_, segment_id_}` in that order
                                                     // (`src/parser/type/complex/row_id.h:36-47`).
    expected.extend_from_slice(&3u32.to_le_bytes()); // segment_offset
    expected.extend_from_slice(&1u32.to_le_bytes()); // segment_id
    expected.extend_from_slice(&size.to_le_bytes()); // trailing size copy
    assert_eq!(expected.len(), size as usize);
    let checksum = crc32_ieee(&expected);
    expected[4..8].copy_from_slice(&checksum.to_le_bytes());

    let mut written = Vec::new();
    entry.write_adv(&mut written);
    assert_eq!(written, expected);
    assert_eq!(entry.size_in_bytes(), size as usize);
    assert_eq!(WalEntry::read_adv(&written), Some((entry, size as usize)));
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:212` (`ReadWriteV2`).
#[tokio::test]
async fn read_write_v2_roundtrips_every_command() {
    let entry = WalEntry::new(
        0,
        0,
        vec![
            WalCmd::CreateDatabase {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                db_comment: "default2_comment".to_string(),
            },
            WalCmd::DropDatabase {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                create_ts: 1,
            },
            WalCmd::CreateTable {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_id: "2".to_string(),
                table_def: mock_table_desc2(),
            },
            WalCmd::DropTable {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                create_ts: 1,
                table_key: "table_key".to_string(),
            },
            WalCmd::Import {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                segment_info: make_segment_info(100, 8, 2),
            },
            WalCmd::CreateIndex {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                index_id: "3".to_string(),
                index_base: {
                    use crate::wal::index_def::{IndexBase, IndexDef, IndexType};
                    IndexDef::Secondary {
                        base: IndexBase {
                            index_type: IndexType::Secondary,
                            index_name: "idx1".to_string(),
                            index_comment: "test comment".to_string(),
                            file_name: "idx1_tbl1".to_string(),
                            column_names: vec!["col1".to_string(), "col2".to_string()],
                        },
                        cardinality: 0,
                        is_json: false,
                    }
                },
                segment_index_infos: Vec::new(),
                table_key: "table_key".to_string(),
            },
            WalCmd::DropIndex {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                index_name: "idx1".to_string(),
                index_id: "3".to_string(),
                create_ts: 1,
                index_key: "index_key".to_string(),
            },
            WalCmd::Append {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                row_ranges: vec![(WalRowId::new(0, 0), DEFAULT_VECTOR_SIZE as u64)],
                block: mock_block_columns(DEFAULT_VECTOR_SIZE),
            },
            WalCmd::Delete {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                row_ids: vec![WalRowId::new(1, 3)],
            },
            WalCmd::Checkpoint { max_commit_ts: 123 },
            WalCmd::Compact {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                index_names: Vec::new(),
                index_ids: Vec::new(),
                new_segment_infos: (0..3).map(|_| make_segment_info(1, 0, 2)).collect(),
                deprecated_segment_ids: vec![0, 1, 2],
            },
            WalCmd::DumpIndex {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                index_name: "idx1".to_string(),
                index_id: "3".to_string(),
                segment_id: 0,
                chunk_infos: vec![WalChunkIndexInfo {
                    chunk_id: 2,
                    base_name: "base_name".to_string(),
                    base_row_id: WalRowId::new(0, 0),
                    row_count: 4,
                    term_count: 0,
                    index_size: 0,
                    deprecate_ts: 0,
                }],
                deprecate_ids: vec![0, 1],
                table_key: "table_key".to_string(),
            },
            WalCmd::RenameTable {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                new_table_name: "tbl2".to_string(),
                old_table_key: "old_table_key".to_string(),
            },
            WalCmd::AddColumns {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                column_idx_list: vec![3, 4],
                column_defs: vec![
                    {
                        use crate::wal::ddl_def::{
                            ColumnDef as RCol, ConstantExpr as RConst, DataType as RType,
                            LogicalType as RLogic, TypeInfo as RTI,
                        };
                        RCol {
                            id: 3,
                            column_type: RType {
                                logical_type: RLogic::Boolean,
                                type_info: RTI::None,
                            },
                            name: "boolean_col".to_string(),
                            constraints: Vec::new(),
                            comment: String::new(),
                            default_expr: RConst::Null,
                            build_bloom_filter: false,
                        }
                    },
                    {
                        use crate::wal::ddl_def::{
                            ColumnDef as RCol, ConstantExpr as RConst, DataType as RType,
                            EmbeddingDataType as RElem, LogicalType as RLogic, TypeInfo as RTI,
                        };
                        RCol {
                            id: 4,
                            column_type: RType {
                                logical_type: RLogic::Embedding,
                                type_info: RTI::Embedding {
                                    element_type: RElem::Float,
                                    dimension: 16,
                                },
                            },
                            name: "embedding_col".to_string(),
                            constraints: Vec::new(),
                            comment: String::new(),
                            default_expr: RConst::Null,
                            build_bloom_filter: false,
                        }
                    },
                ],
                table_key: "table_key".to_string(),
            },
            WalCmd::DropColumns {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                column_names: vec!["boolean_col".to_string(), "embedding_col".to_string()],
                column_ids: vec![3, 4],
                table_key: "table_key".to_string(),
                column_keys: vec!["column_key1".to_string(), "column_key2".to_string()],
            },
            WalCmd::KvBatch {
                kind: KvBatchKind::Catalog,
                writes: vec![
                    (b"tbl:1".to_vec(), b"value".to_vec()),
                    (b"idx:2".to_vec(), Vec::new()),
                ],
            },
            WalCmd::CreateTableSnapshot {
                db_name: "db1".to_string(),
                table_name: "tbl1".to_string(),
                snapshot_name: "snap1".to_string(),
                max_commit_ts: 7,
            },
            WalCmd::CreateDbSnapshot {
                db_name: "db1".to_string(),
                snapshot_name: "snap2".to_string(),
                max_commit_ts: 9,
            },
            WalCmd::CreateSystemSnapshot {
                snapshot_name: "snap3".to_string(),
                max_commit_ts: 11,
            },
            WalCmd::RestoreTableSnapshot {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                snapshot_name: "snap1".to_string(),
                table_def: mock_table_desc2(),
                segment_infos: vec![make_segment_info(100, 8, 2)],
                index_cmds: vec![WalCmd::CreateIndex {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    index_id: "3".to_string(),
                    index_base: {
                        use crate::wal::index_def::{IndexBase, IndexDef, IndexType};
                        IndexDef::Secondary {
                            base: IndexBase {
                                index_type: IndexType::Secondary,
                                index_name: "idx1".to_string(),
                                index_comment: String::new(),
                                file_name: "idx1_tbl1".to_string(),
                                column_names: vec!["col1".to_string()],
                            },
                            cardinality: 0,
                            is_json: false,
                        }
                    },
                    segment_index_infos: Vec::new(),
                    table_key: "table_key".to_string(),
                }],
                files: vec![
                    "db_1/tbl_2/seg_0/blk_0/0.col".to_string(),
                    "db_1/tbl_2/seg_0/blk_0/version".to_string(),
                ],
            },
            WalCmd::RestoreDatabaseSnapshot {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                db_comment: String::new(),
                snapshot_name: "snap2".to_string(),
                table_cmds: vec![WalCmd::RestoreTableSnapshot {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    snapshot_name: "snap2".to_string(),
                    table_def: mock_table_desc2(),
                    segment_infos: Vec::new(),
                    index_cmds: Vec::new(),
                    files: vec!["db_1/tbl_2/seg_0/blk_0/0.col".to_string()],
                }],
            },
            WalCmd::RestoreSystemSnapshot {
                snapshot_name: "snap3".to_string(),
                db_cmds: vec![WalCmd::RestoreDatabaseSnapshot {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    db_comment: "c".to_string(),
                    snapshot_name: "snap3".to_string(),
                    table_cmds: Vec::new(),
                }],
            },
        ],
    );

    let expected = entry.size_in_bytes();
    let mut buf = Vec::with_capacity(expected);
    entry.write_adv(&mut buf);
    assert_eq!(buf.len(), expected);

    let (decoded, consumed) = WalEntry::read_adv(&buf).expect("decode entry");
    assert_eq!(decoded, entry);
    assert_eq!(consumed, expected);
}

/// `WalCmdCreateTableSnapshot::WriteAdv` (`wal_entry_impl.cpp:1289`),
/// `WalCmdCreateDBSnapshot::WriteAdv` (`:1297`) and
/// `WalCmdCreateSystemSnapshot::WriteAdv` (`:1304`): the type byte, then
/// each string as `[i32 length][bytes]`, then the `max_commit_ts` as a
/// little-endian `u64`.
#[tokio::test]
async fn create_snapshot_commands_write_the_reference_layout() {
    fn string(bytes: &mut Vec<u8>, value: &str) {
        bytes.extend_from_slice(&(value.len() as i32).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }

    let mut buf = Vec::new();
    encode_cmd(
        &mut buf,
        &WalCmd::CreateTableSnapshot {
            db_name: "default_db".to_string(),
            table_name: "snap_t".to_string(),
            snapshot_name: "s1".to_string(),
            max_commit_ts: 21,
        },
    );
    let mut want = vec![110u8];
    string(&mut want, "default_db");
    string(&mut want, "snap_t");
    string(&mut want, "s1");
    want.extend_from_slice(&21u64.to_le_bytes());
    assert_eq!(buf, want);

    let mut buf = Vec::new();
    encode_cmd(
        &mut buf,
        &WalCmd::CreateDbSnapshot {
            db_name: "default_db".to_string(),
            snapshot_name: "s2".to_string(),
            max_commit_ts: 23,
        },
    );
    let mut want = vec![111u8];
    string(&mut want, "default_db");
    string(&mut want, "s2");
    want.extend_from_slice(&23u64.to_le_bytes());
    assert_eq!(buf, want);

    let mut buf = Vec::new();
    encode_cmd(
        &mut buf,
        &WalCmd::CreateSystemSnapshot {
            snapshot_name: "s3".to_string(),
            max_commit_ts: 25,
        },
    );
    let mut want = vec![112u8];
    string(&mut want, "s3");
    want.extend_from_slice(&25u64.to_le_bytes());
    assert_eq!(buf, want);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:339`
/// (`WalEntryIterator`).
#[tokio::test]
async fn wal_entry_iterator_replay_stops_at_checkpoint() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);

    let mut iterator = WalEntryIterator::make(&wal_file, true).await.unwrap();
    assert_eq!(iterator.get_all_entries().len(), 6);

    let mut replay_entries = Vec::new();
    let mut max_commit_ts = 0;
    let mut iterator = WalEntryIterator::make(&wal_file, true).await.unwrap();
    while iterator.has_next() {
        let Some(entry) = iterator.next() else {
            break;
        };
        if let Some(ts) = entry.checkpoint_ts() {
            max_commit_ts = ts;
            break;
        }
        replay_entries.push(entry);
    }
    while iterator.has_next() {
        let Some(entry) = iterator.next() else {
            break;
        };
        if entry.commit_ts > max_commit_ts {
            replay_entries.push(entry);
        }
    }

    assert_eq!(max_commit_ts, 123);
    assert_eq!(replay_entries.len(), 1);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:409`
/// (`WalListIterator`).
#[tokio::test]
async fn wal_list_iterator_replay_stops_at_checkpoint() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    mock_wal_file(&wal_file1);
    mock_wal_file(&wal_file2);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
        .await
        .unwrap();
    assert_eq!(drain_wal_list(&mut iterator).await.len(), 12);

    let mut iterator = WalListIterator::new(&[wal_file1, wal_file2]).await.unwrap();
    let mut replay_entries = Vec::new();
    let mut max_commit_ts = 0;
    while iterator.has_next().await {
        let Some(entry) = iterator.next() else {
            break;
        };
        if let Some(ts) = entry.checkpoint_ts() {
            max_commit_ts = ts;
            break;
        }
        replay_entries.push(entry);
    }
    while iterator.has_next().await {
        let Some(entry) = iterator.next() else {
            break;
        };
        if entry.commit_ts > max_commit_ts {
            replay_entries.push(entry);
        }
    }
    assert_eq!(max_commit_ts, 123);
    assert_eq!(replay_entries.len(), 1);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:564`
/// (`DamagedEntryBeforeCheckpointIsIgnored`).
#[tokio::test]
async fn damaged_entry_before_checkpoint_is_ignored() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);
    let offsets = wal_entry_offsets(&wal_file).await;
    assert!(!offsets.is_empty());
    let size_before = std::fs::metadata(&wal_file).unwrap().len();
    corrupt_entry(&wal_file, offsets[0]);

    let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
        .await
        .unwrap();
    assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
    assert_eq!(std::fs::metadata(&wal_file).unwrap().len(), size_before);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:582`
/// (`DamagedEntryTruncatesWalFile`).
#[tokio::test]
async fn damaged_entry_truncates_wal_file() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
    corrupt_entry(&wal_file1, offsets[2]);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2])
        .await
        .unwrap();
    assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
    assert_eq!(
        std::fs::metadata(&wal_file1).unwrap().len(),
        offsets[2] as u64
    );
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:597`
/// (`DamagedFirstEntryDropsWalFile`).
#[tokio::test]
async fn damaged_first_entry_drops_wal_file() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
    corrupt_entry(&wal_file1, offsets[0]);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
        .await
        .unwrap();
    assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
    assert!(!wal_file1.exists());
    assert!(wal_file2.exists());
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:614`
/// (`DamagedTailAfterCheckpointIsTruncated`).
#[tokio::test]
async fn damaged_tail_after_checkpoint_is_truncated() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);
    let offsets = wal_entry_offsets(&wal_file).await;
    assert_eq!(offsets.len(), 6);
    corrupt_entry(&wal_file, offsets[5]);

    let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
        .await
        .unwrap();
    let drained = drain_wal_list(&mut iterator).await;
    assert_eq!(
        std::fs::metadata(&wal_file).unwrap().len(),
        offsets[5] as u64
    );
    assert_eq!(drained.len(), 5);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:634`
/// (`DamagedOlderFileDropsNewerOnes`).
#[tokio::test]
async fn damaged_older_file_drops_newer_ones() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let wal_file3 = dir.path().join("wal3.log");
    let offsets = mock_wal_pair(&wal_file1, &wal_file3).await;
    mock_wal_file_without_checkpoint(&wal_file2).await;
    assert_eq!(offsets.len(), 4);

    corrupt_entry(&wal_file1, offsets[2]);
    corrupt_entry(&wal_file2, offsets[0]);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone(), wal_file3])
        .await
        .unwrap();
    let drained = drain_wal_list(&mut iterator).await;
    assert_eq!(
        std::fs::metadata(&wal_file1).unwrap().len(),
        offsets[2] as u64
    );
    assert!(!wal_file2.exists());
    assert_eq!(drained.len(), 6);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:657`
/// (`NoCheckpointStillPurgesDamage`).
#[tokio::test]
async fn no_checkpoint_still_purges_damage() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let offsets = mock_wal_file_without_checkpoint(&wal_file1).await;
    mock_wal_file_without_checkpoint(&wal_file2).await;
    assert_eq!(offsets.len(), 4);
    corrupt_entry(&wal_file1, offsets[1]);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2])
        .await
        .unwrap();
    let drained = drain_wal_list(&mut iterator).await;
    assert_eq!(
        std::fs::metadata(&wal_file1).unwrap().len(),
        offsets[1] as u64
    );
    assert_eq!(drained.len(), 5);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:676`
/// (`TornTailStopsIteration`).
#[tokio::test]
async fn torn_tail_stops_iteration() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);
    let offsets = wal_entry_offsets(&wal_file).await;
    assert!(offsets.len() >= 6);
    let file = OpenOptions::new().write(true).open(&wal_file).unwrap();
    file.set_len(offsets[5] as u64 + 5).unwrap();

    let mut iter = WalEntryIterator::make(&wal_file, false).await.unwrap();
    let entries = iter.get_all_entries();
    assert_eq!(entries.len(), 5);
    assert!(!iter.is_good());
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:713`
/// (`CorruptedTrailingSizeIsRecoveredByForwardScan`).
#[tokio::test]
async fn corrupted_trailing_size_is_recovered_by_forward_scan() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);
    let offsets = wal_entry_offsets(&wal_file).await;
    assert!(offsets.len() >= 6);

    let mut buf = std::fs::read(&wal_file).unwrap();
    let leading = i32::from_le_bytes(buf[offsets[5]..offsets[5] + 4].try_into().unwrap()) as usize;
    let trail_pos = offsets[5] + leading - 4;
    buf[trail_pos..trail_pos + 4].copy_from_slice(&1024i32.to_le_bytes());
    std::fs::write(&wal_file, buf).unwrap();

    let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
        .await
        .unwrap();
    let drained = drain_wal_list(&mut iterator).await;
    assert_eq!(
        std::fs::metadata(&wal_file).unwrap().len(),
        offsets[5] as u64
    );
    assert_eq!(drained.len(), 5);
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:735`
/// (`EmptyWalFileIsNotAnError`).
#[tokio::test]
async fn empty_wal_file_is_not_an_error() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    std::fs::write(&wal_file, []).unwrap();

    let mut iter = WalEntryIterator::make(&wal_file, false).await.unwrap();
    assert!(iter.get_all_entries().is_empty());
    assert!(iter.is_good());
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:749`
/// (`FileShorterThanEntrySize`).
#[tokio::test]
async fn file_shorter_than_entry_size_is_empty() {
    let dir = tempdir().unwrap();
    let wal_file = dir.path().join("wal.log");
    mock_wal_file(&wal_file);
    let file = OpenOptions::new().write(true).open(&wal_file).unwrap();
    file.set_len(2).unwrap();

    let mut forward = WalEntryIterator::make(&wal_file, false).await.unwrap();
    assert!(forward.get_all_entries().is_empty());
    assert!(!forward.is_good());

    let mut backward = WalEntryIterator::make(&wal_file, true).await.unwrap();
    assert!(backward.get_all_entries().is_empty());
    assert!(!backward.is_good());
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:768`
/// (`AllFilesPurgedLeavesEmptyList`).
#[tokio::test]
async fn all_files_purged_leaves_empty_list() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let offsets1 = mock_wal_file_without_checkpoint(&wal_file1).await;
    let offsets2 = mock_wal_file_without_checkpoint(&wal_file2).await;
    assert_eq!(offsets1.len(), 4);
    assert_eq!(offsets2.len(), 4);

    corrupt_entry(&wal_file1, offsets1[0]);
    corrupt_entry(&wal_file2, offsets2[0]);

    let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
        .await
        .unwrap();
    assert!(!wal_file1.exists());
    assert!(!wal_file2.exists());
    assert!(!iterator.has_next().await);
    assert!(iterator.next().is_none());
}

/// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:793`
/// (`DamageAccumulatesToCheckpointFile`).
#[tokio::test]
async fn damage_accumulates_to_checkpoint_file() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let wal_file3 = dir.path().join("wal3.log");
    let wal_file4 = dir.path().join("wal4.log");
    let offsets1 = mock_wal_file_without_checkpoint(&wal_file1).await;
    mock_wal_file_without_checkpoint(&wal_file2).await;
    let offsets3 = mock_wal_file_without_checkpoint(&wal_file3).await;
    mock_wal_file(&wal_file4);
    assert_eq!(offsets1.len(), 4);
    assert_eq!(offsets3.len(), 4);

    corrupt_entry(&wal_file1, offsets1[2]);
    corrupt_entry(&wal_file3, offsets3[0]);

    let mut iterator = WalListIterator::new(&[
        wal_file1.clone(),
        wal_file2.clone(),
        wal_file3.clone(),
        wal_file4.clone(),
    ])
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(&wal_file1).unwrap().len(),
        offsets1[2] as u64
    );
    assert!(wal_file2.exists());
    assert!(!wal_file3.exists());
    assert!(wal_file4.exists());
    assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
}

/// The purge drops only files it has to; the retained list starts at the
/// checkpoint file. C++: `wal_entry_impl.cpp:2532`.
#[tokio::test]
async fn purge_keeps_the_checkpoint_file_at_the_front() {
    let dir = tempdir().unwrap();
    let wal_file1 = dir.path().join("wal.log");
    let wal_file2 = dir.path().join("wal2.log");
    let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
    corrupt_entry(&wal_file1, offsets[0]);

    let iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
        .await
        .unwrap();
    assert_eq!(iterator.files().len(), 1);
    assert_eq!(iterator.files()[0], wal_file2);
}

/// A command type the port does not model must not truncate the log.
///
/// `ALTER_INDEX_V2` carries an `InitParameter` list; `decode_cmd` used to
/// return `None` for it, and `decode_entries` stops at the first `None`, so
/// every later commit in that log — the rows a restart has to replay — was
/// silently dropped.
#[test]
fn an_alter_index_frame_does_not_truncate_the_log() {
    // One frame: ALTER_INDEX_V2 with six strings and one parameter, then a
    // CHECKPOINT_V2 in the *next* frame.
    let mut alter = Vec::new();
    put_i32(&mut alter, 0); // size
    put_u32(&mut alter, 0); // checksum
    put_i64(&mut alter, 7); // txn id
    put_u64(&mut alter, 20); // commit ts
    put_i32(&mut alter, 1); // one command
    put_i8(&mut alter, WalCommandType::AlterIndexV2 as i8);
    for s in ["db", "1", "t", "2", "idx", "3"] {
        put_str(&mut alter, s);
    }
    put_i32(&mut alter, 1); // one parameter
    put_str(&mut alter, "compress_to_rabitq");
    put_str(&mut alter, "");
    put_i32(&mut alter, 0); // trailing size
    let size = alter.len() as i32;
    alter[0..4].copy_from_slice(&size.to_le_bytes());
    let end = alter.len();
    alter[end - 4..].copy_from_slice(&size.to_le_bytes());
    let checksum = crc32_ieee(&alter);
    alter[4..8].copy_from_slice(&checksum.to_le_bytes());

    let mut checkpoint = Vec::new();
    WalEntry::new(8, 22, vec![WalCmd::Checkpoint { max_commit_ts: 21 }]).write_adv(&mut checkpoint);

    let mut log = alter.clone();
    log.extend_from_slice(&checkpoint);
    let mut entries = Vec::new();
    let mut rest: &[u8] = &log;
    while let Some((entry, size)) = WalEntry::read_adv(rest) {
        entries.push(entry);
        rest = &rest[size..];
    }
    assert_eq!(
        entries.len(),
        2,
        "the checkpoint after ALTER INDEX was lost"
    );
    assert_eq!(entries[1].commit_ts, 22);
    assert!(entries[1].is_checkpoint());
    // The parameters are the command's content: replay applies them, so a
    // decode that dropped them left a re-optimised index with its old
    // configuration.
    assert_eq!(
        entries[0].cmds,
        vec![WalCmd::AlterIndex {
            db_name: "db".into(),
            db_id: "1".into(),
            table_name: "t".into(),
            table_id: "2".into(),
            index_name: "idx".into(),
            index_id: "3".into(),
            params: vec![("compress_to_rabitq".into(), "".into())],
        }]
    );
}

/// `ALTER INDEX` must round-trip through the writer unchanged, parameters
/// included, and the bytes must be the reference's layout
/// (`wal_entry_impl.cpp:1394`).
#[test]
fn alter_index_roundtrips_through_write_adv() {
    let cmd = WalCmd::AlterIndex {
        db_name: "db".into(),
        db_id: "7".into(),
        table_name: "t".into(),
        table_id: "9".into(),
        index_name: "idx".into(),
        index_id: "11".into(),
        params: vec![
            ("compress_to_lvq".into(), "".into()),
            ("lvq_avg".into(), "".into()),
        ],
    };
    let entry = WalEntry::new(5, 6, vec![cmd.clone()]);
    let mut bytes = Vec::new();
    entry.write_adv(&mut bytes);
    assert_eq!(WalEntry::read_adv(&bytes), Some((entry, bytes.len())));
}
