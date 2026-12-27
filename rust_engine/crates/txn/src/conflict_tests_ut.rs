use super::*;

fn append(table: &str) -> TxnOp {
    TxnOp::Append {
        table: table.into(),
    }
}

fn delete(table: &str, rows: &[u64]) -> TxnOp {
    TxnOp::Delete {
        table: table.into(),
        rows: rows.to_vec(),
    }
}

fn update(table: &str, rows: &[u64], segments: &[u32]) -> TxnOp {
    TxnOp::Update {
        table: table.into(),
        rows: rows.to_vec(),
        segments: segments.to_vec(),
    }
}

fn compact(table: &str, segments: &[u32]) -> TxnOp {
    TxnOp::Compact {
        table: table.into(),
        segments: segments.to_vec(),
    }
}

fn create_index(table: &str, index: &str, columns: &[&str]) -> TxnOp {
    TxnOp::CreateIndex {
        table: table.into(),
        index: index.into(),
        columns: columns.iter().map(|c| (*c).into()).collect(),
    }
}

fn drop_index(table: &str, index: &str) -> TxnOp {
    TxnOp::DropIndex {
        table: table.into(),
        index: index.into(),
    }
}

fn dump(table: &str, index: &str, segments: &[u32]) -> TxnOp {
    TxnOp::DumpMemIndex {
        table: table.into(),
        index: index.into(),
        segments: segments.to_vec(),
    }
}

fn drop_table(db: &str, table: &str) -> TxnOp {
    TxnOp::DropTable {
        db: db.into(),
        table: table.into(),
    }
}

fn drop_db(db: &str) -> TxnOp {
    TxnOp::DropDatabase { db: db.into() }
}

/// `CreateTableSnapshot` covers one table; `CreateSystemSnapshot` covers
/// none, which is why the field is optional.
fn snapshot(name: &str, table: Option<&str>) -> TxnOp {
    TxnOp::Snapshot {
        name: name.into(),
        table: table.map(Into::into),
    }
}

/// `new_txn_impl.cpp:3347-3424`: an append is table level - the row range
/// does not exist yet when the check runs.
#[test]
fn append_conflicts_with_schema_and_index_changes_only() {
    let add = TxnOp::AddColumn {
        table: "db.t".into(),
    };
    assert_eq!(
        conflict_between(&append("db.t"), &add),
        Some(Conflict::NoRetry)
    );
    // Symmetric, and `Retry` rather than `NoRetry`: an append already in
    // flight carries the old column count in its WAL entry, so a schema
    // change that commits after it must re-run against the settled buffer
    // (`conflict.rs`'s `AddColumn` arm explains why the port needs this
    // where the reference relies on the block lock).
    assert_eq!(
        conflict_between(&add, &append("db.t")),
        Some(Conflict::Retry)
    );
    // ... and the two sides of a fully qualified name still match.
    assert_eq!(conflict_between(&add, &append("t")), Some(Conflict::Retry));
    // An append on another table is untouched.
    assert_eq!(conflict_between(&add, &append("db.other")), None);

    let index = TxnOp::CreateIndex {
        table: "db.t".into(),
        index: "i".into(),
        columns: vec!["c".into()],
    };
    assert_eq!(
        conflict_between(&append("db.t"), &index),
        Some(Conflict::Retry)
    );
    // `CreateIndex` has the mirrored rule of its own.
    assert_eq!(
        conflict_between(&index, &append("db.t")),
        Some(Conflict::Retry)
    );

    // Another table's schema change is not this append's business.
    let other = TxnOp::AddColumn {
        table: "db.u".into(),
    };
    assert_eq!(conflict_between(&append("db.t"), &other), None);
    // Two appends never conflict: the allocator hands out disjoint ranges.
    assert_eq!(conflict_between(&append("db.t"), &append("db.t")), None);
}

/// `new_txn_impl.cpp:4147-4169`: two deletes are row level.
#[test]
fn deletes_conflict_only_on_overlapping_rows() {
    assert_eq!(
        conflict_between(&delete("db.t", &[1, 2]), &delete("db.t", &[2, 3])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&delete("db.t", &[1, 2]), &delete("db.t", &[3, 4])),
        None
    );
    let update = TxnOp::Update {
        table: "db.t".into(),
        rows: vec![2],
        segments: vec![0],
    };
    assert_eq!(
        conflict_between(&delete("db.t", &[2]), &update),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&delete("db.t", &[9]), &update), None);
}

