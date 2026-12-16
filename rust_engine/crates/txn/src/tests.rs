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

//! Tests for the commit pipeline, the typed WAL and the transaction manager.

// A test owns its threads: `tokio::spawn` here creates the concurrent commit
// the case asserts on, on the test's own runtime.
#![allow(clippy::disallowed_methods)]

use super::*;
use storage::RocksMetaStore;
use tempfile::tempdir;

async fn manager(dir: &std::path::Path) -> TxnManager {
    let store = Arc::new(RocksMetaStore::open(dir.join("kv")).unwrap());
    TxnManager::open(dir.join("wal.log"), store).await.unwrap()
}

/// Per-test directory under the repository's `.scratch/txn` (AGENTS.md §4:
/// test data never goes to `/tmp`).
fn scratch_dir(prefix: &str) -> tempfile::TempDir {
    let output = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/txn");
    std::fs::create_dir_all(&output).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(output)
        .unwrap()
}

fn row(table: &str, seq: u64) -> Vec<u8> {
    row_key(table, seq)
}

#[tokio::test]
async fn a_rejected_prepare_rolls_back_before_visibility_advances() {
    let dir = tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let before = manager.current_ts();
    let turn = manager.reserve_commit_ts();
    let mut rolled_back = false;
    let result = manager
        .commit_prepared(
            manager.begin(),
            turn.ts(),
            async |_| Err(Error::Storage("prepare failed".into())),
            async || {
                assert_eq!(manager.current_ts(), before);
                rolled_back = true;
                Ok(())
            },
        )
        .await;
    assert!(result.is_err());
    assert!(rolled_back);
    assert_eq!(manager.current_ts(), turn.ts());
    assert!(WalManager::read_all(&dir.path().join("wal.log"))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn commit_applies_to_kv() {
    let dir = tempdir().unwrap();
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
            .await
            .unwrap();
        let mut t = m.begin();
        t.put(b"a".to_vec(), b"1".to_vec());
        t.put(b"b".to_vec(), b"2".to_vec());
        let ts = (m.commit(t)).await.unwrap();
        assert!(ts >= 1);
        // commit is visible in the KV store immediately
        assert_eq!(store.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(store.get(b"b").unwrap(), Some(b"2".to_vec()));
    }
    // reopen after the handle is released
    let m2 = manager(dir.path()).await;
    assert_eq!(m2.recover(0).await.unwrap(), 1); // idempotent re-apply
}

#[tokio::test]
async fn recovery_replays_wal_after_reopen() {
    let dir = tempdir().unwrap();
    {
        let m = manager(dir.path()).await;
        for i in 0..3u64 {
            let mut t = m.begin();
            t.put(format!("k{i}").into_bytes(), format!("v{i}").into_bytes());
            (m.commit(t)).await.unwrap();
        }
    }
    // fresh manager + fresh store: KV empty, WAL has 3 -> recover
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap());
    let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
        .await
        .unwrap();
    assert_eq!(m.recover(0).await.unwrap(), 3);
    assert_eq!(store.get(b"k0").unwrap(), Some(b"v0".to_vec()));
    assert_eq!(store.get(b"k2").unwrap(), Some(b"v2".to_vec()));
    // idempotent
    assert_eq!(m.recover(0).await.unwrap(), 3);
}

#[tokio::test]
async fn observed_commit_failures_distinguish_wal_admission_and_durable_readback() {
    let output =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&output).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("wal-progress-")
        .tempdir_in(output)
        .unwrap();
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
    let wal = dir.path().join("wal.log");
    {
        let manager = TxnManager::open(&wal, store.clone()).await.unwrap();
        let mut refused = manager.begin();
        refused.put(b"refused".to_vec(), b"ignored".to_vec());
        let turn = manager.reserve_commit_ts();
        let (error, progress) = observe_wal(manager.commit_at_deferred_with(
            refused,
            turn.ts(),
            async |_| Err(Error::Txn("injected failure before WAL append".into())),
        ))
        .await;
        assert!(error.is_err());
        assert_eq!(progress, WalProgress::BeforeAppend);
        drop(turn);
        assert_eq!(store.get(b"refused").unwrap(), None);

        let mut written = manager.begin();
        written.put(b"written".to_vec(), b"durable".to_vec());
        let (error, progress) =
            observe_wal(FAIL_AFTER_WAL_SYNC.scope((), manager.commit(written))).await;
        assert!(error.is_err());
        assert_eq!(progress, WalProgress::Appended);
        assert_eq!(store.get(b"written").unwrap(), Some(b"durable".to_vec()));
    }
    let reopened = Arc::new(RocksMetaStore::open(dir.path().join("reopened")).unwrap());
    let manager = TxnManager::open(wal, reopened.clone()).await.unwrap();
    assert_eq!(manager.recover(0).await.unwrap(), 1);
    assert_eq!(reopened.get(b"refused").unwrap(), None);
    assert_eq!(reopened.get(b"written").unwrap(), Some(b"durable".to_vec()));
}

#[tokio::test]
async fn cancellation_stops_at_commit_admission() {
    let output =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&output).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("wal-cancel-")
        .tempdir_in(output)
        .unwrap();
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
    let wal = dir.path().join("wal.log");
    {
        let manager = TxnManager::open(&wal, store.clone()).await.unwrap();
        let cancel = CommitCancellation::default();
        let mut waiting = manager.begin();
        waiting.put(b"cancelled".to_vec(), b"absent".to_vec());
        let earlier = manager.reserve_commit_ts();
        let turn = manager.reserve_commit_ts();
        let commit = observe_wal_with_cancellation(
            manager.commit_at_deferred_with(waiting, turn.ts(), async |_| {
                panic!("cancelled write reached WAL preparation")
            }),
            Some(cancel.clone()),
        );
        tokio::pin!(commit);
        tokio::select! {
            biased;
            _ = &mut commit => panic!("write skipped the earlier commit turn"),
            () = std::future::ready(()) => {}
        }
        assert!(cancel.cancel());
        drop(earlier);
        let (result, progress) = commit.await;
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(progress, WalProgress::BeforeAppend);
        drop(turn);

        let mut admitted = manager.begin();
        admitted.put(b"committed".to_vec(), b"visible".to_vec());
        let turn = manager.reserve_commit_ts();
        let cancel = CommitCancellation::default();
        let (result, progress) = observe_wal_with_cancellation(
            manager.commit_at_deferred_with(admitted, turn.ts(), async |_| {
                assert!(!cancel.cancel());
                Ok(())
            }),
            Some(cancel.clone()),
        )
        .await;
        let (ts, durability) = result.unwrap();
        durability.unwrap();
        manager.finish_bottom(ts);
        assert_eq!(progress, WalProgress::Appended);
        assert_eq!(store.get(b"cancelled").unwrap(), None);
        assert_eq!(store.get(b"committed").unwrap(), Some(b"visible".to_vec()));
    }
    let reopened = Arc::new(RocksMetaStore::open(dir.path().join("reopened")).unwrap());
    let manager = TxnManager::open(wal, reopened.clone()).await.unwrap();
    assert_eq!(manager.recover(0).await.unwrap(), 1);
    assert_eq!(reopened.get(b"cancelled").unwrap(), None);
    assert_eq!(
        reopened.get(b"committed").unwrap(),
        Some(b"visible".to_vec())
    );
}

