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

//! `infinity-txn`: the transaction commit pipeline.
//!
//! Mirrors the engine's order (plan 附录 A.4): **WriteWAL (serial) -> CommitBottom
//! (KV atomic write)**. Every commit appends a *typed* command list
//! (`WalCmd`, [`storage::wal_entry`]) to the WAL, in the reference's
//! own `WalEntry` byte layout; recovery reads it back through
//! [`WalEntryIterator::make`] and replays each command, instead of replaying a
//! raw KV put batch.
//!
//! Commands the committing layer can identify are emitted typed: row puts
//! become [`WalCmd::Append`] (the row blob rides in the block's single varchar
//! column, the engine stores rows as encoded text) and tombstones become
//! [`WalCmd::Delete`]. Catalog/DDL records are carried in a
//! [`WalCmd::KvBatch`] because their value codec lives in `infinity-catalog`
//! and replaying them as `WalCmdCreateTableV2`/… needs catalog operations the
//! executor owns; the batch is applied verbatim so nothing is dropped.

#![forbid(unsafe_code)]

pub mod conflict;
pub mod state;

pub use conflict::{conflict_between, Conflict, OptimizeEntry, RowKey, TxnOp};
pub use state::{transaction_type_to_str, txn_state_to_str, TransactionType, TxnState};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{Error, Result, TxnTimeStamp};
use storage::data_block::{BlockValue, DataBlock};
use storage::{KvBatchKind, MetaStore, WalCmd, WalEntry, WalEntryIterator, WalManager, WalRowId};

/// Row record prefix of the engine's KV keys (`row:{table}:{seq:016}`).
const ROW_PREFIX: &str = "row:";
/// Tombstone prefix (`del:{table}:{seq:016}`).
const DEL_PREFIX: &str = "del:";

/// C++: `TxnInfo` (`new_txn_manager.cppm`): what `SHOW TRANSACTIONS` reads
/// from the manager's `txn_map_`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnInfo {
    pub txn_id: u64,
    /// The statement text the transaction was started with.
    pub txn_text: String,
    pub begin_ts: TxnTimeStamp,
}

tokio::task_local! {
    /// The id the current statement already took.
    ///
    /// `NewTxnManager::BeginTxnShared` runs once per statement — a `SELECT`,
    /// `USE` or `SHOW` spends an id without writing a WAL record. The statement
    /// entry point (`Engine::execute`, or a read-only RPC handler) calls
    /// [`TxnManager::begin_statement`], which takes the id; a write path that
    /// then calls [`TxnManager::begin`] reuses it instead of taking a second.
    /// A statement that begins several writes (a `CREATE DATABASE` that
    /// bootstraps `default_db` first) calls `begin_statement` again per write.
    ///
    /// A **task** local, not a thread local: a statement awaits (the WAL, the
    /// allocator, the CPU pool) and is resumed on whichever worker is free, so
    /// a thread local taken on this one is gone by the time the write path
    /// looks for it — it then spends a second id, and the WAL frame carries a
    /// value the reference never produces.
    ///
    /// The scope is opened by the front end that owns the request
    /// ([`Self::with_pending_txn`]); the accessors fall back to an engine-wide
    /// slot when no scope is active, which is how a plain `#[tokio::test]` or a
    /// synchronous caller keeps working.
    pub static PENDING_TXN_ID: std::cell::RefCell<Option<u64>>;
}

thread_local! {
    /// Fallback for a caller that never opened a task-local scope.
    ///
    /// The executor's own unit tests and the synchronous `select_columns` entry
    /// run a whole statement on one thread and cannot open one. A request path
    /// always opens the scope, so this slot is only what they see.
    static PENDING_TXN_ID_UNSCOPED: std::cell::RefCell<Option<u64>> =
        const { std::cell::RefCell::new(None) };
}

/// Writes the statement id into the task-local scope, or the fallback slot.
fn set_pending(value: Option<u64>) {
    if PENDING_TXN_ID
        .try_with(|slot| *slot.borrow_mut() = value)
        .is_err()
    {
        PENDING_TXN_ID_UNSCOPED.with(|slot| *slot.borrow_mut() = value);
    }
}

/// Reads the statement id from the scope, or the fallback slot.
fn get_pending() -> Option<u64> {
    match PENDING_TXN_ID.try_with(|slot| *slot.borrow()) {
        Ok(value) => value,
        Err(_) => PENDING_TXN_ID_UNSCOPED.with(|slot| *slot.borrow()),
    }
}

/// Takes the statement id, clearing the slot it came from.
fn take_pending() -> Option<u64> {
    match PENDING_TXN_ID.try_with(|slot| slot.borrow_mut().take()) {
        Ok(value) => value,
        Err(_) => PENDING_TXN_ID_UNSCOPED.with(|slot| slot.borrow_mut().take()),
    }
}

/// Keys a transaction read, for the conflict check (`NewTxn`'s read set).
#[derive(Default)]
struct ReadSet {
    keys: Vec<Vec<u8>>,
    prefixes: Vec<Vec<u8>>,
}

/// A pending transaction.
pub struct Txn {
    pub id: u64,
    pub begin_ts: TxnTimeStamp,
    /// The statement text (C++ `NewTxn::txn_text_`), for `SHOW TRANSACTIONS`.
    pub txn_text: String,
    writes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Tombstones this transaction writes. They are validated against newer
    /// commits at commit time (`NewTxn::CommitTxn` conflict check).
    deletes: Vec<Vec<u8>>,
    /// The subset of `deletes` the caller applies itself in the bottom half
    /// (`DeleteInBlock`). They stay in `deletes` so the WAL entry keeps the
    /// reference's `DeleteV2` command, but the commit batch leaves them out so
    /// the row stays visible until the commit publishes.
    deferred_deletes: Vec<Vec<u8>>,
    /// Typed WAL commands a DDL prepared for this transaction (e.g.
    /// `WalCmdCreateTableV2`). When non-empty, commit emits these instead of a
    /// `KvBatch` for the catalog records, so the WAL matches the reference.
    typed_commands: Vec<WalCmd>,
    reads: ReadSet,
    /// What the transaction does, in the reference's terms (`NewTxn`'s
    /// `BaseTxnStore::type_` plus the fields its conflict rules read). The
    /// executor sets it before committing; [`TxnOp::Other`] keeps the key-set
    /// check for statements the matrix has no rule for.
    op: TxnOp,
    /// `TxnContext::last_kv_commit_ts_` / `last_commit_ts_`: the manager's pair
    /// when this transaction began. The conflict check needs them to tell a
    /// transaction that committed *before* this snapshot from one that only
    /// finished its KV batch at the same timestamp
    /// (`NewTxnManager::GetCheckCandidateTxns`).
    last_system_kv_commit_ts: TxnTimeStamp,
    last_system_commit_ts: TxnTimeStamp,
    /// The highest commit ts whose WAL record had been appended when this
    /// transaction began (`TxnManager::last_appended`).
    ///
    /// `begin_ts` is `current_ts + 1`, and `current_ts` only moves when the
    /// bottom halves finish **in commit-ts order** (`finish_bottom` walks the
    /// chain from the front), so a bottom half that is still running leaves
    /// `begin_ts` *below* commits that already reached the WAL. A transaction
    /// that appended before this one began is committed history and cannot be a
    /// conflict; the matrix needs this watermark to say so, because the pair
    /// frozen at begin (`last_system_*`) is read from `kv_clock` and moves with
    /// the same lag.
    last_appended_commit_ts: TxnTimeStamp,
    /// The manager's active-transaction registry (C++ `txn_map_`). Dropping a
    /// transaction that was neither committed nor rolled back releases its
    /// slot, as `~NewTxn` calls `RollBackTxn` in the reference.
    active: Arc<Mutex<HashMap<u64, TxnInfo>>>,
}

impl Txn {
    /// The read timestamp that sees every commit the conflict check counts as
    /// this transaction's history: one past the last commit appended before it
    /// began, never below `begin_ts`. Every commit at or below it is published
    /// once [`TxnManager::begin_after_history`] returns.
    pub fn history_read_ts(&self) -> TxnTimeStamp {
        self.begin_ts
            .max(self.last_appended_commit_ts.saturating_add(1))
    }

    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.writes.push((key.into(), value.into()));
    }
    /// Records a tombstone write. The key is validated at commit: if another
    /// transaction deleted it after this one began, the commit gets
    /// `kTxnConflict`.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) {
        self.deletes.push(key.into());
    }
    /// Records a tombstone whose KV write the caller performs after the commit
    /// batch (the bottom half). The WAL entry still lists it, so the command
    /// stream matches the reference, which writes the tombstone in
    /// `DeleteInBlock` too.
    pub fn delete_deferred(&mut self, key: impl Into<Vec<u8>>) {
        let key = key.into();
        self.deferred_deletes.push(key.clone());
        self.deletes.push(key);
    }
    /// Records a read of `key`, so a commit by a transaction that overlaps
    /// this one's lifetime invalidates the commit (C++ `NewTxn::GetStore`).
    pub fn read(&mut self, key: impl Into<Vec<u8>>) {
        self.reads.keys.push(key.into());
    }
    /// Sets the typed WAL commands to emit instead of a `KvBatch` for this
    /// transaction's catalog records. The reference emits typed DDL commands
    /// (`WalCmdCreateTableV2`, …); this channel lets a DDL supply them.
    pub fn set_typed_commands(&mut self, cmds: Vec<WalCmd>) {
        self.typed_commands = cmds;
    }
    /// Records a read of every key under `prefix` (C++ `NewTxn` range read).
    pub fn read_prefix(&mut self, prefix: impl Into<Vec<u8>>) {
        self.reads.prefixes.push(prefix.into());
    }
    /// Declares what this transaction does (`NewTxn`'s store type). The
    /// conflict check turns into the reference's per-type matrix instead of the
    /// key-set comparison as soon as it is set.
    pub fn set_op(&mut self, op: TxnOp) {
        self.op = op;
    }
    pub fn op(&self) -> &TxnOp {
        &self.op
    }
    pub fn len(&self) -> usize {
        self.writes.len() + self.deletes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.deletes.is_empty() && self.typed_commands.is_empty()
    }
}

/// A read timestamp registered with the storage reclamation horizon.
pub struct ReadSnapshot<'a> {
    manager: &'a TxnManager,
    pub ts: TxnTimeStamp,
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let mut readers = self.manager.readers.lock().unwrap();
        let count = readers.get_mut(&self.ts).expect("registered snapshot");
        *count -= 1;
        if *count == 0 {
            readers.remove(&self.ts);
        }
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.id);
        }
    }
}

/// The WAL under one async lock: the reference's `SubmitTxn` + `NewFlush`.
///
/// The reference serialises WAL writes through a queue and one thread,
/// because its writers are OS threads:
///
/// > Concurrent writing WAL is disallowed. So put all WAL writing into a queue
/// > and do serial writing.  (`wal_manager.cppm:121`)
///
/// A queue plus a thread exists only to move the work onto a single executor.
/// Here the committers are tasks, so a `tokio::sync::Mutex` gives the same
/// serialisation with no thread and no queue: whoever holds the guard is the
/// one writer, in the order the lock was taken - which is commit-ts order, the
/// same order the reference's `new_wait_flush_` preserves.
///
/// `append` only hands bytes to the kernel (a `write` on an already-open
/// file), so it runs under the guard. The fsync does not: a second handle on
/// the same inode is cloned under the guard and `sync_all`-ed on the blocking
/// pool, so a slow disk never occupies a runtime worker.
struct WalLog {
    wal: tokio::sync::Mutex<WalManager>,
}

impl WalLog {
    fn new(wal: WalManager) -> Self {
        Self {
            wal: tokio::sync::Mutex::new(wal),
        }
    }

    /// Runs `f` as the one writer (`SubmitTxn` + the job `NewFlush` would run).
    ///
    /// The ordering is unchanged - the closure still runs as the one writer,
    /// under the same guard - and every file operation it performs is async:
    /// `tokio::fs` runs the syscall on the blocking pool, so neither an append
    /// nor a rotation's `fsync` holds a runtime worker (`AGENTS.md` §7.8). The
    /// guard is held across the awaits, which is what keeps one writer; it is a
    /// `tokio::sync::Mutex` guard precisely so that is legal (§7.6).
    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        F: for<'a> AsyncFnOnce(&'a mut WalManager) -> Result<T>,
    {
        let mut wal = self.wal.lock().await;
        f(&mut wal).await
    }

    /// Syncs everything appended so far, including files needed by a WAL batch
    /// that cannot be replayed from the log alone.
    ///
    /// The handle is cloned under the guard, so it covers at least the bytes
    /// this point in the commit order has written. The sync runs on the
    /// blocking pool after the guard is released (`AGENTS.md` §7.10).
    async fn sync(&self, synced_ts: TxnTimeStamp) -> Result<TxnTimeStamp> {
        let (handle, appended, filesystem) = {
            let wal = self.wal.lock().await;
            (
                wal.sync_handle(),
                wal.appended_ts(),
                wal.needs_filesystem_sync(synced_ts),
            )
        };
        WalManager::sync_handle_to_disk(handle, filesystem).await?;
        Ok(appended)
    }
}