/// `new_txn_impl.cpp:4336-4341`: two updates conflict on the whole table,
/// even when the rows are disjoint.
#[test]
fn updates_conflict_at_table_level() {
    let a = TxnOp::Update {
        table: "db.t".into(),
        rows: vec![1],
        segments: vec![0],
    };
    let b = TxnOp::Update {
        table: "db.t".into(),
        rows: vec![2],
        segments: vec![0],
    };
    assert_eq!(conflict_between(&a, &b), Some(Conflict::Retry));
}

/// `new_txn_impl.cpp:4313-4324`: an update meets a dump only when the
/// segments overlap.
#[test]
fn update_and_dump_conflict_per_segment() {
    let update = TxnOp::Update {
        table: "db.t".into(),
        rows: vec![1],
        segments: vec![2],
    };
    let dump = |segments: &[u32]| TxnOp::DumpMemIndex {
        table: "db.t".into(),
        index: "i".into(),
        segments: segments.to_vec(),
    };
    assert_eq!(
        conflict_between(&update, &dump(&[2])),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&update, &dump(&[3])), None);
}

/// `new_txn_impl.cpp:3666-3767`: a compaction conflicts with writes on the
/// table, and two compactions on one table never both run.
#[test]
fn compaction_is_exclusive_per_table() {
    let compact = TxnOp::Compact {
        table: "db.t".into(),
        segments: vec![0, 1],
    };
    assert_eq!(
        conflict_between(&compact, &compact),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&compact, &delete("db.t", &[1])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&compact, &append("db.t")),
        None,
        "the reference has no append-vs-compaction rule"
    );
}

/// `new_txn_impl.cpp:4089-4098`: two dumps on one directory are
/// unrecoverable in the reference, a no-retry conflict here.
#[test]
fn two_dumps_conflict() {
    let dump = TxnOp::DumpMemIndex {
        table: "db.t".into(),
        index: "i".into(),
        segments: vec![0],
    };
    assert_eq!(conflict_between(&dump, &dump), Some(Conflict::NoRetry));
}

#[test]
fn dumps_of_separate_indexes_can_commit() {
    let dump = |table: &str, index: &str| TxnOp::DumpMemIndex {
        table: table.into(),
        index: index.into(),
        segments: vec![0],
    };
    let a = dump("db.t", "i");
    assert_eq!(conflict_between(&a, &dump("db.t", "j")), None);
    assert_eq!(conflict_between(&a, &dump("db.other", "i")), None);
}

/// `new_txn_impl.cpp:3949-4087`: an optimize pass records one entry per
/// index segment it rewrote, and each rule matches on the entry that names
/// the object.
#[test]
fn an_optimize_pass_conflicts_per_entry() {
    let pass = |entries: &[(&str, &str, u32)]| TxnOp::OptimizeIndex {
        entries: entries
            .iter()
            .map(|(table, index, segment)| OptimizeEntry {
                table: (*table).into(),
                index: (*index).into(),
                segment: *segment,
                chunk_infos: Vec::new(),
                deprecate_ids: Vec::new(),
            })
            .collect(),
    };
    let two = pass(&[("db.t", "i1", 0), ("db.t", "i2", 1)]);

    // Two passes never run together, whatever they touch.
    assert_eq!(
        conflict_between(&two, &pass(&[("db.u", "i", 0)])),
        Some(Conflict::Retry)
    );
    // A table the pass touched is a table-level conflict; another is not.
    assert_eq!(
        conflict_between(&two, &append("db.t")),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&two, &append("db.u")), None);

    // A compaction only meets the entry's own segment.
    let compact = |segments: &[u32]| TxnOp::Compact {
        table: "db.t".into(),
        segments: segments.to_vec(),
    };
    assert_eq!(
        conflict_between(&two, &compact(&[1])),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&two, &compact(&[7])), None);
    assert_eq!(
        conflict_between(&compact(&[0]), &two),
        Some(Conflict::NoRetry),
        "the compaction side matches on the same entry"
    );
    assert_eq!(conflict_between(&compact(&[9]), &two), None);

    // A dump meets the entry that names its index.
    let dump = |index: &str| TxnOp::DumpMemIndex {
        table: "db.t".into(),
        index: index.into(),
        segments: vec![0],
    };
    assert_eq!(conflict_between(&two, &dump("i2")), Some(Conflict::Retry));
    assert_eq!(conflict_between(&two, &dump("i9")), None);

    // A drop of one index conflicts only when the pass touched it - unless
    // the pass spans more than one table, where the reference processes
    // every index and therefore conflicts with any drop.
    let drop_index = |index: &str| TxnOp::DropIndex {
        table: "db.t".into(),
        index: index.into(),
    };
    assert_eq!(
        conflict_between(&two, &drop_index("i1")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(conflict_between(&two, &drop_index("i9")), None);
    let wide = pass(&[("db.t", "i1", 0), ("db.u", "i2", 0)]);
    assert_eq!(
        conflict_between(&wide, &drop_index("i9")),
        Some(Conflict::NoRetry)
    );
}

/// `new_txn_impl.cpp:3865-3872`: two drops of an index conflict only when
/// they name the same table and index; the same name on another table is
/// another index.
#[test]
fn dropping_an_index_conflicts_per_table() {
    let drop_index = |table: &str| TxnOp::DropIndex {
        table: table.into(),
        index: "i".into(),
    };
    assert_eq!(
        conflict_between(&drop_index("db.t1"), &drop_index("db.t1")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&drop_index("db.t1"), &drop_index("db.t2")),
        None
    );
}

/// `new_txn_impl.cpp:3909-3947`: dropping a table conflicts with another
/// drop of it and with dropping its database.
#[test]
fn dropping_a_table_conflicts_with_its_database() {
    let drop_table = TxnOp::DropTable {
        db: "db".into(),
        table: "db.t".into(),
    };
    let drop_db = TxnOp::DropDatabase { db: "db".into() };
    assert_eq!(
        conflict_between(&drop_table, &drop_db),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&append("db.t"), &drop_table),
        Some(Conflict::NoRetry)
    );
}