#[tokio::test]
async fn concurrent_commits_are_serialized_and_durable() {
    use std::collections::BTreeSet;
    let dir = tempdir().unwrap();
    const THREADS: u64 = 4;
    const PER: u64 = 25;
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let mgr = Arc::new(
            TxnManager::open(dir.path().join("wal.log"), store.clone())
                .await
                .unwrap(),
        );
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let mgr = mgr.clone();
                tokio::spawn(async move {
                    for j in 0..PER {
                        let mut tx = mgr.begin();
                        tx.put(
                            format!("k{t}_{j}").into_bytes(),
                            format!("v{t}_{j}").into_bytes(),
                        );
                        mgr.commit(tx).await.unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.await.unwrap();
        }
        mgr.flush().await.unwrap();
    }
    // all rows are durable in KV
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
    assert_eq!(
        store.scan_prefix(b"k").unwrap().len(),
        (THREADS * PER) as usize
    );

    // WAL has one record per commit, with unique commit timestamps
    let recs = WalManager::read_all(dir.path().join("wal.log"))
        .await
        .unwrap();
    assert_eq!(recs.len(), (THREADS * PER) as usize);
    let ts: BTreeSet<u64> = recs.iter().map(|r| r.commit_ts).collect();
    assert_eq!(
        ts.len(),
        (THREADS * PER) as usize,
        "commit timestamps must be unique"
    );
}

#[tokio::test]
async fn truncated_wal_recovers_exactly_the_valid_prefix() {
    let dir = tempdir().unwrap();
    let wal = dir.path().join("wal.log");
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(&wal, store).await.unwrap();
        for i in 0..10u64 {
            let mut t = m.begin();
            t.put(row("default_db.t", i), format!("v{i}").into_bytes());
            (m.commit(t)).await.unwrap();
        }
    }
    let full = std::fs::read(&wal).unwrap();
    // simulate a crash that truncates the WAL at many different offsets
    for cut in (0..full.len()).step_by(41) {
        let d2 = tempdir().unwrap();
        // Checkpoint frames and records share `wal.log`, so the truncated
        // prefix is written to the same name the manager opens.
        let wal2 = d2.path().join("wal.log");
        std::fs::write(&wal2, &full[..cut]).unwrap();
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(d2.path().join("kv")).unwrap());
        let m = TxnManager::open(d2.path().join("wal.log"), store.clone())
            .await
            .unwrap();
        let mut appends = Vec::new();
        let mut deletes = Vec::new();
        m.recover_into(0, 0, &mut appends, &mut deletes)
            .await
            .unwrap(); // must not panic
        let expected = WalManager::read_all(&wal2).await.unwrap().len();
        let got = appends.iter().map(|a| a.rows.len()).sum::<usize>();
        assert_eq!(
            got, expected,
            "cut={cut}: recovered {got} rows, expected {expected}"
        );
    }
}

#[tokio::test]
async fn empty_txn_rejected() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    assert!((m.commit(m.begin())).await.is_err());
}

#[tokio::test]
async fn concurrent_deletes_conflict() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t1 = m.begin();
    t1.delete(b"row:1".to_vec());
    let mut t2 = m.begin();
    t2.delete(b"row:1".to_vec());
    (m.commit(t1)).await.unwrap();
    assert!(matches!((m.commit(t2)).await, Err(Error::TxnConflict(_))));

    // A transaction that starts after the winner is not stale.
    let mut t3 = m.begin();
    t3.delete(b"row:1".to_vec());
    (m.commit(t3)).await.unwrap();

    // Disjoint keys never conflict.
    let mut t4 = m.begin();
    t4.delete(b"row:2".to_vec());
    let mut t5 = m.begin();
    t5.delete(b"row:3".to_vec());
    (m.commit(t5)).await.unwrap();
    (m.commit(t4)).await.unwrap();
}

/// The commit path writes a typed `WalCmd::Append` (not a KV batch), and
/// recovery reproduces exactly the rows the KV held before the restart.
#[tokio::test]
async fn append_is_a_typed_command_and_replays_the_same_rows() {
    let dir = tempdir().unwrap();
    let table = "default_db.t";
    let expected: Vec<(Vec<u8>, Vec<u8>)> = (0..5u64)
        .map(|i| (row(table, i), format!("{i}\trow-{i}").into_bytes()))
        .collect();
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
            .await
            .unwrap();
        let mut t = m.begin();
        for (key, value) in &expected {
            t.put(key.clone(), value.clone());
        }
        (m.commit(t)).await.unwrap();
        assert_eq!(store.scan_prefix(b"row:").unwrap(), expected);
    }

    // The record is a typed Append with one coalesced row range.
    let mut iter = WalEntryIterator::make(dir.path().join("wal.log"), false)
        .await
        .unwrap();
    let entry = iter.next().expect("one record");
    assert!(!iter.has_next());
    assert_eq!(entry.cmds.len(), 1);
    match &entry.cmds[0] {
        WalCmd::Append {
            db_name,
            table_name,
            row_ranges,
            block,
            ..
        } => {
            assert_eq!(db_name, "default_db");
            assert_eq!(table_name, "t");
            assert_eq!(row_ranges, &[(WalRowId::new(0, 0), 5)]);
            assert_eq!(block.len(), 1);
            assert_eq!(block[0].values.varchar(3).as_deref(), Some("3\trow-3"));
        }
        other => panic!("expected an Append command, got {other:?}"),
    }

    // Recovery hands the rows back for the engine to append to the segment
    // (`AppendInBlock`); the log itself no longer carries `row:` keys.
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap());
    let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
        .await
        .unwrap();
    let mut appends = Vec::new();
    let mut deletes = Vec::new();
    m.recover_into(0, 0, &mut appends, &mut deletes)
        .await
        .unwrap();
    assert!(deletes.is_empty());
    let rows: Vec<(u64, String)> = appends
        .iter()
        .flat_map(|a| match &a.rows {
            // The frame this engine writes carries the stored text itself.
            ReplayedRows::Text(rows) => rows.clone(),
            ReplayedRows::Typed { .. } => Vec::new(),
        })
        .collect();
    assert_eq!(rows.len(), expected.len());
    for ((seq, text), (key, value)) in rows.iter().zip(expected.iter()) {
        assert_eq!(&row("default_db.t", *seq), key);
        assert_eq!(text.as_bytes(), value.as_slice());
    }
}

/// A delete commits as a typed `WalCmd::Delete` and replays the tombstones.
#[tokio::test]
async fn delete_is_a_typed_command_and_replays_the_tombstones() {
    let dir = tempdir().unwrap();
    let table = "default_db.t";
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
            .await
            .unwrap();
        let mut t = m.begin();
        t.delete(del_key(table, 3));
        t.delete(del_key(table, 4));
        (m.commit(t)).await.unwrap();
        assert_eq!(store.scan_prefix(b"del:").unwrap().len(), 2);
    }
    let mut iter = WalEntryIterator::make(dir.path().join("wal.log"), false)
        .await
        .unwrap();
    let entry = iter.next().expect("one record");
    match &entry.cmds[0] {
        WalCmd::Delete {
            db_name,
            table_name,
            row_ids,
            ..
        } => {
            assert_eq!(db_name, "default_db");
            assert_eq!(table_name, "t");
            assert_eq!(row_ids, &[WalRowId::new(0, 3), WalRowId::new(0, 4)]);
        }
        other => panic!("expected a Delete command, got {other:?}"),
    }

    // The tombstones come back as ids for the block's `version`
    // (`DeleteInBlock`); the log holds no `del:` key of its own.
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap());
    let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
        .await
        .unwrap();
    let mut appends = Vec::new();
    let mut deletes = Vec::new();
    m.recover_into(0, 0, &mut appends, &mut deletes)
        .await
        .unwrap();
    assert!(appends.is_empty());
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].table, table);
    assert_eq!(deletes[0].row_ids, vec![3, 4]);
}

/// Catalog records keep their exact value in a `KvBatch` and replay verbatim.
#[tokio::test]
async fn typed_commands_replace_the_catalog_kv_batch() {
    // A DDL that prepared typed WAL commands emits them instead of a `KvBatch`
    // for the same catalog records (`build_commands`).
    let dir = tempdir().unwrap();
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store)
            .await
            .unwrap();
        let mut t = m.begin();
        t.put(b"tbl:0000000000000001".to_vec(), b"catalog-record".to_vec());
        t.set_typed_commands(vec![WalCmd::Checkpoint { max_commit_ts: 7 }]);
        (m.commit(t)).await.unwrap();
    }
    let mut iter = WalEntryIterator::make(dir.path().join("wal.log"), false)
        .await
        .unwrap();
    let entry = iter.next().expect("one record");
    assert!(
        matches!(
            entry.cmds.as_slice(),
            [WalCmd::Checkpoint { max_commit_ts: 7 }]
        ),
        "expected the typed command to replace the KvBatch, got {:?}",
        entry.cmds
    );
}

