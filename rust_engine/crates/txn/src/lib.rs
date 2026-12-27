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

type TableFloors = std::collections::HashMap<String, TxnTimeStamp>;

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

/// Takes the statement id bound to this task (or the unscoped fallback), so a
/// caller can move it into exactly one owned task.
pub fn take_current_pending_txn() -> Option<u64> {
    take_pending()
}

/// Runs `future` with the statement id `pending` bound to the task.
pub async fn with_pending_txn_value<F: std::future::Future>(
    pending: Option<u64>,
    future: F,
) -> F::Output {
    PENDING_TXN_ID
        .scope(std::cell::RefCell::new(pending), future)
        .await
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
    /// For `begin_visible_snapshot`, the published commit-ts limit; 0 for a
    /// normal begin (which uses [`Self::begin_append_seq`] instead).
    last_appended_commit_ts: TxnTimeStamp,
    /// Physical WAL append sequence observed when this transaction began.
    ///
    /// `current_ts` only moves when bottom halves finish, so a commit whose
    /// WAL record was already appended before this transaction began is
    /// committed history even if its `commit_ts` is above `begin_ts`.  The
    /// timestamp frontier cannot answer that when a standalone checkpoint /
    /// cleanup with a larger ts appends before a smaller reserved turn; the
    /// physical append sequence can: a candidate with `append_seq` in this
    /// snapshot was appended before this transaction began.
    begin_append_seq: u64,
    /// The manager's active-transaction registry (C++ `txn_map_`). Dropping a
    /// transaction that was neither committed nor rolled back releases its
    /// slot, as `~NewTxn` calls `RollBackTxn` in the reference.
    active: Arc<Mutex<HashMap<u64, TxnInfo>>>,
}

impl Txn {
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

    /// Adds typed WAL commands after the ones already set, in the order the
    /// reference appends them to one transaction (an import's `ImportV2`
    /// entries are followed by its `DumpIndexV2` entries in the same frame).
    pub fn append_typed_commands(&mut self, cmds: impl IntoIterator<Item = WalCmd>) {
        self.typed_commands.extend(cmds);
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
/// the same inode is cloned under the guard and `sync_data`-ed on the blocking
/// pool, so a slow disk never occupies a runtime worker.
struct WalLog {
    wal: Arc<tokio::sync::Mutex<WalManager>>,
}

impl WalLog {
    fn new(wal: WalManager) -> Self {
        Self {
            wal: Arc::new(tokio::sync::Mutex::new(wal)),
        }
    }

    /// Runs `f` as one owned WAL writer operation on the engine runtime.
    ///
    /// The guard is taken inside the spawned task and held until the file
    /// operation completes, so cancelling the caller future neither releases
    /// the writer during an in-flight write nor interrupts the operation.
    async fn run_owned<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a mut WalManager,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>,
            > + Send
            + 'static,
    {
        let wal = Arc::clone(&self.wal);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "owned serialized WAL operation must outlive a cancelled caller on the engine runtime"
        )]
        let handle = tokio::task::spawn(async move {
            let mut guard = wal.lock_owned().await;
            let result = f(&mut guard).await;
            let _ = sender.send(result);
        });
        // Detached on purpose: the WAL operation owns its serialization and
        // must finish even if this caller future is dropped.
        drop(handle);
        receiver
            .await
            .map_err(|_| Error::Wal("owned WAL operation dropped".into()))?
    }

    /// Syncs the current WAL inode through at least the captured commit ts.
    /// The write lock is released while the file sync runs on the blocking pool.
    async fn sync(&self) -> Result<(TxnTimeStamp, u64)> {
        let (handle, appended, seq) = {
            let wal = self.wal.lock().await;
            (wal.sync_handle()?, wal.appended_ts(), wal.appended_seq())
        };
        WalManager::sync_handle_to_disk(handle).await?;
        Ok((appended, seq))
    }
}

/// Owns the WAL + KV pair and hands out transactions.
pub struct TxnManager {
    inner: Arc<TxnManagerInner>,
}

impl std::ops::Deref for TxnManager {
    type Target = TxnManagerInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Clone for TxnManager {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// The shared state behind a [`TxnManager`] handle. A handle is cheap to
/// clone, so an owned task can keep the manager alive while it finishes a
/// commit or standalone WAL operation after the caller future is dropped.
#[doc(hidden)]
pub struct TxnManagerInner {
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
    /// Highest physical WAL append sequence handed out by the writer.
    last_appended_seq: AtomicU64,
    /// Physical append sequence captured by the newest successful fsync.
    wal_synced_seq: Arc<AtomicU64>,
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
    /// C++ `NewTxnManager::bottom_txns_`: transactions whose commit ts has
    /// been reserved, keyed by commit ts. The state starts as `Reserved`
    /// (`GetWriteCommitTS` registers the bottom before the txn can commit),
    /// moves to `Pending` when the commit takes the bottom, and to `Done` when
    /// it finishes. The clock can only advance past the **smallest** unfinished
    /// ts, so a higher standalone write cannot publish past a reserved turn.
    bottom_txns: Mutex<std::collections::BTreeMap<TxnTimeStamp, BottomState>>,
    bottom_notify: tokio::sync::Notify,
    /// Turns handed from a caller's [`WriteTurn`] to an owned commit task.
    /// While a ts is in this set, `WriteTurn::drop` must not release the turn
    /// or cancel its reserved bottom: the owned task will do both when the
    /// commit finishes, so dropping the caller future cannot split the commit.
    turn_handoff: Mutex<std::collections::HashSet<TxnTimeStamp>>,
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
    /// Physical WAL append sequence once the record was appended (0 while
    /// still in flight).  This is the candidate's history frontier; commit
    /// timestamps can arrive out of order with a standalone write.
    append_seq: u64,
}

/// C++ `UNCOMMIT_TS` (`default_values.cppm:83`): "not yet".
const UNCOMMIT_TS: TxnTimeStamp = TxnTimeStamp::MAX;

/// Entry state in [`TxnManager::bottom_txns`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BottomState {
    /// `reserve_commit_ts` handed the ts out; the transaction has not yet
    /// reached `commit_deferred_locked` (or was abandoned and its `WriteTurn`
    /// is about to remove this entry).
    Reserved,
    /// `register_bottom` took the bottom half; waiting for `finish_bottom`.
    Pending,
    /// `finish_bottom` finished it; removable once all smaller entries are gone.
    Done,
}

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
        // An owned commit task may have taken over this turn: it must release
        // the turn and its reserved bottom only after the commit finishes.
        if self.manager.turn_is_handed_off(self.ts) {
            return;
        }
        // Release the turn first (so a larger writer cannot race the bottom
        // removal), then cancel a bottom reservation that never reached commit.
        // A committed transaction's entry is `Pending`/`Done`, so this is a
        // no-op for it; `register_bottom`/`finish_bottom` stay the owner.
        self.manager.turn_done(self.ts);
        self.manager.cancel_reserved_bottom(self.ts);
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

/// Finishes a committed transaction's bottom entry if the committing future is
/// cancelled after `commit_deferred_locked` handed the commit off but before
/// the caller received the timestamp and could install its own bottom guard.
struct BottomFinishOnDrop<'a> {
    manager: &'a TxnManager,
    ts: TxnTimeStamp,
}

impl<'a> BottomFinishOnDrop<'a> {
    fn new(manager: &'a TxnManager, ts: TxnTimeStamp) -> Self {
        Self { manager, ts }
    }
}

impl Drop for BottomFinishOnDrop<'_> {
    fn drop(&mut self) {
        self.manager.finish_bottom(self.ts);
    }
}

/// Finalizes a standalone transaction after its WAL record was appended.
/// Installed immediately after the append result returns so cancellation
/// during the post-append sync still registers the conflict candidate and
/// publishes the bottom entry; also runs on a sync error.
struct StandaloneFinalize<'a> {
    manager: &'a TxnManager,
    op: TxnOp,
    commit_ts: TxnTimeStamp,
    append_seq: u64,
    begin_ts: TxnTimeStamp,
    done: bool,
}

impl<'a> StandaloneFinalize<'a> {
    fn new(
        manager: &'a TxnManager,
        op: TxnOp,
        commit_ts: TxnTimeStamp,
        append_seq: u64,
        begin_ts: TxnTimeStamp,
    ) -> Self {
        Self {
            manager,
            op,
            commit_ts,
            append_seq,
            begin_ts,
            done: false,
        }
    }

    fn finish(mut self) {
        self.run();
    }