/// Owns the WAL + KV pair and hands out transactions.
pub struct TxnManager {
    store: Arc<dyn MetaStore>,
    /// Where a transaction's **catalog** records land.
    ///
    /// The reference has one `kv_instance_` for the catalog and keeps rows in
    /// block files; this engine keeps rows in a KV of its own, so a transaction
    /// can span both. Its row commands (`Append`/`Delete`) apply to `store`,
    /// everything else to this one - which is the catalog the DDL writes into.
    /// Both are the same store in a build that keeps them together.
    catalog_store: Arc<dyn MetaStore>,
    wal: WalLog,
    /// The catalog ids of the tables this engine knows (`db.tbl` →
    /// `(db_id, table_id)`). The reference stamps them into every `Append` /
    /// `Delete` command (`WalCmdAppend::db_id_` / `table_id_`); a reader that
    /// resolves a table by id needs them, so an empty string is a real loss.
    table_ids: Mutex<HashMap<String, (String, String)>>,
    /// `wal/wal.log`: the **active** log the reference reads. It carries the
    /// transaction records and, after a checkpoint, the `kNewCheckpoint` frame
    /// the checkpoint wrote into the fresh file (the swap keeps the previous
    /// records in `wal.log.<seal_ts>`).
    wal_path: PathBuf,
    /// `WalManager::last_swap_wal_ts_`: the seal timestamp of the last swap, so
    /// a checkpoint with nothing new does not rotate an empty log.
    last_swap: AtomicU64,
    next_txn_id: AtomicU64,
    /// `NewTxnManager::current_ts_`: the timestamp of the last **completed**
    /// commit. A new transaction's `begin_ts` is `current_ts + 1`, so it sees
    /// every commit up to here and none in flight.
    current_ts: AtomicU64,
    /// `NewTxnManager::prepare_commit_ts_`: the high-water mark that committers
    /// take from. A write transaction takes `+= 2`, which keeps the odd values
    /// for read-only snapshots (`GetReadCommitTS` is `current_ts + 1`), so a
    /// reader's snapshot can never land between a write transaction's begin and
    /// its commit.
    prepare_commit_ts: AtomicU64,
    /// Monotonic high-water mark of commit timestamps whose batch has reached
    /// the store. Set **after** the write lands, so a reader never sees a commit
    /// whose keys are still in flight.
    max_applied: AtomicU64,
    /// `[wal] wal_flush`: when a commit's entry reaches the disk.
    ///
    /// `flush_at_once` syncs inside the commit; `only_write` (the reference's
    /// default) only appends and lets the OS flush; `flush_per_second` syncs at
    /// most once a second. The reference's `NewFlush` applies the same three
    /// modes (`wal_manager_impl.cpp:258`).
    wal_flush: AtomicU64,
    /// Milliseconds of the last `flush_per_second` sync.
    last_wal_sync_ms: AtomicU64,
    /// Highest commit timestamp appended to the active log (rotation seal).
    last_appended: AtomicU64,
    /// Payload of the newest checkpoint frame on disk (the replay floor). The
    /// reference reads it from the WAL as `last_ckp_ts` and **skips** a
    /// checkpoint that would land within 2 of it (`NewTxn::Checkpoint`,
    /// `new_txn_impl.cpp:1769`); the skip spends no write timestamp, so
    /// writing the frame anyway shifted every later record by 2.
    last_frame: AtomicU64,
    /// Highest commit timestamp the last store flush covers
    /// ([`Self::flush`]): the completed-commit clock as it stood when the SST
    /// was written. This is the replay floor a checkpoint frame may claim, and
    /// only records up to it may be dropped from the log.
    synced: AtomicU64,
    /// Highest commit ts whose **entry** is durable in the log.
    ///
    /// `WalManager::NewFlush` appends a batch of transactions and then syncs
    /// once (#3534), so this is the batch high-water mark, not one commit's.
    /// It is not [`Self::synced`]: that one tracks the store's flush.
    wal_synced: Arc<AtomicU64>,
    /// Coordinates the batch sync so commits that arrive together share one
    /// `Sync()` and all waiters wake in parallel when it finishes.
    sync_in_flight: std::sync::atomic::AtomicBool,
    sync_notify: tokio::sync::Notify,
    /// `total_commit_count`: successful commits since open (the reference's
    /// `NewTxnManager::total_committed_txn_count`).
    total_committed: AtomicU64,
    /// `NewTxnManager::total_rollbacked_txn_count`.
    total_rolled_back: AtomicU64,
    /// Last commit timestamp that wrote each key. C++ keeps the same
    /// information as per-transaction stores and compares them in
    /// `CheckConflict1`; keyed by key it answers the same question for the
    /// engine's KV-shaped writes. Rebuilt from the WAL on open (see
    /// [`TxnManager::open`]), never persisted separately.
    write_ts: Mutex<HashMap<Vec<u8>, TxnTimeStamp>>,
    /// C++ `NewTxnManager::txn_map_`: the live transactions, in begin order for
    /// `SHOW TRANSACTIONS`.
    /// SELECT snapshots with outstanding storage reads, counted by timestamp.
    readers: Mutex<std::collections::BTreeMap<TxnTimeStamp, usize>>,
    active: Arc<Mutex<HashMap<u64, TxnInfo>>>,
    /// C++ `NewTxnManager::last_kv_commit_ts_` / `last_commit_ts_`: the pair a
    /// transaction freezes at begin ([`Txn::last_system_kv_commit_ts`]). The KV
    /// timestamp runs one step ahead of the commit ts because the batch is
    /// applied after the commit that produced it, which is the gap the conflict
    /// check has to resolve. Both move together, as they do under the
    /// reference's `locker_`.
    kv_clock: Mutex<(TxnTimeStamp, TxnTimeStamp)>,
    /// C++ `NewTxnManager::check_txn_map_`: every write transaction that took a
    /// commit ts, keyed by that ts, with the store type its conflict rules
    /// read. An entry is pruned once no live transaction can still conflict
    /// with it (`commit_ts < oldest begin_ts`).
    candidates: Mutex<std::collections::BTreeMap<TxnTimeStamp, Candidate>>,
    /// Serialises the checkpoint/cleanup writers, which do not take a commit
    /// ts turn of their own. It is an async Mutex because a commit holds it
    /// across the WAL append's `.await`.
    commit_lock: tokio::sync::Mutex<()>,
    /// C++ `NewTxnManager::wait_conflict_ck_` / `allocator_map_`: every write
    /// transaction that has taken a commit ts, keyed by that ts. Only the
    /// **smallest** one may run its commit, so the WAL entry, the row-id
    /// allocation and the block the append lands in all follow commit-ts order -
    /// which is what keeps a block's row ids a dense prefix (the reference's
    /// `TxnAllocator` hands ranges out in the same order).
    turns: Mutex<std::collections::BTreeSet<TxnTimeStamp>>,
    /// Wakes every `turn_wait` when a smaller commit ts is released. Async
    /// waiters register with `notified().enable()` before re-checking, so a
    /// release between the check and the await cannot be lost.
    turn_notify: tokio::sync::Notify,
    /// C++ `NewTxnManager::bottom_txns_`: transactions whose bottom half has
    /// been taken, keyed by commit ts. `true` when the bottom finished, so the
    /// clock can only advance past the **smallest** unfinished ts.
    bottom_txns: Mutex<std::collections::BTreeMap<TxnTimeStamp, bool>>,
    bottom_notify: tokio::sync::Notify,
}

/// One entry of `NewTxnManager::check_txn_map_`: what a transaction that took a
/// commit ts does, and whether it has finished.
struct Candidate {
    txn_id: u64,
    begin_ts: TxnTimeStamp,
    op: TxnOp,
    /// `TxnContext::kv_commit_ts_`: when the transaction's KV batch became
    /// visible to new snapshots, or [`UNCOMMIT_TS`] while it is still in flight.
    kv_commit_ts: TxnTimeStamp,
}

/// C++ `UNCOMMIT_TS` (`default_values.cppm:83`): "not yet".
const UNCOMMIT_TS: TxnTimeStamp = TxnTimeStamp::MAX;

/// One write transaction's place in commit-ts order (`NewTxnManager::
/// GetWriteCommitTS` -> `wait_conflict_ck_`).
///
/// Dropping it gives the place back, so a statement that fails between taking
/// the timestamp and committing cannot pin every transaction behind it (the
/// reference's `RemoveMapElementForRollbackNoLock`).
pub struct WriteTurn<'a> {
    manager: &'a TxnManager,
    ts: TxnTimeStamp,
}

impl WriteTurn<'_> {
    pub fn ts(&self) -> TxnTimeStamp {
        self.ts
    }

    /// Awaits until this transaction is the smallest unfinished commit ts.
    pub async fn wait(&self) {
        self.manager.turn_wait(self.ts).await;
    }
}

impl Drop for WriteTurn<'_> {
    fn drop(&mut self) {
        self.manager.turn_done(self.ts);
    }
}

/// Releases a place in commit-ts order on every exit path of a commit, and -
/// when the commit did not go through - lets the visibility clock move past the
/// spent timestamp, as `RemoveMapElementForRollbackNoLock` does.
struct CommitRelease<'a> {
    manager: &'a TxnManager,
    ts: TxnTimeStamp,
    committed: &'a std::sync::atomic::AtomicBool,
}

impl Drop for CommitRelease<'_> {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::SeqCst) {
            self.manager.finish_candidate(self.ts, false);
            self.manager.finish_bottom(self.ts);
        }
        self.manager.turn_done(self.ts);
    }
}

/// Runs a commit's undo unless disarmed after the WAL append succeeded.
///
/// Declared after `_commit` and `wal`, so if `before_wal` errors or is
/// cancelled at any `.await`, the undo runs synchronously while `commit_lock`
/// is still held. Once `before_wal` finishes, the WAL append runs synchronously
/// with no `.await`, so cancellation cannot tear the append or skip rollback.
struct PrepareUndo<R: FnOnce()> {
    undo: Option<R>,
}

impl<R: FnOnce()> PrepareUndo<R> {
    fn run(&mut self) {
        if let Some(undo) = self.undo.take() {
            undo();
        }
    }

    fn disarm(&mut self) {
        self.undo = None;
    }
}

impl<R: FnOnce()> Drop for PrepareUndo<R> {
    fn drop(&mut self) {
        self.run();
    }
}

/// Publishes a committed transaction whose caller never took over its bottom.
///
/// [`TxnManager::commit_at_deferred_or_rollback`] awaits the WAL sync after the
/// commit; a caller dropped there never creates the guard that finishes its
/// bottom, and the pending entry would hold the visibility clock forever.
struct PendingBottom<'a> {
    manager: &'a TxnManager,
    ts: TxnTimeStamp,
    armed: bool,
}

impl Drop for PendingBottom<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.manager.finish_bottom(self.ts);
        }
    }
}