#[tokio::test]
async fn catalog_writes_are_carried_as_a_kv_batch() {
    let dir = tempdir().unwrap();
    let key = b"tbl:0000000000000001".to_vec();
    let value = b"catalog-record".to_vec();
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
            .await
            .unwrap();
        let mut t = m.begin();
        t.put(key.clone(), value.clone());
        (m.commit(t)).await.unwrap();
    }
    let mut iter = WalEntryIterator::make(dir.path().join("wal.log"), false)
        .await
        .unwrap();
    let entry = iter.next().expect("one record");
    match &entry.cmds[0] {
        WalCmd::KvBatch { kind, writes } => {
            assert_eq!(*kind, KvBatchKind::Catalog);
            assert_eq!(writes, &[(key.clone(), value.clone())]);
        }
        other => panic!("expected a KvBatch command, got {other:?}"),
    }
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap());
    let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
        .await
        .unwrap();
    m.recover(0).await.unwrap();
    assert_eq!(store.get(&key).unwrap(), Some(value));
}

#[tokio::test]
async fn rollback_frees_the_slot_and_the_next_txn_does_not_conflict() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t1 = m.begin();
    t1.delete(b"row:1".to_vec());
    assert_eq!(m.active_txn_count(), 1);
    m.rollback(t1).unwrap();
    assert_eq!(m.active_txn_count(), 0);
    assert_eq!(m.total_rollbacked_txn_count(), 1);

    // The rolled-back transaction never committed, so the same delete succeeds.
    let mut t2 = m.begin();
    t2.delete(b"row:1".to_vec());
    (m.commit(t2)).await.unwrap();
    assert_eq!(m.total_committed_txn_count(), 1);

    // Nothing reached the WAL: only the committed record is there.
    let recs = WalManager::read_all(dir.path().join("wal.log"))
        .await
        .unwrap();
    assert_eq!(recs.len(), 1);
}

#[tokio::test]
async fn overlapping_write_ranges_conflict() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t1 = m.begin();
    let mut t2 = m.begin();
    t1.put(b"k".to_vec(), b"a".to_vec());
    t2.put(b"k".to_vec(), b"b".to_vec());
    (m.commit(t1)).await.unwrap();
    assert!(matches!((m.commit(t2)).await, Err(Error::TxnConflict(_))));
}

/// `NewTxnManager::GetCheckCandidateTxns`: the candidate test is on the KV
/// commit timestamp, not on the commit ts, and the pair the transaction froze
/// at begin (`last_kv_commit_ts` / `last_commit_ts`) decides the boundary.
#[tokio::test]
async fn a_snapshot_that_saw_a_commit_does_not_conflict_with_it() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let update = |rows: Vec<u64>| TxnOp::Update {
        table: "default_db.t".into(),
        rows,
        segments: vec![0],
    };

    // A commits an update of row 1. Its KV batch becomes visible one step
    // after the commit (`CommitKVInstance`), which is what the manager records.
    let mut a = m.begin();
    a.set_op(update(vec![1]));
    a.put(row("default_db.t", 1), b"a".to_vec());
    let a_ts = (m.commit(a)).await.unwrap();
    assert_eq!(*m.kv_clock.lock().unwrap(), (a_ts + 1, a_ts));

    // B begins after it: its `begin_ts` lands exactly on A's KV commit ts
    // (case 2 of the reference). Update-vs-update is table level, so the only
    // thing that can keep B out of a conflict is A being visible to it.
    let mut b = m.begin();
    assert_eq!(b.begin_ts, a_ts + 1, "begin_ts == A's kv commit ts");
    assert_eq!(
        (b.last_system_kv_commit_ts, b.last_system_commit_ts),
        (a_ts + 1, a_ts)
    );
    b.set_op(update(vec![2]));
    b.put(row("default_db.t", 2), b"b".to_vec());
    (m.commit(b))
        .await
        .expect("A is visible to B, so the pair does not conflict");

    // C began before A committed: same rule, but A's batch is newer than C's
    // snapshot, so C is rejected.
    let mut c = m.begin();
    let mut d = m.begin();
    d.set_op(update(vec![3]));
    d.put(row("default_db.t", 3), b"d".to_vec());
    (m.commit(d)).await.unwrap();
    c.set_op(update(vec![4]));
    c.put(row("default_db.t", 4), b"c".to_vec());
    assert!(matches!((m.commit(c)).await, Err(Error::TxnConflict(_))));
}

/// A bottom half that is still running holds `current_ts` back, and that used
/// to make a **strictly serial** statement sequence conflict with itself.
///
/// The hub's SDK lane hit it as `drop_table` -> `create_table` ->
/// `create_index` answering `4005 ... conflicts with DropTable`: the drop had
/// committed, but a capacity dump an earlier `INSERT` had handed to the bottom
/// kept `current_ts` below it, so the next statement began with a `begin_ts`
/// older than the drop and the matrix read the pair as concurrent.
#[tokio::test]
async fn a_commit_whose_bottom_half_still_runs_does_not_conflict_with_later_work() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;

    // A appends its WAL record and leaves its bottom half for later, so
    // `current_ts` cannot move past A. It writes another table, so the only
    // conflict C could see is the drop below.
    let mut a = m.begin();
    a.set_op(TxnOp::Append {
        table: "default_db.other".into(),
    });
    a.put(row("default_db.other", 1), b"a".to_vec());
    let turn = m.reserve_commit_ts();
    let a_ts = turn.ts();
    let (_, durability) = m.commit_at_deferred(a, a_ts).await.unwrap();
    durability.unwrap();
    assert!(m.current_ts() < a_ts, "the clock waits for A's bottom half");

    // B drops the table and finishes its own bottom half - the clock still
    // cannot move, because A is in front of it.
    let mut b = m.begin();
    b.set_op(TxnOp::DropTable {
        db: "default_db".into(),
        table: "default_db.t".into(),
    });
    b.delete(row("default_db.t", 1));
    let b_ts = (m.commit(b)).await.unwrap();
    assert!(b_ts > a_ts);
    assert!(m.current_ts() < b_ts, "A still holds the clock back");

    // C is the next statement of the same client. B was in the WAL before C
    // began, so C must go through.
    let mut c = m.begin();
    c.set_op(TxnOp::CreateIndex {
        table: "default_db.t".into(),
        index: "default_db.t_idx".into(),
        columns: vec!["c1".into()],
    });
    c.put(b"idx".to_vec(), b"c".to_vec());
    (m.commit(c))
        .await
        .expect("B was appended before C began, so it cannot conflict");

    m.finish_bottom(a_ts);
    drop(turn);
}

#[tokio::test]
async fn read_sets_and_ranges_conflict() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut writer = m.begin();
    writer.put(row("default_db.t", 0), b"a".to_vec());

    // A read-only transaction is never validated: the reference hands it
    // `current_ts + 1` and returns before `CheckConflict1`
    // (`NewTxn::Commit`, `new_txn_impl.cpp:2035-2057`).
    let mut reader = m.begin();
    reader.read(row("default_db.t", 0));
    (m.commit(writer)).await.unwrap();
    assert_eq!((m.commit(reader)).await.unwrap(), m.current_ts() + 1);

    // A *write* transaction that read the key does conflict.
    let mut read_writer = m.begin();
    read_writer.read(row("default_db.t", 0));
    read_writer.put(b"unrelated".to_vec(), b"x".to_vec());
    let mut writer2 = m.begin();
    writer2.put(row("default_db.t", 0), b"b".to_vec());
    (m.commit(writer2)).await.unwrap();
    assert!(matches!(
        (m.commit(read_writer)).await,
        Err(Error::TxnConflict(_))
    ));

    // A range read sees any newer write under the prefix.
    let mut ranged = m.begin();
    ranged.read_prefix(b"row:default_db.t:");
    ranged.put(b"unrelated2".to_vec(), b"y".to_vec());
    let mut writer3 = m.begin();
    writer3.put(row("default_db.t", 1), b"b".to_vec());
    (m.commit(writer3)).await.unwrap();
    assert!(matches!(
        (m.commit(ranged)).await,
        Err(Error::TxnConflict(_))
    ));

    // A read from before the writes, committed without overlap, is fine.
    let mut clean = m.begin();
    clean.read(b"untouched".to_vec());
    clean.put(b"other".to_vec(), b"c".to_vec());
    (m.commit(clean)).await.unwrap();
}