    fn run(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.manager
            .finish_standalone(&self.op, self.commit_ts, self.append_seq, self.begin_ts);
    }
}

impl Drop for StandaloneFinalize<'_> {
    fn drop(&mut self) {
        self.run();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalProgress {
    BeforeAppend,
    Appending,
    Appended,
}

/// Shared progress/cancellation state for one observed statement request.
#[derive(Clone)]
pub struct WalObservationContext {
    progress: Arc<std::sync::atomic::AtomicU64>,
    cancellation: Option<CommitCancellation>,
}

fn progress_to_u64(stage: WalProgress) -> u64 {
    match stage {
        WalProgress::BeforeAppend => 0,
        WalProgress::Appending => 1,
        WalProgress::Appended => 2,
    }
}

fn progress_from_u64(value: u64) -> WalProgress {
    match value {
        1 => WalProgress::Appending,
        2 => WalProgress::Appended,
        _ => WalProgress::BeforeAppend,
    }
}

struct WalObservation {
    context: WalObservationContext,
}

/// A request may be cancelled until the commit takes its ordered WAL turn.
#[derive(Clone, Default)]
pub struct CommitCancellation(Arc<std::sync::atomic::AtomicU8>);

impl CommitCancellation {
    const ACTIVE: u8 = 0;
    const CANCELLED: u8 = 1;
    const ADMITTED: u8 = 2;

    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(
                Self::ACTIVE,
                Self::CANCELLED,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::CANCELLED
    }

    fn admit(&self) -> bool {
        self.0.compare_exchange(
            Self::ACTIVE,
            Self::ADMITTED,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) != Err(Self::CANCELLED)
    }
}

tokio::task_local! {
    static OBSERVED_WAL_PROGRESS: WalObservation;
}

#[cfg(test)]
tokio::task_local! {
    static FAIL_AFTER_WAL_SYNC: ();
    static BEFORE_BEGIN_SAMPLE: Box<dyn Fn()>;
    /// Test-only pause after a commit is applied and before its post-append
    /// sync; `(reached, release)` semaphores let a test drop the future in the
    /// exact cancellation window.
    static COMMIT_SYNC_PAUSE: (Arc<tokio::sync::Semaphore>, Arc<tokio::sync::Semaphore>);
}

#[cfg(test)]
async fn scope_commit_test_locals<F: std::future::Future>(
    pause: Option<(Arc<tokio::sync::Semaphore>, Arc<tokio::sync::Semaphore>)>,
    fail_after_sync: bool,
    future: F,
) -> F::Output {
    if let Some(pair) = pause {
        if fail_after_sync {
            COMMIT_SYNC_PAUSE
                .scope(pair, FAIL_AFTER_WAL_SYNC.scope((), future))
                .await
        } else {
            COMMIT_SYNC_PAUSE.scope(pair, future).await
        }
    } else if fail_after_sync {
        FAIL_AFTER_WAL_SYNC.scope((), future).await
    } else {
        future.await
    }
}

/// Observes WAL admission for one statement. Commit results can distinguish a
/// pre-WAL rejection from an error whose effect must be checked by the caller.
pub async fn observe_wal<F: std::future::Future>(statement: F) -> (F::Output, WalProgress) {
    observe_wal_with_cancellation(statement, None).await
}

pub async fn observe_wal_with_cancellation<F: std::future::Future>(
    statement: F,
    cancellation: Option<CommitCancellation>,
) -> (F::Output, WalProgress) {
    let context = WalObservationContext {
        progress: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        cancellation,
    };
    let observed = context.clone();
    let result = with_wal_observation(Some(context), statement).await;
    (
        result,
        progress_from_u64(observed.progress.load(Ordering::Relaxed)),
    )
}

/// Captures the current observed-WAL context (if any) so an owned child task
/// can share progress and cancellation with its caller.
pub fn capture_wal_observation() -> Option<WalObservationContext> {
    OBSERVED_WAL_PROGRESS
        .try_with(|observation| observation.context.clone())
        .ok()
}

/// Runs `future` under a captured observation context; a no-op when `None`.
pub async fn with_wal_observation<F: std::future::Future>(
    context: Option<WalObservationContext>,
    future: F,
) -> F::Output {
    match context {
        Some(context) => {
            OBSERVED_WAL_PROGRESS
                .scope(WalObservation { context }, future)
                .await
        }
        None => future.await,
    }
}

pub fn observed_wal_attempt() -> bool {
    OBSERVED_WAL_PROGRESS
        .try_with(|observation| observation.context.progress.load(Ordering::Relaxed) != 0)
        .unwrap_or(false)
}

fn note_wal_progress(stage: WalProgress) {
    let _ = OBSERVED_WAL_PROGRESS.try_with(|observation| {
        observation
            .context
            .progress
            .store(progress_to_u64(stage), Ordering::Relaxed);
    });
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
        let manager = TxnManager {
            inner: Arc::new(TxnManagerInner {
                catalog_store: store.clone(),
                store,
                table_ids: Mutex::new(HashMap::new()),
                wal: WalLog::new(wal),
                wal_path,
                next_txn_id: AtomicU64::new(max_id + 1),
                // A checkpoint may have truncated the WAL, so the applied marker in
                // the KV store is the other source of the timestamp high-water mark.
                // The reference seeds both pointers from `start_ts`, the checkpoint
                // frame's commit ts (`NewTxnManager(..., start_ts)`).
                current_ts: AtomicU64::new(start_ts),
                prepare_commit_ts: AtomicU64::new(start_ts + 2),
                max_applied: AtomicU64::new(applied_ts),
                last_appended: AtomicU64::new(max_ts),
                last_appended_seq: AtomicU64::new(0),
                wal_synced_seq: Arc::new(AtomicU64::new(0)),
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
                active: Arc::new(Mutex::new(HashMap::new())),
                kv_clock: Mutex::new((0, 0)),
                candidates: Mutex::new(std::collections::BTreeMap::new()),
                commit_lock: tokio::sync::Mutex::new(()),
                turns: Mutex::new(std::collections::BTreeSet::new()),
                turn_notify: tokio::sync::Notify::new(),
                bottom_txns: Mutex::new(std::collections::BTreeMap::new()),
                bottom_notify: tokio::sync::Notify::new(),
                turn_handoff: Mutex::new(std::collections::HashSet::new()),
            }),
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
        Arc::get_mut(&mut self.inner)
            .expect("TxnManager::with_catalog_store requires an unshared manager")
            .catalog_store = store;
        self
    }

    pub fn begin(&self) -> Txn {
        self.begin_with_text("")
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
        // A nested scope must not hide the id an outer request scope already
        // took: `service.rs` opens one per RPC and calls `begin_statement`, then
        // `Engine::execute_parsed` opens another for the statement list. Reset
        // to `None` there and the second `ensure_statement_id` spends a fresh
        // id, leaving every write frame one id ahead of the reference's.
        let pending = get_pending();
        PENDING_TXN_ID
            .scope(std::cell::RefCell::new(pending), future)
            .await
    }

    /// The id the next statement will take (without taking it).
    pub fn next_txn_id(&self) -> u64 {
        self.next_txn_id.load(Ordering::Relaxed)
    }

    /// A COPY interrupted before WAL append can still own a staging directory.
    /// Keep new transactions from reusing it while recovery is deferred.
    pub fn observe_staging_txn(&self, id: u64) -> Result<()> {
        let next = id
            .checked_add(1)
            .ok_or_else(|| Error::Invalid("invalid staging transaction ID".into()))?;
        self.next_txn_id.fetch_max(next, Ordering::Relaxed);
        Ok(())
    }

    /// C++: `NewTxnManager::BeginTxnShared` — registers the transaction in
    /// `txn_map_` so `SHOW TRANSACTIONS` and `active_txn_count` see it.
    pub fn begin_with_text(&self, txn_text: impl Into<String>) -> Txn {
        // `NewTxnManager::BeginTxnShared` is called once per **statement**, so a
        // read-only statement still spends an id (`SELECT`, `USE`, `SHOW …`).
        // The statement's id is taken by `begin_statement` when one is pending;
        // otherwise this call is its own statement.
        let id = take_pending().unwrap_or_else(|| self.next_txn_id.fetch_add(1, Ordering::SeqCst));
        let txn_text: String = txn_text.into();
        // Sampling the visible snapshot and registering the transaction in
        // `active` is one critical section with candidate pruning
        // (`candidate_prune_watermark` also holds `active` while reading
        // `current_ts`). Without that mutual exclusion a begin could read an
        // old `current_ts`, pause before inserting itself, let two commits
        // publish and a cleanup prune the first of their candidates, and then
        // insert an active `begin_ts` older than the pruned candidate - so its
        // conflict check would no longer see a writer that committed after it
        // began. `current_ts` is monotonic, so once both sides sample under
        // `active`, every transaction that begins after a prune has a
        // `begin_ts` at or above the prune watermark.
        let (begin_ts, begin_append_seq, last_system_kv_commit_ts, last_system_commit_ts) = {
            let mut active = self.active.lock().unwrap();
            #[cfg(test)]
            let _ = BEFORE_BEGIN_SAMPLE.try_with(|hook| hook());
            // `NewTxnManager::BeginTxnShared`: `begin_ts = current_ts_ + 1`. It is
            // one past the last completed commit, so it is *below* this
            // transaction's own commit timestamp (which is `current_ts_ + 2`) and
            // above every commit that finished before it began.
            let begin_ts = self.current_ts.load(Ordering::SeqCst) + 1;
            // What had already reached the WAL when this statement began. It is the
            // floor the conflict check uses: anything appended before this is
            // committed history, however far behind `current_ts` is (see the field).
            let begin_append_seq = self.last_appended_seq.load(Ordering::SeqCst);
            // `BeginTxnShared` hands the transaction the manager's
            // `last_kv_commit_ts_` / `last_commit_ts_` as they are right now.
            let (last_system_kv_commit_ts, last_system_commit_ts) = *self.kv_clock.lock().unwrap();
            let info = TxnInfo {
                txn_id: id,
                txn_text: txn_text.clone(),
                begin_ts,
            };
            active.insert(id, info);
            (
                begin_ts,
                begin_append_seq,
                last_system_kv_commit_ts,
                last_system_commit_ts,
            )
        };
        Txn {
            id,
            begin_ts,
            txn_text,
            writes: Vec::new(),
            deletes: Vec::new(),
            deferred_deletes: Vec::new(),
            typed_commands: Vec::new(),
            reads: ReadSet::default(),
            op: TxnOp::Other,
            last_system_kv_commit_ts,
            last_system_commit_ts,
            last_appended_commit_ts: 0,
            begin_append_seq,
            active: self.active.clone(),
        }
    }

    /// Opens a statement transaction before reading a physical row locator.
    /// Commits with an unfinished bottom half also conflict with this reader.
    pub fn begin_visible_snapshot(&self) -> Txn {
        let mut txn = self.begin();
        let published = txn.begin_ts - 1;
        txn.last_appended_commit_ts = published;
        txn.begin_append_seq = 0;
        txn.last_system_kv_commit_ts = txn.begin_ts;
        txn.last_system_commit_ts = published;
        txn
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
        let candidates = self.candidates.lock().unwrap();
        for (ts, candidate) in candidates.iter() {
            if candidate.txn_id == txn.id {
                continue;
            }
            let appended_before_begin =
                candidate.append_seq > 0 && candidate.append_seq <= txn.begin_append_seq;
            if *ts <= txn.last_appended_commit_ts || appended_before_begin {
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
    /// Candidates below this timestamp cannot conflict with any live or future
    /// snapshot: every future visible snapshot starts at `current_ts + 1`.
    fn candidate_prune_watermark(&self) -> TxnTimeStamp {
        // Hold `active` across both reads: a concurrent `begin_with_text`
        // samples `current_ts` and inserts itself under the same lock, so it
        // can neither sample a stale clock before this watermark nor become
        // active with a begin_ts below it after the watermark is taken.
        let active = self.active.lock().unwrap();
        let alive = active
            .values()
            .map(|info| info.begin_ts)
            .min()
            .unwrap_or(TxnTimeStamp::MAX);
        alive.min(self.current_ts.load(Ordering::SeqCst) + 1)
    }

    fn note_candidate(&self, txn: &Txn, commit_ts: TxnTimeStamp) {
        let oldest = self.candidate_prune_watermark();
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
                append_seq: 0,
            },
        );
    }

    /// Registers a transaction the manager drives itself (`Checkpoint`,
    /// `Cleanup`): the reference opens both as write transactions, so they take
    /// a commit ts and take part in the conflict matrix (`Cleanup` versus a
    /// snapshot, `new_txn_impl.cpp:4410-4466`), but there is no `Txn` handle -
    /// by the time the frame is written the transaction is finished.
    fn note_standalone(
        &self,
        op: TxnOp,
        commit_ts: TxnTimeStamp,
        append_seq: u64,
        begin_ts: TxnTimeStamp,
    ) {
        let oldest = self.candidate_prune_watermark();
        let mut candidates = self.candidates.lock().unwrap();
        candidates.retain(|_, candidate| candidate.kv_commit_ts >= oldest);
        candidates.insert(
            commit_ts,
            Candidate {
                // The manager's own transactions have no id of their own in
                // `txn_map_`; `u64::MAX` can never equal a live transaction's.
                txn_id: u64::MAX,
                begin_ts,
                op,
                kv_commit_ts: self.note_kv_commit(commit_ts),
                append_seq,
            },
        );
    }

    /// The bookkeeping of a standalone manager transaction (`Checkpoint`,
    /// `Cleanup`) once its WAL record is appended: remember the sequence,
    /// register its conflict candidate, and publish its bottom in commit-ts
    /// order. Kept in one place so a cleanup sync failure or cancellation
    /// cannot leave a persisted CLEANUP without its candidate/bottom.
    fn finish_standalone(
        &self,
        op: &TxnOp,
        commit_ts: TxnTimeStamp,
        append_seq: u64,
        begin_ts: TxnTimeStamp,
    ) {
        self.last_appended.fetch_max(commit_ts, Ordering::SeqCst);
        self.note_appended(commit_ts, append_seq);
        self.note_standalone(op.clone(), commit_ts, append_seq, begin_ts);
        // Published in commit-ts order, like any other commit: see
        // [`Self::append_checkpoint_flushed`].
        self.register_bottom(commit_ts);
        self.finish_bottom(commit_ts);
    }

    /// Records a successful physical WAL append: remembers the sequence for
    /// sync waiters and attaches it to the candidate (if any) so a later
    /// transaction can tell whether this write was appended before its begin.
    fn note_appended(&self, commit_ts: TxnTimeStamp, append_seq: u64) {
        self.publish_appended_seq(append_seq);
        if let Some(candidate) = self.candidates.lock().unwrap().get_mut(&commit_ts) {
            candidate.append_seq = append_seq;
        }
    }

    /// Publishes the physical append frontier. Transactions beginning after
    /// this see the append as ordered before their `begin_ts`, so a cleanup or
    /// commit whose record is already in the WAL is not mistaken for a
    /// concurrent writer while its post-append fsync is still in flight.
    fn publish_appended_seq(&self, append_seq: u64) {
        self.last_appended_seq
            .fetch_max(append_seq, Ordering::SeqCst);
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
        use std::collections::btree_map::Entry;
        let mut bottom = self.bottom_txns.lock().unwrap();
        match bottom.entry(commit_ts) {
            Entry::Occupied(mut entry) => {
                if *entry.get() == BottomState::Reserved {
                    entry.insert(BottomState::Pending);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(BottomState::Pending);
            }
        }
    }

    /// Removes a `Reserved` bottom entry if the reservation never reached a
    /// commit (a dropped `WriteTurn`). A committed entry is `Pending`/`Done`
    /// and is left to `finish_bottom`.
    fn cancel_reserved_bottom(&self, commit_ts: TxnTimeStamp) {
        let mut bottom = self.bottom_txns.lock().unwrap();
        let removed = bottom.get(&commit_ts) == Some(&BottomState::Reserved);
        if removed {
            bottom.remove(&commit_ts);
            self.advance_bottom_locked(&mut bottom);
        }
        drop(bottom);
        if removed {
            self.bottom_notify.notify_waiters();
        }
    }

    /// Advances `current_ts` over the contiguous `Done` prefix of the bottom
    /// queue. Caller holds `bottom_txns`.
    fn advance_bottom_locked(
        &self,
        bottom: &mut std::collections::BTreeMap<TxnTimeStamp, BottomState>,
    ) {
        while bottom
            .iter()
            .next()
            .is_some_and(|(_, state)| *state == BottomState::Done)
        {
            let front = *bottom.keys().next().unwrap();
            bottom.remove(&front);
            self.current_ts.fetch_max(front, Ordering::SeqCst);
        }
    }

    /// C++ `NewTxnManager::CommitBottom`: mark this transaction's bottom done
    /// and let the clock move past every finished transaction from the front.
    /// Visibility therefore advances in commit-ts order even when the bottoms
    /// themselves finished the other way round.
    pub fn finish_bottom(&self, commit_ts: TxnTimeStamp) {
        let mut bottom = self.bottom_txns.lock().unwrap();
        if let Some(state) = bottom.get_mut(&commit_ts) {
            *state = BottomState::Done;
        }
        self.advance_bottom_locked(&mut bottom);
        drop(bottom);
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
    pub async fn commit_deferred(&self, txn: Txn) -> Result<(TxnTimeStamp, Result<()>)> {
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
        let turn = self.reserve_commit_ts();
        self.commit_at(txn, turn.ts()).await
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
        // `GetWriteCommitTS` takes the ts, enters the commit-ts turn and
        // registers the bottom entry in one critical section.  Splitting the
        // fetch_add from turns.insert let a larger writer pass a paused
        // reservation, and registering bottom only at commit let a standalone
        // checkpoint/cleanup publish past a smaller reserved ts - both exposed
        // a fixed `begin_ts` snapshot to a late smaller commit.
        let mut turns = self.turns.lock().unwrap();
        let ts = self.prepare_commit_ts.fetch_add(2, Ordering::SeqCst) + 2;
        turns.insert(ts);
        self.bottom_txns
            .lock()
            .unwrap()
            .insert(ts, BottomState::Reserved);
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
            drop(turns);
            self.turn_notify.notify_waiters();
        }
    }

    fn turn_is_handed_off(&self, commit_ts: TxnTimeStamp) -> bool {
        self.turn_handoff.lock().unwrap().contains(&commit_ts)
    }

    fn hand_off_turn(&self, commit_ts: TxnTimeStamp) {
        self.turn_handoff.lock().unwrap().insert(commit_ts);
    }

    fn finish_handed_off_turn(&self, commit_ts: TxnTimeStamp) {
        self.turn_done(commit_ts);
        self.cancel_reserved_bottom(commit_ts);
        self.turn_handoff.lock().unwrap().remove(&commit_ts);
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
        let (ts, durability) = self.submit_commit(txn, commit_ts, true).await?;
        durability?;
        Ok(ts)
    }

    async fn submit_commit(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        publish: bool,
    ) -> Result<(TxnTimeStamp, Result<()>)> {
        // The caller owns a `WriteTurn` for this ts, which may be a separate
        // local or task. Hand the turn to the owned commit task so dropping the
        // caller future cannot release it while the commit is still running.
        self.hand_off_turn(commit_ts);
        let manager = self.clone();
        let observation = capture_wal_observation();
        #[cfg(test)]
        let (pause, fail_after_sync) = (
            COMMIT_SYNC_PAUSE.try_with(|pair| pair.clone()).ok(),
            FAIL_AFTER_WAL_SYNC.try_with(|_| ()).is_ok(),
        );
        let (sender, receiver) = tokio::sync::oneshot::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "owned commit must finish WAL sync and bottom publication after a cancelled caller"
        )]
        let handle = tokio::task::spawn(async move {
            struct TurnOwner {
                manager: TxnManager,
                ts: TxnTimeStamp,
            }
            impl Drop for TurnOwner {
                fn drop(&mut self) {
                    self.manager.finish_handed_off_turn(self.ts);
                }
            }
            let _turn = TurnOwner {
                manager: manager.clone(),
                ts: commit_ts,
            };
            // Cancellation can reject an unadmitted write. Once the WAL job
            // is submitted, the same owner applies the batch and waits for sync.
            // Deferred callers still own publication after their row/file effects.
            let commit = manager.commit_at_deferred_with_inner(
                txn,
                commit_ts,
                async |_| {
                    if sender.is_closed() {
                        return Err(Error::Cancelled);
                    }
                    Ok(())
                },
                publish,
            );
            #[cfg(test)]
            let commit = scope_commit_test_locals(pause, fail_after_sync, commit);
            let result = with_wal_observation(observation, commit).await;
            drop(_turn);
            // A woken caller can immediately reopen this directory. Release the
            // task's RocksDB handles before the send makes the result visible.
            drop(manager);
            let _ = sender.send(result);
        });
        drop(handle);
        receiver
            .await
            .map_err(|_| Error::Txn("owned commit task dropped".into()))?
    }

    /// [`Self::commit_at`] without publishing the commit.
    ///
    /// Returns the commit timestamp together with the durability result of
    /// the post-append sync. A sync failure is **not** turned into an early
    /// error here: the caller still owns the bottom work (rows, indexes, DDL
    /// files) and must finish it before `finish_bottom`, then propagate the
    /// durability error. This mirrors [`Self::commit_prepared`]; returning the
    /// error before the effects would publish the commit early or abandon its
    /// effects.
    pub async fn commit_at_deferred(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
    ) -> Result<(TxnTimeStamp, Result<()>)> {
        self.submit_commit(txn, commit_ts, false).await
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
    ) -> Result<(TxnTimeStamp, Result<()>)>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
    {
        self.commit_at_deferred_with_inner(txn, commit_ts, before_wal, false)
            .await
    }

    /// Shared body of [`Self::commit_at_deferred_with`] and [`Self::commit_at`].
    ///
    /// `finish_on_cancel` is only true for a transaction that has no deferred
    /// bottom work (`commit_at`): a deferred commit's caller owns the rows,
    /// index entries or DDL files and must run them to completion before
    /// `finish_bottom`; cancelling it must never publish a partial commit.
    ///
    /// The second element of the result is the durability outcome of the
    /// post-append sync. For a non-deferred commit the bottom finishes on any
    /// exit path; for a deferred commit a failure leaves the bottom `Pending`
    /// so the caller can run its effects and publish through `BottomGuard`.
    async fn commit_at_deferred_with_inner<F>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        finish_on_cancel: bool,
    ) -> Result<(TxnTimeStamp, Result<()>)>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
    {
        let (ts, append_seq) = self
            .commit_deferred_locked(txn, commit_ts, before_wal, async || Ok(()))
            .await?;
        let _finish_on_drop = finish_on_cancel.then(|| BottomFinishOnDrop::new(self, ts));
        #[cfg(test)]
        if let Ok((reached, release)) = COMMIT_SYNC_PAUSE.try_with(|pair| pair.clone()) {
            reached.add_permits(1);
            let _ = release.acquire().await;
        }
        // The entry is appended inside the commit-ts turn; the fsync happens
        // here, after the turn is released, so commits that arrive together
        // share one `Sync()` - `WalManager::NewFlush` syncs a whole batch from
        // its own thread for the same reason. The turn orders the append, not
        // the durability.
        //
        // A failed fsync (an `EMFILE` from `sync_handle`'s `try_clone`, a disk
        // error) must not leave the entry unfinished. The commit already owns a
        // timestamp and is registered in `bottom_txns`; `finish_bottom` only
        // advances the clock from the *front* of that queue, so an entry left
        // pending stalls every later commit on every table until a restart.
        // For a non-deferred commit the caller sees the error - the row may not
        // have survived a crash - but the barrier moves on. A deferred commit
        // returns the durability error separately so its caller still runs the
        // bottom work and publishes it through `BottomGuard`.
        let durability = self.flush_after_commit(append_seq).await;
        #[cfg(test)]
        let durability = if durability.is_ok() && FAIL_AFTER_WAL_SYNC.try_with(|_| ()).is_ok() {
            Err(Error::Txn("injected failure after WAL sync".into()))
        } else {
            durability
        };
        Ok((ts, durability))
    }

    /// Commits prepared data that a WAL frame references by location. A
    /// rejection rolls it back before the visibility barrier can advance.
    /// Once the append succeeds, the caller finishes the commit's bottom
    /// half even if its durability barrier fails.
    pub async fn commit_prepared<F, R>(
        &self,
        txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rejection: R,
    ) -> Result<(TxnTimeStamp, Result<()>)>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: AsyncFnOnce() -> Result<()>,
    {
        let (ts, append_seq) = self
            .commit_deferred_locked(txn, commit_ts, before_wal, on_rejection)
            .await?;
        let durability = self.flush_after_commit(append_seq).await;
        // The caller owns the bottom work (the import's staged blocks and
        // index population) and installs its own guard on a normal return.
        Ok((ts, durability))
    }

    /// The commit proper: ordered by commit ts, holding `commit_lock` and the
    /// turn until the entry is written and the catalog batch applied.
    async fn commit_deferred_locked<F, R>(
        &self,
        mut txn: Txn,
        commit_ts: TxnTimeStamp,
        before_wal: F,
        on_rejection: R,
    ) -> Result<(TxnTimeStamp, u64)>
    where
        F: AsyncFnOnce(&mut Txn) -> Result<()>,
        R: AsyncFnOnce() -> Result<()>,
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
        let cancelled = OBSERVED_WAL_PROGRESS
            .try_with(|observation| {
                observation
                    .context
                    .cancellation
                    .as_ref()
                    .is_some_and(|cancel| !cancel.admit())
            })
            .unwrap_or(false);
        if cancelled {
            return Err(Error::Cancelled);
        }
        // Admission precedes the callback because it can reserve row ids in
        // commit order. Once admitted, finish the write and report its outcome.
        if let Err(error) = before_wal(&mut txn).await {
            on_rejection().await?;
            return Err(error);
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
        // the commit-ts turn, so the log stays in commit order; the fsync runs
        // in the caller, after the turn is released, so commits that arrive
        // together share one `Sync()`.
        note_wal_progress(WalProgress::Appending);
        let append_seq = match self.append_wal_entry(entry).await {
            Ok(seq) => seq,
            Err(error) => {
                on_rejection().await?;
                return Err(error);
            }
        };
        note_wal_progress(WalProgress::Appended);
        self.last_appended.fetch_max(commit_ts, Ordering::SeqCst);
        self.note_appended(commit_ts, append_seq);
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
        committed.store(true, Ordering::SeqCst);
        Ok((commit_ts, append_seq))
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
            .find(|(_, state)| **state != BottomState::Done)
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
        let mut patches = Vec::new();
        self.recover_into_floors(
            checkpoint_ts,
            &[(String::new(), block_floor)].into_iter().collect(),
            appends,
            deletes,
            &mut patches,
        )
        .await
    }

    async fn append_wal_entry(&self, entry: WalEntry) -> Result<u64> {
        self.wal
            .run_owned(move |wal| {
                Box::pin(async move {
                    wal.append(&entry).await?;
                    Ok::<u64, Error>(wal.appended_seq())
                })
            })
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
        block_floors: &TableFloors,
        appends: &mut Vec<ReplayedAppend>,
        deletes: &mut Vec<ReplayedDelete>,
        patches: &mut Vec<ReplayedPatch>,
    ) -> Result<usize> {
        self.recover_into_floors_with_ids(
            checkpoint_ts,
            block_floors,
            &std::collections::HashMap::new(),
            appends,
            deletes,
            patches,
        )
        .await
    }

    /// [`Self::recover_into_floors`] plus per-table floors keyed by the
    /// qualified `"{db_id}:{table_id}"` identity, used to gate `WalCmd::Patch`
    /// frames (whose table may have been renamed after the frame was written).
    pub async fn recover_into_floors_with_ids(
        &self,
        checkpoint_ts: TxnTimeStamp,
        block_floors: &TableFloors,
        block_id_floors: &TableFloors,
        appends: &mut Vec<ReplayedAppend>,
        deletes: &mut Vec<ReplayedDelete>,
        patches: &mut Vec<ReplayedPatch>,
    ) -> Result<usize> {
        let mut applied = 0;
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
        // The *lowest* table floor, so a segment is only skipped when every
        // table's files really do cover its records.
        let floor = checkpoint_ts.min(block_floors.values().copied().min().unwrap_or(0));
        let covered = covered_segment_paths(&self.wal_path, floor)?;
        for path in segment_paths(&self.wal_path)? {
            if covered.contains(&path) {
                continue;
            }
            let mut iter = WalEntryIterator::make(&path, false).await?;
            while iter.has_next() {
                let Some(mut entry) = iter.next() else {
                    break; // torn / corrupt tail
                };
                // Per record: the row commands name their table, so the block
                // floor is looked up there. The entry-level skip below only
                // takes the cheap way out when *no* table can still need it.
                let for_kv = entry.commit_ts > checkpoint_ts;
                let for_any_blocks = entry.commit_ts > floor;
                if !for_kv && !for_any_blocks {
                    continue;
                }
                let mut writes = Vec::new();
                // By value: a typed frame's block is **moved** into the replay
                // list instead of being copied, and the packed columns are what
                // the apply step decodes - one frame at a time - so the peak is
                // the log's own bytes, not a decoded block per row.
                for cmd in std::mem::take(&mut entry.cmds) {
                    collect_replay_cmd(
                        cmd,
                        entry.commit_ts,
                        block_floors,
                        block_id_floors,
                        for_kv,
                        appends,
                        deletes,
                        patches,
                        &mut writes,
                    )?;
                }
                apply_split(self.store.as_ref(), self.catalog_store.as_ref(), writes)?;
                self.max_applied
                    .fetch_max(entry.commit_ts, Ordering::SeqCst);
                // `CommitReplayTxn`: a replayed entry moves both pointers to its
                // own commit ts, so the live clock resumes above it.
                self.observe_recovered_ts(entry.commit_ts);
                applied += 1;
            }
        }
        // Object-store restore can supply the durable blocks and catalog
        // without a WAL. Resume above the timestamps stored in those blocks
        // so the restored rows are visible and new commits cannot reuse them.
        if let Some(&block_ts) = block_floors.values().max() {
            self.observe_recovered_ts(block_ts);
        }
        Ok(applied)
    }

    /// Startup only. A durable block stamp must never be reused, even if its
    /// segment was published independently of the table's replay floor.
    pub fn observe_recovered_ts(&self, ts: TxnTimeStamp) {
        self.current_ts.fetch_max(ts, Ordering::SeqCst);
        self.prepare_commit_ts.fetch_max(ts, Ordering::SeqCst);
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
        // The whole checkpoint transaction (turn, rotate+append and its
        // standalone finalization) runs in an owned task: cancelling the
        // caller cannot skip recording the frame or finalizing the turn while
        // the detached WAL operation still rotates and appends.
        let manager = self.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "owned checkpoint must finish rotation, append and bookkeeping after a cancelled caller"
        )]
        let handle = tokio::task::spawn(async move { manager.write_checkpoint_owned().await });
        // Dropping the join handle detaches the task. A normal return waits
        // for the task to release its manager before the caller can reopen.
        handle
            .await
            .map_err(|_| Error::Txn("owned checkpoint task dropped".into()))?
    }

    async fn write_checkpoint_owned(&self) -> Result<()> {
        let _commit = self.commit_lock.lock().await;
        // Sample the floor after serialization so a queued WAL-only checkpoint
        // cannot overwrite a newer checkpoint with its earlier floor.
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
        // Reserve through the same path as a normal write so the bottom entry
        // is in the queue before this standalone frame can finish.
        let turn = self.reserve_commit_ts();
        let commit_ts = turn.ts();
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
        // frame ahead of the checkpoint. The seal timestamp is picked by the
        // writer from its own maximum appended commit ts, so a delayed smaller
        // commit cannot leave `seal` stale and reuse an existing file name. The
        // caller syncs the frame once the data it claims is on disk
        // (`TxnManager::sync_wal`).
        let append_seq = self
            .wal
            .run_owned(move |wal| {
                Box::pin(async move {
                    wal.rotate_for_checkpoint().await?;
                    wal.append(&entry).await?;
                    Ok::<u64, Error>(wal.appended_seq())
                })
            })
            .await?;
        self.last_frame.store(frame_ts, Ordering::SeqCst);
        // The checkpoint transaction is committed, so its commit ts becomes the
        // clock's new position - through `CommitBottom`'s ordered publication,
        // not a store: a commit that reserved a smaller ts may still be in
        // flight (it is on its way to `commit_lock`, which this checkpoint
        // holds), and moving `current_ts` past it would make the *next*
        // checkpoint's frame claim a commit whose records are not in the SST.
        self.finish_standalone(&TxnOp::Checkpoint, commit_ts, append_seq, begin_ts);
        Ok(())
    }

    /// C++ `NewTxn::Cleanup`: the cleanup is a transaction of its own
    /// (`TransactionType::kCleanup`), so it spends a timestamp like any other
    /// and leaves one `CLEANUP` command carrying its **begin** ts
    /// (`CleanupTxnStore::ToWalEntry`). Replay ignores it; the frame exists so
    /// a cleanup is visible in the log exactly as it is in the reference's.
    pub async fn append_cleanup(&self) -> Result<()> {
        let manager = self.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "owned cleanup must finish its WAL append, sync and finalization after a cancelled caller"
        )]
        let handle = tokio::task::spawn(async move { manager.append_cleanup_owned().await });
        // Dropping the join handle detaches the task. A normal return waits
        // for the task to release its manager before the caller can reopen.
        handle
            .await
            .map_err(|_| Error::Txn("owned cleanup task dropped".into()))?
    }

    async fn append_cleanup_owned(&self) -> Result<()> {
        let _commit = self.commit_lock.lock().await;
        if self.current_ts.load(Ordering::SeqCst) == 0
            && self.prepare_commit_ts.load(Ordering::SeqCst) == 0
        {
            return Ok(());
        }
        let begin_ts = self.current_ts.load(Ordering::SeqCst) + 1;
        let turn = self.reserve_commit_ts();
        let commit_ts = turn.ts();
        let entry = WalEntry::new(
            self.next_txn_id.fetch_add(1, Ordering::SeqCst) as i64,
            commit_ts,
            vec![WalCmd::Cleanup {
                timestamp: begin_ts,
            }],
        );
        let append_seq = self.append_wal_entry(entry).await?;
        let finalize =
            StandaloneFinalize::new(self, TxnOp::Cleanup, commit_ts, append_seq, begin_ts);
        // Publish the append frontier before waiting for the fsync: a
        // transaction beginning while the cleanup sync is in flight must see
        // this cleanup as already appended before its begin_ts, or it would
        // retry against a cleanup that was ordered before it. The conflict
        // candidate and bottom entry still wait for the guard so an error or
        // cancellation finalizes them in one place.
        self.publish_appended_seq(append_seq);
        let durability = self.sync_wal_to_seq(append_seq).await;
        finalize.finish();
        durability?;
        Ok(())
    }

    /// Rotates a full active log so a single file cannot grow without bound.
    ///
    /// The reference rotates when the WAL passes its size threshold and keeps
    /// every sealed segment until `Cleanup`; so does this engine (see
    /// [`Self::drop_sealed_wal_up_to`]).
    pub async fn rotate_wal_if_large(&self) -> Result<()> {
        const SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
        let _ = self
            .wal
            .run_owned(move |wal| Box::pin(async move { wal.rotate_if_large(SEGMENT_BYTES).await }))
            .await?;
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
    pub async fn flush(&self) -> Result<()> {
        // Read the clock *before* the flush: a commit that lands while RocksDB
        // writes the SST is in the next one, so `synced` never names a batch
        // this flush did not cover.
        let covered = self.current_ts.load(Ordering::SeqCst);
        let store = self.store.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "txn store I/O without executor state"
        )]
        tokio::task::spawn_blocking(move || store.flush())
            .await
            .map_err(|e| Error::Unrecoverable(format!("checkpoint store flush join: {e}")))??;
        self.synced.fetch_max(covered, Ordering::SeqCst);
        Ok(())
    }

    /// Makes the checkpoint frame durable.
    ///
    /// The fsync the checkpoint owns: the frame is the marker every later open
    /// (this engine's and the reference's) needs, and a checkpoint that lost it
    /// would reopen at an older position — or, once the older sealed segment
    /// has been pruned, not open at all. Commit entries are synced in batches
    /// by [`Self::sync_wal_to_seq`], as `WalManager::NewFlush` does.
    pub async fn sync_wal(&self) -> Result<()> {
        // The ts and physical sequence are read under the same guard the fsync
        // handle is taken from, so they name exactly the entries this fsync
        // covers.  The sequence is the durability frontier: commit ts can be
        // appended out of order when a standalone checkpoint/cleanup overtakes
        // a reserved turn.
        let (covered_ts, covered_seq) = self.wal.sync().await?;
        self.wal_synced_seq.fetch_max(covered_seq, Ordering::SeqCst);
        self.wal_synced.fetch_max(covered_ts, Ordering::SeqCst);
        Ok(())
    }

    /// `[wal] wal_flush`: how a commit's entry is made durable.
    pub fn set_wal_flush(&self, mode: WalFlush) {
        self.wal_flush
            .store(mode as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// The commit path's durability step, per `[wal] wal_flush`.
    async fn flush_after_commit(&self, target_seq: u64) -> Result<()> {
        match self.wal_flush() {
            // `flush_at_once`: the entry is on disk when the commit returns.
            WalFlush::FlushAtOnce => self.sync_wal_to_seq(target_seq).await,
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
                self.sync_wal_to_seq(target_seq).await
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
    /// The target is the last append's physical sequence. `sync_wal_to_seq` fsyncs the
    /// whole file, so one call covers every entry behind it. It is a no-op in
    /// the other two modes, and when an earlier sync already covered the tail.
    pub async fn flush_wal_if_due(&self) -> Result<()> {
        if self.wal_flush() != WalFlush::FlushPerSecond {
            return Ok(());
        }
        if !self.sync_window_is_open() {
            return Ok(());
        }
        let target_seq = self.last_appended_seq.load(Ordering::SeqCst);
        if target_seq == 0 || self.wal_synced_seq.load(Ordering::SeqCst) >= target_seq {
            return Ok(());
        }
        self.sync_wal_to_seq(target_seq).await
    }

    /// The mode in effect, for `SHOW CONFIGS` (`wal_flush`).
    pub fn wal_flush(&self) -> WalFlush {
        match self.wal_flush.load(std::sync::atomic::Ordering::Relaxed) {
            1 => WalFlush::FlushAtOnce,
            2 => WalFlush::FlushPerSecond,
            _ => WalFlush::OnlyWrite,
        }
    }

    async fn sync_wal_to_seq(&self, target_seq: u64) -> Result<()> {
        loop {
            if self.wal_synced_seq.load(Ordering::SeqCst) >= target_seq {
                return Ok(());
            }
            let notified = self.sync_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.wal_synced_seq.load(Ordering::SeqCst) >= target_seq {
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
                if self.wal_synced_seq.load(Ordering::SeqCst) >= target_seq {
                    return Ok(());
                }
                return self.sync_wal().await;
            }
            notified.await;
            if self.wal_synced_seq.load(Ordering::SeqCst) >= target_seq {
                return Ok(());
            }
        }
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
    let mut groups: Vec<AppendGroup> = Vec::new();
    let mut kv: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut kv_kind = KvBatchKind::Other;
    let mut del_groups: Vec<(String, Vec<u64>)> = Vec::new();
    for (key, value) in writes {
        collect_write_command(
            key,
            value,
            &mut del_groups,
            &mut groups,
            &mut kv,
            &mut kv_kind,
        );
    }
    let mut cmds: Vec<WalCmd> = groups
        .into_iter()
        .map(|group| build_append(&group.table, &group.rows, table_ids))
        .collect();
    let mut kv_deletes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for key in deletes {
        collect_delete_command(key, &mut del_groups, &mut kv_deletes);
    }
    append_delete_commands(&mut cmds, del_groups, table_ids);
    finish_commands(cmds, kv, kv_kind, kv_deletes, typed)
}

fn collect_write_command(
    key: &[u8],
    value: &[u8],
    del_groups: &mut Vec<(String, Vec<u64>)>,
    groups: &mut Vec<AppendGroup>,
    kv: &mut Vec<(Vec<u8>, Vec<u8>)>,
    kv_kind: &mut KvBatchKind,
) {
    if value == b"1" {
        if let Some((table, seq)) = parse_row_key(key, DEL_PREFIX) {
            add_row_group(del_groups, table, seq);
            return;
        }
    }
    if let (Some((table, seq)), Ok(text)) =
        (parse_row_key(key, ROW_PREFIX), std::str::from_utf8(value))
    {
        add_append_group(groups, table, seq, text);
        return;
    }
    *kv_kind = batch_kind(key);
    kv.push((key.to_vec(), value.to_vec()));
}

fn collect_delete_command(
    key: &[u8],
    del_groups: &mut Vec<(String, Vec<u64>)>,
    kv_deletes: &mut Vec<(Vec<u8>, Vec<u8>)>,
) {
    match parse_row_key(key, DEL_PREFIX) {
        Some((table, seq)) => add_row_group(del_groups, table, seq),
        None => kv_deletes.push((key.to_vec(), b"1".to_vec())),
    }
}

fn add_row_group(del_groups: &mut Vec<(String, Vec<u64>)>, table: &str, seq: u64) {
    match del_groups.last_mut() {
        Some((name, ids)) if name == table => ids.push(seq),
        _ => del_groups.push((table.to_string(), vec![seq])),
    }
}

struct AppendGroup {
    table: String,
    rows: Vec<(u64, String)>,
}

fn add_append_group(groups: &mut Vec<AppendGroup>, table: &str, seq: u64, text: &str) {
    match groups.last_mut() {
        Some(group) if group.table == table => group.rows.push((seq, text.to_string())),
        _ => groups.push(AppendGroup {
            table: table.to_string(),
            rows: vec![(seq, text.to_string())],
        }),
    }
}

fn append_delete_commands(
    cmds: &mut Vec<WalCmd>,
    del_groups: Vec<(String, Vec<u64>)>,
    table_ids: &HashMap<String, (String, String)>,
) {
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
}

fn finish_commands(
    mut cmds: Vec<WalCmd>,
    kv: Vec<(Vec<u8>, Vec<u8>)>,
    kv_kind: KvBatchKind,
    kv_deletes: Vec<(Vec<u8>, Vec<u8>)>,
    typed: &[WalCmd],
) -> Vec<WalCmd> {
    if !typed.is_empty() {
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
    /// The frame's rows, in the form its encoding hands over most cheaply.
    pub rows: ReplayedRows,
}

/// The rows of one replayed append frame.
///
/// A commit that supplies typed commands (`set_typed_commands`, built by
/// `Engine::append_command` on INSERT, COPY/import, checkpoint and block
/// rewrite, compaction/dump, snapshot restore and the state flush) writes the
/// reference's `WalCmdAppendV2` layout: the table's typed columns, handed over
/// **packed** and decoded one frame at a time by the apply step. Rendering every
/// cell to text here and splitting it back made an 80k-row replay pay a rendered
/// row per row of the tail before it applied anything (L/100 sample: 7.4 s of
/// decode, of which the join/split was ~0.5 s).
///
/// A commit that writes row records as KV text and supplies no typed commands
/// keeps the older shape: `build_append` puts the stored text in one
/// `VECTOR_ROW_TEXT` column, which decodes to `(row id, text)`. Replay accepts
/// both; `is_row_text_frame` tells them apart, so a log written before the typed
/// frames existed still opens.
#[derive(Debug, Clone)]
pub enum ReplayedRows {
    /// `(row id, stored row text)`, one per row the frame holds.
    Text(Vec<(u64, String)>),
    /// A typed block, **still packed**, plus the `(base, count)` row ranges it
    /// covers. The apply step decodes it one frame at a time, so the tail the
    /// replay holds is the log's own bytes rather than a decoded value per cell.
    Typed {
        block: Vec<storage::wal::block::BlockColumn>,
        ranges: Vec<(u64, u64)>,
    },
}

impl ReplayedRows {
    /// The number of rows the frame names.
    ///
    /// For a typed frame this is the ranges' total, capped by the block's own
    /// row count when it reports one (a column with no per-row scalar reports
    /// none and keeps every range row). A frame whose columns this build cannot
    /// decode at all still reports its ids here; the apply step writes none of
    /// them, and the rows the frame described live in the block files.
    pub fn len(&self) -> usize {
        match self {
            Self::Text(rows) => rows.len(),
            Self::Typed { block, ranges } => {
                let wanted = ranges
                    .iter()
                    .map(|(_, count)| *count as usize)
                    .sum::<usize>();
                match block.first().map(|column| column.rows()).unwrap_or(0) {
                    0 => wanted,
                    held => wanted.min(held),
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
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

/// An in-place `UPDATE` frame the WAL recorded: the changed cells of
/// `row_ids`, in the typed block. Replay puts them in the table's patch
/// journal at `commit_ts` (a checkpoint fold into the block files drops them
/// from the journal, and the same value re-adds harmlessly).
#[derive(Debug, Clone)]
pub struct ReplayedPatch {
    pub table: String,
    /// See [`ReplayedAppend::table_id`].
    pub table_id: u64,
    /// Database id carried by the frame; a same-named database recreated after
    /// a drop has a different id and must not receive the old patch.
    pub db_id: String,
    pub commit_ts: TxnTimeStamp,
    pub row_ids: Vec<u64>,
    /// The changed columns' ids, in `block`'s column order.
    pub columns: Vec<u64>,
    pub block: Vec<storage::wal::block::BlockColumn>,
}

/// Replay of [`WalCmd::Append`]: the frame's rows in the form the apply step
/// consumes cheapest (`AppendInBlock`).
///
/// A typed frame stays a typed block: the apply step converts only the rows it
/// writes, and only their cells, instead of rendering every cell to text here
/// and splitting it back there.
fn append_rows(
    row_ranges: &[(WalRowId, u64)],
    block: Vec<storage::wal::block::BlockColumn>,
) -> Result<ReplayedRows> {
    // Whether the frame's single column is the row's stored text (this engine,
    // `build_append`) or a typed column (the reference, and any one-column
    // table): the answer is a property of the frame, which the decoded block
    // does not keep, so it is read here.
    let row_text_frame = storage::wal::block::is_row_text_frame(&block);
    if !row_text_frame {
        // Hand the **packed** frame over. Decoding it here would hold a decoded
        // block (a `String`/vector per cell) for every frame of the tail until
        // the apply step runs; the apply step decodes one frame at a time
        // instead, and the peak stays the log's bytes.
        let rows = ReplayedRows::Typed {
            block,
            ranges: row_ranges
                .iter()
                .map(|(base, count)| (base.to_u64(), *count))
                .collect(),
        };
        return Ok(rows);
    }
    let decoded = storage::wal::block::to_data_block(&block);
    // A block holding a column this build's `DataBlock` cannot represent (a
    // multi-vector, a tensor) has no rows to hand back here: the rows live in
    // the segment's block files, which the checkpoint wrote, and refusing the
    // frame would make the directory unopenable.
    let Some(block) = decoded else {
        return Ok(ReplayedRows::Text(Vec::new()));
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
    Ok(ReplayedRows::Text(out))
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

#[allow(clippy::too_many_arguments)]
fn collect_replay_cmd(
    cmd: WalCmd,
    commit_ts: TxnTimeStamp,
    block_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    block_id_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    for_kv: bool,
    appends: &mut Vec<ReplayedAppend>,
    deletes: &mut Vec<ReplayedDelete>,
    patches: &mut Vec<ReplayedPatch>,
    writes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
) -> Result<()> {
    match cmd {
        WalCmd::Append {
            db_name,
            table_name,
            table_id,
            row_ranges,
            block,
            ..
        } => push_replay_append(
            commit_ts,
            block_floors,
            &db_name,
            &table_name,
            &table_id,
            &row_ranges,
            block,
            appends,
        )?,
        WalCmd::Delete {
            db_name,
            table_name,
            table_id,
            row_ids,
            ..
        } => push_replay_delete(
            commit_ts,
            block_floors,
            &db_name,
            &table_name,
            &table_id,
            &row_ids,
            deletes,
        ),
        WalCmd::Patch {
            db_name,
            db_id,
            table_name,
            table_id,
            row_ids,
            columns,
            block,
            ..
        } => push_replay_patch(
            commit_ts,
            block_id_floors,
            db_name,
            db_id,
            table_name,
            table_id,
            &row_ids,
            columns,
            block,
            patches,
        ),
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
                writes.extend(batch.iter().cloned().map(|(k, v)| (k, Some(v))));
            }
        }
        WalCmd::Checkpoint { .. } => {}
        other => {
            let _ = other.command_type();
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_replay_append(
    commit_ts: TxnTimeStamp,
    block_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    db_name: &str,
    table_name: &str,
    table_id: &str,
    row_ranges: &[(WalRowId, u64)],
    block: Vec<storage::wal::block::BlockColumn>,
    appends: &mut Vec<ReplayedAppend>,
) -> Result<()> {
    let table = join_table(db_name, table_name);
    if commit_ts > table_floor(block_floors, &table) {
        let rows = append_rows(row_ranges, block)?;
        appends.push(ReplayedAppend {
            table,
            table_id: table_id.parse().unwrap_or(u64::MAX),
            commit_ts,
            rows,
        });
    }
    Ok(())
}

fn push_replay_delete(
    commit_ts: TxnTimeStamp,
    block_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    db_name: &str,
    table_name: &str,
    table_id: &str,
    row_ids: &[WalRowId],
    deletes: &mut Vec<ReplayedDelete>,
) {
    let table = join_table(db_name, table_name);
    if commit_ts > table_floor(block_floors, &table) {
        deletes.push(ReplayedDelete {
            table,
            table_id: table_id.parse().unwrap_or(u64::MAX),
            commit_ts,
            row_ids: row_ids.iter().map(|id| id.to_u64()).collect(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn push_replay_patch(
    commit_ts: TxnTimeStamp,
    block_id_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    db_name: String,
    db_id: String,
    table_name: String,
    table_id: String,
    row_ids: &[WalRowId],
    columns: Vec<u64>,
    block: Vec<storage::wal::block::BlockColumn>,
    patches: &mut Vec<ReplayedPatch>,
) {
    let patch_floor = block_id_floors
        .get(&format!("{db_id}:{table_id}"))
        .copied()
        .unwrap_or(0);
    if commit_ts > patch_floor {
        patches.push(ReplayedPatch {
            table: join_table(&db_name, &table_name),
            table_id: table_id.parse().unwrap_or(u64::MAX),
            db_id,
            commit_ts,
            row_ids: row_ids.iter().map(|id| id.to_u64()).collect(),
            columns,
            block,
        });
    }
}

fn table_floor(
    block_floors: &std::collections::HashMap<String, TxnTimeStamp>,
    table: &str,
) -> TxnTimeStamp {
    block_floors
        .get(table)
        .copied()
        .unwrap_or_else(|| block_floors.get("").copied().unwrap_or(0))
}

fn covered_segment_paths(
    wal_path: &std::path::Path,
    floor: TxnTimeStamp,
) -> Result<std::collections::HashSet<std::path::PathBuf>> {
    Ok(sealed_segments(wal_path)?
        .into_iter()
        .filter(|(_, seal_ts)| *seal_ts <= floor)
        .map(|(path, _)| path)
        .collect())
}

/// `.slt`/storage text of one typed value (`Literal::to_slt_string`).
///
/// Public because the apply step needs the same rendering for the block values
/// it does not convert directly: the value it buffers has to be the one the text
/// path would have parsed, bit for bit.
pub fn cell_text(value: &BlockValue) -> String {
    if let Some(text) = cell_text_scalar(value) {
        return text;
    }
    if let Some(text) = cell_text_temporal(value) {
        return text;
    }
    cell_text_complex(value)
}

fn cell_text_scalar(value: &BlockValue) -> Option<String> {
    Some(match value {
        BlockValue::Null => "null".to_string(),
        BlockValue::Bool(v) => v.to_string(),
        BlockValue::TinyInt(v) => v.to_string(),
        BlockValue::SmallInt(v) => v.to_string(),
        BlockValue::Int32(v) => v.to_string(),
        BlockValue::Int(v) => v.to_string(),
        BlockValue::HugeInt(v) => v.to_string(),
        BlockValue::Float(v) => v.to_string(),
        BlockValue::Double(v) => v.to_string(),
        BlockValue::Str(v) => v.clone(),
        _ => return None,
    })
}

fn cell_text_temporal(value: &BlockValue) -> Option<String> {
    Some(match value {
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
        _ => return None,
    })
}

fn cell_text_complex(value: &BlockValue) -> String {
    match value {
        BlockValue::Uuid(v) => v.iter().map(|b| format!("{b:02x}")).collect(),
        BlockValue::Embedding(v) => join_numbers(v.iter()),
        BlockValue::Array(v) => join_numbers(v.iter()),
        BlockValue::Mixed(v) => v.text(),
        BlockValue::Json(v) => v.compact(),
        BlockValue::RowId(v) => format!("{}:{}", v.segment_id, v.segment_offset),
        _ => String::new(),
    }
}

/// `[a,b,c]` of numbers, written into one buffer.
///
/// The rendering a vector cell needs is the one text form the engine stores
/// (`[0.1,2,3]`), and a join over per-element strings built one allocation per
/// element: 1024 of them per embedding row.
fn join_numbers<T: std::fmt::Display>(values: impl Iterator<Item = T>) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(2 + 16 * values.size_hint().0);
    out.push('[');
    for (at, value) in values.enumerate() {
        if at > 0 {
            out.push(',');
        }
        let _ = write!(out, "{value}");
    }
    out.push(']');
    out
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

#[cfg(test)]
mod tests;

/// Run with `cargo test -p txn --features loom --lib loom_model`.
///
/// Models the **commit-ts reservation and ordered bottom queue** this crate
/// commits to, which is the part `TxnManager` cannot be instantiated for under
/// loom (it owns a `MetaStore`, a WAL file and a tokio `Notify`). Every
/// interleaving loom produces must satisfy:
///
/// 1. `reserve` hands out a unique even ts, and in one critical section joins
///    `turns` and inserts a `Reserved` bottom entry (the atomic
///    `GetWriteCommitTS` contract). With N reservations the set is exactly
///    `{2, 4, …, 2N}` with no repeat.
/// 2. A bottom entry becomes `Done` only when its ts is present, and the clock
///    advances only over the contiguous `Done` prefix of `bottom`; no entry
///    left in the queue can be at or below the clock. Reservations that have
///    not finished keep their entry and block later `Done` entries behind them.
#[cfg(all(test, feature = "loom"))]
mod loom_model {
    use loom::sync::atomic::{AtomicU64, Ordering};
    use loom::sync::{Arc, Mutex};

    #[derive(Default)]
    struct State {
        /// Unfinished turns (the ts of each is in `bottom` as Reserved/Pending).
        turns: Vec<u64>,
        /// `(ts, 0 = Reserved/Pending, 1 = Done)` sorted by ts.
        bottom: Vec<(u64, u8)>,
        clock: u64,
    }

    struct Protocol {
        next: AtomicU64,
        state: Mutex<State>,
    }

    impl Protocol {
        fn reserve(&self) -> u64 {
            // The real `reserve_commit_ts` takes the turns lock **before**
            // `prepare_commit_ts.fetch_add`, then registers the bottom entry in
            // the same critical section. Mirror that order: no fetch_add can
            // run after another thread has advanced past this reservation.
            let mut state = self.state.lock().unwrap();
            let ts = self.next.fetch_add(2, Ordering::SeqCst) + 2;
            assert!(ts > state.clock, "reserved ts must be above the clock");
            assert!(!state.turns.contains(&ts));
            assert!(!state.bottom.iter().any(|(t, _)| *t == ts));
            state.turns.push(ts);
            state.bottom.push((ts, 0));
            state.bottom.sort_by_key(|(t, _)| *t);
            ts
        }

        fn is_reserved(&self, ts: u64) -> bool {
            let state = self.state.lock().unwrap();
            state.turns.contains(&ts) && state.bottom.iter().any(|(t, done)| *t == ts && *done == 0)
        }

        fn smallest_turn(&self) -> Option<u64> {
            self.state.lock().unwrap().turns.iter().copied().min()
        }

        /// Finishes the bottom half for `ts`: release its turn, mark Done, and
        /// advance the clock over the contiguous Done prefix.
        fn finish(&self, ts: u64) {
            let mut state = self.state.lock().unwrap();
            state.turns.retain(|t| *t != ts);
            let entry = state
                .bottom
                .iter_mut()
                .find(|(t, _)| *t == ts)
                .expect("finish requires a bottom entry");
            assert_eq!(entry.1, 0, "bottom finished twice");
            entry.1 = 1;
            while state.bottom.first().is_some_and(|(_, done)| *done == 1) {
                let (front, _) = state.bottom.remove(0);
                state.clock = state.clock.max(front);
            }
            // Ordered prefix: nothing left in the queue is <= the clock.
            assert!(
                state.bottom.iter().all(|(t, _)| *t > state.clock),
                "bottom queue left an entry at or below the clock"
            );
            // Every live turn still has a pending/reserved bottom entry.
            for turn in &state.turns {
                assert!(
                    state.bottom.iter().any(|(t, done)| t == turn && *done == 0),
                    "live turn lost its bottom entry"
                );
            }
        }

        fn clock(&self) -> u64 {
            self.state.lock().unwrap().clock
        }

        fn is_empty(&self) -> bool {
            self.state.lock().unwrap().bottom.is_empty()
        }
    }

    #[test]
    fn commit_ts_allocation_is_unique_and_ordered() {
        loom::model(|| {
            let proto = Arc::new(Protocol {
                next: AtomicU64::new(0),
                state: Mutex::new(State::default()),
            });
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let proto = proto.clone();
                    loom::thread::spawn(move || {
                        let mut taken = Vec::new();
                        for _ in 0..2 {
                            let ts = proto.reserve();
                            assert!(proto.is_reserved(ts), "reserve must register bottom");
                            let smallest = proto
                                .smallest_turn()
                                .expect("this reservation is a live turn");
                            assert!(smallest <= ts, "the order ran ahead of a live turn");
                            taken.push(ts);
                            proto.finish(ts);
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
            assert_eq!(proto.clock(), 8, "the clock advances over the full prefix");
            assert!(proto.is_empty(), "all bottom entries were drained");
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