impl TxnManager {
    /// Opens the manager, seeding counters from any existing WAL (recovery)
    /// and rebuilding the conflict state from it.
    ///
    /// C++ rebuilds its conflict view from the replayed `WalEntry`s as well
    /// (`NewTxnManager::ReplayWalEntries`); nothing is persisted separately.
    /// Records truncated by a checkpoint do not need to be rebuilt: a new
    /// transaction's `begin_ts` is the WAL/KV high-water mark, so an older
    /// commit can never be "newer than begin_ts".
    pub async fn open(wal_path: impl Into<PathBuf>, store: Arc<dyn MetaStore>) -> Result<Self> {
        // One file holds both the checkpoint frame and the transaction records,
        // as the reference's `wal.log` does: `WalManager` swaps it to
        // `wal.log.<seal_ts>` at a checkpoint and opens a fresh `wal.log`. A
        // directory written by an older build of this engine also keeps its
        // records in `wal.rust`; `segment_paths` still reads that.
        let wal_path = wal_path.into();
        let recs = read_all_segments(&wal_path).await?;
        // The newest checkpoint frame is the floor, exactly as the reference
        // takes `max_checkpoint_ts` from the newest `kNewCheckpoint` entry: the
        // log is the only place the clock's position is written down.
        let frame_ts = recs
            .iter()
            .flat_map(|entry| entry.cmds.iter())
            .filter_map(|cmd| match cmd {
                WalCmd::Checkpoint { max_commit_ts } => Some(*max_commit_ts),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let applied_ts = frame_ts;
        let max_ts = recs.iter().map(|r| r.commit_ts).max().unwrap_or(0);
        let max_id = recs
            .iter()
            .map(|r| r.txn_id.max(0) as u64)
            .max()
            .unwrap_or(0);
        let mut write_ts = HashMap::new();
        for rec in &recs {
            for key in record_write_keys(rec) {
                write_ts.insert(key, rec.commit_ts);
            }
        }
        let wal = WalManager::open(&wal_path).await?;
        // The reference replays the WAL, then reserves exactly one timestamp
        // for the memory-index recovery before its startup checkpoint
        // (`Storage::Init` -> `RecoverMemIndex` -> `BeginRecoveryTxn`, which
        // sets `prepare_commit_ts_ = current_ts_ + 2` and leaves `current_ts_`
        // alone). The reservation is permanent: the startup checkpoint takes
        // `current + 4` and every later commit is offset by the same two.
        let start_ts = max_ts.max(applied_ts);
        let manager = Self {
            catalog_store: store.clone(),
            store,
            table_ids: Mutex::new(HashMap::new()),
            wal: WalLog::new(wal),
            wal_path,
            last_swap: AtomicU64::new(0),
            next_txn_id: AtomicU64::new(max_id + 1),
            // A checkpoint may have truncated the WAL, so the applied marker in
            // the KV store is the other source of the timestamp high-water mark.
            // The reference seeds both pointers from `start_ts`, the checkpoint
            // frame's commit ts (`NewTxnManager(..., start_ts)`).
            current_ts: AtomicU64::new(start_ts),
            prepare_commit_ts: AtomicU64::new(start_ts + 2),
            max_applied: AtomicU64::new(applied_ts),
            last_appended: AtomicU64::new(max_ts),
            synced: AtomicU64::new(applied_ts),
            last_frame: AtomicU64::new(applied_ts),
            wal_synced: Arc::new(AtomicU64::new(start_ts)),
            sync_in_flight: std::sync::atomic::AtomicBool::new(false),
            sync_notify: tokio::sync::Notify::new(),
            wal_flush: AtomicU64::new(DEFAULT_WAL_FLUSH as u64),
            last_wal_sync_ms: AtomicU64::new(0),
            total_committed: AtomicU64::new(0),
            total_rolled_back: AtomicU64::new(0),
            write_ts: Mutex::new(write_ts),
            readers: Mutex::default(),
            active: Arc::new(Mutex::new(HashMap::new())),
            kv_clock: Mutex::new((0, 0)),
            candidates: Mutex::new(std::collections::BTreeMap::new()),
            commit_lock: tokio::sync::Mutex::new(()),
            turns: Mutex::new(std::collections::BTreeSet::new()),
            turn_notify: tokio::sync::Notify::new(),
            bottom_txns: Mutex::new(std::collections::BTreeMap::new()),
            bottom_notify: tokio::sync::Notify::new(),
        };
        // `Storage::Init` -> `RecoverMemIndex` -> `BeginRecoveryTxn`: the
        // reference begins one transaction before its startup checkpoint, so it
        // spends an id there on every open (id 1 on a fresh directory).
        manager.begin_statement();
        manager.end_statement();
        Ok(manager)
    }

    /// Points the transaction manager at the store a directory keeps its
    /// catalog records in (`<dir>/catalog` while rows live in
    /// `<dir>/persistence`).
    pub fn with_catalog_store(mut self, store: Arc<dyn MetaStore>) -> Self {
        self.catalog_store = store;
        self
    }

    pub fn begin(&self) -> Txn {
        self.begin_with_text("")
    }

    /// [`Self::begin`] for a statement that reads rows and then writes by the
    /// ids it read (`DELETE`, `UPDATE`, a compaction): returns once every
    /// commit the conflict check counts as this transaction's history is
    /// visible, so a read at [`Txn::history_read_ts`] sees all of it.
    ///
    /// The conflict check skips every commit whose WAL record was appended
    /// before the begin (`last_appended_commit_ts`), published or not. Read
    /// below such a commit, the statement saw rows that commit had already
    /// deleted or moved, and nothing failed it: a `DELETE` marked ids a
    /// compaction had retired, an `UPDATE` re-added rows it had rewritten, and
    /// a compaction copied rows a `DELETE` had removed. A commit appended after
    /// the begin is concurrent, and the conflict rules judge it.
    pub async fn begin_after_history(&self) -> Txn {
        let txn = self.begin();
        self.wait_visible(txn.last_appended_commit_ts).await;
        txn
    }

    /// Runs `f` between two commits, holding `commit_lock`: a commit's
    /// `before_wal` callback, its WAL append and its catalog batch all run
    /// either before `f` starts or after it returns.
    ///
    /// `f` must not wait on anything a commit holds: every commit waits for it.
    pub async fn between_commits<R>(&self, f: impl AsyncFnOnce() -> R) -> R {
        let _commit = self.commit_lock.lock().await;
        f().await
    }

    /// Takes the id the reference's `BeginTxnShared` takes for one statement.
    ///
    /// The next write on this thread reuses it; a read-only statement simply
    /// leaves it unused, which is exactly what the reference does (its txn map
    /// holds the read-only transaction until it is rolled back).
    pub fn begin_statement(&self) -> u64 {
        let id = self.next_txn_id.fetch_add(1, Ordering::SeqCst);
        set_pending(Some(id));
        id
    }

    /// The current statement's id, taken if the caller has not taken one yet.
    ///
    /// An RPC that runs several statements (a `CREATE DATABASE` that then
    /// `USE`s it) takes one id per statement, as `BeginTxnShared` does.
    pub fn ensure_statement_id(&self) -> u64 {
        if let Some(id) = get_pending() {
            return id;
        }
        let id = self.next_txn_id.fetch_add(1, Ordering::SeqCst);
        set_pending(Some(id));
        id
    }

    /// Ends the statement scope opened by [`Self::begin_statement`].
    pub fn end_statement(&self) {
        set_pending(None);
    }

    /// Runs `future` inside a statement scope: whatever this statement takes
    /// through [`Self::begin_statement`]/[`Self::ensure_statement_id`] is
    /// visible to it on any worker, and is cleared when it finishes.
    ///
    /// A front end that answers one request per task wraps the whole handler in
    /// this, so the id the handler took is the id the write path reuses.
    pub async fn with_pending_txn<F: std::future::Future>(future: F) -> F::Output {
        PENDING_TXN_ID
            .scope(std::cell::RefCell::new(None), future)
            .await
    }

    /// The id the next statement will take (without taking it).
    pub fn next_txn_id(&self) -> u64 {
        self.next_txn_id.load(Ordering::Relaxed)
    }

    /// C++: `NewTxnManager::BeginTxnShared` — registers the transaction in
    /// `txn_map_` so `SHOW TRANSACTIONS` and `active_txn_count` see it.
    pub fn begin_with_text(&self, txn_text: impl Into<String>) -> Txn {
        // `NewTxnManager::BeginTxnShared` is called once per **statement**, so a
        // read-only statement still spends an id (`SELECT`, `USE`, `SHOW …`).
        // The statement's id is taken by `begin_statement` when one is pending;
        // otherwise this call is its own statement.
        let id = take_pending().unwrap_or_else(|| self.next_txn_id.fetch_add(1, Ordering::SeqCst));
        // `NewTxnManager::BeginTxnShared`: `begin_ts = current_ts_ + 1`. It is
        // one past the last completed commit, so it is *below* this
        // transaction's own commit timestamp (which is `current_ts_ + 2`) and
        // above every commit that finished before it began.
        let begin_ts = self.current_ts.load(Ordering::SeqCst) + 1;
        // What had already reached the WAL when this statement began. It is the
        // floor the conflict check uses: anything appended before this is
        // committed history, however far behind `current_ts` is (see the field).
        let last_appended_commit_ts = self.last_appended.load(Ordering::SeqCst);
        // `BeginTxnShared` hands the transaction the manager's
        // `last_kv_commit_ts_` / `last_commit_ts_` as they are right now.
        let (last_system_kv_commit_ts, last_system_commit_ts) = *self.kv_clock.lock().unwrap();
        let info = TxnInfo {
            txn_id: id,
            txn_text: txn_text.into(),
            begin_ts,
        };
        self.active.lock().unwrap().insert(id, info.clone());
        Txn {
            id,
            begin_ts,
            txn_text: info.txn_text,
            writes: Vec::new(),
            deletes: Vec::new(),
            deferred_deletes: Vec::new(),
            typed_commands: Vec::new(),
            reads: ReadSet::default(),
            op: TxnOp::Other,
            last_system_kv_commit_ts,
            last_system_commit_ts,
            last_appended_commit_ts,
            active: self.active.clone(),
        }
    }

    /// C++ `NewTxnManager::CheckConflict1`: the reference's matrix against every
    /// transaction that took an earlier commit ts, falling back to the key-set
    /// comparison for a statement the executor did not classify
    /// ([`TxnOp::Other`]).
    fn conflict(
        &self,
        txn: &Txn,
        commit_ts: TxnTimeStamp,
        seen: &HashMap<Vec<u8>, TxnTimeStamp>,
    ) -> Option<(Conflict, String)> {
        if let Some(conflict) = self.matrix_conflict(txn, commit_ts) {
            return Some(conflict);
        }
        if txn.op != TxnOp::Other {
            // A classified statement is judged by its store type alone: the
            // reference has no row-level `del:` key to compare, and its rules
            // already cover what the key check would have found.
            return None;
        }
        self.key_conflict(txn, seen)
            .map(|reason| (Conflict::Retry, reason))
    }

    /// The reference's `CheckConflictTxnStore` over the candidate map.
    ///
    /// `NewTxnManager::GetCheckCandidateTxns` decides which transactions are
    /// candidates, and the test is on the **KV** commit timestamp, not on the
    /// commit ts: the batch a transaction writes becomes visible a step after
    /// the commit that produced it, so a snapshot can be newer than a commit and
    /// still older than its batch. Three cases at the boundary equal to
    /// `begin_ts`, resolved with the pair the transaction froze at begin
    /// (`last_system_kv_commit_ts` / `last_system_commit_ts`):
    ///
    /// - `other_kv < last_kv`: the batch was already there before this
    ///   transaction began - no conflict;
    /// - `other_kv == last_kv`: the pair is the same one this transaction saw,
    ///   so the order is decided by the commit ts - a commit at or below the
    ///   frozen one happened first and does not conflict;
    /// - `other_kv > last_kv`: the batch appeared after this transaction began -
    ///   conflict.
    fn matrix_conflict(&self, txn: &Txn, commit_ts: TxnTimeStamp) -> Option<(Conflict, String)> {
        let needs_bottom_done = matches!(
            txn.op,
            TxnOp::RenameTable { .. } | TxnOp::AddColumn { .. } | TxnOp::DropColumn { .. }
        );
        // Snapshot in-flight bottom halves *before* locking `candidates` (no
        // nested locks): a DML whose WAL entry was appended before this DDL
        // began (`*ts <= last_appended_commit_ts`) is still NOT finished
        // history while its `BottomGuard` is armed (`done == false`), because
        // its bottom half will still write under the old table name or schema.
        let in_flight_bottom: Vec<TxnTimeStamp> = if needs_bottom_done {
            self.bottom_txns
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(&ts, &done)| (!done && ts != commit_ts).then_some(ts))
                .collect()
        } else {
            Vec::new()
        };
        let candidates = self.candidates.lock().unwrap();
        for (ts, candidate) in candidates.iter() {
            if candidate.txn_id == txn.id {
                continue;
            }
            if *ts <= txn.last_appended_commit_ts && in_flight_bottom.binary_search(ts).is_err() {
                // Its WAL record was appended before this transaction began, so
                // it is committed history rather than a concurrent writer.
                //
                // `begin_ts` cannot make that call on its own: it is
                // `current_ts + 1`, and `current_ts` waits for the bottom halves
                // in commit-ts order, so one bottom half that is still running -
                // an `INSERT` dumping an index, a `COPY` populating segments -
                // leaves `begin_ts` below commits that finished long before this
                // statement. The pair frozen at begin does not help either: it
                // comes from `kv_clock`, which moves on the same lag.
                //
                // Without this skip a strictly serial client is rejected. The
                // hub saw it with the SDK's `drop_table` -> `create_table` ->
                // `create_index`: the last one answered `4005` against the drop
                // its own previous statement had committed.
                continue;
            }
            if candidate.kv_commit_ts < txn.begin_ts {
                // Committed (and visible) before this transaction began.
                continue;
            }
            if candidate.kv_commit_ts == txn.begin_ts {
                if candidate.kv_commit_ts < txn.last_system_kv_commit_ts {
                    continue;
                }
                if candidate.kv_commit_ts == txn.last_system_kv_commit_ts
                    && *ts <= txn.last_system_commit_ts
                {
                    continue;
                }
            }
            // A candidate that began after this transaction committed keeps the
            // ones behind it out too: they began even later.
            if candidate.begin_ts > commit_ts {
                break;
            }
            if let Some(conflict) = conflict_between(&txn.op, &candidate.op) {
                return Some((
                    conflict,
                    format!(
                        "transaction {} (commit ts {}) conflicts with {:?}",
                        candidate.txn_id, ts, candidate.op
                    ),
                ));
            }
        }
        None
    }

    /// The key-set check: a key this transaction wrote, deleted or read was
    /// touched after it began.
    fn key_conflict(&self, txn: &Txn, seen: &HashMap<Vec<u8>, TxnTimeStamp>) -> Option<String> {
        let newer = |key: &[u8]| seen.get(key).is_some_and(|ts| *ts > txn.begin_ts);
        for (key, _) in &txn.writes {
            if newer(key) {
                return Some(format!(
                    "key {} written by a newer transaction (begin_ts={})",
                    key_text(key),
                    txn.begin_ts
                ));
            }
        }
        for key in &txn.deletes {
            if newer(key) {
                return Some(format!(
                    "key {} deleted by a newer transaction (begin_ts={})",
                    key_text(key),
                    txn.begin_ts
                ));
            }
        }
        for key in &txn.reads.keys {
            if newer(key) {
                return Some(format!(
                    "key {} read by this transaction changed (begin_ts={})",
                    key_text(key),
                    txn.begin_ts
                ));
            }
        }
        for prefix in &txn.reads.prefixes {
            if seen
                .iter()
                .any(|(key, ts)| *ts > txn.begin_ts && key.starts_with(prefix))
            {
                return Some(format!(
                    "range {} read by this transaction changed (begin_ts={})",
                    key_text(prefix),
                    txn.begin_ts
                ));
            }
        }
        None
    }

    /// `GetWriteCommitTS` -> `check_txn_map_.emplace`: the transaction becomes a
    /// conflict candidate for everything that is still running.
    fn note_candidate(&self, txn: &Txn, commit_ts: TxnTimeStamp) {
        let oldest = self
            .active
            .lock()
            .unwrap()
            .values()
            .map(|info| info.begin_ts)
            .min()
            .unwrap_or(TxnTimeStamp::MAX);
        // The key log `CleanupTxnBottomNolock` prunes too: a write older than
        // every live transaction's snapshot can never conflict again.
        self.write_ts.lock().unwrap().retain(|_, ts| *ts >= oldest);
        let mut candidates = self.candidates.lock().unwrap();
        // A transaction whose KV batch is visible before the oldest live
        // transaction began can no longer conflict with anything
        // (`CleanupTxnBottomNolock` compares `KVCommitTS()` against the oldest
        // `begin_ts`, `new_txn_manager_impl.cpp:687`).
        candidates.retain(|_, candidate| candidate.kv_commit_ts >= oldest);
        candidates.insert(
            commit_ts,
            Candidate {
                txn_id: txn.id,
                begin_ts: txn.begin_ts,
                op: txn.op.clone(),
                // `TxnContext::kv_commit_ts_` starts at `UNCOMMIT_TS`.
                kv_commit_ts: UNCOMMIT_TS,
            },
        );
    }

    /// Registers a transaction the manager drives itself (`Checkpoint`,
    /// `Cleanup`): the reference opens both as write transactions, so they take
    /// a commit ts and take part in the conflict matrix (`Cleanup` versus a
    /// snapshot, `new_txn_impl.cpp:4410-4466`), but there is no `Txn` handle -
    /// by the time the frame is written the transaction is finished.
    fn note_standalone(&self, op: TxnOp, commit_ts: TxnTimeStamp) {
        let oldest = self
            .active
            .lock()
            .unwrap()
            .values()
            .map(|info| info.begin_ts)
            .min()
            .unwrap_or(TxnTimeStamp::MAX);
        let mut candidates = self.candidates.lock().unwrap();
        candidates.retain(|_, candidate| candidate.kv_commit_ts >= oldest);
        candidates.insert(
            commit_ts,
            Candidate {
                // The manager's own transactions have no id of their own in
                // `txn_map_`; `u64::MAX` can never equal a live transaction's.
                txn_id: u64::MAX,
                begin_ts: commit_ts - 1,
                op,
                kv_commit_ts: self.note_kv_commit(commit_ts),
            },
        );
    }

    /// A committed transaction stays a candidate (older snapshots still have to
    /// see it); a rolled-back one never happened.
    fn finish_candidate(&self, commit_ts: TxnTimeStamp, committed: bool) {
        let mut candidates = self.candidates.lock().unwrap();
        match candidates.get_mut(&commit_ts) {
            Some(candidate) if committed => candidate.kv_commit_ts = self.note_kv_commit(commit_ts),
            _ => {
                candidates.remove(&commit_ts);
            }
        }
    }

    /// `NewTxnManager::CommitKVInstance`: the transaction's batch is now
    /// visible, so the manager's `(last_kv_commit_ts_, last_commit_ts_)` pair
    /// moves to it.
    ///
    /// The reference reads `current_ts_ + 1` here, i.e. one past the commit the
    /// batch belongs to; the port applies the batch inside the commit itself,
    /// so the same value is `commit_ts + 1`.
    fn note_kv_commit(&self, commit_ts: TxnTimeStamp) -> TxnTimeStamp {
        let kv_commit_ts = commit_ts + 1;
        *self.kv_clock.lock().unwrap() = (kv_commit_ts, commit_ts);
        kv_commit_ts
    }

    /// Commits: validate against newer transactions, append the typed command
    /// list to the WAL (serial), then apply the batch atomically to the KV.
    /// Returns the commit timestamp.
    /// C++ `NewTxnManager::GetWriteCommitTS`: the transaction takes its place
    /// in the bottom-half queue *before* it commits, so a later transaction
    /// cannot publish its writes first.
    pub fn register_bottom(&self, commit_ts: TxnTimeStamp) {
        self.bottom_txns.lock().unwrap().insert(commit_ts, false);
    }

    /// C++ `NewTxnManager::CommitBottom`: mark this transaction's bottom done
    /// and let the clock move past every finished transaction from the front
    /// that is strictly below every still-reserved [`WriteTurn`].
    pub fn finish_bottom(&self, commit_ts: TxnTimeStamp) {
        let turns = self.turns.lock().unwrap();
        let min_turn = turns.first().copied().unwrap_or(u64::MAX);
        let mut bottom = self.bottom_txns.lock().unwrap();
        if let Some(done) = bottom.get_mut(&commit_ts) {
            *done = true;
        }
        while bottom
            .iter()
            .next()
            .is_some_and(|(ts, done)| *done && *ts < min_turn)
        {
            let front = *bottom.keys().next().unwrap();
            bottom.remove(&front);
            self.current_ts.fetch_max(front, Ordering::SeqCst);
        }
        drop(bottom);
        drop(turns);
        self.bottom_notify.notify_waiters();
    }

    /// Waits until `commit_ts` is visible (`current_ts` has reached it).
    /// The wait is an `.await`, so a reader waiting on a slow bottom half does
    /// not occupy a thread.
    pub async fn wait_visible(&self, commit_ts: TxnTimeStamp) {
        loop {
            let notified = self.bottom_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.current_ts.load(Ordering::SeqCst) >= commit_ts {
                return;
            }
            notified.await;
        }
    }

    /// [`Self::commit`] without publishing the commit; the caller calls
    /// [`Self::finish_bottom`] when its bottom work is done.
    pub async fn commit_deferred(&self, txn: Txn) -> Result<TxnTimeStamp> {
        let turn = self.reserve_commit_ts();
        let commit_ts = turn.ts();
        self.commit_at_deferred(txn, commit_ts).await
    }

    pub async fn commit(&self, txn: Txn) -> Result<TxnTimeStamp> {
        // C++ distinguishes a read-only transaction (no WAL record, commit ts
        // `current_ts + 1`, `GetReadCommitTS`) from an empty one.
        let read_only = txn.is_empty();
        if read_only && txn.reads.keys.is_empty() && txn.reads.prefixes.is_empty() {
            return Err(Error::Txn("empty transaction".into()));
        }
        if read_only {
            let _commit = self.commit_lock.lock().await;
            return Ok(self.current_ts() + 1);
        }
        // `NewTxnManager::GetWriteCommitTS`: `prepare_commit_ts_ += 2`, taken
        // *before* the conflict check, so a rolled-back transaction still spends
        // its timestamp - the reference never hands the same value out twice.
        let turn = self.reserve_commit_ts();
        let commit_ts = turn.ts();
        self.commit_at(txn, commit_ts).await
    }

    /// Takes the next write commit timestamp without committing anything.
    ///
    /// A caller that has to stamp the bytes it is about to write with the
    /// commit timestamp (the catalog keys of a DDL carry it, as the
    /// reference's `KeyEncode::CatalogDbKey(db, commit_ts)` does) reserves the
    /// value here and hands the value back through [`Self::commit_at`]. The
    /// reference has the same split: the transaction's store is filled before
    /// the timestamp exists, and `GetWriteCommitTS` is what pins it.
    ///
    /// The returned [`WriteTurn`] is the transaction's place in commit-ts
    /// order; holding it until the commit (or dropping it, if the statement
    /// fails first) is what keeps every later commit behind this one.
    pub fn reserve_commit_ts(&self) -> WriteTurn<'_> {
        let mut turns = self.turns.lock().unwrap();
        let ts = self.prepare_commit_ts.fetch_add(2, Ordering::SeqCst) + 2;
        turns.insert(ts);
        drop(turns);
        WriteTurn { manager: self, ts }
    }