#[tokio::test]
async fn active_txn_count_tracks_begin_commit_and_drop() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    assert_eq!(m.active_txn_count(), 0);

    let mut t = m.begin_with_text("INSERT INTO t VALUES (1)");
    assert_eq!(m.active_txn_count(), 1);
    assert_eq!(m.oldest_alive_ts(), t.begin_ts);
    let info = m.get_txn_info_by_id(t.id).expect("registered");
    assert_eq!(info.txn_text, "INSERT INTO t VALUES (1)");
    assert_eq!(m.get_txn_info_array().len(), 1);

    t.put(b"k".to_vec(), b"v".to_vec());
    (m.commit(t)).await.unwrap();
    assert_eq!(m.active_txn_count(), 0);
    assert_eq!(m.oldest_alive_ts(), 0);
    assert!(m.get_txn_info_by_id(1).is_none());

    // Dropping an uncommitted transaction releases its slot too.
    let abandoned = m.begin();
    assert_eq!(m.active_txn_count(), 1);
    drop(abandoned);
    assert_eq!(m.active_txn_count(), 0);
}

/// The conflict map is rebuilt from the WAL on open (nothing is persisted
/// separately); every key a record wrote is present with its commit ts.
#[tokio::test]
async fn restart_rebuilds_the_conflict_state_from_the_wal() {
    let dir = tempdir().unwrap();
    {
        let m = manager(dir.path()).await;
        let mut t = m.begin();
        t.put(row("default_db.t", 0), b"a".to_vec());
        t.delete(del_key("default_db.t", 7));
        (m.commit(t)).await.unwrap();
    }
    let m = manager(dir.path()).await;
    let seen = m.write_ts.lock().unwrap();
    // `TxnManager::open` spends the recovery transaction's timestamp first
    // (`prepare_commit_ts_ = start_ts + 2`, the reference's
    // `BeginRecoveryTxn`), so the first commit here is 4, not 2.
    assert_eq!(seen.get(&row("default_db.t", 0)), Some(&4));
    assert_eq!(seen.get(&del_key("default_db.t", 7)), Some(&4));
}

/// The replay's segment skip needs **both** floors.
///
/// The KV batch of a commit is covered by the checkpoint frame
/// (`checkpoint_ts`); its rows reach a block in the commit's bottom half, so
/// they are covered by the block files' own watermark (`block_floor`). The two
/// advance independently - a checkpoint reads its blocks at `bound_ts` and
/// writes the frame afterwards - so one commit can sit **above** the blocks and
/// **at or below** the frame. Skipping a sealed WAL segment by the frame alone
/// dropped that commit's rows: the segment was sealed with a ts the frame
/// covered, and its rows had no block to be read back from. This is
/// `test_insert_checkpoint`: one 8192-row batch disappeared on the restart
/// after each checkpoint.
#[tokio::test]
async fn a_segment_is_skipped_only_when_both_floors_cover_it() {
    use storage::wal::block::{BlockColumn, ColumnValues};
    use storage::wal::ddl_def::{DataType, LogicalType};
    const SEGMENT_BYTES: usize = 64 * 1024 * 1024;
    let dir = tempdir().unwrap();
    {
        let store: Arc<dyn MetaStore> =
            Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
        let m = TxnManager::open(dir.path().join("wal.log"), store)
            .await
            .unwrap();
        // Past the log's rotation point, so the frame below seals a segment
        // that also holds this commit - the shape a busy server reaches.
        let mut t = m.begin();
        t.set_typed_commands(vec![WalCmd::Append {
            db_name: "default_db".to_string(),
            db_id: "1".to_string(),
            table_name: "t".to_string(),
            table_id: "1".to_string(),
            row_ranges: vec![(WalRowId::new(0, 0), 2)],
            block: vec![BlockColumn::new(
                DataType::new(LogicalType::Varchar),
                ColumnValues::varchars(&[Some("0\trow-0"), Some("1\trow-1")]),
            )],
        }]);
        (m.commit(t)).await.unwrap();
        let mut filler = m.begin();
        filler.set_typed_commands(vec![WalCmd::Append {
            db_name: "default_db".to_string(),
            db_id: "1".to_string(),
            table_name: "t2".to_string(),
            table_id: "2".to_string(),
            row_ranges: vec![(WalRowId::new(0, 0), 1)],
            block: vec![BlockColumn::new(
                DataType::new(LogicalType::Varchar),
                ColumnValues::varchars(&[Some(&"x".repeat(SEGMENT_BYTES))]),
            )],
        }]);
        (m.commit(filler)).await.unwrap();
        m.flush().await.unwrap();
        m.append_checkpoint_flushed().await.unwrap();
        m.rotate_wal_if_large().await.unwrap();
    }
    assert!(
        !sealed_segments(&dir.path().join("wal.log"))
            .unwrap()
            .is_empty(),
        "the test needs a sealed segment"
    );
    let m = TxnManager::open(
        dir.path().join("wal.log"),
        Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap()) as Arc<dyn MetaStore>,
    )
    .await
    .unwrap();
    let frame = m.applied_ts().await.unwrap();
    assert!(frame > 0, "the frame covers the append");
    // The frame covers the append but the blocks do not: its rows still have to
    // come back from the log the skip would have thrown away.
    let mut appends = Vec::new();
    let mut deletes = Vec::new();
    m.recover_into(frame, 0, &mut appends, &mut deletes)
        .await
        .unwrap();
    assert_eq!(
        appends.iter().map(|a| a.rows.len()).sum::<usize>(),
        3,
        "every row above the block floor must be replayed, the sealed segment included"
    );
    // With the blocks at the frame, nothing is left for the log.
    let mut appends = Vec::new();
    let mut deletes = Vec::new();
    m.recover_into(frame, frame, &mut appends, &mut deletes)
        .await
        .unwrap();
    assert!(
        appends.is_empty(),
        "both floors cover every record, so the skip is right: {} row(s) replayed",
        appends.iter().map(|a| a.rows.len()).sum::<usize>()
    );
}

#[tokio::test]
async fn checkpoint_ts_skips_already_applied_records() {
    let dir = tempdir().unwrap();
    {
        let m = manager(dir.path()).await;
        for i in 0..3u64 {
            let mut t = m.begin();
            t.put(row("default_db.t", i), format!("v{i}").into_bytes());
            (m.commit(t)).await.unwrap();
        }
    }
    let store = Arc::new(RocksMetaStore::open(dir.path().join("kv2")).unwrap());
    let m = TxnManager::open(dir.path().join("wal.log"), store.clone())
        .await
        .unwrap();
    // The three commits took timestamps 4, 6 and 8 (`open` spends the
    // recovery transaction's ts first): replaying past the first one leaves
    // the other two.
    assert_eq!(m.recover(4).await.unwrap(), 2);
    let mut appends = Vec::new();
    let mut deletes = Vec::new();
    assert_eq!(
        m.recover_into(4, 4, &mut appends, &mut deletes)
            .await
            .unwrap(),
        2
    );
    let rows: usize = appends.iter().map(|a| a.rows.len()).sum();
    assert_eq!(rows, 2);
}

/// A checkpoint frame is the replay floor: every record at or below it is
/// skipped because the checkpoint's files hold it. A frame written by a
/// WAL-only rotation therefore may not name the clock - the commits since the
/// last flush are in the RocksDB memtable (catalog writes carry no log) and in
/// the block buffer, so naming them hides the entries that recreate them.
///
/// Measured on `test_alter_simple`: the periodic trigger appended such a frame
/// between the DDLs and the flush that follows it, the harness killed the
/// server in that window, and the restart found an empty catalog with a frame
/// claiming ts 17.
#[tokio::test]
async fn a_wal_only_checkpoint_claims_only_the_flushed_commits() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    let committed = (m.commit(t)).await.unwrap();
    assert_eq!(m.synced_ts(), 0, "no store flush has happened yet");
    (m.append_checkpoint_flushed()).await.unwrap();
    let floor = m.applied_ts().await.unwrap();
    assert!(
        floor <= committed,
        "the frame names ts {floor}, which hides the commit at {committed} from the replay"
    );
    // Once the store is flushed the frame may claim it.
    m.flush().await.unwrap();
    (m.append_checkpoint_flushed()).await.unwrap();
    assert!(m.applied_ts().await.unwrap() > committed);
}