/// `new_txn_impl.cpp:3426-3495`: an import carries the append rules
/// **without** the rename one, because the reference overload has no
/// `RenameTable` branch.
#[test]
fn an_import_conflicts_like_an_append_except_on_rename() {
    let import = TxnOp::Import {
        table: "db.t".into(),
    };
    assert_eq!(
        conflict_between(&import, &create_index("db.t", "i", &["c"])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(
            &import,
            &TxnOp::AddColumn {
                table: "db.t".into()
            }
        ),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&import, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&import, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&import, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
    // No rename rule on this overload, unlike `Append`.
    let rename = TxnOp::RenameTable {
        db: "db".into(),
        old: "db.t".into(),
        new: "t2".into(),
    };
    assert_eq!(conflict_between(&import, &rename), None);
    assert_eq!(conflict_between(&import, &import), None);
    assert_eq!(
        conflict_between(&import, &create_index("db.u", "i", &["c"])),
        None,
        "another table's index is not this import's business"
    );
}

/// `new_txn_impl.cpp:4135-4203`: a delete meets a compaction at table
/// level, a drop at table level, and a table snapshot; nothing else.
#[test]
fn a_delete_meets_compaction_drop_and_snapshot() {
    let rows = delete("db.t", &[1]);
    assert_eq!(
        conflict_between(&rows, &compact("db.t", &[0])),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&rows, &compact("db.u", &[0])), None);
    assert_eq!(
        conflict_between(&rows, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&rows, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&rows, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
    // A system snapshot names no table, so it covers nothing.
    assert_eq!(conflict_between(&rows, &snapshot("s", None)), None);
}

/// `new_txn_impl.cpp:4269-4375`: update-vs-schema and update-vs-index are
/// table level, update-vs-delete is row level.
#[test]
fn an_update_meets_schema_index_and_row_level_rules() {
    let rows = update("db.t", &[1], &[0]);
    for schema in [
        TxnOp::AddColumn {
            table: "db.t".into(),
        },
        TxnOp::DropColumn {
            table: "db.t".into(),
            columns: vec!["c".into()],
        },
    ] {
        assert_eq!(
            conflict_between(&rows, &schema),
            Some(Conflict::Retry),
            "{schema:?}"
        );
    }
    assert_eq!(
        conflict_between(&rows, &create_index("db.t", "i", &["c"])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&rows, &drop_index("db.t", "i")),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&rows, &compact("db.t", &[5])),
        Some(Conflict::Retry)
    );
    // Update-vs-delete is the only row-level rule on this side.
    assert_eq!(
        conflict_between(&rows, &delete("db.t", &[1, 2])),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&rows, &delete("db.t", &[7])), None);
    assert_eq!(
        conflict_between(&rows, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&rows, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&rows, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
}

/// `new_txn_impl.cpp:3666-3767`: a compaction meets schema changes, index
/// changes and row writes on the table, plus a table snapshot.
#[test]
fn a_compaction_meets_schema_and_snapshot() {
    let compact_one = compact("db.t", &[0, 1]);
    assert_eq!(
        conflict_between(&compact_one, &create_index("db.t", "i", &["c"])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&compact_one, &update("db.t", &[1], &[0])),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&compact_one, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&compact_one, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&compact_one, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&compact_one, &compact("db.u", &[0])),
        None,
        "another table's compaction is a different segment set"
    );
}

/// `new_txn_impl.cpp:4089-4098` and the dump overload: a dump conflicts
/// with a drop of its own index or its table.
#[test]
fn a_dump_meets_a_drop_of_its_own_index() {
    let d = dump("db.t", "i", &[0]);
    assert_eq!(
        conflict_between(&d, &drop_index("db.t", "i")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(conflict_between(&d, &drop_index("db.t", "j")), None);
    assert_eq!(
        conflict_between(&d, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&d, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
}

/// `new_txn_impl.cpp:3769-3857`: creating an index conflicts with a drop
/// of one of its columns, with writes, and with a snapshot of the table.
#[test]
fn creating_an_index_meets_a_drop_of_its_columns() {
    let index = create_index("db.t", "i", &["c1", "c2"]);
    assert_eq!(
        conflict_between(
            &index,
            &TxnOp::DropColumn {
                table: "db.t".into(),
                columns: vec!["c2".into(), "c3".into()],
            }
        ),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(
            &index,
            &TxnOp::DropColumn {
                table: "db.t".into(),
                columns: vec!["c3".into()],
            }
        ),
        None,
        "a disjoint column set is not this index's business"
    );
    assert_eq!(
        conflict_between(&index, &create_index("db.t", "i", &["c"])),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&index, &create_index("db.t", "j", &["c"])),
        None
    );
    let import = TxnOp::Import {
        table: "db.t".into(),
    };
    assert_eq!(conflict_between(&index, &import), Some(Conflict::Retry));
    assert_eq!(
        conflict_between(&index, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&index, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&index, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
}

/// `new_txn_impl.cpp:3859-3907`: dropping an index meets another drop of
/// it, its table, its database, and a snapshot of the table.
#[test]
fn dropping_an_index_meets_its_table_and_snapshot() {
    let d = drop_index("db.t", "i");
    assert_eq!(
        conflict_between(&d, &drop_index("db.t", "i")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&d, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&d, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&d, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
}

/// `new_txn_impl.cpp:4205-4267`: a rename meets another rename from the
/// same old name, a drop, and a snapshot of either name.
#[test]
fn a_rename_meets_a_snapshot_of_either_name() {
    let rename = TxnOp::RenameTable {
        db: "db".into(),
        old: "db.t".into(),
        new: "t2".into(),
    };
    let other = TxnOp::RenameTable {
        db: "db".into(),
        old: "db.t".into(),
        new: "t3".into(),
    };
    assert_eq!(conflict_between(&rename, &other), Some(Conflict::NoRetry));
    assert_eq!(
        conflict_between(&rename, &drop_table("db", "db.t")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&rename, &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    // `new` is the bare name the executor stores, `old` is qualified.
    assert_eq!(
        conflict_between(&rename, &snapshot("s", Some("db.t"))),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&rename, &snapshot("s", Some("t2"))),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&rename, &snapshot("s", Some("t9"))), None);
}

/// `new_txn_impl.cpp:4377-4534`: two snapshots with one name conflict, a
/// cleanup waits for any snapshot, and database drops serialise on the
/// name.
#[test]
fn snapshots_and_database_drops_serialise_on_the_name() {
    assert_eq!(
        conflict_between(&snapshot("s", None), &snapshot("s", Some("db.t"))),
        Some(Conflict::NoRetry)
    );
    assert_eq!(
        conflict_between(&snapshot("s", None), &snapshot("t", None)),
        None
    );
    assert_eq!(
        conflict_between(&snapshot("s", None), &TxnOp::Cleanup),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(&drop_db("db"), &drop_db("db")),
        Some(Conflict::NoRetry)
    );
    assert_eq!(conflict_between(&drop_db("db"), &drop_db("other")), None);
    // A database drop has no rule against a snapshot.
    assert_eq!(conflict_between(&drop_db("db"), &snapshot("s", None)), None);
}

/// The schema-change side only retries an append or an import on the same
/// table, and matches the bare name of a qualified one.
#[test]
fn a_schema_change_retries_an_in_flight_append() {
    let drop_column = TxnOp::DropColumn {
        table: "db.t".into(),
        columns: vec!["c".into()],
    };
    assert_eq!(
        conflict_between(&drop_column, &append("db.t")),
        Some(Conflict::Retry)
    );
    assert_eq!(
        conflict_between(
            &drop_column,
            &TxnOp::Import {
                table: "db.t".into()
            }
        ),
        Some(Conflict::Retry)
    );
    assert_eq!(conflict_between(&drop_column, &append("db.u")), None);
    // Two schema changes are serialised by the catalog, not here.
    assert_eq!(
        conflict_between(
            &drop_column,
            &TxnOp::AddColumn {
                table: "db.t".into()
            }
        ),
        None
    );
}