    /// C++ `NewTxnManager::GetWriteCommitTS`: takes the next commit ts **and**
    /// takes the transaction's place in the commit-ts order.
    ///
    /// Every statement that appends rows does this first and runs its commit
    /// (conflict check, row-id allocation, WAL entry) through
    /// [`Self::commit_at_deferred_with`]. Because the place is taken before the
    /// range is allocated (`SubmitForAllocation` in the reference), the ids a
    /// checkpoint sees form a dense prefix of the block. Same thing as
    /// [`Self::reserve_commit_ts`]; the name says why the append path takes it.
    pub fn begin_write(&self) -> WriteTurn<'_> {
        self.reserve_commit_ts()
    }

    /// Waits until every smaller commit ts has committed (or gone away).
    async fn turn_wait(&self, commit_ts: TxnTimeStamp) {
        {
            let mut turns = self.turns.lock().unwrap();
            // A ts taken through [`Self::reserve_commit_ts`] joins here, so it
            // is still serialised against the transactions that registered
            // early.
            turns.insert(commit_ts);
            if turns.first().copied() == Some(commit_ts) {
                return;
            }
        }
        loop {
            let notified = self.turn_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let turns = self.turns.lock().unwrap();
                if turns.first().copied() == Some(commit_ts) {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Lets the next commit ts run. Idempotent: the turn is released by the
    /// commit itself and again by [`WriteTurn`]'s `Drop`.
    fn turn_done(&self, commit_ts: TxnTimeStamp) {
        let mut turns = self.turns.lock().unwrap();
        if turns.remove(&commit_ts) {
            let min_turn = turns.first().copied().unwrap_or(u64::MAX);
            let mut advanced = false;
            {
                let mut bottom = self.bottom_txns.lock().unwrap();
                while bottom
                    .iter()
                    .next()
                    .is_some_and(|(ts, done)| *done && *ts < min_turn)
                {
                    let front = *bottom.keys().next().unwrap();
                    bottom.remove(&front);
                    self.current_ts.fetch_max(front, Ordering::SeqCst);
                    advanced = true;
                }
            }
            drop(turns);
            self.turn_notify.notify_waiters();
            if advanced {
                self.bottom_notify.notify_waiters();
            }
        }
    }

    /// Commits a write transaction whose commit timestamp was already taken by
    /// [`Self::reserve_commit_ts`].
    ///
    /// An empty transaction is valid here, unlike [`Self::commit`]: the
    /// reference opens a transaction for every statement and commits it even
    /// when the statement wrote nothing (`CREATE DATABASE … IF NOT EXISTS` on
    /// an existing name stages no store but still takes a write commit ts,
    /// `NewTxn::Commit` -> `GetWriteCommitTS`), so the timestamp is spent and
    /// the log keeps the entry.
    /// Records the catalog ids the reference stamps into `Append`/`Delete`
    /// (`WalCmdAppend::db_id_` / `table_id_`). The caller registers a table as
    /// soon as its catalog record exists, so every later DML entry names it the
    /// way the reference does.
    pub fn register_table_ids(&self, table: &str, db_id: &str, table_id: &str) {
        self.table_ids
            .lock()
            .unwrap()
            .insert(table.to_string(), (db_id.to_string(), table_id.to_string()));
    }

    pub async fn commit_at(&self, txn: Txn, commit_ts: TxnTimeStamp) -> Result<TxnTimeStamp> {
        self.commit_at_deferred(txn, commit_ts)
            .await
            .inspect(|&ts| {
                self.finish_bottom(ts);
            })
    }

    /// [`Self::commit_at`] without publishing the commit: the caller finishes
    /// its own bottom work (in the executor: the index updates) and then calls
    /// [`Self::finish_bottom`], so a transaction is visible only once its rows
    /// *and* its index entries are in place.
    pub async fn commit_at_deferred(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
    ) -> Result<TxnTimeStamp> {
        self.commit_at_deferred_with(txn, commit_ts, async |_| Ok(()))
            .await
    }

    /// [`Self::commit_at_deferred`] with a step that runs **after** the conflict
    /// check and **before** the WAL entry is built.
    ///
    /// That is where the reference allocates the append's row range
    /// (`SubmitForAllocation` sits between the conflict check and `SendToWAL`,
    /// `new_txn_manager_impl.cpp:207-314`): the range is part of the log entry,
    /// and a transaction that lost the conflict never spends one. `before_wal`
    /// gets the transaction so it can fill in the command it is about to log.
    pub async fn commit_at_deferred_with<F>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
    ) -> Result<TxnTimeStamp>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
    {
        let (ts, sync_err) = self
            .commit_at_deferred_or_rollback(txn, commit_ts, before_wal, || {})
            .await?;
        if let Some(err) = sync_err {
            self.finish_bottom(ts);
            return Err(err);
        }
        Ok(ts)
    }

    /// Commits a deferred transaction without awaiting WAL fsync, invoking
    /// `on_rollback` synchronously under `commit_lock` if `before_wal` or
    /// `wal.append_sync` fails (or if cancelled before `append_sync`).
    ///
    /// Returns `Ok(ts)` with zero `.await` points after `append_sync` succeeds
    /// so the caller can arm its `BottomGuard`, mark staging/claims committed,
    /// run its in-memory bottom half, and then await [`Self::flush_after_commit`]
    /// while still holding `BottomGuard`.
    pub async fn commit_at_deferred_no_sync_or_rollback<F, R>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rollback: R,
    ) -> Result<TxnTimeStamp>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: FnOnce(),
    {
        self.commit_deferred_locked(txn, commit_ts, before_wal, on_rollback, || {})
            .await
    }

    /// [`Self::commit_at_deferred_no_sync_or_rollback`] with an `on_applied`
    /// hook that runs synchronously **under `commit_lock` and the commit turn**,
    /// immediately after `apply_split` succeeds and before any later writer can
    /// enter `commit_deferred_locked` (e.g. to move in-memory table registries
    /// atomically with a catalog rename before `INSERT INTO new_name` can
    /// reserve row IDs).
    pub async fn commit_at_deferred_no_sync_with_applied<F, R, A>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rollback: R,
        on_applied: A,
    ) -> Result<TxnTimeStamp>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: FnOnce(),
        A: FnOnce(),
    {
        self.commit_deferred_locked(txn, commit_ts, before_wal, on_rollback, on_applied)
            .await
    }

    /// Commits a deferred transaction, invoking `on_rollback` synchronously
    /// under `commit_lock` if `before_wal` or `wal.append` fails.
    ///
    /// Returns `Ok((ts, sync_err))` once the WAL entry is appended: `finish_bottom(ts)`
    /// stays owned by the caller even when `sync_err` is `Some`, so the caller
    /// can finish its bottom half before publishing `ts` and propagating the error.
    pub async fn commit_at_deferred_or_rollback<F, R>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rollback: R,
    ) -> Result<(TxnTimeStamp, Option<Error>)>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: FnOnce(),
    {
        let ts = self
            .commit_deferred_locked(txn, commit_ts, before_wal, on_rollback, || {})
            .await?;
        // Ownership of the bottom passes to the caller when this returns: every
        // caller arms its own guard before its next await.
        let mut pending = PendingBottom {
            manager: self,
            ts,
            armed: true,
        };
        let sync_err = self.flush_after_commit(ts).await.err();
        pending.armed = false;
        Ok((ts, sync_err))
    }

    /// The commit proper: ordered by commit ts, holding `commit_lock` and the
    /// turn until the entry is written and the catalog batch applied.
    async fn commit_deferred_locked<F, R, A>(
        &self,
        mut txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rollback: R,
        on_applied: A,
    ) -> Result<TxnTimeStamp>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: FnOnce(),
        A: FnOnce(),
    {
        // `GetWriteCommitTS` -> `wait_conflict_ck_`: only the smallest commit ts
        // may write its entry, so the log (and everything the entry decides:
        // row ids, block slots) follows commit order.
        self.turn_wait(commit_ts).await;
        // The checkpoint reads `last_appended` to decide whether it has to
        // rotate, so appending the entry and publishing the new high-water mark
        // must be one step with respect to it (`WalManager::Flush` does both in
        // its own loop, `wal_manager_impl.cpp:288-294`). Taken **after** the
        // turn: a checkpoint never waits for a commit's turn.
        let _commit = self.commit_lock.lock().await;
        // Every exit path below (conflict, allocation failure, WAL error) hands
        // the place back **and** lets the clock move past it, so one failed
        // statement cannot stall the commits after it - the reference's
        // `RemoveMapElementForRollbackNoLock` (`new_txn_manager_impl.cpp:888`).
        let committed = std::sync::atomic::AtomicBool::new(false);
        let _release = CommitRelease {
            manager: self,
            ts: commit_ts,
            committed: &committed,
        };
        self.register_bottom(commit_ts);
        self.note_candidate(&txn, commit_ts);
        {
            let seen = self.write_ts.lock().unwrap();
            if let Some((kind, reason)) = self.conflict(&txn, commit_ts, &seen) {
                // The timestamp is spent; `CommitBottom` advances `current_ts_`
                // past it in commit-ts order even when the transaction rolled
                // back, so the clock keeps the same hole.
                drop(seen);
                self.finish_candidate(commit_ts, false);
                self.finish_bottom(commit_ts);
                return Err(match kind {
                    Conflict::Retry => Error::TxnConflict(reason),
                    Conflict::NoRetry => Error::TxnConflictNoRetry(reason),
                });
            }
        }
        // Acquire the WAL guard *before* `before_wal` mutates any state so
        // there is no suspension point between `before_wal` and `append_sync`.
        // Canonical lock order: `commit_lock -> wal.wal` (neither `before_wal`
        // nor any holder of `wal.wal` acquires the other).
        let mut wal = self.wal.wal.lock().await;
        // Declared after `_release` and `wal`, so a cancelled or failed prepare
        // undoes its work while it still holds `commit_lock`, before the turn
        // is handed on.
        let mut undo = PrepareUndo {
            undo: Some(on_rollback),
        };
        if let Err(err) = before_wal(&mut txn).await {
            undo.run();
            return Err(err);
        }
        let entry = WalEntry::new(
            txn.id as i64,
            commit_ts,
            build_commands(
                &txn.writes,
                &txn.deletes,
                &self.table_ids.lock().unwrap(),
                &txn.typed_commands,
            ),
        );
        // `WalManager::NewFlush` appends a batch of transactions and then fsyncs
        // once (`wal_handle_->Sync()`, #3534). The append happens here, under
        // the commit-ts turn, synchronously (page-cache write only, no fsync)
        // so async cancellation cannot tear the WAL file or skip rollback; the
        // fsync runs in the caller after the turn is released so concurrent
        // commits share one `Sync()`.
        let append_res = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| wal.append_sync(&entry))
            }
            _ => wal.append_sync(&entry),
        };
        if let Err(err) = append_res {
            undo.run();
            return Err(err);
        }
        undo.disarm();
        drop(wal);
        self.last_appended.fetch_max(commit_ts, Ordering::SeqCst);
        let mut writes: Vec<(Vec<u8>, Option<Vec<u8>>)> = txn
            .writes
            .iter()
            .cloned()
            .map(|(k, v)| (k, Some(v)))
            .collect();
        // A tombstone is applied by the caller's bottom half (`DeleteInBlock`),
        // not by this batch: the row must stay visible until the commit
        // publishes. It still rides in `deletes` so the entry lists the
        // `DeleteV2` command the reference writes.
        //
        // The deferred set is looked up through a hash, and the common case
        // (every delete deferred, as a row `DELETE` is) skips the loop: a
        // linear `contains` per key made a 5k-row delete quadratic.
        if txn.deferred_deletes.len() != txn.deletes.len() {
            let deferred: std::collections::HashSet<&[u8]> = txn
                .deferred_deletes
                .iter()
                .map(|key| key.as_slice())
                .collect();
            for key in &txn.deletes {
                if deferred.contains(key.as_slice()) {
                    continue;
                }
                writes.push((key.clone(), None));
            }
        }
        // No applied marker: the replay floor comes from the WAL's checkpoint
        // frame (`TxnManager::last_checkpoint_ts`), exactly as the reference
        // derives it, so the KV holds nothing but the keys themselves.
        apply_split(self.store.as_ref(), self.catalog_store.as_ref(), writes)?;
        // Only now is the batch in the store. The marker is what a flush reports
        // as durable (`synced`), so it may not run ahead of the write: a
        // checkpoint frame built from a marker set before the batch landed
        // would claim a commit the SST does not hold.
        self.max_applied.fetch_max(commit_ts, Ordering::SeqCst);
        {
            let mut seen = self.write_ts.lock().unwrap();
            for (key, _) in &txn.writes {
                seen.insert(key.clone(), commit_ts);
            }
            for key in &txn.deletes {
                seen.insert(key.clone(), commit_ts);
            }
        }
        // `CommitBottom` / `FinalizeTxn`: the clock moves only once the batch is
        // in the store, so a reader's `begin_ts` is `current_ts + 1` and never
        // sees a commit that is still being applied.
        self.total_committed.fetch_add(1, Ordering::Relaxed);
        self.finish_candidate(commit_ts, true);
        on_applied();
        committed.store(true, Ordering::SeqCst);
        Ok(commit_ts)
    }

    /// C++: `NewTxnManager::RollBackTxn`. Drops the transaction's writes and
    /// releases its registry slot and conflict bookkeeping, so a later
    /// transaction neither sees it as active nor conflicts with it.
    pub fn rollback(&self, txn: Txn) -> Result<()> {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&txn.id);
        }
        self.total_rolled_back.fetch_add(1, Ordering::Relaxed);
        // `txn` is dropped here; its `Drop` removes the slot a second time,
        // which is a no-op.
        drop(txn);
        Ok(())
    }

    /// C++: `NewTxnManager::ActiveTxnCount`.
    pub fn active_txn_count(&self) -> usize {
        self.active.lock().unwrap().len()
    }

    /// C++: `NewTxnManager::GetTxnInfoArray` (`SHOW TRANSACTIONS`).
    pub fn get_txn_info_array(&self) -> Vec<TxnInfo> {
        let mut out: Vec<TxnInfo> = self.active.lock().unwrap().values().cloned().collect();
        out.sort_by_key(|info| info.txn_id);
        out
    }

    /// C++: `NewTxnManager::GetTxnInfoByID`.
    pub fn get_txn_info_by_id(&self, txn_id: u64) -> Option<TxnInfo> {
        self.active.lock().unwrap().get(&txn_id).cloned()
    }

    /// C++: `NewTxnManager::GetOldestAliveTS` — the oldest begin timestamp
    /// among live transactions (0 when idle).
    pub fn oldest_alive_ts(&self) -> TxnTimeStamp {
        self.active
            .lock()
            .unwrap()
            .values()
            .map(|info| info.begin_ts)
            .min()
            .unwrap_or(0)
    }

    /// Pins the published snapshot without allocating another statement ID.
    pub fn pin_read(&self) -> ReadSnapshot<'_> {
        let mut readers = self.readers.lock().unwrap();
        let ts = self.current_ts() + 1;
        *readers.entry(ts).or_default() += 1;
        ReadSnapshot { manager: self, ts }
    }

    /// Last retirement whose files can be removed. Sampling the visible clock
    /// under the registration lock also protects readers that start during the sweep.
    pub fn reclaim_through(&self, checkpoint: TxnTimeStamp) -> TxnTimeStamp {
        let readers = self.readers.lock().unwrap();
        let mut through = self.current_ts();
        if let Some((&first, _)) = readers.first_key_value() {
            through = through.min(first);
        }
        drop(readers);
        let oldest = self.oldest_alive_ts();
        if oldest != 0 {
            through = through.min(oldest);
        }
        if checkpoint != 0 {
            through = through.min(checkpoint);
        }
        through
    }

    /// C++: `NewTxnManager::total_committed_txn_count`.
    pub fn total_committed_txn_count(&self) -> u64 {
        self.total_committed.load(Ordering::Relaxed)
    }

    /// C++: `NewTxnManager::total_rollbacked_txn_count`.
    pub fn total_rollbacked_txn_count(&self) -> u64 {
        self.total_rolled_back.load(Ordering::Relaxed)
    }

    /// C++: `NewTxnManager::current_transaction_id` — the id the next `begin`
    /// hands out.
    pub fn current_transaction_id(&self) -> u64 {
        self.next_txn_id.load(Ordering::Relaxed)
    }

    /// C++: `NewTxnManager::CurrentTS` — the timestamp of the last commit.
    pub fn current_ts(&self) -> TxnTimeStamp {
        self.current_ts.load(Ordering::Relaxed)
    }

    /// A one-line summary of what a retry loop gave up against: the newest
    /// commit it could see, and the commit ts whose bottom half is still
    /// pending (the one the visibility clock waits for).
    pub fn conflict_give_up_context(&self) -> String {
        let pending = self
            .bottom_txns
            .lock()
            .unwrap()
            .iter()
            .find(|(_, done)| !**done)
            .map(|(ts, _)| *ts);
        match pending {
            Some(ts) => format!(
                "current_ts={}, still publishing commit ts {ts}",
                self.current_ts()
            ),
            None => format!("current_ts={}", self.current_ts()),
        }
    }

    /// Waits until the visibility clock moves past `seen`, i.e. until some
    /// transaction that had already taken a commit ts finishes its bottom half.
    ///
    /// A statement that lost a conflict retries against a **newer** snapshot,
    /// which only becomes available once the transaction it conflicts with has
    /// committed *and* published. Spinning on the CPU for that (the previous
    /// `thread::yield_now`) blocks the very task that has to make progress when
    /// the two share a runtime worker - on a current-thread runtime it cannot
    /// ever finish, so the retry budget was burned through in a livelock and
    /// the statement failed with "kept conflicting" instead of retrying.
    pub async fn wait_bottom_progress(&self, seen: TxnTimeStamp) {
        loop {
            let notified = self.bottom_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.current_ts.load(Ordering::SeqCst) > seen {
                return;
            }
            if self.bottom_txns.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
                return;
            }
            notified.await;
        }
    }

    /// C++: `NewTxnManager::PrepareCommitTS` — the high-water mark committers
    /// take from. It sits one above `CurrentTS` while a write transaction is
    /// between `GetWriteCommitTS` and `CommitBottom`, and equal to it otherwise.
    pub fn prepare_commit_ts(&self) -> TxnTimeStamp {
        self.prepare_commit_ts.load(Ordering::Relaxed)
    }

    /// Hands every command above `checkpoint_ts` to `f`, in commit order.
    ///
    /// The engine's WAL carries catalog DDL and the segment/chunk metadata of
    /// `IMPORT`/`COMPACT`/`DUMP` as the reference's typed commands; the catalog
    /// store keeps RocksDB's log off, so replaying them is what makes a committed
    /// statement survive a crash before the next checkpoint. Row commands reach
    /// the blocks through [`Self::recover_into`] instead.
    ///
    /// **Async only.** A replayed command is not always synchronous: a restore
    /// recreates a table from a snapshot and awaits the DDL turn, and an index
    /// publish waits for its chunk write. Those used to be bridged back into a
    /// synchronous loop with `block_on`, which only worked because replay runs
    /// before the engine serves anything - a fragile invariant to leave spelled
    /// in a caller. Here the loop itself is a future, so a handler simply awaits.
    ///
    /// The handler takes `&WalCmd`, so it cannot return an `impl Future` tied to
    /// that borrow through a generic `FnMut` (the returned type would have to
    /// name a lifetime the compiler cannot infer). [`AsyncFnMut`] states the
    /// borrow and the future together, which is exactly this shape.
    pub async fn replay_commands<F>(&self, checkpoint_ts: TxnTimeStamp, mut f: F) -> Result<usize>
    where
        F: AsyncFnMut(&WalCmd, TxnTimeStamp) -> Result<()>,
    {
        let mut n = 0;
        for path in segment_paths(&self.wal_path)? {
            let mut iter = WalEntryIterator::make(&path, false).await?;
            while iter.has_next() {
                let Some(entry) = iter.next() else {
                    break;
                };
                if entry.commit_ts <= checkpoint_ts {
                    continue;
                }
                for cmd in &entry.cmds {
                    f(cmd, entry.commit_ts).await?;
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// Replays the WAL into the KV store for all records after `checkpoint_ts`.
    /// Each record is decoded through [`WalEntryIterator::make`] and its typed
    /// commands are applied. Idempotent: re-applying is safe.
    pub async fn recover(&self, checkpoint_ts: TxnTimeStamp) -> Result<usize> {
        let mut appends = Vec::new();
        let mut deletes = Vec::new();
        self.recover_into(checkpoint_ts, checkpoint_ts, &mut appends, &mut deletes)
            .await
    }

    /// [`Self::recover`], with the two row commands handed back instead of being
    /// written to the KV store.
    ///
    /// The engine keeps its rows in the blocks, not in `row:` keys: an append
    /// that never reached a block is applied by the caller (`AppendInBlock`),
    /// and a delete marks the block's `version`. `block_floor` is how far the
    /// block files already go (the newest ts they carry), which is a *different*
    /// boundary from `checkpoint_ts` - the store's applied mark is written
    /// before the bottom half runs, so a crash in between leaves a commit the
    /// KV has and the block has not.
    pub async fn recover_into(
        &self,
        checkpoint_ts: TxnTimeStamp,
        block_floor: TxnTimeStamp,
        appends: &mut Vec<ReplayedAppend>,
        deletes: &mut Vec<ReplayedDelete>,
    ) -> Result<usize> {
        // One floor for every table: the shape a caller with no per-table
        // information has (a test). An engine reopen uses
        // [`Self::recover_into_floors`], which knows each table's own floor.
        self.recover_into_floors(
            checkpoint_ts,
            &[(String::new(), block_floor)].into_iter().collect(),
            appends,
            deletes,
        )
        .await
    }

    /// [`Self::recover_into`] with a floor **per table**.
    ///
    /// A block's `create` timestamp says what that table's files already hold;
    /// it says nothing about any other table. Folding them into one number
    /// takes the maximum, i.e. the fastest table's progress, and every slower
    /// table's tail above it was silently skipped on the next open.
    ///
    /// A table missing from `block_floors` replays from zero: nothing proved its
    /// rows are in a block, and re-adding a row that is already there is a
    /// duplicate the next checkpoint merges by slot, while skipping one is a
    /// lost row.
    pub async fn recover_into_floors(
        &self,
        checkpoint_ts: TxnTimeStamp,
        block_floors: &std::collections::HashMap<String, TxnTimeStamp>,
        appends: &mut Vec<ReplayedAppend>,
        deletes: &mut Vec<ReplayedDelete>,
    ) -> Result<usize> {
        let segment_floors: std::collections::HashMap<String, TableBlockFloor> = block_floors
            .iter()
            .map(|(table, floor)| (table.clone(), TableBlockFloor::scalar(*floor)))
            .collect();
        self.recover_into_segment_floors(checkpoint_ts, &segment_floors, appends, deletes)
            .await
    }

    /// [`Self::recover_into`] with a per-segment floor for every table.
    ///
    /// A compaction writes its merged segment directly at `compact_ts` while a
    /// concurrent `INSERT` into a higher segment may have committed earlier
    /// (`insert_ts < compact_ts`) and only reached the WAL before a crash.
    /// Checking each command against its own segment's on-disk floor replays
    /// that `INSERT` instead of skipping it behind the merged segment's
    /// timestamp. A segment with no block on disk takes the table's default
    /// floor - its rows may live only in the WAL - unless the catalog has
    /// evidence that a compaction retired it ([`TableBlockFloor::dropped_segments`],
    /// which includes the retirement records `Cleanup` leaves behind).
    pub async fn recover_into_segment_floors(
        &self,
        checkpoint_ts: TxnTimeStamp,
        block_floors: &std::collections::HashMap<String, TableBlockFloor>,
        appends: &mut Vec<ReplayedAppend>,
        deletes: &mut Vec<ReplayedDelete>,
    ) -> Result<usize> {
        let fallback = block_floors.get("").cloned().unwrap_or_default();
        let table_floor =
            |table: &str| -> &TableBlockFloor { block_floors.get(table).unwrap_or(&fallback) };
        let all_scalar = block_floors
            .values()
            .all(|f| f.segments.is_empty() && f.blocks.is_empty() && f.dropped_segments.is_empty());
        let mut applied = 0;
        let appends_start = appends.len();
        let deletes_start = deletes.len();
        let mut append_keys: Vec<(String, String)> = Vec::new();
        let mut delete_keys: Vec<(String, String)> = Vec::new();
        // Upgrade compatibility: older engines removed `drop|seg|` on `CLEANUP`
        // without persisting `retired|seg|`. Recover retirement evidence from
        // retained, checkpoint-covered `Compact` WAL commands keyed by
        // `(db_id, table_id)` and cap suppression at the compaction's commit ts
        // so rows from retired segments are never replayed on top of the merged
        // segment while unrelated or newer tables sharing the name are untouched.
        let mut compact_retired: std::collections::HashMap<
            (String, String),
            std::collections::HashMap<u32, TxnTimeStamp>,
        > = std::collections::HashMap::new();
        // Fallback keyed by qualified table name, used only when a legacy
        // `Append`/`Delete` WAL record lacks `table_id`.
        let mut compact_retired_by_name: std::collections::HashMap<
            String,
            std::collections::HashMap<u32, TxnTimeStamp>,
        > = std::collections::HashMap::new();
        // A sealed segment's name carries the timestamp it was sealed at, and
        // every record inside it is at or below that, so a segment both floors
        // already cover can be skipped **without being read**: the loop below
        // floors each record out anyway, but only after the whole file - and
        // `WalEntryIterator::make` reads a segment whole - so a directory with a
        // long history paid for it on every open (measured: 227 MB of segments,
        // 33 s to open 4.6 k rows).
        //
        // **Both floors, not just the store's.** An entry carries two roles -
        // the KV batch (covered by `checkpoint_ts`) and the rows that reach a
        // block in the commit's bottom half (covered by `block_floor`) - and the
        // two advance independently: the checkpoint's frame is written after its
        // blocks were read at `bound_ts`, so a commit that landed while the
        // mirror ran is above the blocks and at or below the frame. Skipping a
        // segment by `checkpoint_ts` alone dropped exactly those rows: the log
        // that held them was sealed with a ts the frame covers, and their blocks
        // were never written (`test_insert_checkpoint`: one 8192-row batch lost
        // on the restart after each checkpoint).
        // The *lowest* conservative table floor, so a segment is only skipped
        // when every table's files really do cover its records.
        let floor = checkpoint_ts.min(
            block_floors
                .values()
                .map(TableBlockFloor::sealed_segment_floor)
                .min()
                .unwrap_or(0),
        );
        let covered: std::collections::HashSet<std::path::PathBuf> =
            sealed_segments(&self.wal_path)?
                .into_iter()
                .filter(|(_, seal_ts)| *seal_ts <= floor)
                .map(|(path, _)| path)
                .collect();
        for path in segment_paths(&self.wal_path)? {
            if covered.contains(&path) {
                continue;
            }
            let mut iter = WalEntryIterator::make(&path, false).await?;
            while iter.has_next() {
                let Some(entry) = iter.next() else {
                    break; // torn / corrupt tail
                };
                // Per record: the row commands name their table and segments,
                // so per-segment floors are checked inside the loop below. The
                // entry-level skip only runs when every table uses a scalar
                // floor (or no segment can still need this commit).
                let for_kv = entry.commit_ts > checkpoint_ts;
                let for_any_blocks = !all_scalar || entry.commit_ts > floor;
                if !for_kv && !for_any_blocks {
                    continue;
                }
                let mut writes = Vec::new();
                for cmd in &entry.cmds {
                    match cmd {
                        WalCmd::Append {
                            db_id,
                            db_name,
                            table_name,
                            table_id,
                            row_ranges,
                            block,
                            ..
                        } => {
                            // Rows live in the block, never in a `row:` key.
                            let table = join_table(db_name, table_name);
                            let tf = table_floor(&table);
                            let needs = if row_ranges.is_empty() {
                                entry.commit_ts > tf.default_floor
                            } else {
                                row_ranges.iter().any(|(start, count)| {
                                    tf.needs_append_range(
                                        start.segment_id,
                                        start.segment_offset,
                                        *count,
                                        entry.commit_ts,
                                    )
                                })
                            };
                            if needs {
                                let mut absent_cache: std::collections::HashMap<u32, TxnTimeStamp> =
                                    std::collections::HashMap::new();
                                let rows: Vec<(u64, String)> =
                                    append_rows(db_name, table_name, row_ranges, block)?
                                        .into_iter()
                                        .filter(|(seq, _)| {
                                            let seg = (*seq >> 32) as u32;
                                            let offset = *seq as u32;
                                            tf.needs_append_row_cached(
                                                seg,
                                                offset,
                                                entry.commit_ts,
                                                &mut absent_cache,
                                            )
                                        })
                                        .collect();
                                if !rows.is_empty() {
                                    append_keys.push((db_id.clone(), table_id.clone()));
                                    appends.push(ReplayedAppend {
                                        table,
                                        table_id: table_id.parse().unwrap_or(u64::MAX),
                                        commit_ts: entry.commit_ts,
                                        rows,
                                    });
                                }
                            }
                        }
                        WalCmd::Delete {
                            db_id,
                            db_name,
                            table_name,
                            table_id,
                            row_ids,
                            ..
                        } => {
                            // The tombstone is the block's `version`; the KV
                            // keeps no `del:` key.
                            let table = join_table(db_name, table_name);
                            let tf = table_floor(&table);
                            let mut absent_cache: std::collections::HashMap<u32, TxnTimeStamp> =
                                std::collections::HashMap::new();
                            let filtered: Vec<u64> = row_ids
                                .iter()
                                .filter(|id| {
                                    tf.needs_delete_row_cached(
                                        id.segment_id,
                                        id.segment_offset,
                                        entry.commit_ts,
                                        &mut absent_cache,
                                    )
                                })
                                .map(|id| id.to_u64())
                                .collect();
                            if !filtered.is_empty() {
                                delete_keys.push((db_id.clone(), table_id.clone()));
                                deletes.push(ReplayedDelete {
                                    table,
                                    table_id: table_id.parse().unwrap_or(u64::MAX),
                                    commit_ts: entry.commit_ts,
                                    row_ids: filtered,
                                });
                            }
                        }
                        WalCmd::Compact {
                            db_id,
                            db_name,
                            table_name,
                            table_id,
                            deprecated_segment_ids,
                            ..
                        } => {
                            if entry.commit_ts <= checkpoint_ts {
                                if !table_id.is_empty() {
                                    let segs = compact_retired
                                        .entry((db_id.clone(), table_id.clone()))
                                        .or_default();
                                    for &seg_id in deprecated_segment_ids {
                                        segs.entry(seg_id)
                                            .and_modify(|ts| *ts = (*ts).max(entry.commit_ts))
                                            .or_insert(entry.commit_ts);
                                    }
                                }
                                let table = join_table(db_name, table_name);
                                let by_name = compact_retired_by_name.entry(table).or_default();
                                for &seg_id in deprecated_segment_ids {
                                    by_name
                                        .entry(seg_id)
                                        .and_modify(|ts| *ts = (*ts).max(entry.commit_ts))
                                        .or_insert(entry.commit_ts);
                                }
                            }
                        }
                        WalCmd::KvBatch {
                            kind: KvBatchKind::Delete,
                            writes: batch,
                        } => {
                            if for_kv {
                                writes.extend(batch.iter().map(|(k, _)| (k.clone(), None)));
                            }
                        }
                        WalCmd::KvBatch { writes: batch, .. } => {
                            if for_kv {
                                writes.extend(batch.iter().cloned().map(|(k, v)| (k, Some(v))))
                            }
                        }
                        WalCmd::Checkpoint { .. } => {}
                        other => {
                            // The reference's log carries its catalog DDL
                            // (`WalCmdCreateDatabaseV2`, `CreateTableV2`,
                            // `CreateIndexV2`, …). Their effect is already in
                            // the C++ key space this engine opens the catalog
                            // from (`Engine::open` -> the C++ layout reader),
                            // and replaying them needs catalog operations the
                            // executor owns, so skip them: aborting here made a
                            // directory the reference had just written
                            // unopenable ("cannot replay typed command
                            // CreateDatabaseV2 without the executor"). Only the
                            // row commands above have to reach the storage.
                            let _ = other.command_type();
                        }
                    }
                }
                apply_split(self.store.as_ref(), self.catalog_store.as_ref(), writes)?;
                self.max_applied
                    .fetch_max(entry.commit_ts, Ordering::SeqCst);
                // `CommitReplayTxn`: a replayed entry moves both pointers to its
                // own commit ts, so the live clock resumes above it.
                self.current_ts.fetch_max(entry.commit_ts, Ordering::SeqCst);
                self.prepare_commit_ts
                    .fetch_max(entry.commit_ts, Ordering::SeqCst);
                applied += 1;
            }
        }
        if !compact_retired.is_empty() || !compact_retired_by_name.is_empty() {
            let mut key_iter = append_keys.into_iter();
            let mut idx = 0usize;
            appends.retain_mut(|append| {
                let keep = if idx < appends_start {
                    true
                } else {
                    let key = key_iter.next().unwrap_or_default();
                    let segs = if !key.1.is_empty() {
                        compact_retired.get(&key)
                    } else {
                        compact_retired_by_name.get(&append.table)
                    };
                    if let Some(segs) = segs {
                        append.rows.retain(|(seq, _)| {
                            let seg = (*seq >> 32) as u32;
                            !segs
                                .get(&seg)
                                .is_some_and(|&compact_ts| append.commit_ts <= compact_ts)
                        });
                    }
                    !append.rows.is_empty()
                };
                idx += 1;
                keep
            });
            let mut key_iter = delete_keys.into_iter();
            let mut idx = 0usize;
            deletes.retain_mut(|delete| {
                let keep = if idx < deletes_start {
                    true
                } else {
                    let key = key_iter.next().unwrap_or_default();
                    let segs = if !key.1.is_empty() {
                        compact_retired.get(&key)
                    } else {
                        compact_retired_by_name.get(&delete.table)
                    };
                    if let Some(segs) = segs {
                        delete.row_ids.retain(|seq| {
                            let seg = (*seq >> 32) as u32;
                            !segs
                                .get(&seg)
                                .is_some_and(|&compact_ts| delete.commit_ts <= compact_ts)
                        });
                    }
                    !delete.row_ids.is_empty()
                };
                idx += 1;
                keep
            });
        }
        Ok(applied)
    }

    /// The replay floor: the timestamp the newest checkpoint frame covers.
    ///
    /// The reference derives `max_checkpoint_ts` from the newest
    /// `kNewCheckpoint` entry and keeps no marker in the KV store
    /// (`wal_manager_impl.cpp:598-670`); doing the same here is what keeps the
    /// KV free of bookkeeping keys, so the row store can go away entirely.
    ///
    /// A missing frame means "nothing was ever checkpointed", i.e. floor 0: the
    /// whole log replays (the block half is still gated by the blocks' own
    /// timestamps, so nothing is applied twice).
    pub async fn applied_ts(&self) -> Result<TxnTimeStamp> {
        for path in segment_paths(&self.wal_path)?.into_iter().rev() {
            let mut newest = 0;
            for entry in WalManager::read_all(&path).await? {
                for cmd in &entry.cmds {
                    if let WalCmd::Checkpoint { max_commit_ts } = cmd {
                        newest = newest.max(*max_commit_ts);
                    }
                }
            }
            if newest > 0 {
                return Ok(newest);
            }
        }
        Ok(0)
    }

    /// C++ `NewCheckpoint`: append the checkpoint entry the reference keeps.
    ///
    /// `GetReplayEntries` derives `last_commit_ts`/`max_checkpoint_ts` from the
    /// newest `kNewCheckpoint` command and refuses to open a writable directory
    /// that has data but no checkpoint ("WAL replay: No checkpoint found in
    /// wal", `wal_manager_impl.cpp:670`). The entry therefore has to survive the
    /// truncation that follows it, and the log must never be left empty.
    ///
    /// The frame is the replay floor: every record at or below it is skipped
    /// because the checkpoint's files hold it. So the payload is exactly what
    /// the last store flush covered ([`Self::synced_ts`]) - not the clock,
    /// which also names commits that are still only in the memtable, and not a
    /// ts frozen when the checkpoint started, which under-claims whatever
    /// committed while the mirror ran (the SST is written at the *end*, so it
    /// holds those too and the replay then redoes them).
    ///
    /// The payload stays odd, as the reference requires (it aborts on an even
    /// `last_ckp_ts`, `new_txn_impl.cpp:1759`). `synced` is a commit ts
    /// (even) after a flush and a frame payload (odd) straight after a replay,
    /// so it is rounded **up** to the next odd value; the frame then covers
    /// every commit the SST holds.
    ///
    /// The caller must have written the block mirror for the same range; a
    /// caller that only rotates the WAL needs no mirror because it writes no
    /// store either - the frame then simply repeats the last flush's floor.
    pub async fn append_checkpoint_flushed(&self) -> Result<()> {
        let frame_ts = self.synced_ts() | 1;
        // The skip is decided on the **clock**, not on the payload: the
        // reference compares against `BeginTxnShared`'s begin ts
        // (`current_ts_ + 1`). Comparing payloads made every WAL-only
        // checkpoint after the first a no-op - the payload only moves when the
        // store is flushed - so the log never rotated.
        let begin_ts = self.current_ts.load(Ordering::SeqCst) + 1;
        let last = self.last_frame.load(Ordering::SeqCst);
        // `NewTxn::Checkpoint`: "last checkpoint ts: last checkpoint txn begin
        // ts" - a checkpoint whose begin ts is within 2 of the previous frame's
        // becomes `kSkippedCheckpoint`, which commits read-only, writes no entry
        // and spends no write timestamp (`new_txn_impl.cpp:1769`). Writing it
        // anyway made a restart spend 2 extra ts, so every record after it was
        // stamped 2 higher than the reference's.
        if last > 0 && last + 2 >= begin_ts {
            return Ok(());
        }
        self.write_checkpoint(frame_ts).await
    }

    async fn write_checkpoint(&self, frame_ts: TxnTimeStamp) -> Result<()> {
        let _commit = self.commit_lock.lock().await;
        // The manager's high-water marks are always current; a directory that
        // holds nothing yet has none of them set.
        let floor = frame_ts
            .max(self.max_applied.load(Ordering::SeqCst))
            .max(self.last_appended.load(Ordering::SeqCst))
            .max(self.current_ts.load(Ordering::SeqCst))
            // The startup reservation already puts the clock at `current + 2`,
            // and the reference's startup checkpoint is written at `current +
            // 4` even when the directory holds nothing yet.
            .max(self.prepare_commit_ts.load(Ordering::SeqCst));
        if floor == 0 {
            return Ok(());
        }
        // A checkpoint is a write transaction in the reference
        // (`NewTxn::Checkpoint`, `TransactionType::kNewCheckpoint`), so it
        // spends a timestamp like any other: `BeginTxnShared` sets the begin ts
        // to `current_ts_ + 1` and the commit takes `prepare_commit_ts_ += 2`.
        // The command carries an odd ts (`checkpoint_ts =
        // txn_context_ptr_->begin_ts_`, which is `current_ts_ + 1` in the
        // reference because every write's bottom half is done by then), and
        // `NewTxn::Checkpoint` rejects an even one outright ("last checkpoint
        // ts isn't correct", `new_txn_impl.cpp:1754`); a directory whose
        // checkpoint frame names an even ts makes the reference abort on
        // startup. The frame's own commit ts is the even value one above it.
        let commit_ts = self.prepare_commit_ts.fetch_add(2, Ordering::SeqCst) + 2;
        // The reference swaps the file first (`kNewCheckpoint` commit path,
        // `wal_manager_impl.cpp:288`), then writes the frame into the new
        // `wal.log`; the records it covers stay in `wal.log.<seal_ts>`.
        let seal = self.last_appended.load(Ordering::SeqCst);
        let rotate = seal > self.last_swap.load(Ordering::SeqCst);
        let entry = WalEntry::new(
            // A checkpoint is an ordinary transaction in the reference
            // (`BeginTxnShared` with `kNewCheckpoint`), so its frame carries a
            // real id.
            self.next_txn_id.fetch_add(1, Ordering::SeqCst) as i64,
            commit_ts,
            vec![WalCmd::Checkpoint {
                max_commit_ts: frame_ts,
            }],
        );
        // One job for the whole step, the way `WalManager::Flush` swaps inside
        // its loop when it reaches the checkpoint entry
        // (`wal_manager_impl.cpp:288-294`): swapping and appending as two jobs
        // let a commit land in the fresh log before the frame, which put a row
        // frame ahead of the checkpoint. The caller syncs the frame once the
        // data it claims is on disk (`TxnManager::sync_wal`).
        self.wal
            .run(async move |wal| {
                if rotate && wal.file_size().await? > 0 {
                    wal.rotate(seal).await?;
                }
                wal.append(&entry).await.map(|_| ())
            })
            .await?;
        if rotate {
            self.last_swap.store(seal, Ordering::SeqCst);
        }
        self.last_frame.store(frame_ts, Ordering::SeqCst);
        self.note_standalone(TxnOp::Checkpoint, commit_ts);
        // The checkpoint transaction is committed, so its commit ts becomes the
        // clock's new position - through `CommitBottom`'s ordered publication,
        // not a store: a commit that reserved a smaller ts may still be in
        // flight (it is on its way to `commit_lock`, which this checkpoint
        // holds), and moving `current_ts` past it would make the *next*
        // checkpoint's frame claim a commit whose records are not in the SST.
        self.register_bottom(commit_ts);
        self.finish_bottom(commit_ts);
        Ok(())
    }

    /// C++ `NewTxn::Cleanup`: the cleanup is a transaction of its own
    /// (`TransactionType::kCleanup`), so it spends a timestamp like any other
    /// and leaves one `CLEANUP` command carrying its **begin** ts
    /// (`CleanupTxnStore::ToWalEntry`). Replay ignores it; the frame exists so
    /// a cleanup is visible in the log exactly as it is in the reference's.
    pub async fn append_cleanup(&self) -> Result<()> {
        let _commit = self.commit_lock.lock().await;
        if self.current_ts.load(Ordering::SeqCst) == 0
            && self.prepare_commit_ts.load(Ordering::SeqCst) == 0
        {
            return Ok(());
        }
        let begin_ts = self.current_ts.load(Ordering::SeqCst) + 1;
        let commit_ts = self.prepare_commit_ts.fetch_add(2, Ordering::SeqCst) + 2;
        let entry = WalEntry::new(
            self.next_txn_id.fetch_add(1, Ordering::SeqCst) as i64,
            commit_ts,
            vec![WalCmd::Cleanup {
                timestamp: begin_ts,
            }],
        );
        self.wal
            .run(async move |wal| wal.append(&entry).await.map(|_| ()))
            .await?;
        self.last_appended.fetch_max(commit_ts, Ordering::SeqCst);
        self.note_standalone(TxnOp::Cleanup, commit_ts);
        // Published in commit-ts order, like any other commit: see
        // [`Self::write_checkpoint`]. Complete the timestamp even if the fsync
        // fails so waiters in `begin_after_history` never stall indefinitely.
        self.register_bottom(commit_ts);
        let _pending = PendingBottom {
            manager: self,
            ts: commit_ts,
            armed: true,
        };
        let sync = self.sync_wal_grouped(commit_ts).await;
        drop(_pending);
        sync?;
        Ok(())
    }

    /// Rotates a full active log so a single file cannot grow without bound.
    ///
    /// The reference rotates when the WAL passes its size threshold and keeps
    /// every sealed segment until `Cleanup`; so does this engine (see
    /// [`Self::drop_sealed_wal_up_to`]).
    pub async fn rotate_wal_if_large(&self) -> Result<()> {
        const SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
        let seal = self.last_appended.load(Ordering::SeqCst);
        let rotated = self
            .wal
            .run(async move |wal| {
                if wal.file_size().await? >= SEGMENT_BYTES {
                    wal.rotate(seal).await?;
                    return Ok(true);
                }
                Ok(false)
            })
            .await?;
        if rotated {
            self.last_swap.store(seal, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Every segment that holds a `Checkpoint` frame at or above `applied`.
    ///
    /// The frame *is* the replay floor: every record at or below it is skipped
    /// on the next open because the checkpoint's files hold it. It therefore has
    /// to survive the truncation that follows it
    /// ([`Self::append_checkpoint_flushed`]) — with the frame gone
    /// [`Self::applied_ts`] answers 0, and an open whose log has since been
    /// emptied replays from the beginning and loses the state the checkpoint
    /// already covered.
    ///
    /// A frame can be in more than one segment: `rotate_wal_if_large` runs after
    /// the frame is appended, so the active log is sealed *with* the frame in it
    /// and a copy can also sit in the log that follows. Every such segment is
    /// kept, not just the first found — dropping the sealed copy is what left a
    /// restart with a single 41-byte log as its only floor.
    async fn checkpoint_frame_segments(
        &self,
        applied: TxnTimeStamp,
    ) -> Result<Vec<std::path::PathBuf>> {
        let mut out = Vec::new();
        for path in segment_paths(&self.wal_path)? {
            for entry in WalManager::read_all(&path).await? {
                for cmd in &entry.cmds {
                    if let WalCmd::Checkpoint { max_commit_ts } = cmd {
                        if *max_commit_ts >= applied {
                            out.push(path.clone());
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Drops the sealed segments whose records the KV store already holds.
    ///
    /// C++ `WalManager::Cleanup` (`wal_manager_impl.cpp`): a checkpoint keeps
    /// its sealed file — the reference deletes `wal.log.<ts>` only at a
    /// cleanup — so the deletion lives here rather than in the checkpoint path.
    /// The caller must pass a timestamp whose records have been fsynced.
    ///
    /// That timestamp is the **lower** of the two floors, not the checkpoint
    /// frame: the frame covers what the KV store holds, while rows live in the
    /// block mirror, which is written for a bounded range. A segment can hold an
    /// `INSERT` whose rows are in no block - committed while the mirror ran, or
    /// replayed into the buffer at open - and dropping it loses them on the next
    /// crash. `Engine::cleanup` passes `min(applied_ts, mirrored_ts)` for that
    /// reason.
    ///
    /// The segment that holds the newest checkpoint frame is never dropped, even
    /// when its records are covered: see [`Self::checkpoint_frame_segments`].
    pub async fn drop_sealed_wal_up_to(&self, applied: TxnTimeStamp) -> Result<bool> {
        let applied = applied.min(self.synced.load(Ordering::SeqCst));
        if applied == 0 {
            return Ok(false);
        }
        let floors = self.checkpoint_frame_segments(applied).await?;
        let mut dropped = false;
        for (path, seal_ts) in sealed_segments(&self.wal_path)? {
            if seal_ts > applied || floors.contains(&path) {
                continue;
            }
            std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
            dropped = true;
        }
        Ok(dropped)
    }

    /// The checkpoint's store step: everything applied so far becomes an SST.
    ///
    /// This does not sync the log (only the checkpoint frame in
    /// [`Self::append_checkpoint_flushed`] is synced) — the SST is what carries the
    /// checkpoint. The checkpoint entry itself is appended by the caller that
    /// owns the checkpoint (`flush_storage`, `checkpoint_wal`): a checkpoint is
    /// a write transaction in the reference and therefore spends a timestamp, so
    /// it must not be appended twice for one flush.
    ///
    /// [`Self::synced_ts`] moves to the **completed-commit** clock, not to
    /// `max_applied`: the clock only passes a commit once its bottom half (the
    /// block mirror, the index entries) is in place, so `synced` names a ts
    /// whose writes of every kind the flush covered.
    pub fn flush(&self) -> Result<()> {
        // Read the clock *before* the flush: a commit that lands while RocksDB
        // writes the SST is in the next one, so `synced` never names a batch
        // this flush did not cover.
        let covered = self.current_ts.load(Ordering::SeqCst);
        self.store.flush()?;
        self.synced.fetch_max(covered, Ordering::SeqCst);
        Ok(())
    }

    /// Makes the checkpoint frame durable.
    ///
    /// The fsync the checkpoint owns: the frame is the marker every later open
    /// (this engine's and the reference's) needs, and a checkpoint that lost it
    /// would reopen at an older position — or, once the older sealed segment
    /// has been pruned, not open at all. Commit entries are synced in batches
    /// by [`Self::sync_wal_grouped`], as `WalManager::NewFlush` does.
    pub async fn sync_wal(&self) -> Result<()> {
        // The ts is read under the same guard the fsync was taken from, so it
        // names exactly the entries that fsync covers.
        let covered = self
            .wal
            .sync(self.wal_synced.load(Ordering::SeqCst))
            .await?;
        self.wal_synced.fetch_max(covered, Ordering::SeqCst);
        Ok(())
    }

    /// `[wal] wal_flush`: how a commit's entry is made durable.
    pub fn set_wal_flush(&self, mode: WalFlush) {
        self.wal_flush
            .store(mode as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// The commit path's durability step, per `[wal] wal_flush`.
    pub async fn flush_after_commit(&self, target_ts: TxnTimeStamp) -> Result<()> {
        match self.wal_flush() {
            // `flush_at_once`: the entry is on disk when the commit returns.
            WalFlush::FlushAtOnce => self.sync_wal_grouped(target_ts).await,
            // `only_write`: the append reaches the kernel and the OS flushes
            // when it wants. A crash of this process does not lose it; the
            // checkpoint is the durability boundary.
            WalFlush::OnlyWrite => Ok(()),
            // `flush_per_second`: at most one sync a second, shared by every
            // commit in that window. The commit that finds the window still
            // open returns immediately, so the *last* commit before a quiet
            // period would otherwise never be synced - `flush_wal_if_due`, on
            // the engine's one-second tick, is what closes that gap.
            WalFlush::FlushPerSecond => {
                if !self.sync_window_is_open() {
                    return Ok(());
                }
                self.sync_wal_grouped(target_ts).await
            }
        }
    }

    /// Whether this commit is the one that opens a new `flush_per_second`
    /// window; a caller that gets `true` owes the fsync.
    fn sync_window_is_open(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut last = self
            .last_wal_sync_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        loop {
            if now.saturating_sub(last) < 1000 {
                return false;
            }
            match self.last_wal_sync_ms.compare_exchange_weak(
                last,
                now,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => last = actual,
            }
        }
    }

    /// `flush_per_second`'s timer half: syncs whatever the commit path left
    /// un-synced, so a quiet engine still reaches its one-second bound.
    ///
    /// Only the last append's timestamp matters: `sync_wal_grouped` fsyncs the
    /// whole file, so one call covers every entry behind it. It is a no-op in
    /// the other two modes, and when an earlier sync already covered the tail.
    pub async fn flush_wal_if_due(&self) -> Result<()> {
        if self.wal_flush() != WalFlush::FlushPerSecond {
            return Ok(());
        }
        if !self.sync_window_is_open() {
            return Ok(());
        }
        let target = self.last_appended.load(Ordering::SeqCst);
        if target == 0 || self.wal_synced.load(Ordering::SeqCst) >= target {
            return Ok(());
        }
        self.sync_wal_grouped(target).await
    }

    /// The mode in effect, for `SHOW CONFIGS` (`wal_flush`).
    pub fn wal_flush(&self) -> WalFlush {
        match self.wal_flush.load(std::sync::atomic::Ordering::Relaxed) {
            1 => WalFlush::FlushAtOnce,
            2 => WalFlush::FlushPerSecond,
            _ => WalFlush::OnlyWrite,
        }
    }

    /// The batch sync of the commit path: one fsync covers every entry
    /// appended up to `target_ts` (`WalManager::NewFlush`,
    /// `wal_manager_impl.cpp:350`).
    ///
    /// A committer checks whether its own `target_ts` is already durable in
    /// `wal_synced`. If not, it takes `sync_lock` and re-checks `wal_synced >=
    /// target_ts` so waiters woken after an earlier leader's `Sync()` return
    /// immediately without issuing redundant fsyncs for newer concurrent appends.
    async fn sync_wal_grouped(&self, target_ts: TxnTimeStamp) -> Result<()> {
        loop {
            if self.wal_synced.load(Ordering::SeqCst) >= target_ts {
                return Ok(());
            }
            let notified = self.sync_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.wal_synced.load(Ordering::SeqCst) >= target_ts {
                return Ok(());
            }
            if self
                .sync_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                struct LeaderGuard<'a>(&'a TxnManager);
                impl Drop for LeaderGuard<'_> {
                    fn drop(&mut self) {
                        self.0.sync_in_flight.store(false, Ordering::Release);
                        self.0.sync_notify.notify_waiters();
                    }
                }
                let _guard = LeaderGuard(self);
                if self.wal_synced.load(Ordering::SeqCst) >= target_ts {
                    return Ok(());
                }
                return self.sync_wal().await;
            }
            notified.await;
            if self.wal_synced.load(Ordering::SeqCst) >= target_ts {
                return Ok(());
            }
        }
    }

    /// Holds the WAL group-commit sync leader slot so a test can observe or
    /// cancel a statement suspended inside [`Self::flush_after_commit`].
    #[cfg(debug_assertions)]
    pub fn pause_wal_sync_for_test(&self) -> WalSyncPauseGuard<'_> {
        while self
            .sync_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            std::thread::yield_now();
        }
        WalSyncPauseGuard(self)
    }

    /// Highest commit timestamp the checkpoint has put into an SST.
    pub fn synced_ts(&self) -> TxnTimeStamp {
        self.synced.load(Ordering::SeqCst)
    }

    /// Highest commit timestamp whose WAL entry is on the disk.
    ///
    /// Distinct from [`Self::synced_ts`], which tracks the checkpoint's SSTs: a
    /// `flush_per_second` engine advances this one on commit (the window's first
    /// commit) and on the timer, and the gap between the two is the durability
    /// bound a crash exposes.
    pub fn wal_synced_ts(&self) -> TxnTimeStamp {
        self.wal_synced.load(Ordering::SeqCst)
    }

    /// Highest commit timestamp written into the WAL.
    ///
    /// `wal_synced_ts` behind this is the window `flush_per_second` leaves to
    /// its timer: the entries are appended but not yet `fsync`ed.
    pub fn wal_appended_ts(&self) -> TxnTimeStamp {
        self.last_appended.load(Ordering::SeqCst)
    }

    /// Moves the `flush_per_second` window into the past, so the next commit
    /// opens a fresh one.
    ///
    /// A test cannot sleep a second to get the same state, and the window's
    /// whole point is that only its **first** commit syncs: every later commit
    /// stays appended-only until `flush_wal_if_due` closes the gap. `cfg(test)`
    /// is not enough - the engine's tests live in another crate - so this is
    /// hidden from the docs rather than compiled out.
    #[doc(hidden)]
    pub fn reset_sync_window(&self) {
        self.last_wal_sync_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn wal_path(&self) -> &PathBuf {
        &self.wal_path
    }
}

// ---------------------------------------------------------------------------
// Commit -> typed commands
// ---------------------------------------------------------------------------

/// Splits `row:{table}:{seq}` / `del:{table}:{seq}` into `(table, seq)`.
/// Applies a transaction's writes to the two stores it can span.
///
/// A row command (`row:`/`del:`, the keys [`build_commands`] turns into
/// `Append`/`Delete`) belongs to the row store; everything else is a catalog
/// record and belongs to the catalog store - the same split the reference makes
/// between its block files and `kv_instance_`. Both halves are written as one
/// atomic batch each, rows first: a crash between them replays the catalog
/// records from the WAL into the catalog store, which is idempotent.
fn apply_split(
    store: &dyn MetaStore,
    catalog_store: &dyn MetaStore,
    writes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
) -> Result<()> {
    let mut rows: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    let mut catalog: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    for (key, value) in writes {
        let is_row =
            parse_row_key(&key, ROW_PREFIX).is_some() || parse_row_key(&key, DEL_PREFIX).is_some();
        if is_row {
            // A row tombstone is a **record** in the row store
            // (`del:<table>:<seq>` => "1"), so a delete keeps its marker. A
            // catalog delete is the absence of the key: the reference's
            // `KVInstance::Delete` removes the record, and leaving a "1" behind
            // would resurrect it as a record with that value.
            rows.push((key, Some(value.unwrap_or_else(|| b"1".to_vec()))));
        } else {
            catalog.push((key, value));
        }
    }
    if !rows.is_empty() {
        store.atomic_batch(&rows)?;
    }
    if !catalog.is_empty() {
        // No flush: the store keeps RocksDB's log off, as the reference's
        // `KVStore` does, and durability comes from the WAL - the commit is
        // fsynced by `commit_at`, and `Engine::open` replays the typed command
        // into the catalog. The next checkpoint flushes the store.
        catalog_store.atomic_batch(&catalog)?;
    }
    Ok(())
}

fn parse_row_key<'a>(key: &'a [u8], prefix: &str) -> Option<(&'a str, u64)> {
    let s = std::str::from_utf8(key).ok()?;
    let rest = s.strip_prefix(prefix)?;
    let (table, seq) = rest.rsplit_once(':')?;
    if table.is_empty() {
        return None;
    }
    Some((table, seq.parse().ok()?))
}

/// The engine's row key for `table`/`seq` (`row:{table}:{seq:016}`).
fn row_key(table: &str, seq: u64) -> Vec<u8> {
    format!("row:{table}:{seq:016}").into_bytes()
}

/// The engine's tombstone key for `table`/`seq` (`del:{table}:{seq:016}`).
fn del_key(table: &str, seq: u64) -> Vec<u8> {
    format!("del:{table}:{seq:016}").into_bytes()
}

/// `(db_name, table_name)` out of the encoded `db.table` key part.
fn split_table(table: &str) -> (String, String) {
    match table.split_once('.') {
        Some((db, name)) => (db.to_string(), name.to_string()),
        None => (String::new(), table.to_string()),
    }
}

/// Inverse of [`split_table`]: the engine's `db.table` key part.
fn join_table(db_name: &str, table_name: &str) -> String {
    if db_name.is_empty() {
        table_name.to_string()
    } else {
        format!("{db_name}.{table_name}")
    }
}

/// Classifies a txn's KV writes + tombstones into typed WAL commands.
///
/// Row records become one [`WalCmd::Append`] per contiguous table run (the
/// stored row text occupies a single varchar column of the block, because the
/// engine persists rows as encoded text, not columnar vectors) and
/// [`WalCmd::Delete`] carries the row ids. Everything else keeps its exact
/// records in a [`WalCmd::KvBatch`].
fn build_commands(
    writes: &[(Vec<u8>, Vec<u8>)],
    deletes: &[Vec<u8>],
    table_ids: &HashMap<String, (String, String)>,
    typed: &[WalCmd],
) -> Vec<WalCmd> {
    struct AppendGroup {
        table: String,
        rows: Vec<(u64, String)>,
    }

    let mut groups: Vec<AppendGroup> = Vec::new();
    let mut kv: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut kv_kind = KvBatchKind::Other;
    let mut del_groups: Vec<(String, Vec<u64>)> = Vec::new();

    for (key, value) in writes {
        // A tombstone **written** as `del:{table}:{seq} = "1"` (compaction
        // renumbers rows and leaves one per moved row) says the same thing a
        // `DeleteV2` does; the KV still receives the write, the WAL carries the
        // reference command instead of a `KvBatch` the reference cannot read.
        if value == b"1" {
            if let Some((table, seq)) = parse_row_key(key, DEL_PREFIX) {
                match del_groups.last_mut() {
                    Some((name, ids)) if name == table => ids.push(seq),
                    _ => del_groups.push((table.to_string(), vec![seq])),
                }
                continue;
            }
        }
        match (parse_row_key(key, ROW_PREFIX), std::str::from_utf8(value)) {
            (Some((table, seq)), Ok(text)) => match groups.last_mut() {
                Some(group) if group.table == table => group.rows.push((seq, text.to_string())),
                _ => groups.push(AppendGroup {
                    table: table.to_string(),
                    rows: vec![(seq, text.to_string())],
                }),
            },
            _ => {
                kv_kind = batch_kind(key);
                kv.push((key.clone(), value.clone()));
            }
        }
    }

    let mut cmds: Vec<WalCmd> = groups
        .into_iter()
        .map(|group| build_append(&group.table, &group.rows, table_ids))
        .collect();

    // Non-row deletes are catalog records that must disappear from the KV (the
    // layout sweep drops a dropped table's keys, the counters and
    // `meta|version`). They travel as their own `KvBatch` so replay removes the
    // keys instead of writing the placeholder value.
    let mut kv_deletes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for key in deletes {
        match parse_row_key(key, DEL_PREFIX) {
            Some((table, seq)) => match del_groups.last_mut() {
                Some((name, ids)) if name == table => ids.push(seq),
                _ => del_groups.push((table.to_string(), vec![seq])),
            },
            None => kv_deletes.push((key.clone(), b"1".to_vec())),
        }
    }
    for (table, seqs) in del_groups {
        let (db_name, table_name) = split_table(&table);
        let (db_id, table_id) = table_ids
            .get(&table)
            .cloned()
            .unwrap_or_else(|| (String::new(), String::new()));
        cmds.push(WalCmd::Delete {
            db_name,
            db_id,
            table_name,
            table_id,
            row_ids: seqs.into_iter().map(WalRowId::from_u64).collect(),
        });
    }

    // A DDL that prepared typed commands emits them instead of the catalog
    // `KvBatch`, matching the reference's `WalCmdCreateTableV2`/… .
    if !typed.is_empty() {
        // The caller supplied the typed commands for this transaction (a DDL's
        // `WalCmdCreateTableV2`, an INSERT's reference `WalCmdAppendV2`); they
        // replace the auto-derived ones rather than joining them.
        return typed.to_vec();
    }
    if !kv.is_empty() {
        cmds.push(WalCmd::KvBatch {
            kind: kv_kind,
            writes: kv,
        });
    }
    if !kv_deletes.is_empty() {
        cmds.push(WalCmd::KvBatch {
            kind: KvBatchKind::Delete,
            writes: kv_deletes,
        });
    }
    cmds
}

/// Catalog / DDL keys of the engine's KV (`infinity-catalog`).
fn batch_kind(key: &[u8]) -> KvBatchKind {
    const CATALOG: [&[u8]; 5] = [b"db:", b"tbl:", b"tblname:", b"idx:", b"catalog|"];
    if CATALOG.iter().any(|p| key.starts_with(p)) {
        KvBatchKind::Catalog
    } else {
        KvBatchKind::Other
    }
}

/// C++: `WalCmdAppendV2` — `row_ranges_` plus the `DataBlock`. The block holds
/// one varchar column with the engine's encoded row text.
fn build_append(
    table: &str,
    rows: &[(u64, String)],
    table_ids: &HashMap<String, (String, String)>,
) -> WalCmd {
    let texts: Vec<&str> = rows.iter().map(|(_, text)| text.as_str()).collect();
    let values = storage::wal::block::ColumnValues::varchars(
        &texts.iter().map(|t| Some(*t)).collect::<Vec<_>>(),
    );
    let mut column = storage::wal::block::BlockColumn::new(
        storage::wal::ddl_def::DataType {
            logical_type: storage::wal::ddl_def::LogicalType::Varchar,
            type_info: storage::wal::ddl_def::TypeInfo::None,
        },
        values,
    );
    // The column carries the row's stored text, not a typed value: mark it, or
    // the replay cannot tell this frame from a one-column table the reference
    // wrote (`row_text`).
    column.vector_type = storage::wal::block::VECTOR_ROW_TEXT;
    let block = vec![column];
    // Contiguous row ids are one range, as the reference writes them.
    let mut row_ranges: Vec<(WalRowId, u64)> = Vec::new();
    for (seq, _) in rows {
        match row_ranges.last_mut() {
            Some((base, count)) if base.to_u64() + *count == *seq => *count += 1,
            _ => row_ranges.push((WalRowId::from_u64(*seq), 1)),
        }
    }
    let (db_name, table_name) = split_table(table);
    let (db_id, table_id) = table_ids
        .get(table)
        .cloned()
        .unwrap_or_else(|| (String::new(), String::new()));
    WalCmd::Append {
        db_name,
        db_id,
        table_name,
        table_id,
        row_ranges,
        block,
    }
}

/// On-disk coverage of a single block `(segment_id, block_id)` read from its
/// `version` file during recovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockFloor {
    /// Persisted rows in this block (`created.last().cumulative_row_count`).
    pub row_count: u32,
    /// Newest create timestamp persisted in this block.
    pub create_ts: TxnTimeStamp,
    /// Newest delete timestamp persisted in this block (`0` if none).
    pub delete_ts: TxnTimeStamp,
}

/// Per-segment and per-block WAL replay floors for one table.
#[derive(Debug, Clone, Default)]
pub struct TableBlockFloor {
    /// Newest create/delete timestamp on disk for each live segment id.
    pub segments: std::collections::HashMap<u32, TxnTimeStamp>,
    /// Per-block `(segment_id, block_id)` coverage read from on-disk `version` files.
    pub blocks: std::collections::HashMap<(u32, u16), BlockFloor>,
    /// Segment ids a compaction retired: the catalog's `drop|seg|` markers and
    /// the retirement records `Cleanup` keeps once it has removed a marker.
    /// A command for one of them is never replayed.
    pub dropped_segments: std::collections::HashSet<u32>,
    /// Fallback scalar floor used when a caller has no per-segment breakdown
    /// (e.g. [`TxnManager::recover_into`] tests) or for empty-segment commands.
    pub default_floor: TxnTimeStamp,
}

impl TableBlockFloor {
    const BLOCK_CAPACITY: u32 = storage::DEFAULT_BLOCK_CAPACITY as u32;

    pub fn scalar(floor: TxnTimeStamp) -> Self {
        Self {
            segments: Default::default(),
            blocks: Default::default(),
            dropped_segments: Default::default(),
            default_floor: floor,
        }
    }

    /// The floor of a segment that has no block on disk and no retirement
    /// record.
    ///
    /// Nothing on disk covers its rows, so every committed command above the
    /// default floor is replayed: a WAL-only `INSERT` into a lower segment is
    /// not covered by a higher (merged) segment's newer floor. A segment a
    /// compaction retired never gets here - its retirement record survives
    /// `Cleanup` and lands in `dropped_segments`.
    fn absent_segment_floor(&self, _segment: u32) -> TxnTimeStamp {
        self.default_floor
    }

    /// Whether a WAL row command at `commit_ts` touching `segment` still needs
    /// to be replayed at the segment level (used when per-block coverage is absent).
    pub fn needs_segment(&self, segment: u32, commit_ts: TxnTimeStamp) -> bool {
        if self.dropped_segments.contains(&segment) {
            return false;
        }
        let seg_floor = self
            .segments
            .get(&segment)
            .copied()
            .unwrap_or_else(|| self.absent_segment_floor(segment));
        commit_ts > seg_floor
    }

    /// Whether any row in `(segment, start_offset..start_offset + row_count)`
    /// at `commit_ts` is missing from the on-disk blocks.
    pub fn needs_append_range(
        &self,
        segment: u32,
        start_offset: u32,
        row_count: u64,
        commit_ts: TxnTimeStamp,
    ) -> bool {
        if self.dropped_segments.contains(&segment) || row_count == 0 {
            return false;
        }
        let Some(&seg_floor) = self.segments.get(&segment) else {
            return commit_ts > self.absent_segment_floor(segment);
        };
        if self.blocks.is_empty() {
            return commit_ts > seg_floor;
        }
        let end_offset = start_offset.saturating_add((row_count - 1).min(u32::MAX as u64) as u32);
        let first_block = (start_offset / Self::BLOCK_CAPACITY) as u16;
        let last_block = (end_offset / Self::BLOCK_CAPACITY) as u16;
        for blk in first_block..=last_block {
            let max_slot = if blk == last_block {
                end_offset % Self::BLOCK_CAPACITY
            } else {
                Self::BLOCK_CAPACITY - 1
            };
            match self.blocks.get(&(segment, blk)) {
                None => return true,
                Some(bf) if max_slot >= bf.row_count || commit_ts > bf.create_ts => return true,
                Some(_) => {}
            }
        }
        false
    }

    /// Whether a single appended row `(segment, offset)` at `commit_ts` is
    /// missing from the on-disk blocks.
    pub fn needs_append_row(&self, segment: u32, offset: u32, commit_ts: TxnTimeStamp) -> bool {
        let mut cache = std::collections::HashMap::new();
        self.needs_row_cached(segment, offset, commit_ts, false, &mut cache)
    }

    /// Whether a delete of `(segment, offset)` at `commit_ts` is missing from
    /// the on-disk blocks.
    pub fn needs_delete_row(&self, segment: u32, offset: u32, commit_ts: TxnTimeStamp) -> bool {
        let mut cache = std::collections::HashMap::new();
        self.needs_row_cached(segment, offset, commit_ts, true, &mut cache)
    }

    fn needs_append_row_cached(
        &self,
        segment: u32,
        offset: u32,
        commit_ts: TxnTimeStamp,
        absent_cache: &mut std::collections::HashMap<u32, TxnTimeStamp>,
    ) -> bool {
        self.needs_row_cached(segment, offset, commit_ts, false, absent_cache)
    }

    fn needs_delete_row_cached(
        &self,
        segment: u32,
        offset: u32,
        commit_ts: TxnTimeStamp,
        absent_cache: &mut std::collections::HashMap<u32, TxnTimeStamp>,
    ) -> bool {
        self.needs_row_cached(segment, offset, commit_ts, true, absent_cache)
    }

    fn needs_row_cached(
        &self,
        segment: u32,
        offset: u32,
        commit_ts: TxnTimeStamp,
        is_delete: bool,
        absent_cache: &mut std::collections::HashMap<u32, TxnTimeStamp>,
    ) -> bool {
        if self.dropped_segments.contains(&segment) {
            return false;
        }
        let Some(&seg_floor) = self.segments.get(&segment) else {
            let floor = *absent_cache
                .entry(segment)
                .or_insert_with(|| self.absent_segment_floor(segment));
            return commit_ts > floor;
        };
        if self.blocks.is_empty() {
            return commit_ts > seg_floor;
        }
        let blk = (offset / Self::BLOCK_CAPACITY) as u16;
        let slot = offset % Self::BLOCK_CAPACITY;
        match self.blocks.get(&(segment, blk)) {
            None => true,
            Some(bf) => {
                let ts = if is_delete {
                    bf.delete_ts
                } else {
                    bf.create_ts
                };
                slot >= bf.row_count || commit_ts > ts
            }
        }
    }

    /// Conservative lower bound below which no segment of this table can still
    /// need WAL replay (used for skipping whole sealed WAL segments).
    pub fn sealed_segment_floor(&self) -> TxnTimeStamp {
        if self.segments.is_empty() && self.blocks.is_empty() {
            self.default_floor
        } else {
            0
        }
    }
}

/// An append the WAL recorded but the block files do not have yet.
#[derive(Debug, Clone)]
pub struct ReplayedAppend {
    /// Qualified table name (`db.tbl`, or `tbl` when the log has no db part).
    pub table: String,
    /// The table **id** the frame was written for. A restore re-creates the
    /// table under a new id, and a dropped name can be created again: rows of
    /// a frame that names an older id belong to a table that no longer exists.
    pub table_id: u64,
    /// The transaction's commit ts, which is the `create` the block's
    /// `version` has to carry (`BlockVersion::Append`).
    pub commit_ts: TxnTimeStamp,
    /// `(row id, stored row text)` per row of the frame's block.
    pub rows: Vec<(u64, String)>,
}

/// A delete the WAL recorded that the block's `version` does not mark yet.
#[derive(Debug, Clone)]
pub struct ReplayedDelete {
    pub table: String,
    /// See [`ReplayedAppend::table_id`].
    pub table_id: u64,
    pub commit_ts: TxnTimeStamp,
    pub row_ids: Vec<u64>,
}

/// Replay of [`WalCmd::Append`]: `(row id, stored row text)` per row, which the
/// caller writes into the block (`AppendInBlock`).
fn append_rows(
    _db_name: &str,
    _table_name: &str,
    row_ranges: &[(WalRowId, u64)],
    block: &[storage::wal::block::BlockColumn],
) -> Result<Vec<(u64, String)>> {
    // A block holding a column this build's `DataBlock` cannot represent (a
    // multi-vector, a tensor) has no rows to hand back here: the rows live in
    // the segment's block files, which the checkpoint wrote, and refusing the
    // frame would make the directory unopenable.
    // Whether the frame's single column is the row's stored text (this engine,
    // `build_append`) or a typed column (the reference, and any one-column
    // table): the answer is a property of the frame, which the decoded block
    // does not keep, so it is read here.
    let row_text_frame = storage::wal::block::is_row_text_frame(block);
    let Some(block) = storage::wal::block::to_data_block(block) else {
        return Ok(Vec::new());
    };
    let block = &block;
    let mut out = Vec::new();
    let mut row = 0usize;
    for (base, count) in row_ranges {
        let base_seq = base.to_u64();
        for offset in 0..*count {
            // A column the encoder could not give a value for makes the row
            // unreadable here; the block the checkpoint wrote still holds it,
            // so the replay skips it rather than refusing to open the
            // directory.
            let Some(text) = row_text(block, row, row_text_frame) else {
                row += 1;
                continue;
            };
            out.push((base_seq + offset, text));
            row += 1;
        }
    }
    Ok(out)
}

/// The stored text of one block row: the columns' rendered values joined by
/// tabs, which is the form the engine keeps in the KV store
/// (`Engine::encode_row_stored`).
///
/// This engine's own append records carry that text in a single varchar column
/// (`build_append`, tagged so it can be recognised); the reference's
/// `WalCmdAppendV2` carries the table's real typed columns instead
/// (`DataBlock::WriteAdv`), so they have to be rendered back. A one-column
/// table is one column either way, which is what `row_text_frame` settles.
fn row_text(block: &DataBlock, row: usize, row_text_frame: bool) -> Option<String> {
    // A table whose columns carry no per-row scalar (a multi-vector) reports a
    // zero row count; the row still has to come back, so the bound only applies
    // when the block does count rows.
    if block.row_count() > 0 && row >= block.row_count() {
        return None;
    }
    let mut cells = Vec::with_capacity(block.column_count());
    if block.column_count() == 1 && block.row_count() > 0 {
        let value = match block.get_value(0, row) {
            Some(value) => cell_text(&value),
            None => "null".to_string(),
        };
        // One column is ambiguous: this engine's frames carry the whole row in
        // it (`build_append`, tagged `VECTOR_ROW_TEXT`), while the reference's
        // frames carry the table's typed columns, and a one-column table has
        // exactly one of those. Only the tag decides. A value already in the
        // marked form is this engine's either way - the reference writes
        // rendered cells, never escapes - so it is kept as it is.
        if row_text_frame || common::row_text::is_marked(&value) {
            return Some(value);
        }
        // A typed cell: a TAB inside it must stay inside it, or the reader sees
        // the rest of the value as other columns' cells.
        return Some(common::row_text::encode(&[value]));
    }
    for column in 0..block.column_count() {
        // Inside the block a missing value is a NULL slot (`BlockValue::Null`
        // is the encoder's own marker, the decoder reports the slot as absent),
        // and the stored text of a NULL row is the literal `null`.
        cells.push(match block.get_value(column, row) {
            Some(value) => cell_text(&value),
            None => "null".to_string(),
        });
    }
    // A cell may carry a TAB of its own (a VARCHAR holding source code), which
    // a plain join would turn into a column separator.
    Some(common::row_text::encode(&cells))
}

/// `.slt`/storage text of one typed value (`Literal::to_slt_string`).
fn cell_text(value: &BlockValue) -> String {
    match value {
        BlockValue::Null => "null".to_string(),
        BlockValue::Bool(v) => v.to_string(),
        BlockValue::TinyInt(v) => v.to_string(),
        BlockValue::SmallInt(v) => v.to_string(),
        BlockValue::Int32(v) => v.to_string(),
        BlockValue::Int(v) => v.to_string(),
        BlockValue::HugeInt(v) => v.to_string(),
        // Shortest round-trip form of the stored width: an `f32` column keeps
        // `0.1` as `0.1` instead of the widened `0.10000000149011612`.
        BlockValue::Float(v) => v.to_string(),
        BlockValue::Double(v) => v.to_string(),
        BlockValue::Decimal(v) => {
            if v.scale == 0 {
                v.value.to_string()
            } else {
                let divisor = 10u128.pow(v.scale);
                let magnitude = v.value.unsigned_abs();
                format!(
                    "{}{}.{:0width$}",
                    if v.value < 0 { "-" } else { "" },
                    magnitude / divisor,
                    magnitude % divisor,
                    width = v.scale as usize
                )
            }
        }
        BlockValue::Str(v) => v.clone(),
        BlockValue::Date(v) => storage::format::days_to_date(v.value),
        BlockValue::Time(v) => storage::format::secs_to_time(v.value),
        BlockValue::DateTime(v) => format!(
            "{} {}",
            storage::format::days_to_date(v.date),
            storage::format::secs_to_time(v.time)
        ),
        BlockValue::Timestamp(v) => format!(
            "{} {}",
            storage::format::days_to_date(v.date),
            storage::format::secs_to_time(v.time)
        ),
        BlockValue::Interval(v) => v.value.to_string(),
        BlockValue::Uuid(v) => v.iter().map(|b| format!("{b:02x}")).collect(),
        BlockValue::Embedding(v) => format!(
            "[{}]",
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
        BlockValue::Array(v) => format!(
            "[{}]",
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
        BlockValue::Mixed(v) => v.text(),
        BlockValue::Json(v) => v.compact(),
        BlockValue::RowId(v) => format!("{}:{}", v.segment_id, v.segment_offset),
    }
}

/// Keys a WAL entry wrote, used to rebuild the conflict state on open.
fn record_write_keys(entry: &WalEntry) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    for cmd in &entry.cmds {
        match cmd {
            WalCmd::Append {
                db_name,
                table_name,
                row_ranges,
                ..
            } => {
                let table = join_table(db_name, table_name);
                for (base, count) in row_ranges {
                    let base_seq = base.to_u64();
                    for offset in 0..*count {
                        keys.push(row_key(&table, base_seq + offset));
                    }
                }
            }
            WalCmd::Delete {
                db_name,
                table_name,
                row_ids,
                ..
            } => {
                let table = join_table(db_name, table_name);
                for row_id in row_ids {
                    keys.push(del_key(&table, row_id.to_u64()));
                }
            }
            WalCmd::KvBatch { writes, .. } => keys.extend(writes.iter().map(|(k, _)| k.clone())),
            _ => {}
        }
    }
    keys
}

fn key_text(key: &[u8]) -> String {
    String::from_utf8_lossy(key).into_owned()
}

/// Sealed WAL segments next to `wal_path`, as `(path, seal timestamp)`, oldest
/// first. `rotate()` names them `wal.log.{seal_ts}`.
fn sealed_segments(wal_path: &std::path::Path) -> Result<Vec<(PathBuf, TxnTimeStamp)>> {
    let dir = wal_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(ts) = name
                .strip_prefix("wal.rust.")
                .or_else(|| name.strip_prefix("wal.log."))
                .and_then(|t| t.parse::<TxnTimeStamp>().ok())
            {
                out.push((entry.path(), ts));
            }
        }
    }
    out.sort_by_key(|(_, ts)| *ts);
    Ok(out)
}

/// Every WAL file in replay order: the sealed segments (oldest first), then the
/// active log.
///
/// The reference names its files `wal.log` / `wal.log.{ts}`; this engine writes
/// the same names. A directory written by an older build of this engine keeps
/// its records in `wal.rust` (with a checkpoint-only `wal.log`), so both are
/// read — a crash on either side then replays what it did not flush.
fn segment_paths(wal_path: &std::path::Path) -> Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = sealed_segments(wal_path)?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    // `wal.rust` is the older layout's entry file; the active `wal.log` is
    // pushed below and must not be listed twice.
    let legacy = wal_path.with_file_name("wal.rust");
    if legacy != wal_path && legacy.exists() {
        out.push(legacy);
    }
    out.push(wal_path.to_path_buf());
    Ok(out)
}

/// Reads every sealed segment in timestamp order, then the active log.
async fn read_all_segments(wal_path: &std::path::Path) -> Result<Vec<WalEntry>> {
    let mut out = Vec::new();
    for path in segment_paths(wal_path)? {
        out.extend(WalManager::read_all(&path).await?);
    }
    Ok(out)
}

#[cfg(debug_assertions)]
pub struct WalSyncPauseGuard<'a>(&'a TxnManager);

#[cfg(debug_assertions)]
impl Drop for WalSyncPauseGuard<'_> {
    fn drop(&mut self) {
        self.0.sync_in_flight.store(false, Ordering::Release);
        self.0.sync_notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests;

/// Loom concurrency-model test (run with `RUSTFLAGS="--cfg loom"`):
///   RUSTFLAGS="--cfg loom" cargo test -p txn --lib loom
///
/// Models the **commit-ts allocation** this crate commits to, which is the
/// part `TxnManager` cannot be instantiated for under loom (it owns a
/// `MetaStore`, a WAL file and a tokio `Notify`). Two invariants are checked
/// over every interleaving loom can produce:
///
/// 1. `reserve_commit_ts` hands out a **unique** ts per reservation. The step
///    is 2 - even values are commits, odd ones their begin ts - so with N
///    reservations the set must be exactly `{2, 4, …, 2N}` with no repeat.
/// 2. At any point while reservations are outstanding, `min(turns)` is one of
///    them: a `turn_done` may only remove a ts that is still there, so the
///    smallest unfinished ts never runs ahead of the reservations that
///    preceded it. That is what makes a commit's place in the order stable
///    until it finishes.
#[cfg(loom)]
mod loom_model {
    use std::collections::BTreeSet;

    use loom::sync::atomic::{AtomicU64, Ordering};
    use loom::sync::{Arc, Mutex};

    /// The protocol [`TxnManager::reserve_commit_ts`] implements: take the next
    /// even ts, and join the set of unfinished turns.
    struct Turns {
        next: AtomicU64,
        live: Mutex<BTreeSet<u64>>,
    }

    impl Turns {
        fn reserve(&self) -> u64 {
            let ts = self.next.fetch_add(2, Ordering::SeqCst) + 2;
            self.live.lock().unwrap().insert(ts);
            ts
        }

        fn done(&self, ts: u64) {
            self.live.lock().unwrap().remove(&ts);
        }

        fn smallest(&self) -> Option<u64> {
            self.live.lock().unwrap().first().copied()
        }
    }

    #[test]
    fn commit_ts_allocation_is_unique_and_ordered() {
        loom::model(|| {
            let turns = Arc::new(Turns {
                next: AtomicU64::new(0),
                live: Mutex::new(BTreeSet::new()),
            });
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let turns = turns.clone();
                    loom::thread::spawn(move || {
                        let mut taken = Vec::new();
                        for _ in 0..2 {
                            let ts = turns.reserve();
                            // While this reservation is live it cannot be
                            // behind the smallest unfinished turn.
                            let smallest = turns.smallest().expect("this ts is live");
                            assert!(smallest <= ts, "the order ran ahead of a live turn");
                            taken.push(ts);
                            turns.done(ts);
                        }
                        taken
                    })
                })
                .collect();
            let mut all = Vec::new();
            for h in handles {
                all.extend(h.join().unwrap());
            }
            all.sort_unstable();
            // Evens only, no repeats, no holes: the reference's
            // `prepare_commit_ts_ += 2` contract.
            assert_eq!(
                all,
                vec![2, 4, 6, 8],
                "every reservation must get its own even commit ts"
            );
        });
    }
}

/// `[wal] wal_flush` (`wal_manager_impl.cpp`, `WalManager::NewFlush`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WalFlush {
    /// Append only; the OS decides when the page cache reaches the disk.
    OnlyWrite = 0,
    /// Write and fsync inside the commit.
    FlushAtOnce = 1,
    /// Write every commit, sync at most once a second.
    FlushPerSecond = 2,
}

/// The value `[wal] wal_flush` takes when the config does not name one.
///
/// One second is the widest window that still bounds a power-loss loss to
/// something an operator can reason about, while taking the per-commit fsync
/// off the commit path: on btrfs a single `fsync` costs tens of milliseconds
/// (`btrfs_sync_log` -> `write_all_supers`), which a bulk DDL run pays once per
/// statement under `flush_at_once`. A process crash still loses nothing - the
/// append reached the kernel, and only a power loss can drop the tail.
pub const DEFAULT_WAL_FLUSH: WalFlush = WalFlush::FlushPerSecond;

impl WalFlush {
    /// Parses `[wal] wal_flush`, rejecting anything it does not know.
    ///
    /// It used to fall back to `FlushAtOnce` on an unknown string, which turned
    /// a typo (`only-write`, an old `flush_method_at_commit = "flush"`) into the
    /// most expensive durability mode with no diagnostic. The reference rejects
    /// an unsupported option too (`config_impl.cpp:2440`).
    pub fn parse(mode: &str) -> std::result::Result<Self, String> {
        match mode.trim().to_ascii_lowercase().as_str() {
            "flush_at_once" => Ok(WalFlush::FlushAtOnce),
            "only_write" => Ok(WalFlush::OnlyWrite),
            "flush_per_second" => Ok(WalFlush::FlushPerSecond),
            other => Err(format!(
                "unsupported wal_flush '{other}': expected one of \
                 flush_at_once, only_write, flush_per_second"
            )),
        }
    }

    /// The config spelling, for a diagnostic that echoes the effective value.
    pub fn as_str(self) -> &'static str {
        match self {
            WalFlush::OnlyWrite => "only_write",
            WalFlush::FlushAtOnce => "flush_at_once",
            WalFlush::FlushPerSecond => "flush_per_second",
        }
    }
}