/// The clock only moves past a commit ts once that commit's bottom is done
/// (`NewTxnManager::CommitBottom` walks `bottom_txns_` in order), or a reader
/// would see rows before their block and index writes. A checkpoint spends a
/// commit ts of its own, so it has to take the same ordered path: jumping the
/// clock to it also lets the *next* checkpoint's frame claim a commit whose
/// records never reached an SST.
#[tokio::test]
async fn a_checkpoint_does_not_publish_an_in_flight_commit() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    // The KV half is in the store; the bottom (the block and index writes) is
    // still open, as it is for every append until `BottomGuard` drops.
    let (pending, durability) = (m.commit_deferred(t)).await.unwrap();
    durability.unwrap();
    assert!(m.current_ts() < pending);
    (m.append_checkpoint_flushed()).await.unwrap();
    assert!(
        m.current_ts() < pending,
        "the checkpoint published ts {pending} before its bottom ran"
    );
}

/// A standalone checkpoint/cleanup takes a commit ts through the same
/// reservation as a writer, so its bottom entry is in `bottom_txns` before it
/// finishes. It cannot advance `current_ts` past a smaller reserved turn:
/// otherwise a reader that begins after the checkpoint would have a
/// `begin_ts` above that smaller commit, and the late commit would appear in
/// the fixed snapshot after it had already been read.
#[tokio::test]
async fn a_standalone_checkpoint_cannot_publish_past_a_reserved_turn() {
    let dir = scratch_dir("standalone-checkpoint-");
    let m = manager(dir.path()).await;
    let held = m.reserve_commit_ts();
    let held_ts = held.ts();
    let before = m.current_ts();

    m.flush().await.unwrap();
    (m.append_checkpoint_flushed()).await.unwrap();

    assert_eq!(
        m.current_ts(),
        before,
        "the standalone checkpoint advanced the clock past reserved ts {held_ts}"
    );
    let reader_begin = m.begin().begin_ts;
    assert!(
        reader_begin <= held_ts,
        "snapshot begin_ts {reader_begin} would include the late commit {held_ts}"
    );

    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    m.commit_at(t, held_ts).await.unwrap();
    assert!(m.current_ts() >= held_ts);
    drop(held);
}

/// A commit at a reserved smaller ts that was appended after a standalone
/// larger ts synced the WAL must not be acknowledged off `wal_synced >= ts`:
/// the durability frontier is the physical append sequence, not commit ts.
#[tokio::test]
async fn a_later_reserved_append_is_fsynced_after_a_larger_standalone_sync() {
    let dir = scratch_dir("later-reserved-");
    let m = manager(dir.path()).await;
    m.set_wal_flush(WalFlush::FlushAtOnce);
    let held = m.reserve_commit_ts();
    let held_ts = held.ts();

    m.flush().await.unwrap();
    m.append_checkpoint_flushed().await.unwrap();
    m.sync_wal().await.unwrap();
    let synced_seq_before = m.wal_synced_seq.load(Ordering::SeqCst);

    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    m.commit_at(t, held_ts).await.unwrap();

    assert!(
        m.wal_synced_seq.load(Ordering::SeqCst) > synced_seq_before,
        "the reserved smaller commit must fsync its own append after the standalone sync"
    );
    drop(held);
}

/// A cleanup with a larger commit ts appends and raises `last_appended`;
/// a transaction beginning between that append and a smaller reserved commit
/// must still see the smaller commit as a conflict candidate once it appends.
#[tokio::test]
async fn cleanup_append_does_not_hide_a_later_concurrent_candidate() {
    let dir = scratch_dir("cleanup-candidate-");
    let m = manager(dir.path()).await;
    let held = m.reserve_commit_ts();
    let held_ts = held.ts();

    m.append_cleanup().await.unwrap();

    let mut ddl = m.begin();
    ddl.set_op(TxnOp::DropColumn {
        table: "default_db.t".into(),
        columns: vec!["c2".into()],
    });
    ddl.put(
        b"catalog|tbl|default_db.t|column|c2".to_vec(),
        b"drop".to_vec(),
    );

    let mut append = m.begin();
    append.set_op(TxnOp::Append {
        table: "default_db.t".into(),
    });
    append.put(row("default_db.t", 0), b"v".to_vec());
    m.commit_at(append, held_ts).await.unwrap();

    assert!(
        matches!(m.commit(ddl).await, Err(Error::TxnConflict(_))),
        "the smaller reserved append must not be skipped by last_appended"
    );
    drop(held);
}

/// Cancelling a non-deferred commit after it was applied but while the
/// post-append sync is pending finishes its bottom entry: `commit_at` has no
/// separate row/DDL bottom work that could be published prematurely.
#[tokio::test]
async fn cancelling_a_non_deferred_commit_during_post_append_sync_finishes_bottom() {
    let dir = scratch_dir("cancel-sync-");
    let m = std::sync::Arc::new(manager(dir.path()).await);
    m.set_wal_flush(WalFlush::FlushAtOnce);
    let reached = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let turn = m.reserve_commit_ts();
    let ts = turn.ts();
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    let m_task = std::sync::Arc::clone(&m);
    let reached_task = std::sync::Arc::clone(&reached);
    let release_task = std::sync::Arc::clone(&release);
    let task = tokio::spawn(async move {
        COMMIT_SYNC_PAUSE
            .scope((reached_task, release_task), m_task.commit_at(t, ts))
            .await
    });

    reached.acquire().await.unwrap().forget();
    let seq = m.last_appended_seq.load(Ordering::SeqCst);
    assert!(seq > m.wal_synced_seq.load(Ordering::SeqCst));
    task.abort();
    let _ = task.await;
    // The commit is owned: cancelling its caller does not abandon the paused
    // post-append sync or publish the bottom before it completes.
    assert!(
        m.current_ts() < ts,
        "the bottom must not publish while the post-append sync is still paused"
    );
    release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while m.current_ts() < ts {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the owned commit must finish its sync and publish the bottom after cancellation");
    assert!(m.wal_synced_seq.load(Ordering::SeqCst) >= seq);
    assert_eq!(
        m.current_ts(),
        ts,
        "the cancellation guard must finish the applied commit's bottom"
    );
    drop(turn);
}

/// A direct `commit` caller cancelled while its post-append sync is paused
/// must not publish the bottom early or abandon the durability step: the
/// owned commit task finishes the sync and then publishes.
#[tokio::test]
async fn cancelling_a_direct_commit_keeps_it_owned_through_sync() {
    let dir = scratch_dir("cancel-direct-commit-");
    let m = std::sync::Arc::new(manager(dir.path()).await);
    m.set_wal_flush(WalFlush::FlushAtOnce);
    let reached = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let before = m.prepare_commit_ts();
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"owned".to_vec());
    let m_task = std::sync::Arc::clone(&m);
    let reached_task = std::sync::Arc::clone(&reached);
    let release_task = std::sync::Arc::clone(&release);
    let task = tokio::spawn(async move {
        COMMIT_SYNC_PAUSE
            .scope((reached_task, release_task), m_task.commit(t))
            .await
    });

    reached.acquire().await.unwrap().forget();
    let ts = before + 2;
    let seq = m.last_appended_seq.load(Ordering::SeqCst);
    assert!(seq > m.wal_synced_seq.load(Ordering::SeqCst));
    task.abort();
    let _ = task.await;
    assert!(
        m.current_ts() < ts,
        "a cancelled direct commit must stay unpublished while its sync is paused"
    );
    release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while m.current_ts() < ts {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the owned direct commit must finish its sync and publish the bottom");
    assert!(m.wal_synced_seq.load(Ordering::SeqCst) >= seq);
    assert_eq!(
        m.store.get(&row("default_db.t", 0)).unwrap(),
        Some(b"owned".to_vec())
    );
}

#[tokio::test]
async fn cancelling_a_queued_deferred_append_still_applies_the_batch() {
    let dir = scratch_dir("cancel-queued-");
    let m = manager(dir.path()).await;
    m.set_wal_flush(WalFlush::FlushAtOnce);
    let mut txn = m.begin();
    let key = row("default_db.t", 0);
    txn.put(key.clone(), b"queued".to_vec());
    let writer = m.wal.wal.lock().await;
    let progress = Arc::new(AtomicU64::new(0));
    let context = WalObservationContext {
        progress: progress.clone(),
        cancellation: None,
    };
    let worker = m.clone();
    let task = tokio::spawn(async move {
        with_wal_observation(Some(context), worker.commit_deferred(txn)).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while progress.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let ts = m.prepare_commit_ts();
    task.abort();
    let _ = task.await;
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while m.wal_synced_seq.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(m.store.get(&key).unwrap(), Some(b"queued".to_vec()));
    assert!(m.current_ts() < ts);
    m.finish_bottom(ts);
}

/// A deferred commit's bottom belongs to the caller's row/DDL effects. Dropping
/// the future while its post-append sync is pending must not finish (publish)
/// the bottom entry before those effects ran.
#[tokio::test]
async fn cancelling_a_deferred_commit_does_not_publish_before_effects() {
    let dir = scratch_dir("cancel-deferred-");
    let m = std::sync::Arc::new(manager(dir.path()).await);
    m.set_wal_flush(WalFlush::FlushAtOnce);
    let before = m.current_ts();
    let reached = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let turn = m.reserve_commit_ts();
    let ts = turn.ts();
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    let m_task = std::sync::Arc::clone(&m);
    let reached_task = std::sync::Arc::clone(&reached);
    let release_task = std::sync::Arc::clone(&release);
    let task = tokio::spawn(async move {
        COMMIT_SYNC_PAUSE
            .scope(
                (reached_task, release_task),
                m_task.commit_at_deferred(t, ts),
            )
            .await
    });

    reached.acquire().await.unwrap().forget();
    let seq = m.last_appended_seq.load(Ordering::SeqCst);
    assert!(seq > m.wal_synced_seq.load(Ordering::SeqCst));
    task.abort();
    let _ = task.await;
    assert_eq!(
        m.current_ts(),
        before,
        "a cancelled deferred commit must stay unpublished until its bottom work finishes"
    );
    release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while m.wal_synced_seq.load(Ordering::SeqCst) < seq {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(m.current_ts(), before);
    m.finish_bottom(ts);
    assert!(m.current_ts() >= ts);
    drop(turn);
}

/// With no live `Txn` handles, an unpublished candidate's KV commit is still
/// at/above `current_ts + 1`; a standalone cleanup must keep it for a future
/// visible snapshot instead of pruning it against the idle sentinel.
#[tokio::test]
async fn idle_cleanup_keeps_candidates_a_visible_snapshot_can_conflict_with() {
    let dir = scratch_dir("idle-cleanup-prune-");
    let m = manager(dir.path()).await;
    let turn = m.reserve_commit_ts();
    let ts = turn.ts();
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    let (committed_ts, durability) = m
        .commit_prepared(t, ts, async |_| Ok(()), async || Ok(()))
        .await
        .unwrap();
    durability.unwrap();
    assert_eq!(committed_ts, ts);
    // The bottom stays Pending, so the candidate's KV commit is unpublished
    // and the active map is empty after the Txn was consumed.
    assert_eq!(m.active_txn_count(), 0);
    assert_eq!(m.current_ts(), 0);
    m.append_cleanup().await.unwrap();
    assert!(
        m.candidates.lock().unwrap().contains_key(&ts),
        "cleanup pruned an unpublished candidate that a visible snapshot can still conflict with"
    );
    m.finish_bottom(ts);
    drop(turn);
}

/// A snapshot reserves ts 4 and began at 1; cleanup overtakes it with ts 6 but
/// really began at 1, so the matrix must see Snapshot vs Cleanup and return a
/// retry instead of skipping the candidate through a fabricated begin ts.
#[tokio::test]
async fn snapshot_reserved_before_cleanup_sees_cleanup_conflict() {
    let dir = scratch_dir("snapshot-cleanup-");
    let m = manager(dir.path()).await;
    let mut snapshot = m.begin();
    snapshot.set_op(TxnOp::Snapshot {
        name: "snap".into(),
        table: Some("default_db.t".into()),
    });
    let turn = m.reserve_commit_ts();
    let snapshot_ts = turn.ts();
    m.append_cleanup().await.unwrap();
    assert!(
        m.prepare_commit_ts() > snapshot_ts,
        "cleanup must overtake the reserved snapshot timestamp"
    );
    let result = m.commit_at_deferred(snapshot, snapshot_ts).await;
    assert!(
        matches!(result, Err(Error::TxnConflict(_))),
        "snapshot must conflict with the overtaking cleanup, got {result:?}"
    );
    drop(turn);
}

/// Dropping a `WriteTurn` cancels its `Reserved` bottom entry and then drains
/// the contiguous `Done` prefix behind it: a standalone cleanup that finished
/// while the turn was held becomes visible only when the reservation goes.
#[tokio::test]
async fn dropping_a_reserved_turn_drains_done_standalone_bottom() {
    let dir = scratch_dir("drain-done-");
    let m = manager(dir.path()).await;
    let held = m.reserve_commit_ts();
    let held_ts = held.ts();

    m.append_cleanup().await.unwrap();
    let cleanup_ts = m.prepare_commit_ts();
    assert!(cleanup_ts > held_ts);
    assert!(
        m.current_ts() < cleanup_ts,
        "cleanup ts {cleanup_ts} advanced past the still-reserved turn {held_ts}"
    );

    drop(held);
    assert_eq!(
        m.current_ts(),
        cleanup_ts,
        "dropping the reserved turn must drain the Done cleanup bottom entry"
    );
}

/// `WalManager::Flush` swaps the file inside its own loop when it reaches a
/// checkpoint entry (`wal_manager_impl.cpp:288-294`), so the swap and the frame
/// are one step on the writer thread. As two jobs a commit could be written
/// into the fresh log before the frame, which would leave a row frame ahead of
/// the checkpoint the directory is opened by.
#[tokio::test]
async fn a_checkpoint_frame_starts_its_fresh_log() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path().join("kv")).unwrap());
    let wal = dir.path().join("wal.log");
    let m = Arc::new(TxnManager::open(&wal, store).await.unwrap());

    let commits = {
        let m = Arc::clone(&m);
        tokio::spawn(async move {
            for i in 0..200u64 {
                let mut t = m.begin();
                t.put(format!("k{i}").into_bytes(), b"v".to_vec());
                m.commit(t).await.unwrap();
            }
        })
    };
    let checkpoints = {
        let m = Arc::clone(&m);
        tokio::spawn(async move {
            for _ in 0..100 {
                let _ = m.append_checkpoint_flushed().await;
            }
        })
    };
    commits.await.unwrap();
    checkpoints.await.unwrap();
    m.append_checkpoint_flushed().await.unwrap();

    let is_checkpoint = |entry: &WalEntry| {
        entry
            .cmds
            .iter()
            .any(|cmd| matches!(cmd, WalCmd::Checkpoint { .. }))
    };
    let mut files = vec![wal.clone()];
    for (path, _) in sealed_segments(&wal).unwrap() {
        files.push(path);
    }
    let mut checked = 0;
    for path in files {
        let entries = WalManager::read_all(&path).await.unwrap();
        if entries.iter().any(is_checkpoint) {
            checked += 1;
            assert!(
                is_checkpoint(&entries[0]),
                "{}: a row frame was written before the checkpoint",
                path.display()
            );
        }
    }
    assert!(checked > 1, "the run must have rotated more than once");
}

/// The checkpoint swaps the active log and writes its frame as one step
/// (`wal_manager_impl.cpp:288-294`). As two steps a commit could land in the
/// fresh log before the frame, and the directory's first frame would stop
/// being the checkpoint.
///
/// Both run in one closure under the writer's lock, so the observable form of
/// that rule is: after a checkpoint the **fresh** log holds the frame alone,
/// and the commit it covers stayed in the sealed one.
#[tokio::test]
async fn a_checkpoint_swaps_and_frames_in_one_step() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    let mut t = m.begin();
    t.put(b"a".to_vec(), b"1".to_vec());
    (m.commit(t)).await.unwrap();

    (m.append_checkpoint_flushed()).await.unwrap();

    // The frame is the fresh log's first record: nothing slipped in front of it.
    let fresh = WalManager::read_all(dir.path().join("wal.log"))
        .await
        .unwrap();
    assert!(
        matches!(
            fresh.first().map(|e| &e.cmds[..]),
            Some([WalCmd::Checkpoint { .. }])
        ),
        "the frame must be the fresh log's first record: {fresh:?}"
    );
    // The commit it covers stayed in the sealed file the swap renamed away.
    let sealed = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("wal.log."))
        })
        .max()
        .expect("the swap sealed the old log");
    let old = WalManager::read_all(&sealed).await.unwrap();
    assert!(
        !old.is_empty(),
        "the record the checkpoint covers stayed in the sealed log"
    );
}

/// The reply carries the job's error, so a failing rotate/append reaches the
/// caller instead of being swallowed by the writer thread.
#[tokio::test]
async fn a_writer_job_error_reaches_the_caller() {
    let dir = scratch_dir("writer-error-");
    let m = manager(dir.path()).await;
    let error = m
        .wal
        .run_owned(|_| Box::pin(async { Err::<(), Error>(Error::Wal("rotate failed".into())) }))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("rotate failed"),
        "unexpected error: {error}"
    );
    // Cleanup submits another job through the same WAL writer.
    tokio::time::timeout(std::time::Duration::from_secs(5), m.append_cleanup())
        .await
        .expect("the failed job retained the WAL writer lock")
        .unwrap();
}

/// The replay hands the commands out in commit order, counts them, and
/// lets the handler **await** - which is the whole point of the async form (a
/// replayed restore awaits the DDL turn, an index publish awaits its write).
#[tokio::test]
async fn replay_commands_yields_every_command_in_order() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    for i in 0..5u64 {
        let mut t = m.begin();
        t.put(row("default_db.t", i), format!("v{i}").into_bytes());
        m.commit(t).await.unwrap();
    }

    let mut seen: Vec<TxnTimeStamp> = Vec::new();
    let count = m
        .replay_commands(0, async |_cmd: &WalCmd, ts: TxnTimeStamp| {
            // A real handler awaits here (a restore takes the DDL turn); the
            // yield is what makes this the async form.
            tokio::task::yield_now().await;
            seen.push(ts);
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(count, seen.len(), "every command is counted exactly once");
    assert!(!seen.is_empty(), "the five commits produced commands");
    let mut ordered = seen.clone();
    ordered.sort_unstable();
    assert_eq!(seen, ordered, "commands arrive in commit order");
}

/// A handler's error stops the replay and is returned to the caller, exactly as
/// the synchronous form propagates it.
#[tokio::test]
async fn replay_commands_stops_on_the_first_error() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    for i in 0..3u64 {
        let mut t = m.begin();
        t.put(row("default_db.t", i), format!("v{i}").into_bytes());
        m.commit(t).await.unwrap();
    }

    let mut calls = 0;
    let result = m
        .replay_commands(0, async |_cmd: &WalCmd, _ts: TxnTimeStamp| {
            calls += 1;
            Err(::common::Error::Invalid("stop here".into()))
        })
        .await;

    assert!(result.is_err(), "the handler's error is propagated");
    assert_eq!(calls, 1, "nothing runs after the first failure");
}

/// `[wal] wal_flush` accepts exactly its three spellings and rejects anything
/// else. The fallback used to be `FlushAtOnce`, so a typo silently bought the
/// most expensive mode; a caller now hears about it instead.
#[test]
fn wal_flush_parses_only_its_three_spellings() {
    assert_eq!(WalFlush::parse("only_write"), Ok(WalFlush::OnlyWrite));
    assert_eq!(WalFlush::parse("flush_at_once"), Ok(WalFlush::FlushAtOnce));
    assert_eq!(
        WalFlush::parse("flush_per_second"),
        Ok(WalFlush::FlushPerSecond)
    );
    // Case and surrounding space are not a spelling difference.
    assert_eq!(
        WalFlush::parse("  Flush_Per_Second  "),
        Ok(WalFlush::FlushPerSecond)
    );
    for bad in ["only-write", "flush", "append", "", "flush_every_second"] {
        assert!(
            WalFlush::parse(bad).is_err(),
            "{bad:?} is not a wal_flush mode and must not be accepted"
        );
    }
    // The default has to be one the parser accepts, or a config written from
    // `as_str` would fail validation.
    assert_eq!(
        WalFlush::parse(DEFAULT_WAL_FLUSH.as_str()),
        Ok(DEFAULT_WAL_FLUSH)
    );
}

/// One spelling for every direction: the config file, `SET CONFIG` and the
/// value `SHOW CONFIGS` reports are the same string.
///
/// `ShownName` used to be CamelCase (`FlushPerSecond`) because the C++ engine
/// renders the enum through `FlushOptionTypeToString`. That made the reported
/// value the one form an operator could not paste back into `wal_flush`, and
/// disagreed with every other knob (`log_level` reports `info`). The response
/// now uses the config spelling, so a value read back is a value that can be
/// written again.
#[test]
fn wal_flush_reports_the_spelling_it_accepts() {
    for mode in [
        WalFlush::OnlyWrite,
        WalFlush::FlushAtOnce,
        WalFlush::FlushPerSecond,
    ] {
        let shown = mode.as_str();
        assert_eq!(
            WalFlush::parse(shown),
            Ok(mode),
            "the reported spelling must parse back to the same mode"
        );
        // And it is the snake_case form, not the removed CamelCase one.
        assert_eq!(shown, shown.to_ascii_lowercase(), "{shown} is snake_case");
        assert!(!shown.contains("Flush"), "{shown} has no interior capitals");
    }
}

/// `TxnManager` reports the mode it is actually using.
#[tokio::test]
async fn wal_flush_getter_reflects_the_setter() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    assert_eq!(m.wal_flush(), DEFAULT_WAL_FLUSH);
    for mode in [
        WalFlush::OnlyWrite,
        WalFlush::FlushAtOnce,
        WalFlush::FlushPerSecond,
    ] {
        m.set_wal_flush(mode);
        assert_eq!(m.wal_flush(), mode);
    }
}

/// `flush_per_second` lets every commit inside its window return un-synced, so
/// the *last* commit before a quiet period would never reach the disk without
/// the timer half. `flush_wal_if_due` is that half.
#[tokio::test]
async fn flush_per_second_timer_syncs_the_commit_the_window_skipped() {
    let dir = tempdir().unwrap();
    let m = manager(dir.path()).await;
    m.set_wal_flush(WalFlush::FlushPerSecond);

    // The first commit opens the window and syncs; the second lands inside it
    // and leaves its entry appended but not synced.
    for i in 0..2u64 {
        let mut t = m.begin();
        t.put(row("default_db.t", i), format!("v{i}").into_bytes());
        m.commit(t).await.unwrap();
    }
    let appended = m.last_appended.load(Ordering::SeqCst);
    assert!(
        m.wal_synced.load(Ordering::SeqCst) < appended,
        "the commit inside the window must leave its entry un-synced"
    );

    // Nothing else will commit, so only the timer can close the gap. The window
    // is moved into the past rather than slept through.
    m.last_wal_sync_ms.store(0, Ordering::Relaxed);
    m.flush_wal_if_due().await.unwrap();
    assert!(
        m.wal_synced.load(Ordering::SeqCst) >= appended,
        "the timer must sync everything the window skipped"
    );

    // A second call with the window already synced is a no-op, not an error.
    m.flush_wal_if_due().await.unwrap();
}

/// The statement id lives in the **task**, so it is the same id before and
/// after the statement suspends, and it is gone once the scope ends.
///
/// `begin_statement` used to write a `thread_local`. A statement awaits (the
/// WAL, the allocator) and resumes on whichever worker is free, so the write
/// path looked for the id on a thread that never saw it and took a second one —
/// the WAL frame then carried a value the reference never produces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_statement_id_rides_on_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path()).await;

    // Inside the scope: the id is taken once and read back after a suspension.
    let (first, again) = TxnManager::with_pending_txn(async {
        let first = m.begin_statement();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        (first, m.ensure_statement_id())
    })
    .await;
    assert_eq!(
        first, again,
        "the write path must reuse the id the statement already took"
    );

    // After the scope, nothing is pending: the next statement takes its own id
    // rather than inheriting the previous one.
    assert!(
        m.ensure_statement_id() > again,
        "a new statement must take a fresh id, not reuse the finished one"
    );
}

/// A spawned child task shares the observed WAL progress/cancellation context
/// with the statement future that spawned it.
#[tokio::test]
async fn spawned_admitted_work_shares_wal_observation() {
    let (_, progress) = observe_wal_with_cancellation(
        async {
            let context = capture_wal_observation();
            tokio::spawn(async move {
                with_wal_observation(context, async {
                    note_wal_progress(WalProgress::Appended);
                })
                .await;
            })
            .await
            .unwrap();
        },
        Some(CommitCancellation::default()),
    )
    .await;
    assert_eq!(progress, WalProgress::Appended);
}

/// A deferred commit whose post-append sync fails returns the durability
/// outcome separately and leaves the bottom `Pending`: the caller still owns
/// its row/index/DDL effects and must run them before publishing.
#[tokio::test]
async fn deferred_sync_failure_returns_durability_without_publishing() {
    let dir = scratch_dir("deferred-sync-fail-");
    let m = manager(dir.path()).await;
    let turn = m.reserve_commit_ts();
    let ts = turn.ts();
    let mut t = m.begin();
    t.put(row("default_db.t", 0), b"v".to_vec());
    let (committed_ts, durability) = FAIL_AFTER_WAL_SYNC
        .scope((), m.commit_at_deferred(t, ts))
        .await
        .unwrap();
    assert_eq!(committed_ts, ts);
    assert!(
        durability.is_err(),
        "the injected sync failure must surface"
    );
    assert!(
        m.current_ts() < ts,
        "a deferred commit with failed durability must stay unpublished until its caller finishes the bottom"
    );
    m.finish_bottom(ts);
    assert!(m.current_ts() >= ts);
    drop(turn);
}

/// A live snapshot's candidate must survive a cleanup that prunes against the
/// oldest active `begin_ts`; the conflict with the published writer is then
/// still observed when the snapshot commits.
#[tokio::test]
async fn a_live_snapshot_keeps_its_conflict_candidate_across_cleanup() {
    let dir = scratch_dir("live-snapshot-prune-");
    let m = manager(dir.path()).await;
    let mut live = m.begin();
    live.set_op(TxnOp::Update {
        table: "default_db.t".into(),
        rows: vec![1],
        segments: vec![0],
    });
    let mut writer = m.begin();
    writer.set_op(TxnOp::Update {
        table: "default_db.t".into(),
        rows: vec![2],
        segments: vec![0],
    });
    writer.put(row("default_db.t", 2), b"w".to_vec());
    let writer_ts = m.commit(writer).await.unwrap();
    m.append_cleanup().await.unwrap();
    assert!(
        m.candidates.lock().unwrap().contains_key(&writer_ts),
        "cleanup pruned a candidate still needed by a live snapshot"
    );
    live.put(row("default_db.t", 1), b"l".to_vec());
    assert!(
        matches!(m.commit(live).await, Err(Error::TxnConflict(_))),
        "the live snapshot must still conflict with the published writer"
    );
}

/// A checkpoint seal must advance past the previous sealed name even when a
/// delayed lower commit grows the active log to the size threshold. Otherwise
/// the size rotation reuses the older file name and overwrites it.
#[tokio::test]
async fn wal_rotation_after_a_checkpoint_seal_does_not_overwrite_the_old_segment() {
    use storage::wal::block::{BlockColumn, ColumnValues};
    use storage::wal::ddl_def::{DataType, LogicalType};
    const SEGMENT_BYTES: usize = 64 * 1024 * 1024;
    let dir = scratch_dir("seal-clobber-");
    let m = manager(dir.path()).await;
    let held = m.reserve_commit_ts();
    let held_ts = held.ts();
    m.append_cleanup().await.unwrap();
    m.flush().await.unwrap();
    m.append_checkpoint_flushed().await.unwrap();
    let sealed_before: Vec<_> = sealed_segments(&dir.path().join("wal.log")).unwrap();
    assert!(
        !sealed_before.is_empty(),
        "the checkpoint must have sealed the cleanup segment"
    );
    let old_path = sealed_before.last().unwrap().0.clone();
    let old_bytes = std::fs::read(&old_path).unwrap();

    // A delayed smaller commit carrying the bulk of the active log. Its
    // commit ts is below the checkpoint's, so the rotation seal must use the
    // writer's monotonic maximum instead of reusing the older sealed name.
    let mut big = m.begin();
    big.set_op(TxnOp::Append {
        table: "default_db.t".into(),
    });
    big.set_typed_commands(vec![WalCmd::Append {
        db_name: "default_db".to_string(),
        db_id: "1".to_string(),
        table_name: "t".to_string(),
        table_id: "1".to_string(),
        row_ranges: vec![(WalRowId::new(0, 0), 1)],
        block: vec![BlockColumn::new(
            DataType::new(LogicalType::Varchar),
            ColumnValues::varchars(&[Some(&"x".repeat(SEGMENT_BYTES))]),
        )],
    }]);
    m.commit_at(big, held_ts).await.unwrap();
    m.rotate_wal_if_large().await.unwrap();
    assert_eq!(
        std::fs::read(&old_path).unwrap(),
        old_bytes,
        "size rotation overwrote the previously sealed WAL segment"
    );
    let sealed_after: Vec<_> = sealed_segments(&dir.path().join("wal.log")).unwrap();
    assert!(
        sealed_after.iter().any(|(p, _)| *p != old_path),
        "the size rotation must seal under a strictly newer name"
    );
    drop(held);
}

/// A recovered non-empty log leaves the writer's high-water marks at zero
/// (like the reference), so the first checkpoint appends its frame to the
/// recovered active log without sealing it; the frame itself then raises the
/// high-water mark for later rotations.
#[tokio::test]
async fn first_checkpoint_after_reopen_does_not_seal_the_recovered_active_log() {
    let dir = scratch_dir("reopen-seal-");
    {
        let m = manager(dir.path()).await;
        let mut t = m.begin();
        t.put(row("default_db.t", 0), b"v".to_vec());
        m.commit(t).await.unwrap();
    }
    let m = manager(dir.path()).await;
    m.flush().await.unwrap();
    m.append_checkpoint_flushed().await.unwrap();
    let active = WalManager::read_all(dir.path().join("wal.log"))
        .await
        .unwrap();
    assert!(
        active.iter().any(|e| e
            .cmds
            .iter()
            .any(|c| matches!(c, WalCmd::Checkpoint { .. }))),
        "the first checkpoint frame must land in the recovered active log"
    );
    assert!(
        sealed_segments(&dir.path().join("wal.log"))
            .unwrap()
            .is_empty(),
        "the recovered log must not be sealed before a new append raises the writer high-water mark"
    );
}

/// `begin_with_text` samples `current_ts` under the `active` lock it also uses
/// to register itself. Holding that lock while advancing `current_ts` proves a
/// concurrently beginning transaction takes the newer timestamp instead of a
/// stale one sampled before it could enter `active`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn begin_samples_current_ts_after_acquiring_the_active_lock() {
    let dir = scratch_dir("begin-active-lock-");
    let m = Arc::new(manager(dir.path()).await);
    let turn = m.reserve_commit_ts();
    let ts = turn.ts();
    // Advance the visible clock exactly at the sample boundary. An earlier
    // sample would see the old clock, and an unlocked sample fails try_lock.
    let worker = Arc::clone(&m);
    let hook = Box::new(move || {
        assert!(matches!(
            worker.active.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        worker.register_bottom(ts);
        worker.finish_bottom(ts);
    });
    let begin_ts = BEFORE_BEGIN_SAMPLE.sync_scope(hook, || m.begin().begin_ts);
    let advanced = m.current_ts();
    assert!(advanced >= ts);
    assert_eq!(
        begin_ts,
        advanced + 1,
        "begin must sample current_ts after acquiring active, not before"
    );
    drop(turn);
}
