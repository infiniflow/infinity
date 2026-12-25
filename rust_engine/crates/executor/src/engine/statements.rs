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

use super::*;
use crate::engine::pg_compat::materialization;

#[cfg(test)]
thread_local! {
    /// Forces the fusion children to run on the inline (serial) path so a test
    /// can compare the spawned path's result set and ordering against it.
    static FORCE_SERIAL_FUSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_force_serial_fusion(force: bool) {
    FORCE_SERIAL_FUSION.with(|flag| flag.set(force));
}

#[cfg(test)]
fn force_serial_fusion() -> bool {
    FORCE_SERIAL_FUSION.with(|flag| flag.get())
}

#[cfg(not(test))]
fn force_serial_fusion() -> bool {
    false
}

/// Test probe: number of SMVE indexes successfully restored from a persisted
/// chunk instead of being rebuilt from the column.
#[cfg(test)]
pub(crate) static SMVE_CHUNK_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl QueryResult {
    /// This result's rows as display text (what a `.slt` file or the CLI shows).
    pub fn rows_text(&self) -> Vec<Vec<String>> {
        match self {
            QueryResult::Rows { rows, .. } => rows.text_rows(),
            _ => Vec::new(),
        }
    }

    /// This result's rows, materialised from the column buffers.
    pub fn rows_values(&self) -> Vec<Vec<Value>> {
        match self {
            QueryResult::Rows { rows, .. } => rows.rows(),
            _ => Vec::new(),
        }
    }

    /// A result set built from `Value` rows: the columns are typed from what the
    /// rows hold (`i64`, `f64`, `bool`, text) and the cells go into buffers.
    pub fn values(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        let mut batch = Batch::from_rows(rows);
        batch.columns = columns.clone();
        QueryResult::Rows {
            columns,
            rows: batch,
            total_hits_count: None,
        }
    }

    /// A result set whose rows are already display text (`SHOW`, `DESCRIBE`,
    /// `EXPLAIN`, ...): each cell becomes a text cell, which renders back to
    /// exactly the same text.
    pub fn text(columns: Vec<String>, rows: Vec<Vec<String>>) -> Self {
        let mut batch = Batch::from_rows(
            rows.into_iter()
                .map(|r| r.into_iter().map(Value::Str).collect())
                .collect(),
        );
        batch.columns = columns.clone();
        QueryResult::Rows {
            columns,
            rows: batch,
            total_hits_count: None,
        }
    }
}

tokio::task_local! {
    /// Tables whose commit bottom the current **task** is running right now
    /// (see `Engine::run_commit_bottom`).
    ///
    /// A task local, not a thread local: the bottom half is a task now, so it
    /// can be resumed on a different runtime worker mid-flight. A thread local
    /// would lose the mark across such a hop and the re-entrance check would
    /// take the table's gate a second time - the self-lock
    /// `docs/THREADS_TO_TOKIO.md` §5.8 records.
    static BOTTOM_HELD: std::cell::RefCell<std::collections::HashSet<String>>;
    /// Set inside an owned admitted task; a nested `run_admitted` runs inline
    /// because the outer owned task already carries the admission guarantees.
    static ADMITTED_TASK: ();
}

fn index_text_build_row(
    index: &mut super::text_index::TextIndex,
    seq: usize,
    value: Value,
) -> Result<()> {
    let text = match value {
        Value::Str(s) => s,
        other => other.to_slt_string(),
    };
    let doc = super::text_index::prepare_bounded_doc(seq as u64, &text, &index.tokenizer)?;
    super::state::index_row_direct(index, &doc);
    Ok(())
}

pub(super) fn index_text_until_seal(
    index: &mut super::text_index::TextIndex,
    rows: &mut std::vec::IntoIter<(usize, Value)>,
    capacity: usize,
) -> Result<()> {
    for (seq, value) in rows {
        index_text_build_row(index, seq, value)?;
        if index.should_seal(capacity) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
type TextBuildHook = Box<
    dyn FnMut(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        + Send,
>;

#[cfg(test)]
thread_local! {
    /// Runs inside a full-text build, right after the rows are read and before
    /// the index is published. The tests use it to land a compaction in exactly
    /// that window: the schedule that breaks a build is otherwise a race, and a
    /// compaction cannot be driven from the same task that is building.
    ///
    /// **Returns a future.** The hook's job is to run a whole statement
    /// (a compaction), which is async; a synchronous hook could only reach it
    /// through `block_on`, which parks the building task's thread - and the
    /// compaction it waits for needs a worker to make progress. Awaiting it
    /// here keeps the window open across the hook without parking anything.
    static TEXT_BUILD_HOOK: std::cell::RefCell<Option<TextBuildHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs [`TEXT_BUILD_HOOK`] for this thread; `None` removes it.
#[cfg(test)]
pub(crate) fn set_text_build_hook(hook: Option<TextBuildHook>) {
    TEXT_BUILD_HOOK.with(|slot| *slot.borrow_mut() = hook);
}

#[cfg(test)]
async fn run_text_build_hook(build_dir: &str) -> Result<()> {
    // Taken out while it runs: a hook that reaches a second build would
    // otherwise re-enter the `RefCell` borrow below.
    let hook = TEXT_BUILD_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        let result = hook(build_dir).await;
        TEXT_BUILD_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        return result;
    }
    Ok(())
}

/// A hook parked at one of the named points inside a compaction's commit: the
/// arguments are the table and the point.
#[cfg(test)]
type CompactionWindowHook = Box<dyn Fn(&str, &str) + Send>;

/// Hook for the window [`Engine::compact_all_segments`] leaves open between
/// recording the merged segment's chunk and retiring the source segments'
/// records. Global rather than thread-local: it fires after a commit boundary,
/// which may be a different thread than the one that started the compaction.
#[cfg(test)]
static COMPACTION_WINDOW_HOOK: std::sync::Mutex<Option<CompactionWindowHook>> =
    std::sync::Mutex::new(None);

/// Installs [`COMPACTION_WINDOW_HOOK`]; the hook gets the table's name and the
/// point it fired at, so a test parked here is not woken by another test's
/// compaction (`cargo test` runs the suite in one process, many threads).
#[cfg(test)]
pub(crate) fn set_compaction_window_hook(hook: Option<CompactionWindowHook>) {
    *COMPACTION_WINDOW_HOOK.lock().unwrap() = hook;
}

#[cfg(test)]
pub(crate) fn run_compaction_window_hook(table: &str, at: &str) {
    let hook = COMPACTION_WINDOW_HOOK.lock().unwrap();
    if let Some(hook) = hook.as_ref() {
        hook(table, at);
    }
}

/// What [`Engine::publish_text_index`] did with a freshly built index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextPublish {
    /// Stored in the table's cache: later statements reuse it.
    Cached,
    /// The rows were renumbered under the build, so its postings name ids of a
    /// layout that is gone. The build is worthless for every reader.
    Renumbered,
    /// A compaction committed after the build read: the postings still describe
    /// what this statement sees, but a statement above the merge would resolve
    /// the ids it left behind. Answer this one from it, cache nothing.
    ReadTooOld,
    /// The cache already holds more documents than the build read: the build
    /// started before documents reached the index (an import appends to the
    /// cached index itself) and publishing it would drop them from every later
    /// statement. Keep the cache, answer this one from it.
    Superseded,
}

/// A `SELECT`'s result, as a boxed `Send` future that borrows the engine.
///
/// Named because the chain is recursive (`WITH` nests) and therefore boxed, and
/// because the same shape is spelled at several call sites.
type SelectFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Vec<String>, Batch, Option<usize>)>> + Send + 'a>,
>;

/// Locks `gate`, and reports what it was waiting on if that takes too long.
///
/// The report has to be produced **without touching the wait**: wrapping
/// `lock()` in `tokio::time::timeout` cancels the waiter on expiry, and a
/// cancelled waiter goes to the back of the queue when it asks again. Under a
/// stream of commits on the same table that made the checkpoint lose the gate
/// for ever - each 60 s timeout re-queued it behind the next commit, which is
/// starvation this helper would have *caused*, not observed.
///
/// So the wait is a plain `lock().await`, and a separate task prints after the
/// deadline. It is started before the wait and aborted when the guard arrives.
/// Every gate wait currently in flight, keyed by the gate's address.
///
/// Only filled when `INF_DEADLOCK_SECS` is set. A stall where every thread is
/// parked has no thread *inside* a wait, so the report has to come from the
/// waiting tasks themselves; this map is what lets a late report name the
/// others waiting on the same gate.
static GATE_WAITERS: std::sync::Mutex<Option<std::collections::HashMap<usize, Vec<String>>>> =
    std::sync::Mutex::new(None);

fn gate_waiter_enter(addr: usize, what: &str) {
    let mut map = GATE_WAITERS.lock().unwrap();
    if map.is_none() {
        *map = Some(Default::default());
    }
    map.as_mut()
        .unwrap()
        .entry(addr)
        .or_default()
        .push(what.to_string());
}

fn gate_waiter_leave(addr: usize, what: &str) {
    let mut map = GATE_WAITERS.lock().unwrap();
    if let Some(map) = map.as_mut() {
        if let Some(list) = map.get_mut(&addr) {
            if let Some(at) = list.iter().position(|w| w == what) {
                list.remove(at);
            }
            if list.is_empty() {
                map.remove(&addr);
            }
        }
    }
}

/// The gate each task currently **holds**, keyed by the gate's address.
///
/// A deadlock report names the waiters; this names the holder, which is the
/// half no thread dump can show (the holder is not parked on a lock, it simply
/// never returns). The instant is when it was taken, so the report can say
/// whether the holder has been in there for 5 s (slow work) or 400 s (stuck).
/// Only filled when `INF_DEADLOCK_SECS` is set.
/// One held gate: the token that owns the entry, what took it, and when.
type GateHold = (u64, String, std::time::Instant);

static GATE_HOLDERS: std::sync::Mutex<Option<std::collections::HashMap<usize, GateHold>>> =
    std::sync::Mutex::new(None);

/// Hands out holder tokens, so a release can only clear **its own** entry.
///
/// `gate_holder_clear(addr)` used to remove whatever was registered, which let
/// a late drop erase the entry of the task that had taken the gate since -
/// and a report then said `holder=None` for a gate that really was held, the
/// one answer that sends an investigation the wrong way.
static GATE_HOLDER_TOKENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn gate_holder_set(addr: usize, what: &str) -> u64 {
    let token = GATE_HOLDER_TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut map = GATE_HOLDERS.lock().unwrap();
    if map.is_none() {
        *map = Some(Default::default());
    }
    map.as_mut()
        .unwrap()
        .insert(addr, (token, what.to_string(), std::time::Instant::now()));
    token
}

pub(crate) fn gate_holder_clear(addr: usize, token: u64) {
    let mut map = GATE_HOLDERS.lock().unwrap();
    if let Some(map) = map.as_mut() {
        if map.get(&addr).is_some_and(|(held, _, _)| *held == token) {
            map.remove(&addr);
        }
    }
}

fn gate_holder(addr: usize) -> Option<String> {
    GATE_HOLDERS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&addr).cloned())
        .map(|(_, what, since)| format!("{what} (held {:?})", since.elapsed()))
}

/// Every registered holder, `addr -> what`. Printed beside a report whose
/// `holder=None`, so the address the waiter asked about can be compared against
/// the ones actually registered - a gate taken through a path that does not
/// register, or an address that differs by one deref, both look like "nobody
/// holds it" otherwise.
fn gate_holders_snapshot(addr: usize) -> String {
    let map = GATE_HOLDERS.lock().unwrap();
    let Some(map) = map.as_ref() else {
        return "uninitialised".to_string();
    };
    if map.is_empty() {
        return "empty".to_string();
    }
    map.iter()
        .map(|(a, (_, what, since))| format!("{a:#x}={what} ({:?})", since.elapsed()))
        .collect::<Vec<_>>()
        .join(", ")
        + &format!(" [asked {addr:#x}]")
}

fn gate_waiters(addr: usize) -> Vec<String> {
    GATE_WAITERS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&addr).cloned())
        .unwrap_or_default()
}

pub(crate) async fn lock_or_report<'a, T>(
    gate: &'a tokio::sync::Mutex<T>,
    what: &str,
) -> GateGuard<'a, T> {
    let Some(secs) = std::env::var("INF_DEADLOCK_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
    else {
        return GateGuard {
            guard: gate.lock().await,
            addr: 0,
            token: 0,
        };
    };
    let addr = gate as *const _ as usize;
    gate_waiter_enter(addr, what);
    // `abort()` cannot stop a task that has already woken from its sleep and is
    // in the middle of `eprintln!`, so the report would sometimes print "still
    // waiting after 45s" for a gate acquired at 44.9 s - a false positive is
    // worse than no report. This flag is the authoritative answer, set by the
    // waiter itself the instant the guard arrives.
    let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let report = crate::scheduler::scheduler().spawn_task({
        let what = what.to_string();
        let acquired = std::sync::Arc::clone(&acquired);
        async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            if acquired.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            // `{:#?}` forces the capture: `Display` prints "<disabled>" unless
            // `RUST_LIB_BACKTRACE` is set, and this is exactly the run where it
            // is worth having.
            common::log_error!(
                "[DEADLOCK] {what}: still waiting after {secs}s; holder={:?} holders=[{}] \
                 waiters={:?}\n{:#?}",
                gate_holder(addr),
                gate_holders_snapshot(addr),
                gate_waiters(addr),
                std::backtrace::Backtrace::force_capture()
            );
        }
    });
    let guard = gate.lock().await;
    acquired.store(true, std::sync::atomic::Ordering::Release);
    report.abort();
    gate_waiter_leave(addr, what);
    let token = gate_holder_set(addr, what);
    GateGuard { guard, addr, token }
}

/// A guard that also clears the holder registry when the lock is released.
pub(crate) struct GateGuard<'a, T> {
    guard: tokio::sync::MutexGuard<'a, T>,
    addr: usize,
    token: u64,
}

impl<T> std::ops::Deref for GateGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> std::ops::DerefMut for GateGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for GateGuard<'_, T> {
    fn drop(&mut self) {
        gate_holder_clear(self.addr, self.token);
    }
}

/// [`lock_or_report`] for an `RwLock`'s **write** half.
pub(crate) async fn lock_or_report_write<'a, T>(
    lock: &'a tokio::sync::RwLock<T>,
    what: &str,
) -> tokio::sync::RwLockWriteGuard<'a, T>
where
    T: ?Sized,
{
    let Some(secs) = std::env::var("INF_DEADLOCK_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
    else {
        return lock.write().await;
    };
    let report = crate::scheduler::scheduler().spawn_task({
        let what = what.to_string();
        async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            eprintln!(
                "[DEADLOCK] {what}: still waiting for the write lock after {secs}s\n{:#?}",
                std::backtrace::Backtrace::force_capture()
            );
        }
    });
    let guard = lock.write().await;
    report.abort();
    guard
}

/// [`lock_or_report`] for an `RwLock`'s **read** half.
pub(crate) async fn lock_or_report_read<'a, T>(
    lock: &'a tokio::sync::RwLock<T>,
    what: &str,
) -> tokio::sync::RwLockReadGuard<'a, T>
where
    T: ?Sized,
{
    let Some(secs) = std::env::var("INF_DEADLOCK_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
    else {
        return lock.read().await;
    };
    let report = crate::scheduler::scheduler().spawn_task({
        let what = what.to_string();
        async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            eprintln!(
                "[DEADLOCK] {what}: still waiting for the read lock after {secs}s\n{:#?}",
                std::backtrace::Backtrace::force_capture()
            );
        }
    });
    let guard = lock.read().await;
    report.abort();
    guard
}

/// Marks one table's bottom for the duration of its task-local scope.
pub(crate) struct HeldBottom;

impl HeldBottom {
    /// Whether the current task already holds the table's bottom gate.
    pub(crate) fn holds(table: &str) -> bool {
        BOTTOM_HELD
            .try_with(|held| held.borrow().contains(table))
            .unwrap_or(false)
    }

    /// Runs `body` as the table's bottom, marking the table for its duration.
    ///
    /// The scope is entered here and exits with the future, so an early return
    /// or a cancelled task still clears the mark - a guard's `Drop` cannot do
    /// that across an `.await`.
    pub(crate) async fn scope<F, T>(table: &str, body: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        let mut held = std::collections::HashSet::new();
        held.insert(table.to_string());
        BOTTOM_HELD.scope(std::cell::RefCell::new(held), body).await
    }

    /// Snapshot the table marks a child task must inherit. An owned task
    /// spawned from inside a bottom half runs the same logical bottom.
    pub(crate) fn capture() -> Vec<String> {
        BOTTOM_HELD
            .try_with(|held| held.borrow().iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Runs `body` with an inherited set of bottom marks.
    pub(crate) async fn scope_all<F, T>(tables: Vec<String>, body: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        BOTTOM_HELD
            .scope(std::cell::RefCell::new(tables.into_iter().collect()), body)
            .await
    }
}

tokio::task_local! {
    /// The session a statement running on this task belongs to (plan §6.1).
    /// A statement outside a session leaves it unset and sees the process-wide
    /// default database.
    ///
    /// A **task** local, not a thread local: a statement now awaits (WAL,
    /// allocator, bottom, CPU decode), so it can be resumed on a different
    /// runtime worker than the one it started on. A thread local would then
    /// read `None` mid-statement and resolve an unqualified table against the
    /// wrong database.
    pub static ACTIVE_SESSION: Option<i64>;
}

thread_local! {
    /// The session a **pool thread** is acting for.
    ///
    /// The request path keeps the session in the task-local `ACTIVE_SESSION`,
    /// but work dispatched to the CPU/blocking pools (`spawn_cpu`, `spawn_io`)
    /// runs on a thread that has no task context. `scheduler` copies the
    /// task-local into this thread-local before running such a job, so a decode
    /// that resolves `db()` still sees the statement's database.
    static POOL_SESSION: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Sets the session for the duration of `future`, as a **task local**.
///
/// The bottom half is a task now, so the session has to travel as a task-local:
/// a thread-local write before an `.await` would be lost the moment the task is
/// resumed on another worker. `POOL_SESSION` stays as the fallback for a
/// blocking-pool job (a decode), which has no task context at all.
pub(crate) async fn with_pool_session_async<F: std::future::Future>(
    session: Option<i64>,
    future: F,
) -> F::Output {
    // `ACTIVE_SESSION` is already a task local, so pinning the value there is
    // exactly what the statement's own `execute` does.
    ACTIVE_SESSION.scope(session, future).await
}

/// Sets the pool thread's session for the duration of `f`.
pub(crate) fn with_pool_session<T>(session: Option<i64>, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<i64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            POOL_SESSION.with(|c| c.set(self.0));
        }
    }
    let previous = POOL_SESSION.with(|c| c.replace(session));
    let _restore = Reset(previous);
    f()
}

/// The session the current task (or pool thread) belongs to.
pub(crate) fn active_session() -> Option<i64> {
    // Inside a task, the task-local is authoritative (it may be `None` for a
    // statement that belongs to no session). A pool thread has no task context,
    // so it falls back to the session carried across the dispatch.
    match ACTIVE_SESSION.try_with(|id| *id) {
        Ok(id) => id,
        Err(_) => POOL_SESSION.with(|c| c.get()),
    }
}

/// Runs `f` with `id` as the task's session.
///
/// A task-local scope, not a guard: tokio restores the binding when the future
/// completes (including on a panic), which is the same "the binding must not
/// outlive the statement" contract the old thread-local guard had.
pub async fn with_session_scope<T, F>(id: i64, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    ACTIVE_SESSION.scope(Some(id), f).await
}

/// Takes back the chunk-store registration when `open` fails after installing it.
///
/// The registration happens before the WAL directory is created and before
/// `TxnManager::open`, and both can fail; without this guard every `?` in
/// between would leave a store registered for a directory no engine has open -
/// and the manager behind it never drops, so the same object directory could not
/// be opened again in this process. Once the engine exists, [`Engine::drop`]
/// owns the cleanup and the guard is disarmed.
struct StoreRegistration {
    root: PathBuf,
    armed: bool,
}

impl StoreRegistration {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            armed: true,
        }
    }

    /// The constructed engine owns the cleanup from here on.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StoreRegistration {
    fn drop(&mut self) {
        if self.armed {
            storage::chunk_store::uninstall_chunk_store_for(&self.root);
        }
    }
}

/// One `MatchClause`'s search, boxed at its call site: the future is one of the
/// engine's largest (it holds a whole scan and a rerank), and inlining it into
/// the fusing loop put several copies on one stack frame.
type BoxedMatch<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Vec<Vec<Value>>, Vec<String>)>> + Send + 'a>,
>;

/// The groups `rank_features=<col>^<tag>^<weight>,…` names: the scoring
/// column's position in the schema, and the `(tag, weight)` pairs listed for it.
type RankFeatureGroups = Vec<(usize, Vec<(String, f64)>)>;

/// The arguments of [`Engine::search_text_query_tree`].
///
/// The call site is the only one, and it builds every value in one place; a
/// struct keeps the long list named instead of positional.
struct TextQueryArgs<'a> {
    table: &'a str,
    columns: &'a str,
    query: &'a str,
    topn: usize,
    delta_term: f64,
    delta_phrase: f64,
    threshold: Option<f64>,
    bm25: (f64, f64),
    /// Rows the predicate / `filter=` / `IN (…)` admit, applied before the tree
    /// ranks and truncates - the WAND path's rule.
    allowed: Option<&'a crate::engine::wand::DocFilter>,
    /// `minimum_should_match=<spec>`: a share of the parsed tree's leaf count.
    minimum_should_match: Option<&'a str>,
    /// `rank_features` groups, added to each hit's score from the tag payloads.
    rank_features: &'a RankFeatureGroups,
    operator: crate::invertedindex::search::query_builder::OperatorOption,
    naive_scan: bool,
}

/// Turns a captured catalog batch into the typed WAL command of a DDL.
type DdlTypedBuilder =
    Box<dyn FnOnce(&[(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd> + Send>;
/// Post-commit DDL work that must finish before the DDL lock is released.
type DdlAfterCommit<T> = Box<dyn FnOnce(&Engine, &T) + Send>;

impl Engine {
    /// Opens without a WAL: catalog writes are buffered behind an undo journal
    /// and survive a reopen only if a checkpoint ran after they committed.
    pub async fn open_without_wal_async(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_async(
            dir,
            EngineOptions {
                wal_enabled: false,
                ..EngineOptions::default()
            },
        )
        .await
    }

    pub async fn open_with_capacity_async(
        dir: impl AsRef<Path>,
        exchange_capacity: usize,
    ) -> Result<Self> {
        Self::open_async(
            dir,
            EngineOptions {
                exchange_capacity,
                ..EngineOptions::default()
            },
        )
        .await
    }

    /// [`Self::open_async`] with the default options.
    pub async fn open_default_async(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_async(dir, EngineOptions::default()).await
    }

    /// The synchronous open, for a caller that has no runtime to await on -
    /// the external `sqllogictest::DB` trait's `run` and a `fn main` that has
    /// not entered one yet. Everything else awaits [`Self::open_async`].
    ///
    /// It is legal only where the caller owns its thread: `block_on_runtime`
    /// asserts it is off the runtime, so a task cannot reach this by accident.
    pub fn open_blocking(dir: impl AsRef<Path>, options: EngineOptions) -> Result<Self> {
        crate::scheduler::scheduler().block_on_runtime(Self::open_async(dir, options))
    }

    /// The **synchronous** open, for a caller with no runtime to await on.
    ///
    /// Opens the engine, awaiting the startup recovery.
    ///
    /// The body the synchronous [`Self::open`] bridges; moving the
    /// awaits here is what lets a server open an engine **on the runtime** it
    /// will serve from, instead of parking a thread for the whole replay.
    pub async fn open_async(dir: impl AsRef<Path>, options: EngineOptions) -> Result<Self> {
        // The engine's runtime, created before any engine work. Every fan-out
        // below (a rebuild's tables, a segment's term batches, an HNSW build's
        // buckets) spawns on the runtime installed here, and `index::parallel`
        // has no pool of its own: a fan-out that ran first would silently
        // collapse to the calling thread. Opening the engine is the point where
        // that stops being possible.
        let _ = crate::scheduler::scheduler();
        let dir: PathBuf = dir.as_ref().to_path_buf();
        // `Config::SnapshotDir()`: snapshots live next to the data root unless
        // the caller names a directory (the CLI always does).
        let snapshot_dir = options
            .snapshot_dir
            .clone()
            .unwrap_or_else(|| dir.join("snapshot"));
        let snapshot_root = crate::snapshot::resolve_snapshot_root(&snapshot_dir).await?;
        // The catalog lives at `<dir>/catalog` by default: the path and the
        // substrate the C++ engine uses for its catalog RocksDB, so a C++ engine
        // can open the directory the port wrote. `[storage] catalog_dir` may
        // point somewhere else - the reference treats it as an independent
        // setting (`config.cppm:35`, `config_impl.cpp:402`), so a deployment
        // that mounts the catalog on its own volume keeps that layout here too.
        let catalog_dir = options
            .catalog_dir
            .clone()
            .unwrap_or_else(|| dir.join("catalog"));
        let path = catalog_dir.clone();
        let catalog_store = crate::scheduler::scheduler()
            .spawn_blocking(move || storage::open_store(&path))
            .await?;
        // A no-WAL open first undoes whatever the previous process wrote after
        // its last checkpoint, then wraps the store so this process's writes
        // are journaled too. Doing the rollback in both modes is defensive: a
        // journal can only be left behind by a no-WAL run.
        deferred_catalog::rollback_pending(catalog_store.as_ref(), &catalog_dir)?;
        let catalog_store: Arc<dyn MetaStore> = if options.wal_enabled {
            catalog_store
        } else {
            Arc::new(deferred_catalog::DeferredCatalogStore::new(
                catalog_store,
                &catalog_dir,
            ))
        };
        // The catalog **is** the reference's key space: every DDL writes the
        // C++ layout directly, and no native record exists beside it, so the
        // store holds exactly the keys a C++ engine would have written.
        let catalog = Catalog::with_store(catalog_store);
        catalog.init_key_space()?;
        // The reference keeps its data files in objects and describes them in
        // `pm|object|`; open the `data/` tree before anything reads a block.
        let persistence = match options.object_dir.as_ref() {
            Some(object_dir) => {
                let object_dir = object_dir.clone();
                let data_dir = dir.join("data");
                let store = catalog.store().clone();
                let pm = crate::scheduler::scheduler()
                    .spawn_blocking(move || {
                        storage::persistence::PersistenceManager::with_catalog(
                            store,
                            object_dir,
                            data_dir,
                            storage::persistence::DEFAULT_OBJECT_SIZE_LIMIT,
                        )
                    })
                    .await?;
                pm.restore_missing_files().await?;
                Some(Arc::new(pm))
            }
            None => None,
        };
        // `InfinityContext::instance().persistence_manager()`: once the engine
        // has a manager, **every** data file it writes is published through it
        // and every mapping is resolved through it - blocks, index chunks and
        // the full-text chunk cache alike, exactly as the reference's file
        // workers do. Without one the direct-disk store stays installed, so a
        // plain directory behaves as before.
        // Installed **for this engine's root**, not as the process default: a
        // process may hold several engines, each with its own manager and its
        // own directory, and the one opened last must not serve the earlier
        // ones' reads, writes and cleanups.
        // The registration is undone by the guard if anything below fails
        // (the WAL directory, `TxnManager::open`, the replay, the startup
        // checkpoint); once the engine is built, its `Drop` takes over.
        let mut registration = None;
        match persistence.as_ref() {
            Some(pm) => {
                storage::chunk_store::install_chunk_store_for(
                    &dir,
                    Arc::new(storage::chunk_store::PersistentChunkStore::new(
                        Arc::clone(pm),
                        &dir,
                    )),
                );
                registration = Some(StoreRegistration::new(&dir));
            }
            // A plain open never undoes a manager another open installed: one
            // engine per process makes this a no-op, and a process with several
            // (a test suite) keeps the object profile while it is in use.
            None => storage::chunk_store::install_local_chunk_store_unless_persistent(),
        }
        // The row/meta store, on the same substrate as the catalog.
        let wal_dir = dir.join("wal");
        let txn = TxnManager::open(wal_dir.join("wal.log"), catalog.store().clone())
            .await?
            .with_catalog_store(catalog.store().clone());
        let engine = Engine {
            inner: Arc::new(EngineInner {
                deferred_imports: Default::default(),
                storage: Storage {
                    catalog,
                    flush_lock: Default::default(),
                    checkpoint_lock: tokio::sync::Mutex::new(()),
                    derived_dump_locks: Default::default(),
                    dumps_in_flight: Default::default(),
                    // The subsystems are built above, so the storage is writable
                    // the moment it exists: the reference's standalone/leader
                    // startup path reaches `kWritable` in `AdminToWriter` before
                    // it serves a request, and every caller of `open` expects to
                    // write. `set_storage_mode` moves it elsewhere.
                    mode: Mutex::new(StorageMode::Writable),
                },
                txn,
                context: Context {
                    block_maps: Mutex::new(BlockMapCache::new()),
                    buffer_budget: std::sync::atomic::AtomicUsize::new(8 * 1024 * 1024 * 1024),
                    block_map_hits: std::sync::atomic::AtomicU64::new(0),
                    block_map_misses: std::sync::atomic::AtomicU64::new(0),
                    config: Mutex::new(HashMap::new()),
                    unsealed_reclaim_lock: tokio::sync::Mutex::new(()),
                    #[cfg(test)]
                    dump_probe: Mutex::new(None),
                    memindex_total: std::sync::atomic::AtomicUsize::new(0),
                    memindex_capacity: std::sync::atomic::AtomicUsize::new(64 * 1024),
                    flush_dumps_mem_index: std::sync::atomic::AtomicBool::new(false),
                    unsealed_backoff_until: std::sync::atomic::AtomicU64::new(0),
                    unsealed_reclaim_requested: std::sync::atomic::AtomicBool::new(false),
                    checkpoints_completed: std::sync::atomic::AtomicU64::new(0),
                    recall: std::sync::Mutex::new(std::collections::HashMap::new()),
                    object_store: Mutex::new(None),
                    hnsw_budget: std::sync::atomic::AtomicUsize::new(8 * 1024 * 1024 * 1024),
                    spann_stats: Mutex::new(std::collections::HashMap::new()),
                    // 8, not the reference's 6: this is the **same** number the
                    // checkpoint uses as a segment's layer cap, so the value
                    // `SHOW INDEX` prints is the one that decides a rebuild.
                    max_open_chunks_per_index: std::sync::atomic::AtomicUsize::new(8),
                    plaid_chunk_target_rows: std::sync::atomic::AtomicUsize::new(
                        crate::blocks::index_chunk::PLAID_CHUNK_TARGET_ROWS,
                    ),
                    memory_limit: std::sync::atomic::AtomicU64::new(0),
                    memory_checked_at: std::sync::atomic::AtomicU64::new(0),
                    memory_pressure_level: std::sync::atomic::AtomicU8::new(0),
                    memory_ceiling_generation: std::sync::atomic::AtomicU64::new(0),
                    memory_reclaim_passes: std::sync::atomic::AtomicU64::new(0),
                    memory_reclaimed_bytes: std::sync::atomic::AtomicU64::new(0),
                    spann_async_build: std::sync::atomic::AtomicBool::new(false),
                    spann_page_budget: std::sync::atomic::AtomicUsize::new(Self::SPANN_PAGE_BUDGET),
                    spann_dirty_budget: std::sync::atomic::AtomicUsize::new(
                        Self::SPANN_DIRTY_BUDGET,
                    ),
                    pending_budget: std::sync::atomic::AtomicUsize::new(512 * 1024 * 1024),
                    index_builder_gates: Mutex::new(Default::default()),
                    query_count: std::sync::atomic::AtomicU64::new(0),
                    connected_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs().to_string())
                        .unwrap_or_default(),
                    last_cleanup_ts: std::sync::atomic::AtomicU64::new(0),
                },
                dir,
                snapshot_dir,
                snapshot_root,
                persistence,
                index_epoch: std::sync::atomic::AtomicU64::new(0),
                mirrored_ts: std::sync::atomic::AtomicU64::new(0),
                active_reads: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
                patch_replay_floors: Mutex::new(HashMap::new()),
                patch_row_revisions: Mutex::new(HashMap::new()),
                patch_io_locks: Mutex::new(HashMap::new()),
                multivector_codebooks: Mutex::new(HashMap::new()),
                multivector_codebook_locks: Mutex::new(HashMap::new()),
                result_cache: Mutex::new(HashMap::new()),
                plan_cache: Arc::new(planner::result_cache::SharedCache::new()),
                current_db: Mutex::new("default_db".to_string()),
                sessions: Mutex::new(HashMap::new()),
                tables: Arc::new(Mutex::new(HashMap::new())),
                ddl_lock: Arc::new(tokio::sync::Mutex::new(())),
                table_ddl_locks: Mutex::new(HashMap::new()),
                bg_processor: Mutex::new(None),
                write_admission: Arc::new(tokio::sync::RwLock::new(())),
                shutdown_requested: tokio::sync::watch::Sender::new(false),
                trigger_tasks: std::sync::Mutex::new(Vec::new()),
                spann_builds_inflight: Mutex::new(std::collections::HashSet::new()),
                batch_locks: Mutex::new(HashMap::new()),
                import_gates: Mutex::new(HashMap::new()),
                bottom_gates: Mutex::new(HashMap::new()),
                bottom_queues: Mutex::new(BottomQueues::default()),
                allocator: Mutex::new(None),
                allocator_jobs: std::sync::atomic::AtomicUsize::new(0),
                batches_since_trim: std::sync::atomic::AtomicUsize::new(0),
                cpu_sample: Mutex::new(None),
                queries: Mutex::new(diagnostics::QueryRegistry::default()),
                profile_enabled: std::sync::atomic::AtomicBool::new(false),
                #[cfg(feature = "testing")]
                armed_panic: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                force_typed_wal_failure: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                fail_insert_after_publish: std::sync::atomic::AtomicUsize::new(0),
            }),
            self_weak: Arc::new(Mutex::new(std::sync::Weak::new())),
        };
        // The catalog records first: the reference keeps its catalog store
        // log-less and recovers every committed DDL and every segment/chunk
        // record by replaying the typed WAL command, so a directory that was
        // killed before its next checkpoint still has its schema. Replaying
        // before the blocks matters - the block recovery walks the tables.
        // A no-WAL engine's durable state is the last checkpoint: the catalog
        // journal above already undid everything written after it, and letting
        // the log put those DDLs and rows back would contradict the mode (the
        // reference replays only records up to its last checkpoint ts).
        let wal_enabled = options.wal_enabled;
        // `INFINITY_PROFILE_OPEN=1`: the phases of an open, which is the cost a
        // host pays per process (the embedded engine opens on every command).
        // The same shape as `INFINITY_PROFILE_IMPORT` in the CLI.
        let profile = std::env::var_os("INFINITY_PROFILE_OPEN").is_some();
        let open_start = std::time::Instant::now();
        let mut phase = std::time::Instant::now();
        let mut mark = |name: &str| {
            if profile {
                eprintln!("open {name}: {:?}", phase.elapsed());
            }
            phase = std::time::Instant::now();
        };
        let applied = engine.txn.applied_ts().await?;
        mark("applied_ts");
        // What the recovery actually did, reported once below. A restart used to
        // log nothing about it: `INFINITY_PROFILE_OPEN` timed the phases, but the
        // numbers - how many commands, how many rows, how many segments - were
        // nowhere, so "the row count is wrong after a kill -9" could only be
        // investigated by reproducing it.
        let mut replayed_commands = 0usize;
        let mut stamps = import::BlockStamps::default();
        if wal_enabled {
            // The async replay: a replayed restore awaits the DDL turn and an
            // index publish awaits its chunk write, so the loop is a future.
            // The handler borrows `engine` immutably while `replay_commands`
            // borrows `engine.txn` - two disjoint immutable borrows, which is
            // why this needs no clone of the engine.
            // COPY publishes its own blocks before its WAL append. Even a
            // create stamp with no matching frame can therefore be an import.
            // Identify ordinary appends and compactions in the retained log,
            // including records below a catalog-only startup checkpoint.
            engine
                .txn
                .replay_commands(0, async |cmd: &storage::WalCmd, ts| {
                    stamps.record(cmd, ts);
                    if ts > applied {
                        crate::wal_bridge::replay_async(&engine, cmd, ts).await?;
                        replayed_commands += 1;
                    }
                    Ok(())
                })
                .await?;
            engine.recover_import_staging(applied, &stamps).await?;
            // A replayed restore builds the indexes it restores, which fills the
            // table's analyzer maps from the catalog as the log stood then. A
            // `CREATE INDEX` or `DROP INDEX` replayed after it writes only the
            // catalog, so the maps kept the restored indexes: after the restore
            // and a `DROP INDEX` of the column's regular index, a query was
            // analyzed with the dropped index's analyzer.
            engine.reload_all_analyzers();
        }
        mark("replay_commands");
        // The blocks next, then the WAL's rows on top: what the files carry is
        // already applied, so the replay starts above the newest timestamp they
        // hold (the reference's checkpoint record gives it the same floor).
        // Per table: a block's `create` says which appends *that table's* files
        // already hold. One global floor was too high - the fastest table's
        // checkpoint raised it above another table's rows that were still only
        // in the append buffer, and the replay then skipped their tail
        // (`ix_08: 238 rows after restart, expected 325`).
        let (floors, floor_ids) =
            engine.replay_block_floors_with_ids(|id, ts| stamps.mirrored(id, ts))?;
        drop(stamps);
        mark("recover_blocks");
        // Two floors, because the two halves of a commit reach the disk in
        // sequence: the KV batch is written first, the block in `CommitBottom`
        // after. A record above `applied` (the newest checkpoint frame) still
        // has KV work to do; a record above its table's floor still has to reach
        // a block.
        let mut restored_rows = 0usize;
        let mut restored_deletes = 0usize;
        if wal_enabled {
            let mut replayed_appends = Vec::new();
            let mut replayed_deletes = Vec::new();
            let mut replayed_patches = Vec::new();
            engine
                .txn
                .recover_into_floors_with_ids(
                    applied,
                    &floors,
                    &floor_ids,
                    &mut replayed_appends,
                    &mut replayed_deletes,
                    &mut replayed_patches,
                )
                .await?;
            restored_rows = replayed_appends.iter().map(|a| a.rows.len()).sum();
            restored_deletes = replayed_deletes.iter().map(|d| d.row_ids.len()).sum();
            engine.apply_replayed_rows(replayed_appends, replayed_deletes, replayed_patches)?;
        }
        mark("recover_into");
        // The floor map carries one entry per table plus the `""` global, which
        // is a fallback and not a table.
        let floor_tables = floors.len() - usize::from(floors.contains_key(""));
        let mut mapped_tables = 0usize;
        let mut mapped_segments = 0usize;
        // `MetaTableObject::RestoreTableCache`: the allocator has no memory of
        // its own across a restart. The segment map, and the row id to continue
        // from, come from the catalog's segment/block layer and the blocks'
        // `version` files (`GetSegmentRowCount` / `GetCurrentSegmentRowCount`).
        // Without this the first checkpoint of the new process mirrors only the
        // segments written since the restart, and the block mirror deletes the
        // directories of the segments it did not produce - which is how a
        // replayed import lost the rows of every earlier segment.
        for meta in engine.storage.catalog.list_tables().unwrap_or_default() {
            let key = engine.table_key(&meta.name);
            let counts = engine.block_segment_row_counts(&key);
            // The rows the replay put back sit **above** the rows the files
            // hold, and the map has to cover them: it is what the mirror sizes
            // each block's window from, so a map that stops at the on-disk
            // extent left every replayed row in the append buffer while the
            // checkpoint still raised the floor `CLEANUP` prunes the WAL by -
            // and the next restart found only the rows the files had.
            let buffered = engine.buffered_segment_extents(&meta.name);
            let next = engine.next_row_seq(&key).unwrap_or(0);
            let mut tables = engine.tables.lock().unwrap();
            let entry = tables.entry(key).or_default();
            for (id, rows) in counts.into_iter().chain(buffered) {
                let segment = entry
                    .segments
                    .entry(id)
                    .or_insert(SegmentEntry { id, rows: 0 });
                segment.rows = segment.rows.max(rows.min(u32::MAX as u64) as u32);
            }
            if next > 0 {
                entry.row_counter = Some(((next >> 32) as u32, (next & 0xffff_ffff) as u32, false));
            }
            entry.write_batches = entry.segments.len();
            mapped_tables += 1;
            mapped_segments += entry.segments.len();
        }
        mark("segment_map");
        let mut engine = engine;
        engine.invalidate_index_caches(None);
        let mut facts = crate::engine::index_build::SecondaryFactsCache::default();
        for index in engine.storage.catalog.list_indexes()? {
            (engine, facts) = crate::scheduler::scheduler()
                .spawn_blocking(move || {
                    engine.rebuild_index_with_facts(&index, Some(&mut facts))?;
                    Ok::<_, Error>((engine, facts))
                })
                .await?;
        }
        mark("rebuild_indexes");
        // The one line a restart should have: what it took from the WAL, what it
        // put back, and how much of the catalog it had to map to do it.
        //
        // Gated on the replay having done **something**: an open on an empty
        // directory, or on one a clean shutdown left checkpointed, has nothing to
        // report and stays silent - the same rule the per-index lines in
        // `recover_mem_index` follow.
        if replayed_commands > 0 || restored_rows > 0 || restored_deletes > 0 {
            common::log_info!(
                "recovery: replayed {replayed_commands} WAL command(s) above ts {applied}, \
                 restored {restored_rows} row(s) and {restored_deletes} delete(s) over \
                 {floor_tables} table floor(s); {mapped_tables} table(s) / {mapped_segments} \
                 segment(s) mapped, {:?} so far",
                open_start.elapsed()
            );
        }
        // `Storage::Init` finishes with two write transactions: the startup
        // checkpoint and (on a directory that has no system timestamp yet) the
        // creation of `default_db`. Both spend a timestamp, and a directory the
        // reference wrote carries their commit ts in the WAL and in the catalog
        // keys, so skipping them would shift every later timestamp by two.
        //
        // The checkpoint is a real one: `NewTxn::Checkpoint` flushes the KV
        // before it writes the frame, so everything the replay just put back
        // (DDL, segment marks, chunk records) is in an SST by the time the frame
        // claims it. Without the flush the next crash would lose those records
        // and the frame would hide the WAL entries that recreate them.
        // Through the transaction manager, not the store alone: the flush also
        // records how far the SST goes (`synced`), which is what a WAL-only
        // checkpoint frame is allowed to claim. The whole startup checkpoint
        // runs in one owned task so cancelling the open future cannot drop the
        // standalone frame's finalization while its detached WAL append runs.
        engine
            .run_admitted(|engine| {
                Box::pin(async move {
                    engine.txn.flush().await?;
                    engine.txn.append_checkpoint_flushed().await?;
                    // The frame is appended unsynced (the commit path syncs in
                    // batches, as NewFlush does); the startup checkpoint is its
                    // own batch, so sync it here. Without this a directory whose
                    // only frame is this one would reopen at an older position -
                    // or not at all once that segment is pruned - after a power
                    // loss.
                    engine.txn.sync_wal().await?;
                    Ok(())
                })
            })
            .await?;
        mark("startup_checkpoint");
        if !engine.storage.catalog.has_database_record("default_db")? {
            engine
                .ddl_commit_typed(
                    TxnOp::CreateDatabase {
                        db: "default_db".to_string(),
                    },
                    || engine.storage.catalog.create_database("default_db", false),
                    |batch| {
                        crate::wal_bridge::create_database_command_from_batch(batch, "default_db")
                    },
                )
                .await?;
        }
        // The reference stamps `db_id`/`table_id` into every row command; a
        // directory opened here has to name its tables the same way.
        for meta in engine.storage.catalog.list_tables().unwrap_or_default() {
            engine.register_table_ids(&meta);
        }
        // `NewTxn::RecoverMemIndex`: a checkpoint does not dump a memory index,
        // so the rows its chunks do not cover are re-indexed into the tail
        // here, once the blocks, the WAL and the segment map are all in place.
        engine.recover_mem_index_parallel().await?;
        // The in-memory indexes were just rebuilt; the quota reads this total.
        engine.recompute_memindex_total();
        mark("recover_mem_index");
        if profile {
            common::log_info!("open total: {:?}", open_start.elapsed());
        }
        // The engine is complete: its `Drop` releases the registration, and the
        // guard must not undo it under a live engine.
        if let Some(registration) = registration.as_mut() {
            registration.disarm();
        }
        Ok(engine)
    }

    /// Best-effort database id for a (possibly qualified) table name.
    ///
    /// The catalog tracks table ids but not database ids, so the id is the
    /// database's position in the catalog's listing (`default_db` first), made
    /// 1-based to match the reference: `default_db` is `db_1`, the first user
    /// database `db_2`, and so on. Unqualified names resolve against
    /// `default_db`.
    pub(crate) fn database_id_of(&self, table: &str) -> u64 {
        let db = if table.contains('.') {
            table.split('.').next().unwrap_or("default_db")
        } else {
            "default_db"
        };
        self.database_id(db)
    }

    /// The C++ database id of `db`: its 1-based position in the catalog's
    /// listing (`default_db` first).
    pub fn database_id(&self, db: &str) -> u64 {
        // The record carries the id `CREATE DATABASE` handed out
        // (`next_database_id_ + 1`), which is what names `db_{id}`.
        if let Ok(Some(id)) = self.storage.catalog.database_id_of_name(db) {
            return id;
        }
        // A database implied but not recorded (`default_db` on a directory that
        // predates its record) falls back to its position.
        self.storage
            .catalog
            .list_databases()
            .unwrap_or_default()
            .iter()
            .position(|d| d == db)
            .map(|p| p as u64 + 1)
            .unwrap_or(1)
    }

    /// Folds a batch's memory growth into the ledger the memory governor reads.
    ///
    /// **This does not drain and does not request a drain.** Draining here would
    /// take other tables' bottom gates from inside its own table's bottom half
    /// (the cross-table cycle the block drain documents) and would put a block
    /// write plus an index dump on the statement's latency. Whether to reclaim
    /// is `reclaim_memory`'s decision, taken from the process's own watermarks
    /// once per tick; a write only has to make sure the ledger it reads is
    /// current.
    ///
    /// `table` names the table whose charge changed (the per-row call); `None`
    /// asks for a full recompute (an explicit check).
    pub(crate) fn enforce_unsealed_memory_quota(&self, table: Option<&str>) {
        // A write in flight owns its indexes until it commits: the
        // reference's `NewTxn::Import` never reaches the tracer (`PopulateIndex`
        // is the only thing that dumps, once per index per segment, at the
        // end). Firing the waterlines from the staging loop split the chunks at
        // batch boundaries - see `TableEntry::staging_imports`.
        if table.is_some_and(|table| self.has_staging_import(table)) {
            return;
        }
        // Fold in what changed: one table when the caller names it (O(that
        // table's indexes)), everything for an explicit check. The ledger has to
        // be current before the next tick decides, and only this call site knows
        // which table moved.
        match table {
            Some(table) => self.refresh_memindex_charge(table),
            None => {
                self.recompute_memindex_total();
            }
        }
    }

    /// The quota check for a table whose rows just grew.
    ///
    /// [`Self::enforce_unsealed_memory_quota`] is driven by the **index** write path,
    /// so a table with no index never reached it - and that is exactly the table
    /// whose append buffer grows unbounded. This runs at the end of a commit
    /// instead and raises the same flag.
    pub(crate) fn enforce_quota_after_append(&self, table: &str) {
        self.enforce_unsealed_memory_quota(Some(table));
    }

    /// Whether an `IMPORT` is currently staging rows into `table`.
    ///
    /// While it is, the append path's dump triggers (the row capacity and the
    /// memory quota) stay off: the reference's `NewTxn::Import` never reaches
    /// them, and letting them fire cut an index's chunks at whatever batch
    /// boundary the reader had reached. `populate_import_indexes` writes the
    /// chunks once, inside the transaction, as `PopulateIndex` does.
    pub(crate) fn has_staging_import(&self, table: &str) -> bool {
        self.tables
            .lock()
            .unwrap()
            .get(&self.table_key(table))
            .is_some_and(|entry| entry.has_staging_import())
    }

    /// Records one sampled query's recall (`SPANN_DESIGN.md` §11.3 item 4).
    ///
    /// The exact answer is computed by the *same* scoring code with the candidate
    /// set removed, over the warm vector cache: no metric arithmetic is
    /// duplicated, and the sample never decodes the table. A query that is not
    /// scoring from the cache (cold cache, or a filtered query, which has none)
    /// is skipped instead of paying for a full decode - the monitor is a
    /// sampler, not a reason to make one query O(table).
    ///
    /// The monitor's lock is only held across the sample decision and the
    /// update, never across the exact pass: that pass can take milliseconds, and
    /// holding the map would serialise every other index's queries behind it.
    #[allow(clippy::too_many_arguments)]
    async fn observe_recall(
        &self,
        key: &crate::engine::recall::RecallKey,
        scan: knn_scan::PhysicalKnnScan<'_>,
        keep: &(dyn Fn(&[Value]) -> bool + Sync),
        bmp_scores: &HashMap<usize, f64>,
        mv_scores: &HashMap<usize, f64>,
        scored: &[(usize, f64, f64)],
        elapsed: std::time::Duration,
    ) {
        if scored.is_empty() {
            return;
        }
        {
            let mut monitors = self.context.recall.lock().unwrap();
            let Some(monitor) = monitors.get_mut(key) else {
                return;
            };
            if !monitor.sample() {
                return;
            }
        }
        let exact_scan = knn_scan::PhysicalKnnScan {
            vector_candidates: None,
            ..scan
        };
        let Ok(state) = exact_scan.execute(keep, bmp_scores, mv_scores).await else {
            return;
        };
        let exact = exact_scan.finish(state).scored;
        if exact.is_empty() {
            return;
        }
        let wanted: std::collections::HashSet<usize> =
            exact.iter().map(|(seq, _, _)| *seq).collect();
        let found = scored
            .iter()
            .filter(|(seq, _, _)| wanted.contains(seq))
            .count();
        let est = found as f32 / wanted.len() as f32;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(monitor) = self.context.recall.lock().unwrap().get_mut(key) {
            let _ = monitor.observe(now, est, elapsed.as_secs_f32() * 1000.0);
        }
    }

    /// The rows an indexed predicate names, for the columnar select.
    ///
    /// `col = v` probes the key (memory tail + sealed chunks); a conjunction of
    /// bounds on one column becomes one range read; an `AND` of two predicates on
    /// different columns intersects their row sets, so `lang = ? AND kind = ?`
    /// narrows through both indexes instead of neither. `None` means no part of
    /// the predicate is answerable (or the index cannot order the key, a hashed
    /// varchar), and the caller scans the table instead.
    ///
    /// The set is a **narrowing hint**: a conjunct no index answers is left out,
    /// so the caller still evaluates the whole predicate over the rows it reads.
    ///
    /// The bounded comparisons are widened to inclusive intervals (`>` becomes
    /// `>=`), which only ever admits more rows, never fewer - the same reason the
    /// residual predicate is never skipped.
    pub(crate) fn indexed_predicate_rows(
        &self,
        table: &str,
        schema: &[String],
        expr: &Expr,
    ) -> Option<Vec<u64>> {
        self.indexed_rows(table, schema, expr).0
    }

    /// The rows an indexed predicate names, only when the index answers the
    /// **whole** predicate.
    ///
    /// This is the form a caller may trust on its own - a search's candidate
    /// mask, which nothing re-checks afterwards. A partially answered predicate
    /// returns `None` even when [`Self::indexed_predicate_rows`] could narrow it.
    pub(crate) fn indexed_predicate_exact_rows(
        &self,
        table: &str,
        schema: &[String],
        expr: &Expr,
    ) -> Option<Vec<u64>> {
        let (rows, complete) = self.indexed_rows(table, schema, expr);
        if complete {
            rows
        } else {
            None
        }
    }

    /// One `col <op> literal` from the index: the rows, and whether that set is
    /// the comparison's own answer.
    fn indexed_axis_rows(
        &self,
        table: &str,
        schema: &[String],
        pos: usize,
        op: parser::CmpOp,
        value: &Value,
    ) -> (Option<Vec<u64>>, bool) {
        let Some(column) = schema.get(pos) else {
            return (None, false);
        };
        let (open_lo, open_hi) = self.open_ends(table, column);
        // An inclusive bound is the key's own answer; an exclusive one is
        // widened to `>=`/`<=`, so the row on the bound is admitted too and the
        // predicate has to be re-evaluated.
        let (rows, exclusive) = match op {
            parser::CmpOp::Eq => (
                self.index_lookup(table, column, &value_to_literal(value.clone())),
                false,
            ),
            parser::CmpOp::Ge | parser::CmpOp::Gt => (
                self.index_range_lookup(table, column, &[(value.clone(), open_hi)]),
                op == parser::CmpOp::Gt,
            ),
            parser::CmpOp::Le | parser::CmpOp::Lt => (
                self.index_range_lookup(table, column, &[(open_lo, value.clone())]),
                op == parser::CmpOp::Lt,
            ),
            _ => return (None, false),
        };
        // A float lookup is widened (`float_key_range`), so it is never the
        // comparison's own answer.
        let complete = rows.is_some() && !exclusive && !self.float_secondary_index(table, column);
        (rows, complete)
    }

    /// The open ends of a range read of `column`'s index: the infinities for a
    /// float index, where `i64::MIN`/`i64::MAX` are values a row can hold,
    /// and the `i64` limits otherwise.
    fn open_ends(&self, table: &str, column: &str) -> (Value, Value) {
        if self.float_secondary_index(table, column) {
            (Value::Float(f64::NEG_INFINITY), Value::Float(f64::INFINITY))
        } else {
            (Value::Int(i64::MIN), Value::Int(i64::MAX))
        }
    }

    /// `(rows, complete)` for one predicate tree.
    ///
    /// `complete` says the row set *is* the predicate's answer rather than a
    /// superset of it.
    fn indexed_rows(
        &self,
        table: &str,
        schema: &[String],
        expr: &Expr,
    ) -> (Option<Vec<u64>>, bool) {
        // `col <op> literal`; a literal on the left is left to the scan.
        fn axis(expr: &Expr) -> Option<(usize, parser::CmpOp, &Value)> {
            match expr {
                Expr::Cmp(a, op, b) => match (&**a, &**b) {
                    (Expr::Column(pos), Expr::Literal(value)) => Some((*pos, *op, value)),
                    _ => None,
                },
                _ => None,
            }
        }
        if let Some((pos, op, value)) = axis(expr) {
            return self.indexed_axis_rows(table, schema, pos, op, value);
        }
        // `a >= lo AND a < hi` (either order, either bound): one interval read
        // instead of two, and exact when both bounds were inclusive.
        if let Expr::And(left, right) = expr {
            if let (Some((lpos, lop, lvalue)), Some((rpos, rop, rvalue))) =
                (axis(left), axis(right))
            {
                if lpos == rpos {
                    if let Some(column) = schema.get(lpos) {
                        let (mut lo, mut hi) = self.open_ends(table, column);
                        let mut exclusive = false;
                        for (op, value) in [(lop, lvalue), (rop, rvalue)] {
                            match op {
                                parser::CmpOp::Gt | parser::CmpOp::Ge => {
                                    exclusive |= op == parser::CmpOp::Gt;
                                    lo = value.clone();
                                }
                                parser::CmpOp::Lt | parser::CmpOp::Le => {
                                    exclusive |= op == parser::CmpOp::Lt;
                                    hi = value.clone();
                                }
                                parser::CmpOp::Eq => {
                                    lo = value.clone();
                                    hi = value.clone();
                                }
                                _ => {
                                    exclusive = true;
                                }
                            }
                        }
                        let rows = self.index_range_lookup(table, column, &[(lo, hi)]);
                        let complete = rows.is_some()
                            && !exclusive
                            && !self.float_secondary_index(table, column);
                        return (rows, complete);
                    }
                }
            }
            // Two conjuncts that answer on their own columns: intersect. The
            // result is exact only when both were - the other conjunct was not
            // checked against these rows.
            let (left_rows, left_complete) = self.indexed_rows(table, schema, left);
            let (right_rows, right_complete) = self.indexed_rows(table, schema, right);
            return match (left_rows, right_rows) {
                (Some(mut a), Some(mut b)) => {
                    // Both lookups already return ascending ids; the sort is the
                    // guard that keeps a future caller from turning this
                    // intersection into a silent row filter.
                    b.sort_unstable();
                    a.retain(|seq| b.binary_search(seq).is_ok());
                    (Some(a), left_complete && right_complete)
                }
                (Some(a), None) => (Some(a), false),
                (None, Some(b)) => (Some(b), false),
                (None, None) => (None, false),
            };
        }
        (None, false)
    }

    /// The row ids `filters` admit, when every one of them is answerable from a
    /// secondary index alone.
    ///
    /// Nothing re-checks a search's candidate mask, so a partially answered
    /// filter cannot be used: `None` means "decode the rows" (the caller's
    /// columnar or row path), which is exact by construction.
    pub(crate) fn indexed_filter_rows(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Option<std::collections::HashSet<u64>> {
        let schema = self.table_schema(table).ok()?;
        let mut out: Option<std::collections::HashSet<u64>> = None;
        for filter in filters {
            let ids = self.indexed_predicate_exact_rows(table, &schema, filter)?;
            let set: std::collections::HashSet<u64> = ids.into_iter().collect();
            out = Some(match out {
                None => set,
                Some(prev) => prev.intersection(&set).copied().collect(),
            });
        }
        out
    }

    /// Decodes `ids` from `table`, reading only the `wanted` schema column
    /// indices (leaving other slots as `Value::Null` so positions stay aligned
    /// with the table schema).
    pub(crate) fn fetch_rows_by_ids_wanted(
        &self,
        table: &str,
        ids: &[u64],
        wanted: Option<&[usize]>,
    ) -> Result<Vec<Vec<Value>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(cols) = wanted {
            if let Ok(mut cursor) = self.block_cursor(table) {
                let pairs = cursor.rows_wanted_cols(ids, Some(cols))?;
                if pairs.len() == ids.len()
                    && pairs
                        .iter()
                        .zip(ids.iter())
                        .all(|((seq, _), id)| *seq == *id as usize)
                {
                    return Ok(pairs.into_iter().map(|(_, row)| row).collect());
                }
                let mut by_id: HashMap<usize, Vec<Value>> = pairs.into_iter().collect();
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(row) = by_id.get(&(*id as usize)) {
                        out.push(row.clone());
                    }
                }
                let _ = &mut by_id;
                return Ok(out);
            }
        }
        let defaults = self.table_defaults(table).unwrap_or_default();
        let types = self.column_types(table).unwrap_or_default();
        let mut rows = Vec::new();
        for (_, v) in self.row_texts(table, ids)? {
            rows.push(self.parse_stored_row(table, &defaults, &types, &v)?);
        }
        Ok(rows)
    }

    /// The session's current database.
    pub(crate) fn db(&self) -> String {
        // A statement that belongs to a session sees that session's database;
        // everything else (a test, a background task) sees the default.
        if let Some(id) = active_session() {
            if let Some(db) = self.sessions.lock().unwrap().get(&id) {
                return db.clone();
            }
        }
        self.current_db.lock().unwrap().clone()
    }

    /// Registers a session, with the database it starts in.
    pub fn open_session(&self, db: impl Into<String>) -> i64 {
        static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.sessions.lock().unwrap().insert(id, db.into());
        id
    }

    /// Opens a session scoped to a live database, using the exact catalog name.
    /// The built-in database is also available on directories without its record.
    pub async fn open_session_on_database(
        self: &Arc<Self>,
        database: String,
    ) -> Result<Option<i64>> {
        if database != "default_db" {
            let engine = Arc::clone(self);
            let name = database.clone();
            // The catalog uses a synchronous RocksDB lookup. Register the session
            // after awaiting it so a cancelled startup cannot leave a registration.
            let exists = crate::scheduler::scheduler()
                .spawn_blocking(move || engine.storage.catalog.has_database_record(&name))
                .await?;
            if !exists {
                return Ok(None);
            }
        }
        Ok(Some(self.open_session(database)))
    }

    /// Drops a session. `false` when the id was never registered (or already
    /// dropped), which the server reports as `SessionNotFound`.
    pub fn close_session(&self, id: i64) -> bool {
        self.sessions.lock().unwrap().remove(&id).is_some()
    }

    /// The database `id` is in, or `None` for an unknown session.
    pub fn session_db(&self, id: i64) -> Option<String> {
        self.sessions.lock().unwrap().get(&id).cloned()
    }

    /// Runs one statement for `id`, so `USE` and unqualified table names see
    /// that session's database instead of the process-wide default.
    pub async fn execute_in_session(&self, id: i64, sql: &str) -> Result<Vec<QueryResult>> {
        if self.session_db(id).is_none() {
            return Err(Error::NotFound(format!("session {id}")));
        }
        self.with_session_async(id, self.execute(sql)).await
    }

    /// Runs `f` with `id` as the active session.
    ///
    /// This is the scope the wire layer needs once a statement can run on any
    /// pool thread: everything inside `f` — not only `execute`, but the
    /// catalog lookups and helper calls it makes — sees that session's
    /// database, and the previous binding is restored afterwards.
    pub fn with_session<T>(&self, id: i64, f: impl FnOnce() -> T) -> T {
        // The scope restores the binding when it completes, panic included, so
        // a failed statement cannot leave its session on a reused task.
        ACTIVE_SESSION.sync_scope(Some(id), f)
    }

    /// The form the wire handler awaits: the scope wraps the whole statement,
    /// across its suspensions.
    pub async fn with_session_async<T, F>(&self, id: i64, f: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        with_session_scope(id, f).await
    }

    /// True when at least one index (secondary / fulltext / vector / sparse /
    /// multi-vector) is maintained in memory. An insert into a table with none
    /// skips the per-row index hook entirely.
    pub(crate) fn any_in_memory_index(&self) -> bool {
        self.tables.lock().unwrap().values().any(|e| {
            !e.text.is_empty()
                || !e.hnsw_mem.is_empty()
                || !e.secondary.indexes.is_empty()
                || !e.ivf_mem.is_empty()
                || !e.mv.is_empty()
                || !e.sparse.is_empty()
        })
    }

    /// Whether **this table** holds an index the insert hook maintains.
    ///
    /// The hook used to ask whether *any* table had one, so a table with no
    /// index took the indexed path too and - while that path was one appender
    /// thread - queued behind every other table.
    pub(crate) fn table_has_memory_index(&self, table: &str) -> bool {
        let key = self.table_key(table);
        self.tables.lock().unwrap().get(&key).is_some_and(|entry| {
            !entry.text.is_empty()
                || !entry.hnsw_mem.is_empty()
                || !entry.secondary.indexes.is_empty()
                || !entry.ivf_mem.is_empty()
                || !entry.mv.is_empty()
                || !entry.sparse.is_empty()
        })
    }

    /// True when `table` has an index declaration. Consulted together with
    /// [`Self::any_in_memory_index`] so the per-row hook runs whenever any
    /// index state could need it.
    pub(crate) fn has_index_declaration(&self, table: &str) -> bool {
        self.storage
            .catalog
            .indexes_of_table(table)
            .map(|is| !is.is_empty())
            .unwrap_or(true)
    }

    /// Drops the decoded-row cache; every mutation that rewrites or removes
    /// rows calls it before the next scan.
    /// The engine as an owned handle, when it lives in an `Arc`.
    ///
    /// `Weak::upgrade` fails for an engine created without an `Arc`; callers
    /// then fall back to running the work on their own thread.
    pub fn engine_handle(&self) -> Option<Arc<Engine>> {
        let inner = self.self_weak.lock().unwrap().upgrade()?;
        Some(Arc::new(Engine {
            inner,
            self_weak: Arc::clone(&self.self_weak),
        }))
    }

    /// Records the engine's own handle so it can be handed to worker threads
    /// (`BottomExecutor`, `MemIndexAppender`, `TxnAllocator`).
    pub fn install_engine_handle(self: &Arc<Self>) {
        *self.self_weak.lock().unwrap() = Arc::downgrade(&self.inner);
    }

    /// Runs bottom halves on the shared blocking pool (`Engine::submit_bottom`).
    pub(crate) fn attach_bottom_pool(self: &Arc<Self>) {
        self.install_engine_handle();
        self.bottom_queues.lock().unwrap().attached = true;
    }

    /// Whether bottoms run on the shared pool rather than inline.
    pub(crate) fn bottom_pool_attached(&self) -> bool {
        self.bottom_queues.lock().unwrap().attached
    }

    /// Queues a bottom-half job on its table's FIFO.
    ///
    /// Returns `false` when no pool is attached (the caller then runs the job
    /// inline). One job per table is in flight; the drain loop runs the next
    /// queued job when the previous one finishes, so a table's bottoms keep
    /// their commit order without bounding the *number* of tables that can be
    /// in flight (the reference's `crc32(table_id) % n` routing does).
    pub(crate) async fn submit_bottom(&self, task: Arc<BottomWork>) -> bool {
        let Some(engine) = self.engine_handle() else {
            return false;
        };
        let table = task.table_id.clone();
        {
            let mut queues = self.bottom_queues.lock().unwrap();
            if !queues.attached {
                return false;
            }
            queues
                .pending
                .entry(table.clone())
                .or_default()
                .push_back(task);
            if !queues.running.insert(table.clone()) {
                return true; // a job of this table is already draining
            }
        }
        // One **task** per burst: it drains this table's queue and returns, so
        // an idle table costs a future, not a pool thread. A bottom half awaits
        // its own index writes, which is why it cannot be a blocking-pool job.
        crate::scheduler::scheduler().spawn_task(async move {
            loop {
                let next = {
                    let mut queues = engine.bottom_queues.lock().unwrap();
                    match queues
                        .pending
                        .get_mut(&table)
                        .and_then(|queue| queue.pop_front())
                    {
                        Some(task) => task,
                        None => {
                            queues.running.remove(&table);
                            return;
                        }
                    }
                };
                if storage::wal::bottom_executor::BottomTask::is_committing(&*next) {
                    // The table's mark lives for exactly this job, so a nested
                    // dump from inside the bottom sees it and does not re-take
                    // the gate.
                    let job = storage::wal::bottom_executor::BottomTask::commit_bottom(&*next);
                    HeldBottom::scope(&table, job).await;
                }
            }
        });
        true
    }

    /// Runs `work` as an owned task so that dropping the caller's future
    /// cannot abandon an admitted commit partway through its bottom work.
    ///
    /// Once a write passes the conflict check its timestamp, WAL entry and
    /// catalog/row batch are committed; its row, index and DDL-file effects
    /// must all finish before the bottom entry is published. Moving the whole
    /// admitted sequence (commit + effects + `BottomGuard`) into this task
    /// keeps the caller's cancellation limited to dropping the result channel.
    /// The task holds admission even if its caller drops the receiver.
    pub(crate) async fn run_admitted<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: for<'x> FnOnce(
                &'x Engine,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<T>> + Send + 'x>,
            > + Send
            + 'static,
    {
        // Already inside an owned admitted task: that task already has the
        // admission guarantees, so nesting runs inline and keeps the statement,
        // session, observation and bottom marks intact.
        if ADMITTED_TASK.try_with(|_| ()).is_ok() {
            return work(self).await;
        }
        // A queued shutdown writer excludes new readers. Never wait behind it:
        // a bottom task may itself be part of the work shutdown is draining.
        let admission = Arc::clone(&self.write_admission)
            .try_read_owned()
            .map_err(|_| Error::Cancelled)?;
        if *self.shutdown_requested.borrow() {
            return Err(Error::Cancelled);
        }
        let engine = self.clone_owned();
        let session = active_session();
        let read_ts = crate::engine::state::read_ts();
        // Move the statement id out of the caller exactly once: batching
        // loops that call back into this hook must not hand the same id to
        // two spawned batches.
        let pending = txn::take_current_pending_txn();
        let wal_observation = txn::capture_wal_observation();
        let held_bottom = HeldBottom::capture();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        crate::scheduler::scheduler().spawn_task(async move {
            let result = ADMITTED_TASK
                .scope(
                    (),
                    with_pool_session_async(session, async move {
                        crate::engine::state::with_pool_read_ts_async(read_ts, async move {
                            txn::with_wal_observation(wal_observation, async move {
                                HeldBottom::scope_all(
                                    held_bottom,
                                    txn::with_pending_txn_value(pending, work(&engine)),
                                )
                                .await
                            })
                            .await
                        })
                        .await
                    }),
                )
                .await;
            // The work future has dropped its engine handle. Release admission
            // before replying so the caller can shut down or reopen immediately.
            drop(admission);
            let _ = sender.send(result);
        });
        receiver
            .await
            .unwrap_or_else(|_| Err(Error::Txn("admitted statement task dropped".into())))
    }

    /// Stops all front ends from admitting writes, waits for owned effects,
    /// then performs the server and embedded host's final maintenance.
    pub async fn shutdown(&self) {
        // Wake pre-commit source reads first, then drain writes that already
        // crossed admission. A reader checks the signal under its shared guard.
        self.shutdown_requested.send_replace(true);
        drop(self.write_admission.write().await);
        let tasks = std::mem::take(&mut *self.trigger_tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
        self.stop_background_tasks().await;
        // The host awaits this entire sequence before tearing down its runtime.
        // Only this task can enter the write paths after admission closes.
        ADMITTED_TASK
            .scope((), async {
                if self.has_work_since_checkpoint().await {
                    self.set_flush_dumps_mem_index(true);
                    if let Err(e) = self.flush().await {
                        common::log_error!("shutdown: final checkpoint failed: {e}");
                    }
                }
                // Seal secondary tails even on a read-only session so the next
                // open can skip a table scan. Cleanup prunes sealed WAL segments.
                self.dump_secondary_indexes().await;
                if let Err(e) = self.cleanup().await {
                    common::log_error!("shutdown: final cleanup failed: {e}");
                }
            })
            .await;
    }

    /// Runs one statement's post-commit work the way `NewTxnManager::
    /// CommitBottom` does: on the `BottomExecutor` worker that owns `table`,
    /// the caller waiting for it, or inline when no pool is attached.
    pub(crate) async fn run_commit_bottom<F>(&self, table: &str, work: F) -> Result<()>
    where
        // Higher-ranked: the body may borrow the engine for as long as its own
        // future lives, which is what lets the pool path build a `'static` job
        // around a handle it owns.
        F: for<'x> FnOnce(
                &'x Engine,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<()>> + Send + 'x>,
            > + Send
            + 'static,
    {
        // The bottom half of one table's commit is serialised by its gate, but a
        // step inside a bottom can run another: the memindex quota check dumps an
        // index from the insert's own bottom half, and the dump takes the bottom
        // of the same table. Re-entering the gate on this thread would deadlock
        // (an engine without a bottom executor runs the bottom inline), so the
        // inner call runs its work directly - the gate protects the table from
        // *other* threads, and this one already holds it.
        let key = self.table_key(table);
        if HeldBottom::holds(&key) {
            // Re-entered from inside this table's own bottom: run the work in
            // place, under the mark this task already carries.
            return work(self).await;
        }
        if self.engine_handle().is_none() || !self.bottom_pool_attached() {
            let gate = self.bottom_gate(table);
            let _turn =
                lock_or_report(&gate, &format!("commit bottom: bottom gate of {key}")).await;
            return HeldBottom::scope(&key, work(self)).await;
        }
        let engine = self.engine_handle().expect("checked above");
        // The bottom may run on another task, so the session travels with it
        // (the `HeldBottom` task-local does the same for the gate).
        let session = active_session();
        // The read timestamp travels with it for the same reason: the pool
        // task has no statement context, so `read_ts()` there would otherwise
        // read whatever the previous job left behind.
        let read_ts = crate::engine::state::read_ts();
        // The work closes over its own engine handle: a pool job is `'static`,
        // so it cannot borrow the statement's engine.
        let work_engine = Arc::clone(&engine);
        let job: BottomJob = Box::new(move || {
            // The future owns its own handle, so it outlives this call.
            let engine = Arc::clone(&work_engine);
            Box::pin(async move {
                let work = work(&engine);
                // The bottom runs as its own task: carry the session across.
                // The table's mark is installed by the drain
                // (`HeldBottom::scope`), so the nested `run_commit_bottom`
                // calls inside `work` see it.
                with_pool_session_async(session, async move {
                    crate::engine::state::with_pool_read_ts_async(read_ts, work).await
                })
                .await
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        });
        let (done, finished) = tokio::sync::oneshot::channel();
        let task = Arc::new(BottomWork {
            table_id: key.clone(),
            gates: vec![self.bottom_gate(table)],
            work: std::sync::Mutex::new(Some(job)),
            done: std::sync::Mutex::new(Some(done)),
            finished: std::sync::Mutex::new(Some(finished)),
        });
        self.submit_bottom(task.clone()).await;
        task.wait().await
    }

    /// Starts `TxnAllocator` on first use and returns its queue.
    ///
    /// Like the reference, the allocator is a **thread**, not a lock: an append
    /// submits its table and row count and waits for the base id, so ids stay
    /// contiguous in submission order even when several transactions allocate
    /// at once. An engine that is not held in an `Arc` cannot be handed to the
    /// thread, so it falls back to allocating inline (the same fallback the
    /// bottom half uses).
    pub(crate) fn allocator(&self) -> Option<Arc<Allocator>> {
        if let Some(allocator) = self.allocator.lock().unwrap().clone() {
            return Some(allocator);
        }
        self.engine_handle()?;
        // Bounded, like the reference's blocking queue: every append blocks on
        // its answer anyway, so a producer that outran the allocator would pile
        // jobs up with no upper limit. The cap is generous enough that the
        // allocator only ever sees a burst of concurrently committing
        // statements, never a backlog. A tokio channel carries it (plan 6.12.4
        // step 2), so the send can become `.await` when the statement path is
        // async; today both ends are blocking threads.
        let (jobs, mut queue) = tokio::sync::mpsc::channel::<AllocJob>(ALLOC_QUEUE_CAPACITY);
        // Keep a weak reference to the shared `EngineInner`, not to the
        // short-lived temporary `Arc<Engine>` returned by `engine_handle`:
        // downgrading that local handle died as soon as this function returned
        // and broke the allocator before its first job.
        let weak = self.weak_ref();
        // The consumer is a **task**, not a blocking thread. Both ends of the
        // queue are async now (`send().await` here and in the committers, the
        // reply is a `oneshot`), and a job body only touches the in-memory row
        // counter, so draining with `recv().await` costs a future and no
        // thread. It used to be a blocking thread because the committers
        // reached it through `block_on`; they no longer do, so the parked
        // thread the note here used to justify has nothing left to wait for.
        crate::scheduler::scheduler().spawn_task(async move {
            while let Some(job) = queue.recv().await {
                match weak.upgrade() {
                    Some(engine) => {
                        engine
                            .allocator_jobs
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        job(&engine);
                    }
                    None => break,
                }
            }
        });
        let allocator = Arc::new(Allocator { jobs });
        *self.allocator.lock().unwrap() = Some(allocator.clone());
        Some(allocator)
    }

    /// The gate a transaction's bottom half holds for `table`.
    ///
    /// `BottomExecutor` gives the reference the same shape with a thread pool
    /// sharded by table id: two transactions of one table take their bottom
    /// turn in order, transactions of different tables overlap.
    pub(crate) fn bottom_gate(&self, table: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = self.table_key(table);
        let mut gates = self.bottom_gates.lock().unwrap();
        Arc::clone(gates.entry(key).or_default())
    }

    /// The live-row count, using the incremental counter when available.
    pub(crate) fn live_row_count(&self, table: &str) -> Result<usize> {
        let key = self.table_key(table);
        if let Some(live) = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.live_rows)
        {
            return Ok(live);
        }
        let live = self.row_count(table)?;
        self.tables
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .live_rows = Some(live);
        Ok(live)
    }

    /// Marks the C++ block mirror stale after a schema or row-id rewrite.
    /// Block reads fall back to the KV row store until the next checkpoint
    /// rewrites the mirror.
    /// The files no longer describe the rows - a column was dropped, rows were
    /// renumbered, a compaction moved them. The next checkpoint has to rewrite
    /// the table even though no append went through the allocator.
    pub(crate) fn invalidate_block_mirror(&self, table: &str) {
        let key = self.table_key(table);
        let table_id = self
            .storage
            .catalog
            .get_table_by_name(&key)
            .ok()
            .flatten()
            .map(|meta| meta.id);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(&key) {
            entry.block_rows = None;
            entry.block_index = None;
            entry.live_rows = None;
            entry.note_write();
        }
        // The files this engine mapped no longer describe the table: drop the
        // mappings so the next read maps what is on disk now.
        if let Some(table_id) = table_id {
            self.drop_block_maps(table_id);
        }
    }

    /// Whether the files under `data/` no longer describe the table's rows:
    /// a row was appended or deleted, a column was dropped or a compaction
    /// renumbered the rows, and the next checkpoint has not rewritten the
    /// mirror yet. A reader must then merge the append buffer over the blocks.
    ///
    /// Per process only: a restart rebuilds the buffer by replaying the WAL
    /// above the newest checkpoint frame, so a mark kept in the store would say
    /// nothing the replay does not.
    pub(crate) fn mirror_dirty(&self, table: &str) -> bool {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| entry.mirror_dirty)
            .unwrap_or(false)
    }

    /// Whether the table has block files at all. A table whose rows were only
    /// ever buffered (an import replayed from the WAL, a directory that was
    /// never checkpointed) has none, and its clean `mirror_dirty` flag must not
    /// be read as "the blocks are the table".
    pub(crate) fn has_block_mirror(&self, table: &str) -> bool {
        self.block_index_for(table)
            .map(|index| !index.lock().unwrap().is_empty())
            .unwrap_or(false)
    }

    /// The key of a table's [`TableEntry`]: the fully-qualified lower-case
    /// name (the C++ catalog's `db.table` key).
    /// Records that `table` was just accessed, for the reclaim fusion's age arm.
    ///
    /// The stamp is [`Self::current_ts`] - the newest **committed** ts - not the
    /// calling transaction's own commit ts. The latter is not published until
    /// that commit lands (and never, if it rolls back), so it would write a time
    /// no other reader can compare against into a figure the reclaim loop ranks.
    ///
    /// A table with no entry yet is ignored: nothing is cached for it, so there
    /// is nothing to age.
    pub(crate) fn note_table_access(&self, table: &str) {
        let now = self.current_ts();
        let key = self.table_key(table);
        let Ok(mut tables) = self.tables.lock() else {
            return;
        };
        if let Some(entry) = tables.get_mut(&key) {
            // Monotonic: a long transaction that finishes late reads an older
            // snapshot and must not move the clock back.
            if now > entry.last_access_ts {
                entry.last_access_ts = now;
            }
        }
    }

    pub(crate) fn table_key(&self, table: &str) -> String {
        if table.contains('.') {
            table.to_ascii_lowercase()
        } else {
            format!("{}.{}", self.db(), table.to_ascii_lowercase())
        }
    }

    /// Tells the WAL which catalog ids name `meta`'s table: the reference
    /// stamps them into every `Append`/`Delete` (`WalCmdAppend::db_id_` /
    /// `table_id_`), and a reader that resolves a table by id needs them.
    pub(crate) fn register_table_ids(&self, meta: &catalog::TableMeta) {
        let db = meta
            .name
            .split('.')
            .next()
            .unwrap_or("default_db")
            .to_string();
        let db_id = self.database_id(&db);
        self.txn
            .register_table_ids(&meta.name, &db_id.to_string(), &meta.id.to_string());
    }

    /// The sparse-gram full-text columns of one scan, for `RegexIndexRewrite`.
    /// Only a column indexed with a sparse-gram analyzer can narrow a
    /// `regex()` predicate.
    pub(crate) fn regex_index_catalog(
        &self,
        table: &str,
        columns: &[String],
    ) -> planner::regex_rewrite::RegexIndexCatalog {
        use planner::regex_rewrite::RegexIndexCatalog;
        // The maps as the catalog has them now: left as they were before a
        // `DROP INDEX`, they still named a dropped sparse-gram index, and the
        // rewrite then read an index that is gone and admitted no row. When
        // they cannot be read, no rewrite: `regex()` stays an exact filter.
        if self.try_hydrate_analyzers(table).is_err() {
            return RegexIndexCatalog::new();
        }
        let key = self.table_key(table);
        let mut catalog = RegexIndexCatalog::new();
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&key) else {
            return catalog;
        };
        for (i, column) in columns.iter().enumerate() {
            let Some(analyzer) = entry.analyzers.get(column) else {
                continue;
            };
            // Only a `sparsegram` index rewrites regex queries; the family match
            // is the same case-sensitive one `AnalyzerPool::get_analyzer` uses.
            let Ok(analyzer::AnalyzerName::SparseGram { min_n, max_n, fold }) =
                analyzer::parse_analyzer_name(analyzer)
            else {
                continue;
            };
            // This column's index with that analyzer: `analyzers_by_index`
            // spans every column, and another column's sparse-gram index of
            // the same analyzer is not one `fulltext_filter_record` reads for
            // this one.
            let index_name = entry
                .column_index_analyzers
                .get(column)
                .and_then(|by_index| by_index.iter().find(|(_, a)| *a == analyzer))
                .or_else(|| {
                    entry
                        .analyzers_by_index
                        .iter()
                        .find(|(_, a)| *a == analyzer)
                })
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| format!("{column}_ft_index"));
            catalog = catalog.with_column(i, index_name, min_n, max_n, fold);
        }
        catalog
    }

    /// The table's live column ids, in schema order.
    ///
    /// The buffer is keyed by column id, so a reader that walks it positionally
    /// needs the id order the table has **now** - that is what turns its cells
    /// into the `Vec<Value>` a plan indexes by position.
    pub(crate) fn table_schema_ids(&self, table: &str) -> Result<Vec<u64>> {
        Ok(self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?
            .ids)
    }

    /// The default of each column of `ids`, as a value the buffer can fill a
    /// row with: a column the row predates takes this.
    pub(crate) fn fill_values(&self, table: &str, ids: &[u64]) -> Vec<Value> {
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(table) else {
            return vec![Value::Null; ids.len()];
        };
        ids.iter()
            .map(|id| {
                meta.ids
                    .iter()
                    .position(|want| want == id)
                    .and_then(|at| meta.defaults.get(at).cloned().flatten())
                    .map(|text| Value::from_literal(&default_literal(&text)))
                    .unwrap_or(Value::Null)
            })
            .collect()
    }

    pub(crate) fn table_schema(&self, table: &str) -> Result<Vec<String>> {
        Ok(self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?
            .columns)
    }

    /// The table's block map (C++ `BlockIndex`), opened lazily from the
    /// C++-format mirror's `version` files. The decoded blocks go through the
    /// engine-wide `Context::buffer` LRU.
    pub(crate) fn block_index_for(
        &self,
        table: &str,
    ) -> Option<Arc<Mutex<storage::block_index::BlockIndex>>> {
        let table = self.table_key(table);
        let key = table.clone();
        // The cache check comes first: resolving the name through the catalog
        // reads the table's metadata from the store, and a scan asks for the
        // index once per block, so a lookup that never used the cache made a
        // ten-row result pay for a catalog read per block it touched.
        //
        // The cached index names the table id it was opened for, and the
        // catalogue is consulted only when that id may have moved.
        let cached = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.block_index.clone());
        let (db_id, table_id, _) = self.storage.catalog.table_record_cached(&table).ok()??;
        // A name can outlive the table it pointed at: a `DROP` followed by a
        // restore (or a re-create) hands the name to a new id **in the same
        // process**. The cached index still names the old id, and every
        // `BlockId` it yields resolves to the dropped table's directory - a
        // restored table would read the rows written after the snapshot.
        if let Some(index) = cached {
            if index.lock().unwrap().table_id() == table_id {
                return Some(index);
            }
        }
        self.tables
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .block_index = None;
        let index =
            storage::block_index::BlockIndex::open(self.blocks_root(), db_id, table_id).ok()?;
        let shared = Arc::new(Mutex::new(index));
        self.tables
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .block_index = Some(shared.clone());
        Some(shared)
    }

    /// The append/delete/import journals, rebuilt from the block files on the
    /// first use in this process.
    ///
    /// All five lists come out of one derivation so their lengths agree - the
    /// block `version` writer zips `totals` with `ts` and would otherwise write
    /// a `create` list that differs from the reference's.
    pub(crate) fn ensure_journals(&self, table: &str) -> Journals {
        let tkey = self.table_key(table);
        let cached = {
            let tables = self.tables.lock().unwrap();
            tables.get(&tkey).and_then(|entry| {
                Some((
                    entry.append_totals.clone()?,
                    entry.append_ts.clone()?,
                    entry.append_copy.clone()?,
                    entry.deleted_ids.clone()?,
                    entry.delete_ts.clone()?,
                ))
            })
        };
        if let Some((appends, append_ts, append_copy, deletes, delete_ts)) = cached {
            return Journals {
                appends,
                append_ts,
                append_copy,
                deletes,
                delete_ts,
            };
        }
        self.load_journals(table, Vec::new())
    }

    pub(crate) fn load_journals(&self, table: &str, replayed: Vec<(usize, u64, u64)>) -> Journals {
        let tkey = self.table_key(table);
        let (appends, append_ts, append_copy, deletes, delete_ts, imports) =
            self.journals_from_blocks(&tkey, replayed);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey).or_default();
        entry.append_totals = Some(appends);
        entry.append_ts = Some(append_ts);
        entry.append_copy = Some(append_copy);
        entry.deleted_ids = Some(deletes);
        // The journal was just rebuilt: a set built from the old one no longer
        // describes it.
        entry.deleted_set = None;
        entry.delete_ts = Some(delete_ts);
        entry.imports = Some(imports);
        Journals {
            appends: entry.append_totals.clone().unwrap_or_default(),
            append_ts: entry.append_ts.clone().unwrap_or_default(),
            append_copy: entry.append_copy.clone().unwrap_or_default(),
            deletes: entry.deleted_ids.clone().unwrap_or_default(),
            delete_ts: entry.delete_ts.clone().unwrap_or_default(),
        }
    }

    /// Stamps one append record with the commit ts that appended it.
    ///
    /// The record is named by the index [`Engine::note_append`] returned, which
    /// `reserve_rows_at` hands back to every writer that appends. A commit says
    /// exactly which record it created (`BlockVersion::Append(commit_ts, rows)`
    /// sits on the append the transaction made, not on whatever landed last),
    /// and no other definition can be right: a positional "the last n records"
    /// form cannot tell a row count from a record count.
    pub(crate) fn settle_append_at(&self, table: &str, index: usize, ts: u64) {
        if index == usize::MAX {
            return;
        }
        let n = self.append_totals(table).len();
        if n == 0 || index >= n {
            return;
        }
        let mut log = self.append_ts(table);
        log.resize(n, 0);
        log[index] = ts;
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        tables.entry(tkey).or_default().append_ts = Some(log);
    }

    /// Rewrites the append log after a compaction merged `sources` into a new
    /// segment of `new_rows` rows.
    ///
    /// The log is cumulative over the table's rows in segment-id order, which
    /// is the order the mirror lays segments out in. A compaction removes the
    /// merged segments' rows and appends the new segment's, so every boundary
    /// after a removed segment shifts down by the rows removed before it, the
    /// boundaries *inside* a removed segment disappear, and the new segment's
    /// single append goes last. A merge of every segment therefore leaves one
    /// entry, and a partial merge keeps the untouched segments' `version`
    /// batches exactly as they were.
    ///
    /// Returns `(totals, ts, copy)` in the shape the three logs are stored in.
    pub(crate) fn rebase_appends(
        &self,
        table: &str,
        layout: &[(u32, u64)],
        sources: &std::collections::HashSet<u32>,
        new_rows: u64,
        new_ts: u64,
    ) -> (Vec<u64>, Vec<u64>, Vec<u64>) {
        let old_totals = self.append_totals(table);
        let old_ts = self.append_ts(table);
        let old_copy = self.append_copy(table);
        let mut out = (Vec::new(), Vec::new(), Vec::new());
        // Walk the old boundaries next to the layout that produced them, so a
        // boundary is dropped exactly when its segment was merged away.
        let mut segment_start = 0u64;
        let mut removed = 0u64;
        let mut i = 0usize;
        for (segment, rows) in layout {
            let segment_end = segment_start + rows;
            let merged = sources.contains(segment);
            while i < old_totals.len() && old_totals[i] <= segment_end {
                let total = old_totals[i];
                if !merged && total > segment_start {
                    let shifted = total - removed;
                    if out.0.last().is_none_or(|last| *last < shifted) {
                        out.0.push(shifted);
                        out.1.push(old_ts.get(i).copied().unwrap_or(0));
                        out.2.push(old_copy.get(i).copied().unwrap_or(0));
                    }
                }
                i += 1;
            }
            if merged {
                removed += rows;
            }
            segment_start = segment_end;
        }
        let base = out.0.last().copied().unwrap_or(0);
        out.0.push(base + new_rows);
        out.1.push(new_ts);
        out.2.push(1);
        out
    }

    /// The null bitmap's coverage for a block written by `COPY`/`IMPORT`.
    ///
    /// The reference creates an imported block's column vectors with a bitmask
    /// of exactly the imported row count, so the unused bits of its last byte
    /// stay clear and rows appended to the block later get no bit at all
    /// (measured: `IMPORT` 100 + `INSERT` 10 keeps the bitmap at 100 bits).
    /// A block opened by an `INSERT` gets every bit of every touched byte.
    ///
    /// `block_start` is the block's first row in the table-wide append order,
    /// which is what `append_totals` counts (a segment's rows do not restart
    /// it).
    pub(crate) fn block_bitmap_bits(
        &self,
        table: &str,
        block_start: usize,
        rows: usize,
    ) -> Option<usize> {
        let totals = self.append_totals(table);
        let kinds = self.append_copy(table);
        // The append that wrote the block's first row.
        let idx = totals.partition_point(|total| (*total as usize) <= block_start);
        if idx >= totals.len() || kinds.get(idx).copied() != Some(1) {
            return None;
        }
        let end = (totals[idx] as usize).min(block_start + rows);
        Some(end.saturating_sub(block_start))
    }

    /// How many rows the append log says were committed at or before `bound`.
    ///
    /// The records are cumulative and in row-id order, so the committed ones are
    /// a prefix of the table's ids - which is what lets a checkpoint write a
    /// block without a hole. A record with no timestamp yet belongs to a
    /// transaction that has not finished (`reserve_rows` without the ts, settled
    /// by its bottom half), and the count stops there.
    pub(crate) fn committed_rows(&self, table: &str, bound: u64) -> usize {
        let totals = self.append_totals(table);
        let ts = self.append_ts(table);
        let mut prev = 0u64;
        let mut rows = 0usize;
        for (i, total) in totals.iter().enumerate() {
            let batch = total.saturating_sub(prev);
            prev = *total;
            match ts.get(i).copied().unwrap_or(0) {
                0 => break,
                stamp if stamp > bound => break,
                _ => rows += batch as usize,
            }
        }
        rows
    }

    /// The imported extent of `segment`, when it still holds exactly the rows a
    /// `COPY` wrote (`None` once an `INSERT` appended to it).
    pub(crate) fn imported_extent(&self, table: &str, segment: u32, rows: u64) -> Option<u64> {
        let journals = self.ensure_journals(table);
        let _ = journals;
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(&self.table_key(table))?;
        let (_, imported, _) = entry
            .imports
            .as_ref()?
            .iter()
            .find(|(id, _, _)| *id == segment)?;
        (*imported == rows).then_some(*imported)
    }

    /// After a `COPY`: every segment whose row count grew was written by this
    /// statement, so its imported extent is its current row count.
    pub(crate) fn settle_import_extent(&self, table: &str, before: &[(u32, u64)]) {
        for (segment, rows) in self.segment_row_counts(table) {
            let previous = before
                .iter()
                .find(|(id, _)| *id == segment)
                .map(|(_, r)| *r)
                .unwrap_or(0);
            if rows > previous {
                self.note_import_rows(table, segment, rows);
            }
        }
    }

    /// Every row id deleted since the table was created.
    pub(crate) fn deleted_ids(&self, table: &str) -> Vec<u64> {
        self.load_deletes(table).0
    }

    /// [`Self::deleted_ids`] as a bitmap, built once per journal load.
    ///
    /// A bulk `DELETE`/`UPDATE` asks whether each of its rows is already gone
    /// (`row_is_present` -> `is_deleted`), and scanning the journal for every
    /// one of them made the statement quadratic in the journal's length. The
    /// bitmap is built on the first lookup, shared (`Arc`) by every later
    /// reader, and dropped when `ensure_journals` rebuilds the journal from the
    /// blocks.
    ///
    /// Shared rather than copied: a statement reads the tombstones several
    /// times (the index probe, the mask, the exact scan), and each read used to
    /// deep-copy the whole set. Handing out the `Arc` makes those reads one
    /// refcount bump.
    pub(crate) fn deleted_set(&self, table: &str) -> Arc<common::RowBitmap> {
        let key = self.table_key(table);
        {
            let tables = self.tables.lock().unwrap();
            if let Some(set) = tables
                .get(&key)
                .and_then(|entry| entry.deleted_set.as_ref())
            {
                return Arc::clone(set);
            }
        }
        // Loading the journal takes the table lock itself, so it runs outside
        // it (`ensure_journals` re-reads the block `version` files).
        let set = Arc::new(common::RowBitmap::of(self.deleted_ids(table)));
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        match entry.deleted_set {
            // Another thread built it while this one loaded: keep the first.
            Some(ref existing) => Arc::clone(existing),
            None => {
                entry.deleted_set = Some(Arc::clone(&set));
                set
            }
        }
    }

    /// The deleted row ids and their delete timestamps, both loaded together.
    ///
    /// The block `version` files say which rows are gone and when
    /// (`BlockVersion::deleted_`); the KV delete log is a cache of the same
    /// history and only contributes ids the files do not have yet. Loading
    /// both here keeps `deleted_ids` and `delete_ts` aligned by construction
    /// and outside the table lock (the block read takes it).
    pub(crate) fn load_deletes(&self, table: &str) -> (Vec<u64>, Vec<u64>) {
        let journals = self.ensure_journals(table);
        (journals.deletes, journals.delete_ts)
    }

    /// Stamps `count` delete entries starting at `first` with their commit ts.
    pub(crate) fn settle_delete_at(&self, table: &str, first: usize, count: usize, ts: u64) {
        if count == 0 || first == usize::MAX {
            return;
        }
        // One journal load for both halves: a second call would clone the
        // whole cached journal again.
        let (ids, mut log) = self.load_deletes(table);
        let n = ids.len();
        if first >= n {
            return;
        }
        log.resize(n, 0);
        for value in &mut log[first..(first + count).min(n)] {
            *value = ts;
        }
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        tables.entry(tkey).or_default().delete_ts = Some(log);
    }

    /// Stamps the last `count` deletes with the commit timestamp their
    /// transaction got (`BlockVersion::Delete(row_id, commit_ts)`).
    pub(crate) fn settle_delete_ts(&self, table: &str, count: usize, ts: u64) {
        let (ids, mut log) = self.load_deletes(table);
        let n = ids.len();
        if count == 0 || n == 0 {
            return;
        }
        log.resize(n - count.min(n), 0);
        log.resize(n, ts);
        let tkey = self.table_key(table);
        let mut tables = self.tables.lock().unwrap();
        tables.entry(tkey).or_default().delete_ts = Some(log);
    }

    /// Test-only: the production paths call [`Self::reserve_rows_from`].
    #[cfg(test)]
    pub(crate) async fn reserve_rows(
        &self,
        table: &str,
        n: usize,
        new_segment: bool,
    ) -> Result<RowRange> {
        self.reserve_rows_from(table, n, new_segment, new_segment, None)
            .await
    }

    /// [`Self::reserve_rows`] for a statement that allocates inside its own
    /// commit, where the commit ts is already known: the append record is
    /// settled at once, so a checkpoint can tell it from an append still in
    /// flight.
    ///
    /// **Always inline, never through the allocator queue.** The allocator
    /// thread exists so that row ids follow **commit order** (its doc comment
    /// in `state.rs` says so). But every caller of this function runs inside
    /// `before_wal`, which the commit chain invokes while it holds the commit-ts
    /// turn - so at most one transaction allocates at a time, in commit order,
    /// and the turn already provides the ordering the queue was there for.
    ///
    /// Routing it through the queue instead is what forced a `block_on` on a
    /// runtime worker that was holding both the turn and `commit_lock`: a
    /// parked worker holding a `tokio::sync::Mutex` guard, waiting for a reply
    /// only another worker could make. See `docs/THREADS_TO_TOKIO.md` §1.2.
    pub(crate) fn reserve_rows_at(
        &self,
        table: &str,
        n: usize,
        new_segment: bool,
        ts: u64,
    ) -> Result<RowRange> {
        // `ts` is deliberately **not** recorded on the append record here. The
        // record exists (the row ids are taken), but the rows only become
        // readable in the commit's bottom half; stamping it now would let
        // `committed_rows` count rows that are still in flight. The caller
        // settles it with `settle_append_at` once they are published, which is
        // where the reference's block keeps `created_` and its data together.
        let _ = ts;
        self.reserve_rows_inline(table, n, new_segment, new_segment, None)
    }

    /// [`Self::reserve_rows`] with the append's provenance stated separately:
    /// `copy` is true for `COPY`/`IMPORT` (which may also continue a segment
    /// it already opened, so it is not the same question as `new_segment`).
    ///
    /// This is the **only** form. It used to have a synchronous twin that
    /// bridged the allocator reply with `block_on`; the allocator is a task on
    /// the engine's runtime, so that bridge parked the worker the reply needed
    /// and deadlocked the caller (`docs/THREADS_TO_TOKIO.md` §1.2).
    pub(crate) async fn reserve_rows_from(
        &self,
        table: &str,
        n: usize,
        new_segment: bool,
        copy: bool,
        ts: Option<u64>,
    ) -> Result<RowRange> {
        let Some(allocator) = self.allocator() else {
            return self.reserve_rows_inline(table, n, new_segment, copy, ts);
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        let table = table.to_string();
        // The job body runs on the allocator task and only touches memory, so
        // sending it is a bounded queue push and awaiting the reply is a
        // `oneshot` - neither holds a thread.
        allocator
            .jobs
            .send(Box::new(move |engine| {
                let _ = reply.send(engine.reserve_rows_inline(&table, n, new_segment, copy, ts));
            }))
            .await
            .map_err(|_| Error::Txn("the row allocator stopped".into()))?;
        answer
            .await
            .map_err(|_| Error::Txn("the row allocator stopped".into()))?
    }

    /// The allocation itself, run on the allocator thread (`TxnAllocator::
    /// Process` -> `AllocateRowID`).
    pub(crate) fn reserve_rows_inline(
        &self,
        table: &str,
        n: usize,
        new_segment: bool,
        copy: bool,
        ts: Option<u64>,
    ) -> Result<RowRange> {
        if n > Self::MAX_APPEND_ROWS {
            // `TableCache::PrepareAppendNolock` refuses this outright
            // (`default_values.cppm:49`, 65536). It also bounds a single
            // allocation to at most two ranges below.
            return Err(Error::Invalid(format!(
                "attempt to append {n} rows, the limit is {}",
                Self::MAX_APPEND_ROWS
            )));
        }
        let key = self.table_key(table);
        // The segment floor is read **before** the entry is locked:
        // `next_segment_id` walks the block layout and the catalog, and both
        // reach this same table entry.
        let floor = self.next_segment_id(table);
        // The allocator's counter, resolved **before** the entry is locked:
        // `next_row_seq` reads the block layout, which reaches
        // `block_index_for` and takes the same lock.
        let mut tables = self.tables.lock().unwrap();
        let start = match tables.entry(key.clone()).or_default().row_counter {
            Some(v) => v,
            None => {
                // Resolve the first counter without the lock - the block layout
                // has to be read - then take the lock again and re-check:
                // another writer may have opened the
                // segment while this thread was reading, and both must not hand
                // out the same ids.
                drop(tables);
                let next = self.next_row_seq(table)?;
                tables = self.tables.lock().unwrap();
                match tables.entry(key.clone()).or_default().row_counter {
                    Some(v) => v,
                    None => ((next >> 32) as u32, (next & 0xffff_ffff) as u32, false),
                }
            }
        };
        let entry = tables.entry(key).or_default();
        let (mut seg, mut off, sealed) = start;
        // The C++ row id is `segment_id << 32 | offset`. A `COPY` seals the
        // segment it writes, and an `INSERT` that follows one opens a new
        // segment, while consecutive `INSERT`s keep appending to the same one —
        // which is why two `COPY`s of 99 rows yield ids 0…98 and
        // 4294967296…4294967394, but two one-row `INSERT`s yield 0 and 1.
        //
        // A `COPY` that arrives in several batches is still **one** statement
        // (the reference's `Import` writes every block in one transaction), so
        // only its first batch opens a segment; the rest continue it.
        // `off > 0` is the "this segment already holds rows" test; a segment
        // that was *claimed* but not filled yet (an import that opened it and
        // has not written its first batch) is already taken as well, or a second
        // `COPY` would reuse its ids.
        // A new segment gets the id the catalog says comes next, never
        // `seg + 1`: a compaction retires segments, and reusing a retired id
        // would hand this write the row ids, chunk names and block directory of
        // a dead segment.
        let opens_segment = new_segment && (off > 0 || entry.segments.contains_key(&seg));
        let after_sealed_segment = !copy && sealed;
        if opens_segment || after_sealed_segment {
            // Opening a segment takes the next id the catalog knows of - never
            // a retired one (`MetaTableObject::GetNextSegmentID` reads the
            // segment map, which keeps a retired entry until cleanup).
            seg = (seg + 1).max(floor);
            off = 0;
        }
        // Exactly `Self::SEGMENT_CAPACITY` rows seal a segment
        // (`catalog_cache_impl.cpp:61`): the next append opens the following
        // one, which is how a table larger than 8,388,608 rows gets its second
        // segment without any compaction.
        if off as usize >= Self::SEGMENT_ROW_CAPACITY {
            seg = (seg + 1).max(floor);
            off = 0;
        }
        // **Split at the segment boundary.** A segment's offset is a `u32` and
        // only `SEGMENT_ROW_CAPACITY` (8,388,608) of its values are slots, so an
        // append that runs past the last slot would hand out ids no block can
        // hold - `block_of` would name a block past the segment's 1024, and the
        // reference's `PrepareAppendNolock` never does that: it fills the
        // current segment and puts the rest at offset 0 of the next one.
        let base = ((seg as usize) << 32) | off as usize;
        let room = Self::SEGMENT_ROW_CAPACITY.saturating_sub(off as usize);
        let mut ranges = [(base, 0usize), (0, 0usize)];
        let mut range_count = 0usize;
        let mut left = n;
        let mut at_seg = seg;
        let mut at_off = off as usize;
        while left > 0 {
            let take = left.min(Self::SEGMENT_ROW_CAPACITY - at_off);
            let range_base = ((at_seg as usize) << 32) | at_off;
            if range_count < ranges.len() {
                ranges[range_count] = (range_base, take);
                range_count += 1;
            }
            entry
                .segments
                .entry(at_seg)
                .and_modify(|s| s.rows = s.rows.max((at_off + take) as u32))
                .or_insert(SegmentEntry {
                    id: at_seg,
                    rows: (at_off + take) as u32,
                });
            at_off += take;
            left -= take;
            if left > 0 {
                // The next segment: the catalog's next id, never a retired one.
                at_seg = (at_seg + 1).max(floor);
                at_off = 0;
                debug_assert!(
                    range_count < ranges.len(),
                    "one append cannot span three segments"
                );
            }
        }
        if n == 0 {
            ranges[0] = (base, 0);
            range_count = 1;
            // A **claim** on a segment, not an append: `begin_import` reserves
            // zero rows to take a segment of its own before its first batch. The
            // row above (`row_counter = (seg, 0)`) is not enough to tell a second
            // claimer apart - `opens_segment` tests `off > 0` or "the segment is
            // already listed", and both are false for a segment nobody has
            // listed yet - so two imports beginning before either writes would
            // both get segment 0 and hand out the same ids. Listing the segment
            // is the claim; it creates no append record.
            if new_segment {
                entry
                    .segments
                    .entry(at_seg)
                    .and_modify(|s| s.rows = s.rows.max(at_off as u32))
                    .or_insert(SegmentEntry {
                        id: at_seg,
                        rows: at_off as u32,
                    });
            }
        }
        let _ = room;
        entry.row_counter = Some((at_seg, at_off as u32, copy));
        if n > 0 {
            entry.note_write();
        }
        drop(tables);
        // One `create` per append in the mirror's `version` file.
        let append = self.note_append(table, n, copy, ts);
        Ok(RowRange {
            base,
            append,
            ranges,
            range_count,
        })
    }

    /// The import's first batch: opens a segment of the statement's own and
    /// hands back its cursor (`TableMeta::GetSegmentIDs1` -> `ApplySegmentIDs`
    /// in the reference, which is what keeps another writer out of it).
    pub(crate) async fn begin_import(&self, table: &str) -> Result<ImportCursor> {
        // `ApplySegmentIDs`: the statement claims a fresh segment and owns every
        // offset in it. No append record is written yet - the whole import is
        // one transaction, and its records are only created when it commits.
        let range = self.reserve_rows_from(table, 0, true, true, None).await?;
        Ok(ImportCursor {
            segment: (range.base >> 32) as u32,
            offset: 0,
            batches: Vec::new(),
        })
    }

    /// The import's next batch: continues **its own** segment.
    ///
    /// The table's `row_counter` is shared by every writer, so a concurrent
    /// `INSERT` moves it on; the import must not read it again or its blocks
    /// would start at another writer's offset.
    pub(crate) async fn reserve_import_rows(
        &self,
        table: &str,
        n: usize,
        cursor: ImportCursor,
    ) -> Result<(RowRange, ImportCursor)> {
        let Some(allocator) = self.allocator() else {
            return Ok(self.reserve_import_rows_inline(table, n, cursor));
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        let table = table.to_string();
        allocator
            .jobs
            .send(Box::new(move |engine| {
                let _ = reply.send(engine.reserve_import_rows_inline(&table, n, cursor));
            }))
            .await
            .map_err(|_| Error::Txn("the row allocator stopped".into()))?;
        answer
            .await
            .map_err(|_| Error::Txn("the row allocator stopped".into()))
    }

    pub(crate) fn reserve_import_rows_inline(
        &self,
        table: &str,
        n: usize,
        cursor: ImportCursor,
    ) -> (RowRange, ImportCursor) {
        let base = ((cursor.segment as usize) << 32) | cursor.offset as usize;
        let offset = cursor.offset.saturating_add(n as u32);
        {
            let key = self.table_key(table);
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key).or_default();
            entry
                .segments
                .entry(cursor.segment)
                .and_modify(|s| s.rows = s.rows.max(offset))
                .or_insert(SegmentEntry {
                    id: cursor.segment,
                    rows: offset,
                });
            entry.note_write();
        }
        let mut batches = cursor.batches.clone();
        batches.push(n);
        (
            RowRange {
                base,
                append: usize::MAX,
                // The import caller already splits its batch at
                // `SEGMENT_CAPACITY - offset` (`import.rs`), so one range.
                ranges: [(base, n), (0, 0)],
                range_count: 1,
            },
            ImportCursor {
                segment: cursor.segment,
                offset,
                batches,
            },
        )
    }

    /// Records a write batch (`COPY`/`INSERT`) against `table`.
    pub(crate) fn bump_writes(&self, table: &str) {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .write_batches += 1;
    }

    /// True when `table` has been written in more than one batch.
    pub(crate) fn multi_segment(&self, table: &str) -> bool {
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.write_batches)
            .unwrap_or(0)
            >= 2
    }

    pub(crate) fn table_meta(&self, table: &str) -> Result<catalog::TableMeta> {
        self.storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))
    }

    /// One-lock snapshot of a table's analyzer maps (`index name -> analyzer`
    /// and `column -> analyzer`) for a text query that consults many indexes.
    pub(crate) fn analyzer_maps_snapshot(
        &self,
        table: &str,
    ) -> (
        std::collections::HashMap<String, String>,
        std::collections::HashMap<String, String>,
    ) {
        self.hydrate_analyzers(table);
        let key = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        match tables.get(&key) {
            Some(entry) => (entry.analyzers_by_index.clone(), entry.analyzers.clone()),
            None => Default::default(),
        }
    }

    /// The analyzer recorded for the index named `index_name` on `table`, i.e.
    /// the analyzer of the column that index covers.
    pub(crate) fn analyzer_of_index(&self, table: &str, index_name: &str) -> Option<String> {
        self.hydrate_analyzers(table);
        let key = self.table_key(table);
        if let Some(a) = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.analyzers_by_index.get(index_name).cloned())
        {
            return Some(a);
        }
        let column = self
            .storage
            .catalog
            .index_by_name(table, index_name)
            .ok()??
            .column;
        let key = self.table_key(table);
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.analyzers.get(&column).cloned())
    }

    /// `(column, min_n, max_n, fold)` for every full-text index whose analyzer
    /// is a sparse gram analyzer. Only these indexes can consume the literal
    /// runs of a `regex()` predicate (C++ `SparseGramParams`).
    pub(crate) fn sparsegram_index_params(
        &self,
        table: &str,
    ) -> Result<Vec<(String, u32, u32, bool)>> {
        let mut out = Vec::new();
        for im in self.storage.catalog.indexes_of_table(table)? {
            if !im.index_type.eq_ignore_ascii_case("FULLTEXT") {
                continue;
            }
            let Some(analyzer) = im
                .options
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("analyzer"))
                .map(|(_, v)| v)
            else {
                continue;
            };
            if let Some((min_n, max_n, fold)) =
                crate::regex_literal::parse_sparsegram_analyzer(analyzer)
            {
                out.push((im.column, min_n, max_n, fold));
            }
        }
        Ok(out)
    }

    /// Columns of `table` that carry any index, for the `EXPLAIN` index/leftover
    /// filter split.
    pub(crate) fn indexed_columns(&self, table: &str) -> Result<Vec<String>> {
        Ok(self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .map(|i| i.column)
            .collect())
    }

    /// Begins a multi-statement transaction (`NewTxn`). Its writes are staged
    /// until `EngineTxn::commit`.
    ///
    /// **Test-only**, like [`EngineTxn`] itself: production statements stage
    /// and commit in one chain and never hold a transaction open across calls.
    #[cfg(test)]
    pub fn begin_txn(&self) -> EngineTxn<'_> {
        EngineTxn {
            engine: self,
            handle: self.engine_handle(),
            txn: Some(self.txn.begin()),
            appends: Vec::new(),
            deletes: Vec::new(),
            dumps: Vec::new(),
        }
    }

    /// `DESCRIBE <table>`: the same four columns as the reference's
    /// `SHOW TABLE … COLUMNS` (`name`, `type`, `default`, `comment`), in
    /// definition order.
    pub(crate) async fn describe_table(&self, table: &str) -> Result<QueryResult> {
        Ok(QueryResult::values(
            vec![
                "name".to_string(),
                "type".to_string(),
                "default".to_string(),
                "comment".to_string(),
            ],
            self.table_column_display_rows(table).await?,
        ))
    }

    /// [`Self::publish_rows`] from the stored text form.
    ///
    /// An import streams its batches through one transaction, so it keeps the
    /// encoded `(row id, text)` pairs rather than a second copy of the parsed
    /// rows; they are decoded here, once the commit has finished with them.
    pub(crate) fn publish_encoded_rows<T: AsRef<[u8]>>(
        &self,
        table: &str,
        rows: &[(usize, T)],
    ) -> Result<()> {
        self.publish_encoded_rows_with(table, rows, |_, _| Ok(()))
    }

    /// [`Self::publish_encoded_rows`], handing each parsed batch to `also`.
    ///
    /// The caller that also maintains the decoded-row cache passes a closure
    /// here: it gets the `Vec<Value>` this parse produced instead of parsing the
    /// same text a second time (`append_row_cache` used to).
    pub(crate) fn publish_encoded_rows_with<T, F>(
        &self,
        table: &str,
        rows: &[(usize, T)],
        mut also: F,
    ) -> Result<()>
    where
        T: AsRef<[u8]>,
        F: FnMut(&str, &[(usize, Vec<Value>)]) -> Result<()>,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let defaults = self.table_defaults(table).unwrap_or_default();
        let types = self.column_types(table).unwrap_or_default();
        // Batch by batch: holding the parsed values of the whole file next to
        // its stored text doubled the peak (4.6 GB resident for a 326 MB
        // import). Each batch is parsed, appended to the buffer and dropped.
        const CHUNK: usize = 8192;
        let mut published: Vec<(usize, Vec<Value>)> = Vec::with_capacity(CHUNK.min(rows.len()));
        for (seq, text) in rows {
            match self.parse_stored_row(table, &defaults, &types, text.as_ref()) {
                Ok(values) => published.push((*seq, values)),
                // Never drop a row because its text form would not parse: the
                // cells are simply that text, which is what the writer stores.
                Err(_) => {
                    let raw = String::from_utf8_lossy(text.as_ref()).into_owned();
                    let cells: Vec<Value> = common::row_text::split(&raw)
                        .into_iter()
                        .map(|c| Value::Str(c.into_owned()))
                        .collect();
                    published.push((*seq, cells));
                }
            }
            if published.len() >= CHUNK {
                also(table, &published)?;
                self.refresh_block_mirror_extra(table, &published)?;
                published.clear();
            }
        }
        if !published.is_empty() {
            also(table, &published)?;
            self.refresh_block_mirror_extra(table, &published)?;
        }
        Ok(())
    }

    /// Direct-from-`Literal` sibling of [`Self::publish_encoded_rows_with`]:
    /// avoids encoding every column into tab-escaped `row_text` only to split
    /// and parse it back cell by cell.
    pub(crate) fn publish_literal_rows_with<F>(
        &self,
        table: &str,
        rows: &[Vec<Literal>],
        rendered: &[Vec<String>],
        seq_at: impl Fn(usize) -> usize,
        mut also: F,
    ) -> Result<()>
    where
        F: FnMut(&str, &[(usize, Vec<Value>)]) -> Result<()>,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let defaults = self.table_defaults(table).unwrap_or_default();
        let types = self.column_types(table).unwrap_or_default();
        const CHUNK: usize = 8192;
        let mut published: Vec<(usize, Vec<Value>)> = Vec::with_capacity(CHUNK.min(rows.len()));
        for (k, (row, ren)) in rows.iter().zip(rendered.iter()).enumerate() {
            let mut values: Vec<Value> = Vec::with_capacity(row.len().max(defaults.len()));
            for (i, lit) in row.iter().enumerate() {
                let ty = types.get(i);
                let ren_str = ren.get(i).map(|s| s.as_str()).unwrap_or("");
                values.push(crate::engine::state::literal_cell_value(lit, ren_str, ty)?);
            }
            while values.len() < defaults.len() {
                let i = values.len();
                values.push(match defaults.get(i).and_then(|d| d.as_deref()) {
                    Some(d) => Value::from_literal(&default_literal(d)),
                    None => Value::Null,
                });
            }
            published.push((seq_at(k), values));
            if published.len() >= CHUNK {
                also(table, &published)?;
                self.refresh_block_mirror_extra(table, &published)?;
                published.clear();
            }
        }
        if !published.is_empty() {
            also(table, &published)?;
            self.refresh_block_mirror_extra(table, &published)?;
        }
        Ok(())
    }

    /// Publishes already-converted canonical row values into the append buffer.
    ///
    /// The INSERT path converts each row once before the commit so the typed WAL
    /// and the block mirror see the same values; this only chunks and forwards
    /// them, matching `publish_literal_rows_with`'s chunked publish.
    pub(crate) fn publish_values_with<F>(
        &self,
        table: &str,
        rows: &[Vec<Value>],
        seq_at: impl Fn(usize) -> usize,
        mut also: F,
    ) -> Result<()>
    where
        F: FnMut(&str, &[(usize, Vec<Value>)]) -> Result<()>,
    {
        if rows.is_empty() {
            return Ok(());
        }
        const CHUNK: usize = 8192;
        let mut published: Vec<(usize, Vec<Value>)> = Vec::with_capacity(CHUNK.min(rows.len()));
        for (k, row) in rows.iter().enumerate() {
            published.push((seq_at(k), row.clone()));
            if published.len() >= CHUNK {
                also(table, &published)?;
                self.refresh_block_mirror_extra(table, &published)?;
                published.clear();
            }
        }
        if !published.is_empty() {
            also(table, &published)?;
            self.refresh_block_mirror_extra(table, &published)?;
        }
        Ok(())
    }

    /// The `(db_id, table_id, table_key)` of a table from its catalog key.
    pub(crate) fn table_ident(&self, table: &str) -> Result<Option<(String, String, String)>> {
        let bare = table.rsplit('.').next().unwrap_or(table);
        for (k, v) in self.storage.catalog.store().scan_prefix(b"catalog|tbl|")? {
            let key = String::from_utf8_lossy(&k).into_owned();
            let parts: Vec<&str> = key.split('|').collect();
            if parts.len() >= 5 && parts[3] == bare {
                return Ok(Some((
                    parts[2].to_string(),
                    String::from_utf8_lossy(&v).into_owned(),
                    key,
                )));
            }
        }
        Ok(None)
    }

    /// The table's own catalog key (`catalog|tbl|{db_id}|{name}|{ts}`), which
    /// the reference carries as `table_key` in `CreateIndexV2`. Empty when the
    /// table has no layout record yet.
    pub(crate) fn table_catalog_key(&self, table: &str) -> Result<String> {
        // `table` may be qualified (`default_db.wdldl`); the catalog key holds
        // the bare name under `catalog|tbl|{db_id}|{bare}|{ts}`.
        let bare = match table.split_once('.') {
            Some((_, bare)) => bare,
            None => table,
        };
        let Some((db_id, _table_id, ts)) = self.storage.catalog.table_record_cached(table)? else {
            return Ok(String::new());
        };
        Ok(storage::catalog_format::catalog_table_key(
            &db_id.to_string(),
            bare,
            ts,
        ))
    }

    /// Turns the captured batch into the reference's typed WAL command (`WalCmdCreateTableV2`,
    /// `WalCmdCreateIndexV2`, …). The catalog writes are still applied to the
    /// store by `commit_at`; replay deliberately skips typed DDL (the catalog
    /// is durable at commit), so this only changes the WAL's bytes.
    pub(crate) async fn table_ddl_lock(&self, table: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let key = self.table_key(table);
        let lock = {
            let mut locks = self.table_ddl_locks.lock().unwrap();
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    pub(crate) async fn ddl_commit_typed<T>(
        &self,
        op: TxnOp,
        f: impl FnOnce() -> Result<T>,
        typed_builder: impl FnOnce(&[(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd>
            + Send
            + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        self.ddl_commit_typed_opts(op, f, typed_builder, true).await
    }

    /// [`Self::ddl_commit_typed`] with work that has to run **after** the commit
    /// but **before** the DDL lock is released.
    ///
    /// `DROP DATABASE` uses this to forget its tables' registry entries. Doing
    /// it after the call returns would run with no lock, so a database and table
    /// re-created in that window (and a write that registered the new table)
    /// could have their entry removed by the older statement.
    pub(crate) async fn ddl_commit_typed_then<T>(
        &self,
        op: TxnOp,
        f: impl FnOnce() -> Result<T>,
        typed_builder: impl FnOnce(&[(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd>
            + Send
            + 'static,
        after_commit: impl FnOnce(&Engine, &T) + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        self.ddl_commit_typed_full(op, f, typed_builder, true, Some(after_commit))
            .await
    }

    pub(crate) async fn ddl_commit_typed_opts<T>(
        &self,
        op: TxnOp,
        f: impl FnOnce() -> Result<T>,
        typed_builder: impl FnOnce(&[(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd>
            + Send
            + 'static,
        check_noop: bool,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        self.ddl_commit_typed_full(op, f, typed_builder, check_noop, None::<fn(&Engine, &T)>)
            .await
    }

    async fn ddl_commit_typed_full<T, A>(
        &self,
        op: TxnOp,
        f: impl FnOnce() -> Result<T>,
        typed_builder: impl FnOnce(&[(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd>
            + Send
            + 'static,
        check_noop: bool,
        after_commit: Option<A>,
    ) -> Result<T>
    where
        T: Send + 'static,
        A: FnOnce(&Engine, &T) + Send + 'static,
    {
        // Lock order: per-table `table_ddl_lock` (if any) -> global `ddl_lock`.
        // Same-table DDL holds `table_ddl_lock` across the commit so same-table
        // index mutations cannot conflict on `CheckConflictTxnStore`. The global
        // `ddl_lock` is held until the commit turn is reserved (or through the
        // commit for `DropDatabase`), then released before the commit for the
        // per-table DDLs: table-id allocations and commit turns share one order,
        // while unrelated tables can still coalesce in `sync_wal_to_seq`.
        let table_guard = match &op {
            TxnOp::CreateTable { table, .. }
            | TxnOp::DropTable { table, .. }
            | TxnOp::CreateIndex { table, .. }
            | TxnOp::DropIndex { table, .. } => Some(self.table_ddl_lock(table).await),
            _ => None,
        };
        let release_before_commit = matches!(
            op,
            TxnOp::CreateTable { .. }
                | TxnOp::DropTable { .. }
                | TxnOp::CreateIndex { .. }
                | TxnOp::DropIndex { .. }
        );
        let ddl_guard = Some(self.ddl_lock.clone().lock_owned().await);
        let (out, mut batch) = self.storage.catalog.capture(f)?;
        // A statement that changes nothing must not spend a timestamp. The
        // reference commits such a transaction through `GetReadCommitTS` — an
        // odd ts, no WAL entry — so `DROP TABLE IF EXISTS <missing>` leaves
        // every later ts where it was. The C++-layout rewrite always emits the
        // whole layout (the sweep deletes it, the rewrite writes it back), so
        // "nothing changed" has to be decided by comparing the batch with the
        // store: a put that would write the same bytes and a delete of a key
        // that is already absent are both no-ops.
        if batch.is_empty() || (check_noop && self.batch_is_noop(&batch)?) {
            return Ok(out);
        }
        let (invalidate_table_name, index_only) = match &op {
            TxnOp::CreateTable { table, .. } | TxnOp::DropTable { table, .. } => {
                (Some(table.clone()), false)
            }
            TxnOp::CreateIndex { table, .. } | TxnOp::DropIndex { table, .. } => {
                (Some(table.clone()), true)
            }
            _ => (None, false),
        };
        let typed_builder: DdlTypedBuilder = Box::new(typed_builder);
        let after_commit: Option<DdlAfterCommit<T>> =
            after_commit.map(|after| Box::new(after) as DdlAfterCommit<T>);
        // The whole commit (turn reservation, WAL append, apply, sync and
        // cache invalidation) runs in an owned task: cancelling the statement
        // future must not drop `CommitRelease` while a detached WAL append is
        // still persisting a replayable frame.
        self.run_admitted(move |engine| {
            Box::pin(async move {
                let _table_guard = table_guard;
                let mut ddl_guard = ddl_guard;
                let turn = engine.txn.reserve_commit_ts();
                let commit_ts = turn.ts();
                if release_before_commit {
                    ddl_guard.take();
                }
                Catalog::restamp(&mut batch, commit_ts);
                let typed = typed_builder(&batch);
                let mut txn = engine.txn.begin();
                // The reference's store type: the conflict matrix reads it, so a DDL
                // meets the appends/updates/compactions that overlap with it
                // (`NewTxn::CheckConflictTxnStore`).
                txn.set_op(op);
                for (key, value) in batch {
                    match value {
                        Some(value) => txn.put(key, value),
                        None => txn.delete(key),
                    }
                }
                if let Some(cmd) = typed {
                    txn.set_typed_commands(vec![cmd]);
                }
                // A DDL's catalog method returns before its transaction commits (it
                // hands the batch back for the WAL and the commit), so the cache has to
                // be dropped again here: a reader between the two would otherwise
                // repopulate it with the pre-commit schema.
                let committed = engine.txn.commit_at_deferred(txn, commit_ts).await;
                if let Some(tbl) = invalidate_table_name.as_deref() {
                    if index_only {
                        engine.storage.catalog.invalidate_table_indexes(tbl);
                    } else {
                        engine.storage.catalog.invalidate_table(tbl);
                    }
                } else {
                    engine.storage.catalog.invalidate_tables();
                }
                let (ts, durability) = committed?;
                // The post-commit registry work must run even when the
                // post-append sync failed: the catalog change is already
                // applied, so skipping callbacks would leave a stale registry
                // for a DROP that recovered frames still mean to apply.
                let _visible = crate::engine::state::BottomGuard::new(&engine.txn, ts);
                if let Some(after) = after_commit {
                    after(engine, &out);
                }
                drop(_visible);
                durability?;
                // The catalog records this DDL wrote are made durable by the commit
                // (`apply_split` flushes the store the moment it takes a batch without
                // RocksDB's log). A directory with `checkpoint_interval = "0s"` keeps
                // its schema across a `kill -9` for that reason, as the reference's
                // does by replaying the typed DDL command.
                Ok(out)
            })
        })
        .await
    }

    /// [`Self::ddl_commit_typed`] for a statement whose data side effects must
    /// not exist before its transaction is published.
    ///
    /// `stage` computes the catalog batch **and** the plan for the effects; it
    /// runs inside the capture, so it sees the schema the statement is
    /// creating. `effects` runs after the conflict check and the WAL write, and
    /// before `finish_bottom` makes the commit visible: a statement that loses
    /// a conflict leaves no buffer cell and no `{id}.col` behind, which is what
    /// lets two DDLs commit without serialising their whole commit phase.
    pub(crate) async fn ddl_commit_with_effects<T, E, F, G>(
        &self,
        table_lock: Option<&str>,
        op: TxnOp,
        stage: impl FnOnce() -> Result<(T, E)>,
        effects: F,
        typed_builder: G,
    ) -> Result<T>
    where
        T: Send + 'static,
        E: Send + 'static,
        F: for<'x> FnOnce(
                &'x Engine,
                E,
                u64,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<()>> + Send + 'x>,
            > + Send
            + 'static,
        G: for<'x> FnOnce(&'x Engine, &'x [(Vec<u8>, Option<Vec<u8>>)]) -> Option<storage::WalCmd>
            + Send
            + 'static,
    {
        // Same-table DDLs (`CREATE TABLE`/`DROP TABLE`/`CREATE INDEX`/`DROP
        // INDEX`) hold the per-table lock across the commit and its effects;
        // the lock order stays per-table -> global `ddl_lock`.
        let table_guard = match table_lock {
            Some(table) => Some(self.table_ddl_lock(table).await),
            None => None,
        };
        // A database drop uses the global lock. Keep it through begin and turn
        // reservation so no drop can commit between capture and this DDL.
        let ddl = self.ddl_lock.clone().lock_owned().await;
        let ((out, plan), mut batch) = self.storage.catalog.capture(stage)?;
        if batch.is_empty() || self.batch_is_noop(&batch)? {
            return Ok(out);
        }
        // The commit, its durability wait and the data-file effects are one
        // owned task: cancelling the statement future must not publish a
        // timestamp whose ADD COLUMN files never reached the blocks.
        self.run_admitted(move |engine| {
            Box::pin(async move {
                let _table_guard = table_guard;
                let publish_before_build = matches!(op, TxnOp::CreateIndex { .. });
                let mut txn = engine.txn.begin();
                let turn = engine.txn.reserve_commit_ts();
                drop(ddl);
                let commit_ts = turn.ts();
                Catalog::restamp(&mut batch, commit_ts);
                let typed = typed_builder(engine, &batch);
                txn.set_op(op);
                for (key, value) in batch {
                    match value {
                        Some(value) => txn.put(key, value),
                        None => txn.delete(key),
                    }
                }
                if let Some(cmd) = typed {
                    txn.set_typed_commands(vec![cmd]);
                }
                let committed = engine.txn.commit_at_deferred(txn, commit_ts).await;
                engine.storage.catalog.invalidate_tables();
                let (ts, durability) = committed?;
                // ADD/DROP COLUMN must publish after their file effects. A new
                // index can serve a scan during construction, so publish its
                // catalog entry before the build to unblock unrelated writers.
                // Both paths keep the table guard and task through the effects.
                let visible = crate::engine::state::BottomGuard::new(&engine.txn, ts);
                let _until_effects = if publish_before_build {
                    drop(visible);
                    None
                } else {
                    Some(visible)
                };
                effects(engine, plan, commit_ts).await?;
                durability?;
                Ok(out)
            })
        })
        .await
    }

    /// Registers a statement with the query registry and returns the guard that
    /// deregisters it. C++ `SessionManager::AddQueryRecord` + `RemoveQueryRecord`.
    pub(crate) fn begin_query<'a>(&'a self, stmt: &Statement, sql: &str) -> QueryGuard<'a> {
        let kind = diagnostics::statement_kind(stmt).to_string();
        let text = sql.trim().to_string();
        let started = std::time::Instant::now();
        let started_wall = std::time::SystemTime::now();
        let query_id = {
            let mut registry = self.queries.lock().unwrap();
            let query_id = registry.next_id();
            registry.add_running(diagnostics::RunningQuery {
                query_id,
                query_kind: kind.clone(),
                query_text: text.clone(),
                started,
                started_wall,
            });
            query_id
        };
        QueryGuard {
            engine: self,
            query_id,
            query_kind: kind,
            query_text: text,
            started,
        }
    }

    /// Executes a `SELECT` and returns its typed rows. The public
    /// [`QueryResult`] renders cells as text, but `INSERT … SELECT` and
    /// `CREATE TABLE … AS SELECT` must preserve values (and NULLs) before
    /// casting them to the target schema.
    pub(crate) fn run_select<'a>(&'a self, stmt: &'a Statement) -> SelectFuture<'a> {
        // `WITH` makes this mutually recursive with `run_select_with_ctes`, so
        // the future is boxed rather than named.
        Box::pin(async move { self.run_select_with_ctes(stmt, &HashMap::new()).await })
    }

    /// [`Self::run_select`] with the CTEs bound by an enclosing `WITH` clause.
    /// Each binding is materialised in order, so a later CTE (and the outer
    /// query) can scan an earlier one.
    pub(crate) async fn run_select_with_ctes(
        &self,
        stmt: &Statement,
        outer_ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
    ) -> Result<(Vec<String>, Batch, Option<usize>)> {
        self.run_select_with_ctes_boxed(stmt, outer_ctes).await
    }

    /// [`Self::run_select_with_ctes`], with the future boxed and `Send`.
    ///
    /// The function is recursive (`WITH` nests), and a self-referential
    /// `async fn` cannot prove its own `Send`ness: the auto-trait check sees
    /// itself through the box and gives up. Naming the recursive call's type as
    /// `dyn Future + Send` breaks that cycle, which is what lets a SELECT run
    /// on a runtime worker and its fan-out be spawned there.
    fn run_select_with_ctes_boxed<'a>(
        &'a self,
        stmt: &'a Statement,
        outer_ctes: &'a HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
    ) -> SelectFuture<'a> {
        Box::pin(async move {
            let mut cte_scope = outer_ctes.clone();
            if let Statement::Select { ctes, .. } = stmt {
                for cte in ctes {
                    // Only the bindings that precede this CTE are visible inside
                    // it, plus anything inherited from an enclosing query.
                    let visible: Vec<String> = cte_scope.keys().cloned().collect();
                    let query = self.qualify_tables_in(cte.query.as_ref(), &visible);
                    // `WITH` nests, so the recursive call is boxed: an `async fn`
                    // cannot name its own future type. `total_hits_count`
                    // belongs to the outermost SELECT only: a CTE's own LIMIT
                    // keeps its early stop instead of counting the whole input
                    // for a count the caller drops.
                    let (mut columns, rows, _total_hits_count) =
                        crate::engine::state::with_total_hits(
                            false,
                            self.run_select_with_ctes_boxed(&query, &cte_scope),
                        )
                        .await?;
                    if !cte.columns.is_empty() {
                        if cte.columns.len() != columns.len() {
                            return Err(Error::Invalid(format!(
                                "WITH query '{}' has {} column(s) available but {} specified",
                                cte.alias,
                                columns.len(),
                                cte.columns.len()
                            )));
                        }
                        columns = cte.columns.clone();
                    }
                    // A CTE is a relation the operators scan, so it is kept as rows.
                    cte_scope.insert(cte.alias.to_ascii_lowercase(), (columns, rows.rows()));
                }
            }
            let Statement::Select {
                items,
                from,
                join,
                where_pred,
                group_by,
                aliases,
                having,
                order_by,
                limit,
                offset,
                limit_expr,
                offset_expr,
                search,
                distinct,
                cross_tables,
                ..
            } = stmt
            else {
                return Err(Error::Invalid("run_select requires a SELECT".into()));
            };
            let single_table = join.is_none() && cross_tables.is_empty();
            // A non-literal LIMIT/OFFSET is evaluated here, before the fast paths
            // below inspect the resolved values.
            let limit_value: Option<u64> = match (limit, limit_expr) {
                (Some(n), _) => Some(*n),
                (None, Some(e)) => Some(self.eval_limit_expr(e)?),
                _ => None,
            };
            let offset_value: Option<u64> = match (offset, offset_expr) {
                (Some(n), _) => Some(*n),
                (None, Some(e)) => Some(self.eval_limit_expr(e)?),
                _ => None,
            };
            // `SELECT count(*)` with no other clause is answered from the key
            // counts alone; the generic path materialises every row.
            //
            // The shortcut only applies to a **base table**: a derived table
            // (`FROM (SELECT …) d`) and a CTE have no catalog row count, so
            // `row_count` answered 0 and `SELECT count(*) FROM (SELECT …)`
            // returned 0 rows while `SELECT *` returned the real ones.
            let countable = from.as_ref().is_some_and(|t| {
                !t.trim_start().to_ascii_uppercase().starts_with("SELECT ")
                    && !cte_scope.contains_key(&t.to_ascii_lowercase())
            });
            if countable
                && single_table
                && where_pred.is_none()
                && group_by.is_empty()
                && having.is_none()
                && order_by.is_empty()
                && limit_value.is_none()
                && offset_value.is_none()
                && search.is_none()
                && !*distinct
                && items.len() == 1
                && aliases.len() <= 1
            {
                if let parser::SelectItem::Aggregate(a) = &items[0] {
                    // `AggFunc` is not re-exported; the debug name is stable.
                    if format!("{:?}", a.func) == "Count" && a.args.is_empty() && !a.distinct {
                        if let Some(t) = from.as_ref() {
                            // `row_count` answers 0 for a table the catalog does
                            // not know, which made `SELECT count(*) FROM typo`
                            // indistinguishable from an empty table. The
                            // reference reports the missing table (3022), so
                            // check it before taking the shortcut.
                            if !self.table_exists(t) {
                                // The `table '<name>' does not exist` spelling
                                // is the one `Error::status_code` maps to 3022.
                                return Err(Error::Invalid(format!("table '{t}' does not exist")));
                            }
                            let n = self.row_count(t)?;
                            let name = aliases
                                .first()
                                .cloned()
                                .flatten()
                                .unwrap_or_else(|| "count(star)".to_string());
                            let total_hits_count =
                                crate::engine::state::total_hits_enabled().then_some(1usize);
                            return Ok((
                                vec![name],
                                Batch::from_rows(vec![vec![Value::Int(n as i64)]]),
                                total_hits_count,
                            ));
                        }
                    }
                }
            }
            // `FROM (SELECT …)`: run the subquery first and scan its result. A
            // `FROM <cte>` uses the rows materialised above the same way.
            let derived: Option<(Vec<String>, Vec<Vec<Value>>)> = match from.as_ref() {
                Some(f) if f.trim_start().to_ascii_uppercase().starts_with("SELECT ") => {
                    Some(self.derived_table(f.trim()).await?)
                }
                Some(f) => cte_scope.get(&f.to_ascii_lowercase()).cloned(),
                None => None,
            };
            // Scalar/EXISTS subqueries are rewritten before planning: the planner
            // has no access to the storage engine. The enclosing relation's columns
            // are the scope a nested query may correlate with - a derived table's
            // or a CTE's columns, else the base table's.
            let outer_columns = match (&derived, from.as_ref()) {
                (Some((columns, _)), _) => columns.clone(),
                (None, Some(table)) => self
                    .table_schema(&self.table_key(table))
                    .unwrap_or_default(),
                (None, None) => Vec::new(),
            };
            // A correlated subquery becomes a dependent join: every nested query
            // that reads this relation's columns is rewritten into a hidden scan
            // column, filled in below once the outer rows are materialised (see
            // `dependent.rs`). Uncorrelated nested queries keep going through the
            // constant folder.
            let dependent = crate::dependent::plan(self, stmt, &outer_columns, &cte_scope)?;
            let stmt: &Statement = dependent.as_ref().map(|d| &d.stmt).unwrap_or(stmt);
            let resolved = self
                .resolve_stmt_subqueries(stmt, &cte_scope, &outer_columns)
                .await?;
            let stmt: &Statement = resolved.as_ref().unwrap_or(stmt);
            // The rewritten statement is the one that gets planned; its clauses
            // shadow the parsed ones (only the nested queries changed).
            let Statement::Select {
                items,
                where_pred,
                group_by,
                having,
                order_by,
                ..
            } = stmt
            else {
                unreachable!("run_select checked the statement is a SELECT");
            };
            // `SELECT … UNNEST(col) …`: expand an array/JSON column into one
            // row per element, then let the normal planner handle WHERE,
            // GROUP BY and aggregates over the expanded relation.
            let mut where_pred = where_pred.clone();
            let mut group_by = group_by.to_vec();
            let mut having = having.clone();
            let mut items_owned: Vec<SelectItem> = items.to_vec();
            let mut unnest_expansion: Option<(String, Vec<Vec<Value>>)> = None;
            let unnest_idx = items_owned.iter().position(|it| {
                matches!(it, SelectItem::Func { name, .. }
                if name.eq_ignore_ascii_case("UNNEST"))
            });
            if let (Some(t), Some(ui)) = (from.as_ref(), unnest_idx) {
                let (arg_col, alias) = match &items_owned[ui] {
                    SelectItem::Func { args, .. } => (
                        match args.first() {
                            Some(ExprAst::Column(c)) => Some(c.clone()),
                            _ => None,
                        },
                        aliases.get(ui).cloned().flatten(),
                    ),
                    _ => (None, None),
                };
                if let Some(col) = arg_col {
                    let schema = self.table_schema(t)?;
                    if let Some(ci) = schema.iter().position(|c| c == &col) {
                        let col_ty = self.column_types(t)?.get(ci).cloned().unwrap_or_default();
                        let float_elems = array_elem_is_float(&col_ty);
                        let is_json_col = is_json_type(&col_ty);
                        // Elements must be typed embeddings: the result
                        // serializer marks a text cell NULL and writes zeros.
                        let elem_embedding = col_ty
                            .trim()
                            .to_ascii_uppercase()
                            .strip_prefix("ARRAY(")
                            .and_then(|r| r.strip_suffix(')'))
                            .map(|inner| inner.trim().to_string())
                            .filter(|inner| crate::engine::types::is_embedding_type(inner));
                        let new_name = alias.unwrap_or_else(|| format!("__unnest_{col}"));
                        let mut out: Vec<Vec<Value>> = Vec::new();
                        for (_seq, row) in self.fetch_rows_with_ids(t).await? {
                            let mut elements: Vec<Value> = Vec::new();
                            // a JSON column's stored text may have been read as
                            // a number, so re-render it before parsing
                            let cell: Option<String> = match row.get(ci) {
                                Some(Value::Str(c)) => Some(c.clone()),
                                Some(other) if is_json_col => Some(other.to_slt_string()),
                                _ => None,
                            };
                            if let Some(cell) = cell {
                                if !is_json_col {
                                    if let Some(elems) = brace_array_elems(&cell) {
                                        for e in elems {
                                            if let Some(elem_ty) = elem_embedding.as_deref() {
                                                match crate::engine::state::embedding_value_from_text(
                                                    elem_ty, &e,
                                                ) {
                                                    Some(value) => elements.push(value),
                                                    None => elements.push(parse_value(&e)),
                                                }
                                                continue;
                                            }
                                            let text = if float_elems { fmt_float6(&e) } else { e };
                                            elements.push(parse_value(&text));
                                        }
                                    }
                                } else {
                                    // JSON elements keep their textual form
                                    match expression::json::parse(&cell) {
                                        Some(expression::json::Json::Arr(items)) => {
                                            for v in items {
                                                elements.push(Value::Str(v.compact()));
                                            }
                                        }
                                        Some(other) => elements.push(Value::Str(other.compact())),
                                        None => {}
                                    }
                                }
                            }
                            for v in elements {
                                let mut r = row.clone();
                                r.push(v);
                                out.push(r);
                            }
                        }
                        // Filters written against the output expression
                        // (`uc2 > 1` is sent as `unnest(c2) > 1`) must see
                        // the expanded column.
                        if let Some(p) = where_pred.as_ref() {
                            where_pred = Some(rewrite_unnest_pred(p, &col, &new_name));
                        }
                        if let Some(p) = having.as_ref() {
                            having = Some(Box::new(rewrite_unnest_pred(p, &col, &new_name)));
                        }
                        group_by = group_by
                            .iter()
                            .map(|g| rewrite_unnest_expr(g, &col, &new_name))
                            .collect();
                        items_owned[ui] = SelectItem::Column(new_name.clone());
                        unnest_expansion = Some((new_name, out));
                    }
                }
            }
            let items: &[SelectItem] = &items_owned;
            // `FROM (SELECT …)`: run the subquery first and scan its result.
            // Its columns become a synthetic table so names resolve. A `FROM <cte>`
            // uses the rows materialised above the same way.
            let from_derived: Option<String> = if derived.is_some() && cross_tables.is_empty() {
                Some("__derived".to_string())
            } else {
                from.clone()
            };
            // The name a nested query uses for this relation: the CTE alias or the
            // base table (the derived-table alias is not in the AST, so a derived
            // table's columns are referenced unqualified).
            let outer_table_name = from.clone().unwrap_or_default();
            let from = &from_derived;
            // A WHERE clause must be a predicate: `WHERE c1` on a
            // non-boolean column is rejected by the reference.
            if let (Some(t), Some(p), None) = (from.as_ref(), where_pred.as_ref(), derived.as_ref())
            {
                self.validate_where_predicate(t, p)?;
            }
            // SUM/AVG require a numeric argument.
            if let (Some(t), None) = (from.as_ref(), derived.as_ref()) {
                self.validate_aggregate_args(t, items)?;
            }
            // `AND`/`OR`/`NOT` take boolean operands: a projected
            // arithmetic expression such as `c1 + 0.1 and c2 - 1.0` is
            // invalid (the reference rejects it).
            for it in items {
                match it {
                    SelectItem::Expr(e) => validate_boolean_expr(e)?,
                    SelectItem::Func { args, .. } => {
                        for a in args {
                            validate_boolean_expr(a)?;
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(_), Some(s)) = (from.as_ref(), search.as_deref()) {
                validate_search_pseudo_columns(s, items)?;
                // an outer WHERE cannot be combined with an in-subsearch filter
                if where_pred.is_some() && s.matches.iter().any(|m| m.filter.is_some()) {
                    return Err(Error::Invalid(
                        "cannot have both a where clause and a subsearch filter".into(),
                    ));
                }
            }
            let mut tables: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(t) = from {
                let cols = match &derived {
                    Some((cols, _)) => cols.clone(),
                    None => self.table_schema(t)?,
                };
                tables.push((t.clone(), cols));
            }
            let mut unnest_rows: Option<Vec<Vec<Value>>> = None;
            if let Some((name, rows)) = unnest_expansion {
                if let Some(entry) = tables.first_mut() {
                    entry.1.push(name);
                }
                unnest_rows = Some(rows);
            }
            for table in cross_tables {
                let (name, columns) = if table
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("SELECT ")
                {
                    let relation = self.derived_table(table).await?;
                    let columns = relation.0.clone();
                    cte_scope.insert(table.clone(), relation);
                    (table.clone(), columns)
                } else if let Some((name, (columns, _))) =
                    cte_scope.get_key_value(&table.to_ascii_lowercase())
                {
                    (name.clone(), columns.clone())
                } else {
                    (table.clone(), self.table_schema(table)?)
                };
                tables.push((name, columns));
            }
            if let Some(JoinClause { table, .. }) = join {
                tables.push((table.clone(), self.table_schema(table)?));
            }
            // SEARCH MATCH: run the search first, then expose its result rows
            // (plus hidden ROW_ID/SIMILARITY/DISTANCE/SCORE columns) as the scan.
            // A derived table's rows are the scan source from the start.
            let mut override_rows: Option<Vec<Vec<Value>>> = derived.map(|(_, rows)| rows);
            // A plain projection answered by the block mirror arrives as a block, not
            // as rows: `direct_projection` hands it over untouched.
            let mut override_block: Option<Batch> = None;
            // The search is **deferred** to `run_plan`, which runs it once the
            // optimizer has pruned the scan's column list. That is what lets
            // `SELECT ROW_ID()` keep none of the table's columns and skip
            // reading the ranked rows, without a second copy of the pruner's
            // decision here. The scan's schema still carries the four hidden
            // columns, so the binder resolves `SCORE()`/`ROW_ID()` against them.
            let mut search_pred: Option<Expr> = None;
            let mut is_search = false;
            if let (Some(_t), Some(_s)) = (from.as_ref(), search.as_deref()) {
                if let Some(p) = where_pred.as_ref() {
                    search_pred = Some(planner::predicate_expr(p, &tables[0].1)?);
                }
                if let Some(entry) = tables.first_mut() {
                    entry
                        .1
                        .extend(planner::SEARCH_HIDDEN_NAMES.iter().map(|x| x.to_string()));
                    is_search = true;
                }
            }
            // Projection-only scan: read just the selected columns from the
            // C++ block mirror when that mirror is as fresh as the row
            // store (plan #87). `SELECT id, name` then avoids decoding the
            // wide columns (embeddings, text) altogether.
            // The projection-only scan reads just the selected columns, so a row it
            // returns has neither the dependent join's hidden columns nor the
            // width the hidden-value pass expects.
            if override_rows.is_none()
                && dependent.is_none()
                && single_table
                && search.is_none()
                && where_pred.is_none()
                && group_by.is_empty()
                && having.is_none()
                && order_by.is_empty()
                && limit_value.is_none()
                && offset_value.is_none()
                && !*distinct
            {
                if let Some(t) = from.as_ref() {
                    override_block = self.try_projection(t, items)?;
                }
            }
            // `ROW_ID()` outside a SEARCH exposes the row's sequence number
            // as a hidden scan column.
            let mut rowid_col = false;
            if search.is_none() {
                if let Some(t) = from.as_ref() {
                    if unnest_rows.is_none() && uses_row_id(items) {
                        if let Some(entry) = tables.first_mut() {
                            entry.1.push("#_row_id".into());
                        }
                        let rows: Vec<Vec<Value>> = self
                            .fetch_rows_with_ids(t)
                            .await?
                            .into_iter()
                            .map(|(seq, mut r)| {
                                r.push(Value::Int(seq as i64));
                                r
                            })
                            .collect();
                        override_rows = Some(rows);
                        rowid_col = true;
                    }
                }
            }
            let _ = rowid_col;
            // `CREATE_TIMESTAMP()` / `DELETE_TIMESTAMP()` are hidden scan
            // columns of every table, exactly like `ROW_ID()` above: the values
            // come from each block's `version` file
            // (`BlockVersion::GetCreateTS`/`GetDeleteTS` in the reference), so
            // the scan appends them and the projection reads them by position.
            if search.is_none() {
                if let Some(t) = from.as_ref() {
                    let (want_create, want_delete) = uses_timestamps(items);
                    if unnest_rows.is_none() && (want_create || want_delete) {
                        let mut stamps = self.row_timestamps(t);
                        if let Some(entry) = tables.first_mut() {
                            if want_create {
                                entry.1.push("#_create_timestamp".into());
                            }
                            if want_delete {
                                entry.1.push("#_delete_timestamp".into());
                            }
                        }
                        let rows: Vec<Vec<Value>> = self
                            .fetch_rows_with_ids(t)
                            .await?
                            .into_iter()
                            .map(|(seq, mut r)| {
                                // A row the blocks do not hold (still in the
                                // append buffer) has no version record. The
                                // reference answers `MAX_TIMESTAMP` past a
                                // version's extent (`BlockVersion::GetCreateTS`
                                // fills `u64::MAX`, which prints as `-1` through
                                // the `kBigInt` column), so it does the same
                                // here rather than inventing a ts.
                                let (create_ts, delete_ts) =
                                    stamps.remove(&seq).unwrap_or((u64::MAX, 0));
                                if want_create {
                                    r.push(Value::Int(create_ts as i64));
                                }
                                if want_delete {
                                    r.push(Value::Int(delete_ts as i64));
                                }
                                r
                            })
                            .collect();
                        override_rows = Some(rows);
                    }
                }
            }
            // An ORDER BY key that names a select alias is rewritten to the
            // corresponding output label.
            let order_keys: Vec<parser::OrderKey> = order_by
                .iter()
                .map(|ok| {
                    let mut ok = ok.clone();
                    if let Some(i) = aliases
                        .iter()
                        .position(|a| a.as_deref() == Some(ok.column.as_str()))
                    {
                        if let Some(item) = items.get(i) {
                            ok.column = planner::item_label(item);
                        }
                    }
                    ok
                })
                .collect();
            if unnest_rows.is_some() {
                override_rows = unnest_rows;
            }
            // The dependent join's value columns belong to the scanned relation, so
            // the statements rewritten by `dependent.rs` resolve them like any
            // other column (the same way `#_row_id` and the search columns work).
            if let Some(dep) = dependent.as_ref() {
                if let Some(entry) = tables.first_mut() {
                    entry.1.extend(dep.column_names());
                }
            }
            // C++ `QueryBinder::BindSelect` is the entry point that turns a parsed
            // `SELECT` into a bound plan; it owns the clause ordering.
            // The SEARCH clause decides which pseudo-columns this statement may
            // read (`SCORE` needs a fusion or a text/tensor match,
            // `DISTANCE`/`SIMILARITY` need a vector match with a matching
            // metric). Building the reduced `SearchExpr` here is what the
            // reference's `BoundSearch` inspects.
            let search_expr = search.as_ref().map(|clause| {
                use planner::bind_context::{
                    KnnDistanceType, MatchExpr, SearchExpr, SparseMetricType,
                };
                let mut match_exprs = Vec::with_capacity(clause.matches.len());
                for m in &clause.matches {
                    match m.kind.to_ascii_uppercase().as_str() {
                        "DENSE" | "VECTOR" => {
                            let metric = match m.args.get(2) {
                                Some(ExprAst::Literal(parser::Literal::Str(s))) => {
                                    s.to_ascii_lowercase()
                                }
                                _ => String::new(),
                            };
                            let kind = match metric.as_str() {
                                "ip" | "inner_product" => KnnDistanceType::InnerProduct,
                                "cosine" => KnnDistanceType::Cosine,
                                "hamming" => KnnDistanceType::Hamming,
                                _ => KnnDistanceType::L2,
                            };
                            match_exprs.push(MatchExpr::Knn(kind));
                        }
                        "SPARSE" => {
                            match_exprs.push(MatchExpr::MatchSparse(SparseMetricType::InnerProduct))
                        }
                        "TENSOR" => match_exprs.push(MatchExpr::MatchTensor),
                        "TEXT" => match_exprs.push(MatchExpr::Match),
                        _ => {}
                    }
                }
                SearchExpr::new(match_exprs, clause.fusion.is_some())
            });
            let mut plan = planner::binder::QueryBinder::new()
                .bind_select_with_search(
                    items,
                    &tables,
                    join.as_ref(),
                    where_pred.as_ref(),
                    &group_by,
                    having.as_deref(),
                    &order_keys,
                    limit_value,
                    offset_value,
                    *distinct,
                    search_expr.as_ref(),
                )?
                .plan;
            // `SELECT sum(c1) AS s` names the output column `s`.
            apply_select_aliases(&mut plan, aliases);
            // A full-text `threshold=` filter is answered by the index: the
            // score needs corpus statistics a row-local predicate cannot see,
            // so resolve the qualifying rows once and feed them down.
            if !is_search && override_rows.is_none() && single_table {
                if let (Some(t), Some(p)) = (from.as_ref(), where_pred.as_ref()) {
                    if let Some((col, query, packed)) = fulltext_index_call(p) {
                        let (opts, hint) = packed.split_once('\u{1}').unwrap_or((&packed, ""));
                        // Only a `threshold=` filter (needs corpus stats) or a
                        // query targeted at a gram index (needs substring
                        // semantics) departs from the row-local term match.
                        let sparsegram = !hint.is_empty()
                            && self
                                .analyzer_of_index(t, hint)
                                .map(|a| a.to_ascii_lowercase().starts_with("sparsegram"))
                                .unwrap_or(false);
                        let has_threshold = opts
                            .split(';')
                            .any(|o| o.trim().to_ascii_lowercase().starts_with("threshold="));
                        if !sparsegram && !has_threshold {
                            override_rows = None;
                        } else if !hint.is_empty() && has_threshold {
                            // A positive threshold needs the index-aware BM25
                            // score, and a named `col@index` must validate and
                            // use that record's analyzer instead of falling back
                            // to the column default. Use the exact provider so
                            // the bare named form agrees with the indexed-scan
                            // path.
                            let schema = self.table_schema(t)?;
                            let expr = planner::predicate_expr(p, &schema)?;
                            let mut ids: Vec<u64> =
                                self.fulltext_filter_mask(t, &expr).await?.iter().collect();
                            ids.sort_unstable();
                            let wanted = if dependent.is_none() {
                                plan_wanted_schema_cols(&schema, &plan, None)
                            } else {
                                None
                            };
                            let mut out =
                                self.fetch_rows_by_ids_wanted(t, &ids, wanted.as_deref())?;
                            if rowid_col {
                                for (r, id) in out.iter_mut().zip(ids.iter()) {
                                    r.push(Value::Int(*id as i64));
                                }
                            }
                            override_rows = Some(out);
                        } else if sparsegram {
                            let schema = self.table_schema(t)?;
                            let needle = query.trim().trim_matches('"').to_lowercase();
                            let keep: Vec<u64> = match schema.iter().position(|c| c == &col) {
                                None => Vec::new(),
                                Some(ci) => self
                                    .fetch_rows_with_ids_wanted(t, &[], Some(&[ci]))
                                    .await?
                                    .into_iter()
                                    .filter(|(_, r)| match r.get(ci) {
                                        Some(Value::Str(s)) => s.to_lowercase().contains(&needle),
                                        Some(v) => {
                                            v.to_slt_string().to_lowercase().contains(&needle)
                                        }
                                        None => false,
                                    })
                                    .map(|(id, _)| id as u64)
                                    .collect(),
                            };
                            let wanted = if dependent.is_none() {
                                plan_wanted_schema_cols(&schema, &plan, None)
                            } else {
                                None
                            };
                            let mut out =
                                self.fetch_rows_by_ids_wanted(t, &keep, wanted.as_deref())?;
                            if rowid_col {
                                for (r, id) in out.iter_mut().zip(keep.iter()) {
                                    r.push(Value::Int(*id as i64));
                                }
                            }
                            override_rows = Some(out);
                        } else {
                            let m = MatchClause {
                                kind: "TEXT".into(),
                                column: col,
                                args: vec![
                                    ExprAst::Literal(Literal::Str(query)),
                                    ExprAst::Literal(Literal::Str(opts.to_string())),
                                ],
                                filter: None,
                            };
                            // Only the row id is read here, so that is the whole
                            // column list the search has to produce.
                            let row_id_only = ["#_row_id".to_string()];
                            let (rows, _) = self
                                .search_text_terms(t, &m, None, &[], &row_id_only)
                                .await?;
                            let mut ids: Vec<u64> = rows
                                .iter()
                                // The row id is the **last** hidden column, as in
                                // the reference (`column_cnt_ - 1`).
                                .filter_map(|r| match r.last() {
                                    Some(Value::Int(i)) => Some(*i as u64),
                                    _ => None,
                                })
                                .collect();
                            // Table order, not score order: this is a WHERE filter.
                            ids.sort_unstable();
                            let wanted = if dependent.is_none() {
                                self.table_schema(t)
                                    .ok()
                                    .and_then(|s| plan_wanted_schema_cols(&s, &plan, None))
                            } else {
                                None
                            };
                            let mut out =
                                self.fetch_rows_by_ids_wanted(t, &ids, wanted.as_deref())?;
                            if rowid_col {
                                for (r, id) in out.iter_mut().zip(ids.iter()) {
                                    r.push(Value::Int(*id as i64));
                                }
                            }
                            override_rows = Some(out);
                        }
                    }
                }
            }
            // index scan: an equality predicate on an indexed single-table
            // column fetches only the matching rows.
            if !is_search && override_rows.is_none() && single_table {
                if let (Some(t), Some(pred)) = (from.as_ref(), where_pred.as_ref()) {
                    if let Some((col, CmpOp::Eq, val)) = pred.as_column_literal() {
                        if let Some(ids) = self.index_lookup(t, col, val) {
                            let wanted = if dependent.is_none() {
                                self.table_schema(t)
                                    .ok()
                                    .and_then(|s| plan_wanted_schema_cols(&s, &plan, None))
                            } else {
                                None
                            };
                            let mut rows =
                                self.fetch_rows_by_ids_wanted(t, &ids, wanted.as_deref())?;
                            if rowid_col {
                                for (r, id) in rows.iter_mut().zip(ids.iter()) {
                                    r.push(Value::Int(*id as i64));
                                }
                            }
                            override_rows = Some(rows);
                        }
                    }
                }
            }
            // C++ `ApplyFastRoughFilter` then `IndexScanBuilder`, the first two
            // optimizer rules. Both need the table's index catalog, which the
            // planner does not own, so the executor binds it to this scan.
            let mut candidate = None;
            let mut unmatchable = false;
            let mut fulltext_substring = false;
            let mut rough_filter_done = false;
            // The scan's catalog, kept so the production optimizer can run the
            // reference's `ApplyFastRoughFilter` rule against the real indexes
            // instead of the empty one `FastRoughFilterRule::default()` carries.
            let mut scan_catalog: Option<planner::index_scan::IndexCatalog> = None;
            let scan_source = plan_scan_of(&plan);
            if single_table && override_rows.is_none() {
                if let (Some(t), Some((_, scan_columns))) = (from.as_ref(), scan_source.as_ref()) {
                    let mut catalog = self.index_catalog(t, scan_columns);
                    // The analyzed form of every `filter_fulltext` query, so the
                    // planner asks the index for the same terms the index holds
                    // (C++ builds a `SearchDriver` from the column's analyzer).
                    if let Some(pred) = where_pred.as_ref() {
                        let bound = planner::predicate_expr(pred, scan_columns)?;
                        catalog.fulltext_terms =
                            self.fulltext_query_terms(t, scan_columns, &bound)?;
                    }
                    scan_catalog = Some(catalog.clone());
                    unmatchable = planner::index_scan::ApplyFastRoughFilter::build(&plan, &catalog)
                        .iter()
                        .any(|binding| {
                            binding.evaluator.tag()
                                == planner::index_scan::FastRoughFilterTag::AlwaysFalse
                        });
                    if !unmatchable {
                        // The reference's first two rules, in its order
                        // (`optimizer_impl.cpp:40-41`): the rough filter, then the
                        // index scan. The rule rewrites the plan into an
                        // `IndexScan` node that owns the evaluator; the executor
                        // reads it back from there.
                        let regex = self.regex_index_catalog(t, scan_columns);
                        let mut index_optimizer = planner::optimize::Optimizer::new();
                        index_optimizer.add_rule(Box::new(
                            planner::optimize::FastRoughFilterRule::new(catalog.clone()),
                        ));
                        index_optimizer.add_rule(Box::new(
                            planner::index_scan::IndexScanRule::new(
                                catalog.clone(),
                                Some(regex.clone()),
                            ),
                        ));
                        plan = index_optimizer.optimize(plan)?;
                        rough_filter_done = true;
                        if let Some(pushed) = plan_index_candidate(&plan) {
                            // A sparse-gram leaf needs the whole-scan cache bypass;
                            // per-leaf matching still follows each index's tokenizer.
                            fulltext_substring = fulltext_has_sparsegram(
                                self,
                                t,
                                scan_columns,
                                &pushed.index_filter,
                            );
                            candidate = Some((*pushed).clone());
                        }
                    }
                }
            }
            // index scan: the planner already merged the predicate into per-column
            // intervals (`Secondary { ranges }`), so an integer range is answered
            // from the sealed chunks and the tail instead of materialising the
            // whole table. This has to run after `IndexScanBuilder` (the candidate
            // only exists from here on) and before `run_plan`; `=` never gets here
            // (see `index_scan_range_rows`).
            if !is_search && override_rows.is_none() && single_table {
                if let (Some(t), Some((_, scan_columns)), Some(candidate)) =
                    (from.as_ref(), scan_source.as_ref(), candidate.as_ref())
                {
                    if let Some(ids) =
                        self.index_scan_range_rows(t, &candidate.evaluator, scan_columns)
                    {
                        let wanted = if dependent.is_none() {
                            self.table_schema(t).ok().and_then(|s| {
                                plan_wanted_schema_cols(&s, &plan, Some((candidate, scan_columns)))
                            })
                        } else {
                            None
                        };
                        let mut rows = self.fetch_rows_by_ids_wanted(t, &ids, wanted.as_deref())?;
                        if rowid_col {
                            for (r, id) in rows.iter_mut().zip(ids.iter()) {
                                r.push(Value::Int(*id as i64));
                            }
                        }
                        override_rows = Some(rows);
                    }
                }
            }
            // The inner side of the dependent join runs once per distinct key over
            // the materialised outer relation; each row then carries the result as
            // an ordinary column, so `WHERE`, `HAVING`, `ORDER BY` and the
            // projection see it through the regular path.
            if let Some(dep) = dependent.as_ref() {
                // With a join the hidden columns belong to the FROM side, which is
                // what the join source consumes as its left input.
                let Some(table) = from.as_ref() else {
                    return Err(Error::Invalid(
                        "correlated subquery needs a source relation".into(),
                    ));
                };
                // `tables` already carries the enclosing relation's columns (a CTE
                // or a derived table has no catalog entry), and a derived table's
                // rows are the scan source from the start. The dependent join's
                // hidden names were appended last: the rows do not have them yet.
                let mut schema = tables
                    .first()
                    .map(|(_, columns)| columns.clone())
                    .unwrap_or_default();
                schema.truncate(schema.len().saturating_sub(dep.column_names().len()));
                let mut rows = match override_rows.take() {
                    Some(rows) => rows,
                    None => self.fetch_rows(table).await?,
                };
                dep.apply(self, &cte_scope, &outer_table_name, &schema, &mut rows)
                    .await?;
                override_rows = Some(rows);
            }
            // A `SEARCH` materialised its rows in the scan's **pruned** layout,
            // not the table's: `None` tells the operators the rows already match
            // `Scan.columns`, so nothing remaps them (a remap would read the
            // table's offsets out of a row that only carries the kept columns).
            let source_columns = if is_search {
                None
            } else {
                tables.first().map(|(_, columns)| columns.clone())
            };
            let (columns, rows, total_hits_count) = self
                .run_plan(
                    plan,
                    &cte_scope,
                    override_rows,
                    override_block,
                    source_columns,
                    candidate,
                    unmatchable,
                    fulltext_substring,
                    scan_catalog,
                    rough_filter_done,
                    search.as_deref().map(|s| (s.clone(), search_pred.clone())),
                )
                .await?;
            Ok((columns, rows, total_hits_count))
        })
    }

    /// Answers `Projection(Scan)` and `Projection(Filter(Scan))` from the
    /// materialised rows, without the operator chain.
    ///
    /// The chain is generic: every row is pushed into a `DataChunk` (cloning
    /// each `Value`), the projection expression is evaluated per row by the
    /// interpreter and the result is copied back out. For a select list that is
    /// nothing but column references - the overwhelming majority of scans - all
    /// of that is a copy of the row. Measured on 40,000 `INT + VARCHAR` rows,
    /// the chain is ~15 ms of a ~28 ms `SELECT id, name`.
    ///
    /// `None` leaves the plan to the operators (an expression in the select
    /// list, an aggregate, a sort, an index scan, ...).
    pub(crate) async fn direct_projection(
        &self,
        plan: &LogicalPlan,
        rows: &mut Option<Vec<Vec<Value>>>,
        block: &mut Option<Batch>,
        source_columns: Option<&Vec<String>>,
    ) -> Result<Option<(Vec<String>, Batch)>> {
        // `SELECT *` (every column, in order, no expression) reaches the
        // executor as a bare scan: the columns the scan names are the result, so
        // the block reader is the whole plan.
        if let LogicalPlan::Scan { table, columns } = plan {
            if block.is_some() || rows.is_some() {
                return Ok(None);
            }
            // Only the `SELECT *` shape: the scan names the table's leading
            // columns in schema order. A reordered or widened list is a
            // projection the operators must apply.
            let Ok(schema) = self.table_schema(table) else {
                return Ok(None);
            };
            if !columns
                .iter()
                .enumerate()
                .all(|(i, name)| schema.get(i) == Some(name))
            {
                return Ok(None);
            }
            let Some(pos): Option<Vec<usize>> = (match source_columns {
                Some(full) => columns
                    .iter()
                    .map(|name| full.iter().position(|c| c == name))
                    .collect::<Option<Vec<_>>>(),
                None => Some((0..columns.len()).collect()),
            }) else {
                return Ok(None);
            };
            let Some(mut batch) = self.read_columns_batch(table, &pos, None)? else {
                return Ok(None);
            };
            batch.columns = columns.clone();
            return Ok(Some((columns.clone(), batch)));
        }
        let LogicalPlan::Projection {
            input,
            exprs,
            names,
        } = plan
        else {
            return Ok(None);
        };
        let mut indices = Vec::with_capacity(exprs.len());
        for expr in exprs {
            match expr {
                Expr::Column(i) => indices.push(*i),
                _ => return Ok(None),
            }
        }
        // The indices are positions in the scan's column list. When the scan
        // was lowered against a *pruned* list while the rows were materialised
        // in the unpruned one (an index scan, a `LazyLoad` projection), the two
        // do not line up and the operators' remapping is what makes the answer
        // right - leave such a plan to them.
        let scan_columns = match &**input {
            LogicalPlan::Scan { columns, .. } => Some(columns),
            LogicalPlan::Filter { input, .. } => match &**input {
                LogicalPlan::Scan { columns, .. } => Some(columns),
                _ => None,
            },
            _ => None,
        };
        let Some(scan_columns) = scan_columns else {
            return Ok(None);
        };
        if indices.iter().any(|i| *i >= scan_columns.len()) {
            return Ok(None);
        }
        // The rows are laid out as `source_columns`; the plan's indices are
        // positions in `scan_columns` (the lowerer prunes the ones the query
        // does not read). Map one onto the other, and - when they differ -
        // compact each row to the scan layout once, so the projection and the
        // predicate index the same list.
        // A name that `source_columns` does not hold means the rows are already
        // in the scan's layout (a `SEARCH` appends hidden columns the table
        // schema has no name for), so no remapping is needed.
        let pos: Vec<usize> = match source_columns {
            Some(full) if full != scan_columns => scan_columns
                .iter()
                .map(|name| full.iter().position(|c| c == name))
                .collect::<Option<Vec<usize>>>()
                .unwrap_or_else(|| (0..scan_columns.len()).collect()),
            _ => (0..scan_columns.len()).collect(),
        };
        let (table, columns, predicate) = match &**input {
            LogicalPlan::Scan { table, columns } => (table, columns, None),
            LogicalPlan::Filter { input, predicate } => match &**input {
                LogicalPlan::Scan { table, columns } => (table, columns, Some(predicate)),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        // The block mirror already answered this projection: it holds exactly
        // the output columns, so the plan's projection is an identity over it.
        if let Some(mut projected) = block.take() {
            if projected.width() == indices.len() {
                projected.columns = names.clone();
                return Ok(Some((names.clone(), projected)));
            }
            *block = Some(projected);
        }
        // A select list that is nothing but columns, with no predicate, is a
        // column selection: the block reader fills the typed buffers of the
        // columns the query names and the block is handed over as it is. No row
        // is built, so nothing is decoded twice.
        if predicate.is_none() && rows.is_none() {
            let wanted: Vec<usize> = indices
                .iter()
                .filter_map(|i| pos.get(*i).copied())
                .collect();
            if wanted.len() == indices.len() {
                if let Some(mut batch) = self.read_columns_batch(table, &wanted, None)? {
                    if batch.data.len() == wanted.len() {
                        batch.columns = names.clone();
                        return Ok(Some((names.clone(), batch)));
                    }
                }
            }
        }
        // Only now that the shape is known is the materialised row set taken:
        // it is the caller's, and a plan this function declines must keep it.
        let mut filtered = false;
        let mut rows = match rows.take() {
            Some(rows) => rows,
            None => {
                let prune = predicate
                    .map(|pred| prune_conditions(pred, columns))
                    .unwrap_or_default();
                // Decode only the columns the projection and the predicate
                // read: on a wide row (an embedding, a tensor) the rest is not
                // even looked at. The reader keeps the row width, so every
                // index the plan carries still lines up.
                // The plan's indices are positions in the scan's (pruned) list;
                // the reader wants positions in the table's.
                let mut needed: Vec<usize> = indices
                    .iter()
                    .filter_map(|i| pos.get(*i).copied())
                    .collect();
                if let Some(pred) = predicate {
                    let mut pred_cols = Vec::new();
                    predicate_columns(pred, &mut pred_cols);
                    needed.extend(pred_cols.iter().filter_map(|i| pos.get(*i).copied()));
                }
                needed.sort_unstable();
                needed.dedup();
                // A predicate runs inside the reader, on the row buffer, so a
                // row it rejects is never built: the plan's indices are in the
                // scan's layout, so the predicate is rewritten to the row's.
                // A predicate is only run inside the reader when it is expected
                // to reject most rows (`=` against a constant): filtering there
                // saves the rejected rows' buffers, while a predicate that
                // matches everything would only add a copy of each row.
                let narrowed = if self.wide_text_columns(table) {
                    None
                } else if let Some(pred) = predicate.filter(|pred| is_equality_predicate(pred)) {
                    let predicate = remap_columns(pred, &pos);
                    let read = self
                        .read_blocks_filtered_values(table, &needed, &prune, &|row: &[Value]| {
                            predicate.eval_predicate(row)
                        })
                        .await
                        .ok();
                    filtered = read.is_some();
                    read
                } else {
                    self.read_blocks_pruned_values(table, &needed, &prune)
                        .await
                        .ok()
                };
                match narrowed {
                    Some((_, rows)) => {
                        // A delete reaches the block's `version` at the next
                        // checkpoint; until then it lives in the table's delete
                        // log. The block reader returns the tombstoned rows
                        // (the count guards in `try_rows` expect them), so this
                        // path - which does not run the row set through
                        // `try_rows` - drops them here.
                        let dead = self
                            .tombstone_set_at(table, crate::read_ts())
                            .unwrap_or_default();
                        rows.into_iter()
                            .filter(|(seq, _)| !dead.contains(*seq as u64))
                            .map(|(_, cells)| cells)
                            .collect()
                    }
                    None => match self
                        .fetch_rows_pruned_wanted(table, &prune, Some(&needed))
                        .await
                        .ok()
                    {
                        Some(rows) => rows,
                        None => return Ok(None),
                    },
                }
            }
        };
        if !pos.iter().copied().eq(0..pos.len()) {
            rows = rows
                .into_iter()
                .map(|row| {
                    pos.iter()
                        .map(|p| row.get(*p).cloned().unwrap_or(Value::Null))
                        .collect()
                })
                .collect();
        }
        if let (Some(pred), false) = (predicate, filtered) {
            rows.retain(|row| pred.eval_predicate(row));
        }
        // The scan already produced the selected columns in order: hand the rows
        // over instead of copying every cell out of them again.
        let identity = indices.iter().copied().eq(0..indices.len());
        let out = if identity {
            for row in &mut rows {
                row.truncate(indices.len());
            }
            rows
        } else {
            rows.into_iter()
                .map(|row| {
                    indices
                        .iter()
                        .map(|i| row.get(*i).cloned().unwrap_or(Value::Null))
                        .collect()
                })
                .collect()
        };
        let mut batch = Batch::from_rows(out);
        batch.columns = names.clone();
        Ok(Some((names.clone(), batch)))
    }

    pub(crate) async fn fetch_rows(&self, table: &str) -> Result<Vec<Vec<Value>>> {
        Ok(self
            .fetch_rows_with_ids(table)
            .await?
            .into_iter()
            .map(|(_, r)| r)
            .collect())
    }

    /// [`Self::fetch_rows`] with block pruning and column subsetting: only
    /// `wanted` schema column indices are decoded (leaving other slots as
    /// `Value::Null` so positions stay aligned).
    pub(crate) async fn fetch_rows_pruned_wanted(
        &self,
        table: &str,
        prune: &[crate::fast_rough_filter::PruneCond],
        wanted: Option<&[usize]>,
    ) -> Result<Vec<Vec<Value>>> {
        if prune.is_empty() && wanted.is_none() {
            return self.fetch_rows(table).await;
        }
        if let Some(rows) = self.try_rows_pruned_wanted(table, prune, wanted).await? {
            return Ok(rows.into_iter().map(|(_, r)| r).collect());
        }
        self.fetch_rows(table).await
    }

    /// [`Self::fetch_rows_with_ids`] with block pruning and column subsetting.
    /// When `wanted` is `Some`, only those schema column indices are decoded;
    /// full-row `row_cache` is not populated with partial rows.
    pub(crate) async fn fetch_rows_with_ids_wanted(
        &self,
        table: &str,
        prune: &[crate::fast_rough_filter::PruneCond],
        wanted: Option<&[usize]>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        if prune.is_empty() && wanted.is_none() {
            return self.fetch_rows_with_ids(table).await;
        }
        if let Some(rows) = self.try_rows_pruned_wanted(table, prune, wanted).await? {
            return Ok(rows);
        }
        self.row_set_from(table).await
    }

    /// Next storage sequence id for `table` (max existing + 1).
    ///
    /// The ids in use are the blocks' (a directory whose rows live there) plus
    /// the append buffer's, which holds the commits above the last checkpoint.
    /// Handing out an id twice would overwrite a row the mirror already holds.
    pub(crate) fn next_row_seq(&self, table: &str) -> Result<usize> {
        // The highest `(segment, rows)` pair the rows already occupy. A write
        // continues in the segment it was in - the one the block layout and the
        // append buffer both point at - not in a fresh one; only an empty table
        // opens the id the catalog says comes next
        // (`MetaTableObject::GetNextSegmentID` reads the segment map, which
        // keeps a retired entry until cleanup).
        let mut max = 0usize;
        for (id, rows) in self.block_segment_row_counts(table) {
            max = max.max(((id as usize) << 32) | rows as usize);
        }
        // Ids only: materialising the rows here would render every typed
        // vector to text for a maximum this reads none of.
        for seq in self.pending_row_ids(table) {
            max = max.max(seq + 1);
        }
        if max == 0 {
            // Nothing written yet: the very first append opens the segment the
            // catalog says comes next, never a retired one
            // (`MetaTableObject::GetNextSegmentID` reads the segment map, which
            // keeps a retired entry until cleanup).
            max = (self.next_segment_id(table) as usize) << 32;
        }
        Ok(max)
    }

    /// Fills `ResultCacheGetter`'s cache with one scan node's rows
    /// (`ResultCacheSetter`): the key is the node shape plus the timestamp the
    /// rows were read at, so a later query at the same timestamp can reuse
    /// them. The write paths clear the cache.
    pub(crate) fn cache_scan_rows(&self, table: &str, columns: &[String], rows: &[Vec<Value>]) {
        if rows.is_empty()
            || !self.result_cache_active()
            || crate::engine::pg_compat::materialization::active()
        {
            return;
        }
        // A scan of this shape is what the getter keys on.
        let node = planner::LogicalPlan::Scan {
            table: table.to_string(),
            columns: columns.to_vec(),
        };
        let key = planner::result_cache::cache_key(&node, self.current_ts());
        self.plan_cache.put(
            key,
            planner::result_cache::CacheContent {
                columns: columns.to_vec(),
                rows: rows.to_vec(),
            },
        );
    }

    /// Non-deleted rows with their storage sequence ids (tombstones are skipped).
    /// Rows shorter than the schema (e.g. after `ALTER TABLE ADD COLUMN`) are
    /// padded with their column defaults.
    pub(crate) async fn fetch_rows_with_ids(
        &self,
        table: &str,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        // No decoded-row cache: a scan reads the block mirror, whose pages are
        // the page cache behind an mmap (`docs/MAP_MANAGER_PLAN.md` §13). The
        // cache this replaced cloned every row out on each hit, so it paid a
        // full `Vec<Value>` per row to avoid decoding - and the pages it saved
        // re-reading were already resident.
        self.row_set_from(table).await
    }

    /// Every live row of `table`, as a scan reads them.
    ///
    /// One place decides where a row comes from - the blocks, plus the append
    /// buffer for the tail above the last checkpoint - so the scan, the count
    /// and the compaction answer from the same set. A table no block can hold
    /// has only the buffer: the port keeps no row journal.
    pub(crate) async fn row_set_from(&self, table: &str) -> Result<Vec<(usize, Vec<Value>)>> {
        // The block mirror is the authoritative value source once it covers every
        // live row; the buffer then only supplies the rows appended since.
        if let Some(rows) = self.try_rows(table).await? {
            return Ok(rows);
        }
        let deleted = self.tombstone_set_at(table, crate::read_ts())?;
        Ok(self
            .pending_rows_for_query(table)?
            .into_iter()
            .filter(|(seq, _)| !deleted.contains(*seq as u64))
            .collect())
    }

    /// Keeps a decoded row set for the next scan, when it is small and scalar.
    ///
    pub(crate) fn fetch_rows_including_deleted(
        &self,
        table: &str,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        self.fetch_rows_including_deleted_from(table, 0)
    }

    /// [`Self::fetch_rows_including_deleted`] from row id `first` on.
    ///
    /// Blocks below `first` are skipped without decoding them and the buffer
    /// starts at `first`, so a reopened engine indexes only the rows its
    /// sealed chunks do not cover.
    pub(crate) fn fetch_rows_including_deleted_from(
        &self,
        table: &str,
        first: usize,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        self.fetch_rows_including_deleted_wanted(table, first..usize::MAX, None)
    }

    /// [`Self::fetch_rows_including_deleted_from`] for a **column subset**.
    ///
    /// A caller that wants one column (an index recovery projecting the column
    /// it indexes) must say so: the unprojected walk decodes every column of
    /// every row, and a MULTIVECTOR column is rendered float by float - three
    /// secondary indexes reopening over the full walk cost 1.4 GB of tensor
    /// text each on rgrep's 62 k-row table.
    ///
    /// Each cell is read back with its column's declared type
    /// ([`decode_owned_cell`]), as a visible scan reads it, so a `VARCHAR` cell
    /// stays the text it was stored as. Inferring the type from the text gave
    /// every index built from these rows `'007'` as the integer 7 and `'1e3'`
    /// as the float 1000: a secondary index keyed the hash of `7`, a full-text
    /// index the token `7`, and neither found the row by its own text.
    /// The append buffer's rows among `cols`, column-aligned like the block
    /// half: only the named columns are materialised, the rest stay `Null`.
    ///
    /// `pending_rows_of` builds every cell of every row - a tensor column
    /// float by float - which an index recovery that wants one column paid for
    /// and then discarded.
    pub(crate) fn pending_columns_from(
        &self,
        table: &str,
        range: std::ops::Range<usize>,
        cols: &[usize],
        seen: &std::collections::HashSet<usize>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        use crate::engine::pg_compat::materialization;
        let key = self.table_key(table);
        let order = self.table_schema_ids(table).unwrap_or_default();
        let fill = self.fill_values(table, &order);
        let tables = self.tables.lock().unwrap();
        let Some(e) = tables.get(&key) else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for k in 0..e.pending_rows.len() {
            let seq = e.pending_rows.row_id(k);
            if !range.contains(&seq) || seen.contains(&seq) {
                continue;
            }
            materialization::reserve_elements::<(usize, Vec<Value>)>(1)?;
            materialization::reserve_elements::<Value>(order.len())?;
            let mut values = vec![Value::Null; order.len()];
            for &col in cols {
                if let Some(&id) = order.get(col) {
                    values[col] = e
                        .pending_rows
                        .read_cell(k, id, fill.get(col))?
                        .map(std::borrow::Cow::into_owned)
                        .unwrap_or(Value::Null);
                }
            }
            rows.push((seq, values));
        }
        Ok(rows)
    }
    pub(crate) fn fetch_rows_including_deleted_wanted(
        &self,
        table: &str,
        range: std::ops::Range<usize>,
        wanted: Option<&[usize]>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let name = self.table_key(table);
        let types = self.column_types(&name).unwrap_or_default();
        let keeps_text: Vec<bool> = types
            .iter()
            .map(|t| crate::blocks::keeps_cell_text(t))
            .collect();
        // The blocks hold every row a segment ever held, tombstoned slots
        // included - which is what the index mirrors count. The append buffer
        // adds the rows above the last checkpoint, exactly as it does for a
        // visible scan.
        let mut rows: Vec<(usize, Vec<Value>)> = self
            .read_blocks_including_deleted_wanted(&name, range.clone(), wanted)?
            .into_iter()
            .map(|(seq, cells)| {
                let row = cells
                    .into_iter()
                    .enumerate()
                    .map(|(col, cell)| {
                        decode_owned_cell(keeps_text.get(col).copied().unwrap_or(false), cell)
                    })
                    .collect();
                (seq, row)
            })
            .collect();
        // The block reader already returns the append buffer's rows; the second
        // pass here re-materialised them only to be deduplicated away. It stays
        // as a fallback (a table whose types cannot be mapped returns no block
        // rows), but it reads the wanted columns when the caller named any.
        let seen: std::collections::HashSet<usize> = rows.iter().map(|(seq, _)| *seq).collect();
        match wanted {
            Some(cols) => rows.extend(self.pending_columns_from(&name, range, cols, &seen)?),
            None => rows.extend(
                self.pending_rows_of(&name)
                    .into_iter()
                    .filter(|(seq, _)| range.contains(seq) && !seen.contains(seq)),
            ),
        }
        rows.sort_by_key(|(seq, _)| *seq);
        Ok(rows)
    }

    /// One column's `(row id, value)` for every row of `table` at or above
    /// `first`, tombstones included.
    ///
    /// The full-text walk only tokenises one column, so it must not decode the
    /// other 92: the block half decodes the named column and the append buffer
    /// half materialises only it. De-duplication, ordering, NULL and default
    /// values are exactly `fetch_rows_including_deleted_wanted`'s.
    pub(crate) fn fetch_column_from(
        &self,
        table: &str,
        idx: usize,
        first: usize,
    ) -> Result<Vec<(usize, Value)>> {
        Ok(self
            .fetch_rows_including_deleted_wanted(table, first..usize::MAX, Some(&[idx]))?
            .into_iter()
            .map(|(seq, cells)| (seq, cells.into_iter().nth(idx).unwrap_or(Value::Null)))
            .collect())
    }

    /// Every row id the table holds, tombstoned slots included, ascending.
    ///
    /// The ids alone: a recovery that only needs to know which rows an index
    /// is missing must not decode the rows to find out. This used to go through
    /// [`Self::read_blocks_including_deleted_from`], which renders **every cell
    /// of every column** and then dropped all of it for the `seq` - a
    /// MULTIVECTOR cell is one `fmt_f32_cpp` per float it holds, so on rgrep's
    /// index (62 k rows, 1.4 GB of tensor text) a reopen spent minutes here
    /// before the first query could start (sampled: all of it inside
    /// `fmt_f32_cpp` under `recover_mem_index`).
    ///
    /// How many rows a block holds is its `version` file's answer - the same
    /// number `decode_rows_of_values` walks (`created.last()`), so the ids are
    /// the ones a decode would have produced, and no column is read.
    pub(crate) fn row_ids_including_deleted(&self, table: &str) -> Result<Vec<usize>> {
        let table = self.qualified_table(table);
        let root = self.blocks_root();
        let mut out = Vec::new();
        for id in self.visible_block_ids(&table) {
            let Ok(block) = self.block_map(&table, &root, id) else {
                continue;
            };
            let rows = block
                .version()
                .created
                .last()
                .map(|c| c.cumulative_row_count.max(0) as usize)
                .unwrap_or(0);
            let base = ((id.segment_id as usize) << 32)
                | (id.block_id as usize * storage::format::DEFAULT_BLOCK_CAPACITY);
            out.extend(base..base + rows);
        }
        // The tail above the last checkpoint is the append buffer's. Its ids are
        // taken as ids - materialising the rows to read their first field would
        // clone every buffered tensor.
        if let Some(entry) = self.tables.lock().unwrap().get(&self.table_key(&table)) {
            out.extend((0..entry.pending_rows.len()).map(|k| entry.pending_rows.row_id(k)));
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Full rows from the C++ block mirror.
    ///
    /// The mirror is a snapshot of the rows that existed when it was written,
    /// so it serves every row whose id it recorded. Rows appended afterwards
    /// (INSERT/COPY/UPDATE, or a column rewrite) are read from the row journal,
    /// and rows deleted afterwards are hidden by their tombstones; no
    /// checkpoint is needed for the mirror to stay authoritative.
    ///
    /// Returns `None` when the table has no block mirror or the mirror does not
    /// match its recorded row ids, so the caller falls back to the KV row store.
    pub(crate) async fn try_rows(&self, table: &str) -> Result<Option<TableRows>> {
        self.try_rows_pruned_wanted(table, &[], None).await
    }

    /// [`Self::try_rows`] with block pruning: a block whose prefilter rules
    /// out the predicate is never decoded.
    pub(crate) async fn try_rows_pruned_wanted(
        &self,
        table: &str,
        prune: &[crate::fast_rough_filter::PruneCond],
        wanted_cols: Option<&[usize]>,
    ) -> Result<Option<TableRows>> {
        let table = if table.contains('.') {
            table.to_string()
        } else {
            format!("{}.{}", self.db(), table.to_ascii_lowercase())
        };
        let table = table.as_str();
        let key = self.table_key(table);
        let schema = self.table_schema(table)?;
        if schema.is_empty() {
            return Ok(None);
        }
        // A mirror that is untouched since it was written is the table: the
        // blocks hold the row set and the values, so no journal scan follows.
        // That is what makes the block layout the storage of record - a
        // directory whose `row:` keys are gone still answers every scan (plan
        // C), and the read costs one pass over the blocks instead of one over
        // the blocks plus one over the KV.
        //
        // `mirror_dirty` is also what a replay sets when it applies a frame
        // above the checkpoint, so a directory that was merely reopened (no WAL
        // tail) takes this path with no snapshot at all: the decoded blocks are
        // the id list.
        let snapshot = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.block_rows.clone());
        let all_cols: Vec<usize>;
        let wanted: &[usize] = match wanted_cols {
            Some(cols) => cols,
            None => {
                all_cols = (0..schema.len()).collect();
                &all_cols
            }
        };
        // All rows still buffered: read them as the `Value`s they already are
        // (see `buffered_rows_values`). The visibility rules are the ones the
        // block reader applies to the same rows.
        if !self.wide_text_columns(table) {
            if let Some(rows) = self.buffered_rows_values(table, wanted_cols)? {
                return Ok(Some(rows));
            }
        }
        let rows = match self.read_blocks_pruned_values(table, wanted, prune).await {
            Ok((_, rows)) => rows,
            Err(error @ Error::ResourceLimit(_)) => return Err(error),
            Err(_) => return Ok(None),
        };
        // The snapshot and the scan both list the rows the mirror makes
        // visible (a tombstoned slot is in neither), so a different length
        // means the mirror was rewritten between the snapshot and the read.
        if let Some(snapshot) = &snapshot {
            // `snapshot` counts the rows the *files* hold; the append buffer
            // adds the ones the commits since the checkpoint wrote, so only a
            // short read means the mirror was rewritten under us.
            if prune.is_empty() && rows.len() < snapshot.len() {
                return Ok(None);
            }
        }
        // The block rows are the answer for everything the files hold, pruned
        // or not. A pruned read simply has fewer of them (the blocks the
        // prefilter ruled out are not decoded).
        let hidden = self.tombstone_set_at(table, crate::read_ts())?;
        let mut out: Vec<(usize, Vec<Value>)> = rows
            .into_iter()
            .filter(|(seq, _): &(usize, Vec<Value>)| !hidden.contains(*seq as u64))
            .collect();
        // A mirror that is untouched since it was written is the whole table.
        // `mirror_dirty` also covers what a replay sets when it applies a frame
        // above the checkpoint, so a directory that was merely reopened takes
        // this path with no snapshot at all: the decoded blocks are the id list.
        if prune.is_empty() && !self.mirror_dirty(table) {
            return Ok(Some(out));
        }
        // The tail above the last checkpoint is the append buffer's: rows it
        // holds that the blocks do not, minus the ones deleted since.
        let have: std::collections::HashSet<usize> = out.iter().map(|(seq, _)| *seq).collect();
        out.extend(
            self.pending_rows_for_query(table)?
                .into_iter()
                .filter(|(seq, _)| !hidden.contains(*seq as u64) && !have.contains(seq)),
        );
        out.sort_by_key(|(seq, _)| *seq);
        Ok(Some(out))
    }

    pub(crate) fn try_projection(
        &self,
        table: &str,
        items: &[SelectItem],
    ) -> Result<Option<Batch>> {
        let table = if table.contains('.') {
            table.to_string()
        } else {
            format!("{}.{}", self.db(), table.to_ascii_lowercase())
        };
        let table = table.as_str();
        let schema = self.table_schema(table)?;
        let mut wanted: Vec<usize> = Vec::new();
        for item in items {
            match item {
                SelectItem::Column(name) => {
                    let base = name.split('.').next_back().unwrap_or(name);
                    let Some(i) = schema.iter().position(|c| c == base) else {
                        return Ok(None);
                    };
                    wanted.push(i);
                }
                _ => return Ok(None),
            }
        }
        if wanted.is_empty() {
            return Ok(None);
        }
        let key = self.table_key(table);
        let snapshot = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.block_rows.clone());
        // No snapshot means nothing has written the mirror in this process (a
        // directory that was merely opened): the block files are still the row
        // set, and the guard below is only there to catch a rewrite that ran
        // under this read.

        // A table whose rows are all still in the append buffer (no checkpoint
        // yet) is read straight out of it: the block reader would render every
        // cell to text and this function would parse it back to the `Value` the
        // buffer already holds.
        if !self.wide_text_columns(table) {
            if let Some(rows) = self.buffered_rows_values(table, Some(&wanted))? {
                let deleted = self.tombstone_set(table)?;
                let kept: Vec<Vec<Value>> = rows
                    .into_iter()
                    .filter(|(seq, _)| !deleted.contains(*seq as u64))
                    .map(|(_, cells)| cells)
                    .collect();
                return Ok(Some(self.block_of(table, &wanted, kept)?));
            }
        }
        // The block mirror is already columnar: fill the typed buffers of the
        // selected columns and hand the block over. The reader applies the
        // tombstones and the append buffer itself, so nothing here rebuilds a
        // row.
        let Some(batch) = self.read_columns_batch(table, &wanted, None)? else {
            return Ok(None);
        };
        // The files alone hold `snapshot.len()` rows; the append buffer adds
        // the ones the commits since the checkpoint wrote. Fewer than the
        // snapshot means the mirror was rewritten under us.
        if snapshot.as_ref().is_some_and(|s| batch.row_count < s.len()) {
            return Ok(None);
        }
        Ok(Some(batch))
    }

    /// Builds a result block out of already materialised rows of the columns
    /// `wanted`, typed from the table's declared types.
    fn block_of(&self, table: &str, wanted: &[usize], rows: Vec<Vec<Value>>) -> Result<Batch> {
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&self.qualified_table(table))?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let mut data: Vec<ColumnData> = wanted
            .iter()
            .map(|pos| ColumnData::new(meta.types.get(*pos).map(String::as_str).unwrap_or("")))
            .collect();
        for row in &rows {
            for (c, column) in data.iter_mut().enumerate() {
                // The rows keep the table's width: the cells this projection
                // does not read are `Null` in them, so the column a result
                // buffer wants is `wanted[c]`, not `c`.
                match row.get(wanted[c]) {
                    Some(value) => column.push_value(value),
                    None => column.push_null(),
                }
            }
        }
        let columns = wanted
            .iter()
            .map(|pos| meta.columns.get(*pos).cloned().unwrap_or_default())
            .collect();
        Ok(Batch::new(columns, data, rows.len()))
    }

    /// The sidecar holding a table's wide (blob-referenced) cells.
    /// Whether a table has a column whose stored text form is not stable across
    /// the write and scan paths (a multi-vector, a tensor, a sparse vector), so
    /// the buffered `Value` fast path must not answer for it and the read goes
    /// through the block decoder instead.
    pub(crate) fn wide_text_columns(&self, table: &str) -> bool {
        match self.storage.catalog.get_table_by_name(table) {
            Ok(Some(meta)) => meta.types.iter().any(|t| {
                let t = t.trim().to_ascii_uppercase();
                t.starts_with("MULTIVECTOR") || t.starts_with("TENSOR") || t.starts_with("SPARSE")
            }),
            _ => false,
        }
    }

    /// Decodes one stored cell of column `col` ([`decode_owned_cell`]).
    pub(crate) fn decode_cell(
        &self,
        _table: &str,
        types: &[String],
        col: usize,
        cell: &str,
    ) -> Result<Value> {
        let declared = types.get(col).map(String::as_str).unwrap_or("");
        if let Some((dimension, element_type)) = crate::blocks::embedding_shape(declared) {
            if cell.eq_ignore_ascii_case("null") {
                return Ok(Value::Null);
            }
            let column_type = crate::blocks::column_type_of(declared).unwrap_or(10);
            return match crate::blocks::encode_value_with_shape(
                declared,
                Some((dimension, element_type)),
                column_type,
                cell,
            ) {
                Ok(Some(bytes)) => Ok(Value::Embedding {
                    dimension,
                    element_type,
                    bytes,
                }),
                Ok(None) => Ok(Value::Null),
                Err(_) => Ok(Value::Embedding {
                    dimension,
                    element_type,
                    bytes: vec![0u8; crate::columnar::embedding_row_width(dimension, element_type)],
                }),
            };
        }
        if crate::blocks::keeps_cell_text(declared) {
            return Ok(decode_owned_cell(true, cell.to_string()));
        }
        Ok(parse_value(cell))
    }

    /// The stored text form of one row, which the block writer and the reader
    /// agree on.
    pub(crate) fn encode_row_stored(
        &self,
        _table: &str,
        row: &[Literal],
        types: &[String],
    ) -> Result<String> {
        Ok(encode_row(row, types))
    }

    /// The stored text of the given row ids, from the blocks (or from the
    /// append buffer for a table the block cursor cannot serve).
    ///
    /// The text form is what the full-text and vector paths score, so they ask
    /// for it directly instead of going through a `Vec<Value>`.
    pub(crate) fn row_texts(&self, table: &str, ids: &[u64]) -> Result<Vec<(usize, Vec<u8>)>> {
        let mut out = Vec::with_capacity(ids.len());
        let mut __fk = 0usize;
        if let Ok(mut cursor) = self.block_cursor(table) {
            for &id in ids {
                let seq = id as usize;
                if let Some(text) = cursor.row(seq)? {
                    out.push((seq, text));
                }
            }
            return Ok(out);
        }
        for &id in ids {
            let seq = id as usize;
            if let Some(text) = self.pending_row_text(table, seq)? {
                out.push((seq, text));
            }
        }
        Ok(out)
    }

    pub(crate) fn fetch_some_rows_with_ids(
        &self,
        table: &str,
        ids: &[u64],
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        self.fetch_some_rows_with_ids_wanted(table, ids, None)
    }

    /// [`Self::fetch_some_rows_with_ids`] decoding only `wanted` columns; the
    /// other slots stay `Value::Null` so schema positions remain aligned.
    pub(crate) fn fetch_some_rows_with_ids_wanted(
        &self,
        table: &str,
        ids: &[u64],
        wanted: Option<&[usize]>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let defaults = self.table_defaults(table).unwrap_or_default();
        let mut out = Vec::with_capacity(ids.len());
        // A point read: the id names its segment, block and slot, so the row
        // comes out of one block (or the append buffer, when it was written
        // after the last checkpoint). The cursor decodes each block the ids
        // touch once, so a bulk statement does not pay a block decode per row.
        if let Ok(mut cursor) = self.block_cursor(table) {
            return cursor.rows_wanted_cols(ids, wanted);
        }
        // A table whose columns have no block layout lives in the buffer only.
        let types = self.column_types(table).unwrap_or_default();
        for &id in ids {
            let seq = id as usize;
            if let Some(text) = self.pending_row_text(table, seq)? {
                let mut row = self.parse_stored_row(table, &defaults, &types, &text)?;
                if let Some(wanted) = wanted {
                    for (i, cell) in row.iter_mut().enumerate() {
                        if !wanted.contains(&i) {
                            *cell = Value::Null;
                        }
                    }
                }
                out.push((seq, row));
            }
        }
        Ok(out)
    }

    /// `IndexBuilder`: builds the HNSW index of `column` from every live row.
    /// The rows go through the same append hook as an insert, so the graph is
    /// the reference's in-memory segment; the next dump seals it into a chunk.
    pub(crate) async fn build_hnsw_index(&self, table: &str, column: &str) -> Result<()> {
        self.build_hnsw_index_of(table, column, None).await
    }

    /// `IndexBuilder` for one catalog record (see
    /// [`Self::hnsw_mem_segments_of`]).
    ///
    /// Async because the build itself fans out: one tokio task per segment.
    /// The rows go through the same append hook an insert does, so the graph is
    /// the reference's in-memory segment; the next dump seals it into a chunk.
    pub(crate) async fn build_hnsw_index_of(
        &self,
        table: &str,
        column: &str,
        only: Option<u64>,
    ) -> Result<()> {
        let schema = self.table_schema(table)?;
        let Some(ci) = schema.iter().position(|c| c == column) else {
            return Ok(());
        };
        let profile = std::env::var_os("INFINITY_PROFILE_IMPORT").is_some();
        let t_read = std::time::Instant::now();
        // Read the column, then hand it to the memory segment as one batch: the
        // reference's `IndexBuilder` calls `InsertVecs` once for the table, and
        // `InsertVecs` builds it in parallel buckets. Feeding the rows one at a
        // time made `CREATE INDEX` a serial point-by-point build.
        // Decoded straight out of the blocks as `f32`, not through the stored
        // text: `read_block_column_including_deleted` renders every cell with
        // `to_slt_string` and `parse_vec_f32` parses it back, which on SIFT 1M
        // (128d) cost ~2.5 s of the build and allocated 128 strings per row on
        // the way. The block already holds exactly these `f32`s.
        let declared = self
            .storage
            .catalog
            .get_table_by_name(&self.table_key(table))
            .ok()
            .flatten()
            .and_then(|meta| meta.types.get(ci).cloned())
            .unwrap_or_default();
        let shape = crate::blocks::embedding_shape(&declared);
        // The graphs this record's rows go into: one per `(index, segment)`.
        let graphs = match only {
            Some(id) => self.hnsw_mem_segments_of(table, column, Some(id))?,
            None => self.hnsw_mem_segments(table, column)?,
        };
        // A `CREATE INDEX` builds every segment's graph **concurrently**, one
        // tokio task each, which is what the reference's per-segment
        // `PopulateIndex` produces once its segments are dispatched. Each task
        // reads only its own segment's rows: the graphs are independent, and a
        // task that read the whole column would multiply the work by the
        // segment count.
        //
        // Within a task the rows are fed one **block** at a time, and
        // `insert_batch` splits that block into per-bucket tasks of its own
        // (`for_each_cpu_bound`), so the build is parallel on both axes.
        let mut inserted = 0usize;
        let t_build = std::time::Instant::now();
        let workers = self.hnsw_build_workers();
        let mut by_segment: std::collections::BTreeMap<
            u32,
            Vec<std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>,
        > = Default::default();
        for graph in graphs {
            let segment = { graph.lock().await.segment };
            by_segment.entry(segment).or_default().push(graph);
        }
        if shape.is_some() {
            // One **tokio task per segment**, as the reference's per-segment
            // `PopulateIndex` is dispatched. Each task builds only its own
            // segment's graph, and inside it `insert_batch` splits each block
            // into per-bucket tasks of its own - so the two axes nest in the
            // reference's order (segments across, buckets within).
            //
            // A task needs an owned engine handle; a bare `Engine` (a unit test
            // that opened a directory itself) has none, and takes the serial
            // pass below, which does the same work.
            let segments: Vec<(u32, Vec<_>)> = by_segment.into_iter().collect();
            // `workers` is the bucket fan-out **inside** a segment, not the
            // number of segments. Clamping it to `segments.len()` made a
            // one-segment build (SIFT 1M fits in one `SEGMENT_ROW_CAPACITY`
            // segment) a single-core graph build - the shape issue #3573
            // reports as "Rust HNSW build is 6x slower".
            let workers = self.hnsw_build_workers();
            let handle = self.engine_handle();
            match handle {
                Some(engine) => {
                    // The task needs owned names: the statement's borrowed ones
                    // cannot outlive it.
                    let table = table.to_string();
                    let column = column.to_string();
                    let total = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let counter = std::sync::Arc::clone(&total);
                    crate::fanout::for_each_async(segments, workers, move |(segment, mems)| {
                        let engine = engine.clone();
                        let total = std::sync::Arc::clone(&counter);
                        let table = table.clone();
                        let column = column.clone();
                        async move {
                            let n = engine
                                .build_hnsw_segment(
                                    &table, &column, ci, shape, segment, mems, workers,
                                )
                                .await?;
                            total.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                            Ok(())
                        }
                    })
                    .await?;
                    inserted = total.load(std::sync::atomic::Ordering::Relaxed);
                }
                _ => {
                    // No engine handle (an engine not held in an `Arc`):
                    // still one segment at a time, but each segment's own
                    // buckets fan out.
                    let mut counts = Vec::new();
                    for (segment, mems) in segments {
                        counts.push(
                            self.build_hnsw_segment(
                                table, column, ci, shape, segment, mems, workers,
                            )
                            .await?,
                        );
                    }
                    inserted = counts.into_iter().sum();
                }
            }
        } else {
            // A column whose declaration carries no dimension (a `TENSOR`
            // family the vector path does not cover) keeps the text route.
            let mut pending: Vec<(u64, Vec<f32>)> = Vec::new();
            for (seq, text) in self.read_block_column_including_deleted(table, ci)? {
                pending.push((seq as u64, parse_vec_f32(&text)));
                if pending.len() >= Self::COPY_BATCH_ROWS {
                    let segment = (pending[0].0 >> 32) as u32;
                    if let Some(mems) = by_segment.get(&segment) {
                        for mem in mems {
                            let rows: Vec<(u64, &Vec<f32>)> =
                                pending.iter().map(|(s, v)| (*s, v)).collect();
                            crate::hnsw_mem::HnswIndexInMem::insert_batch(mem, &rows, workers)
                                .await;
                        }
                    }
                    inserted += pending.len();
                    pending.clear();
                }
            }
            if !pending.is_empty() {
                let segment = (pending[0].0 >> 32) as u32;
                if let Some(mems) = by_segment.get(&segment) {
                    for mem in mems {
                        let rows: Vec<(u64, &Vec<f32>)> =
                            pending.iter().map(|(s, v)| (*s, v)).collect();
                        crate::hnsw_mem::HnswIndexInMem::insert_batch(mem, &rows, workers).await;
                    }
                }
                inserted += pending.len();
            }
        }
        if profile {
            common::log_info!(
                "hnsw build profile: {:?} for {inserted} rows (since statement start {:?})",
                t_build.elapsed(),
                t_read.elapsed()
            );
        }
        // The graph is heap and `memindex_bytes_of` now takes it from `mem_usage`,
        // which no write charged: without this the watermarks never saw a graph
        // `CREATE INDEX` built.
        self.refresh_memindex_charge(table);
        Ok(())
    }

    /// Builds one segment's HNSW graphs, reading only that segment's rows.
    ///
    /// The unit a `CREATE INDEX`'s per-segment task runs. `mems` is every graph
    /// the segment owns (one per HNSW index on the column), because they all
    /// read the same rows.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_hnsw_segment(
        &self,
        table: &str,
        _column: &str,
        ci: usize,
        shape: Option<(usize, i32)>,
        segment: u32,
        mems: Vec<Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>,
        workers: usize,
    ) -> Result<usize> {
        let Some((dim, element_type)) = shape else {
            return Ok(0);
        };
        let mut count = 0usize;
        // One `insert_batch` per block: the block is the reference's batching
        // unit (`InsertVecs(block_offset, ColumnVector &, offset, row_count)`),
        // and `insert_batch` splits it into per-bucket tasks.
        //
        // The batches are collected first and inserted afterwards: the cursor
        // hands them out through a **synchronous** callback, and the insert is
        // an `await` now (its per-bucket fan-out is a task fan-out). A block is
        // at most `DEFAULT_BLOCK_CAPACITY` rows, so holding the segment's
        // batches does not change the peak beyond the copy the insert makes.
        // The whole segment goes to `insert_batch` in **one** call, not one
        // call per block.
        //
        // A block is 8192 rows, which at 8 threads is 8 buckets of 1024 rows -
        // each finishes in milliseconds, so the fan-out spends more time in
        // task setup than in graph construction, and the 122 blocks of a 1M-row
        // segment run strictly one after another (`insert_batch` is awaited).
        // The reference hands `InsertVecs` the whole batch and lets
        // `kBuildBucketSize` decide the split, so a 1M-row build is 8 buckets
        // of 125k, not 122 rounds of 8 x 1024.
        let mut rows: Vec<(u64, Vec<f32>)> = Vec::new();
        {
            let mut cursor = self.block_cursor(table)?;
            cursor.vectors_by_block_of(ci, dim, element_type, Some(segment), &mut |batch| {
                count += batch.len();
                rows.extend(batch.iter().cloned());
                true
            })?;
        }
        for mem in &mems {
            let dims = { mem.lock().await.dims };
            let fit: Vec<(u64, &Vec<f32>)> = rows
                .iter()
                .filter(|(_, v)| v.len() == dims)
                .map(|(seq, v)| (*seq, v))
                .collect();
            if !fit.is_empty() {
                crate::hnsw_mem::HnswIndexInMem::insert_batch(mem, &fit, workers).await;
            }
        }
        Ok(count)
    }

    /// The memory graphs of `table`'s HNSW indexes, topped up from the catalog.
    ///
    /// `only` narrows the result to one index record: a build or a recovery
    /// step feeds rows to **that** index's graph, and the reference's `MemIndex`
    /// is keyed by index id, so a column carrying two HNSW indexes must not
    /// receive the same rows twice through one shared graph.
    pub(crate) fn hnsw_mem_segments_of(
        &self,
        table: &str,
        column: &str,
        only: Option<u64>,
    ) -> Result<Vec<Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>> {
        let key = self.table_key(table);
        let schema = self.table_schema(table)?;
        // Read before the table lock: `segment_row_counts` takes it too, and
        // calling it under the guard self-locked the engine.
        let segments: Vec<(u32, u64)> = self.segment_row_counts(table);
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(key).or_default();
        // One graph per `(index, segment)`, materialised from the catalog's
        // index records and the table's segments. The reference's `MemIndex`
        // map is keyed `idx_seg|{db}|{tbl}|{index_id}|{seg}|mem_index`, so a
        // second `CREATE INDEX … USING HNSW` on a column the first one covers
        // gets graphs of its own, and every segment of a table gets its own.
        {
            let indexes = self.storage.catalog.indexes_of_table(table)?;
            let types = self.column_types(table)?;
            for im in indexes {
                if !im.index_type.eq_ignore_ascii_case("HNSW") {
                    continue;
                }
                let Some(ci) = schema.iter().position(|c| c == &im.column) else {
                    continue;
                };
                let Some(dims) = types.get(ci).and_then(|t| type_dim(t)) else {
                    continue;
                };
                let options = crate::blocks::index_chunk::HnswOptions::from_options(&im.options);
                entry.hnsw_options.insert(im.id, (dims, options));
                for (segment, _) in &segments {
                    entry.hnsw_mem.entry((im.id, *segment)).or_insert_with(|| {
                        Arc::new(tokio::sync::Mutex::new(
                            crate::hnsw_mem::HnswIndexInMem::new_with(dims, &options, *segment),
                        ))
                    });
                }
            }
            entry.hnsw_probed = true;
        }
        let ids: Vec<u64> = match only {
            Some(id) => vec![id],
            None => self.index_ids_on_column(table, column),
        };
        // Every segment's graph for each requested index, ascending by segment
        // so a caller's iteration order is stable.
        Ok(entry
            .hnsw_mem
            .iter()
            .filter(|((id, _), _)| ids.contains(id))
            .map(|(_, m)| Arc::clone(m))
            .collect())
    }

    /// [`Self::hnsw_mem_segments_of`] over every HNSW index on `column`.
    pub(crate) fn hnsw_mem_segments(
        &self,
        table: &str,
        column: &str,
    ) -> Result<Vec<Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>> {
        self.hnsw_mem_segments_of(table, column, None)
    }

    /// Builds (once) the inverted index for a text column from its live rows.
    ///
    /// The build walks the rows one batch at a time, so it can straddle a
    /// compaction - which renumbers every row and drops the cached indexes at a
    /// new `TableEntry::text_epoch`. A build therefore only publishes at the
    /// epoch it started at, and a cached index is only reused when it was
    /// published at the current one (see [`Self::publish_text_index`]). Without
    /// that, a build that read the pre-compaction ids could land *after* the
    /// compaction rebuilt the index: every hit would then name a row the merge
    /// moved, `fetch_some_rows_with_ids` drops those, and `MATCH` answers
    /// nothing on a table full of matches (`TestParallelFulltextIndexReadWrite`,
    /// on the query that runs after its writers stopped).
    pub(crate) async fn text_index_for(
        &self,
        table: &str,
        column: &str,
        tokenizer: TextTokenizer,
    ) -> Result<SharedTextIndex> {
        Ok(self
            .text_index_with_tokenizer(table, column, tokenizer)
            .await?
            .0)
    }

    /// [`Self::text_index_for`] **and** the tokeniser the returned index's
    /// postings were written with.
    ///
    /// The two have to travel together: two `FULLTEXT` indexes on one column may
    /// declare different analyzers, so the caller's `tokenizer` (the column's own
    /// choice, `column_analyzer_name`) is not necessarily the record's. A query
    /// path that pairs the index with the other one cannot look a term up -
    /// `RowFulltextProvider` compares the pair and must give up on a mismatch -
    /// and `filter_fulltext` then keeps every row instead of narrowing. The
    /// caller passes the tokeniser only as the fallback for a record that names
    /// none.
    pub(crate) async fn text_index_with_tokenizer(
        &self,
        table: &str,
        column: &str,
        tokenizer: TextTokenizer,
    ) -> Result<(SharedTextIndex, TextTokenizer)> {
        let (index_id, _) = self.fulltext_record(table, column).ok_or_else(|| {
            Error::Invalid(format!(
                "fulltext index does not exist for column '{column}'"
            ))
        })?;
        self.text_index_with_tokenizer_of_id(table, index_id, column, tokenizer)
            .await
    }

    /// The **cached** index for `column`, or an error — never a build.
    ///
    /// A query may read an index; it may not create one. Building on the read
    /// path meant a `MATCH` decoded the column, tokenised it and filled the gap
    /// between the blocks and the chunks, all inside a statement that was only
    /// asking a question — and it did so again for every column whose cache a
    /// compaction had cleared. The two places that may fill a gap are the open
    /// walk (`recover_mem_index`) and the pass a write runs after its bottom
    /// half (`apply_index_batch`); by the time a client can query, both have
    /// run.
    ///
    /// A missing cache is therefore an internal inconsistency, not a reason to
    /// rebuild: the caller that has another answer (an exact scan) uses it, and
    /// the one that does not reports this.
    ///
    /// **Not for the planner's `filter_fulltext` push-down.** That one is a
    /// narrowing hint whose alternative is decoding every row of every column,
    /// so it keeps the loading form ([`Self::text_index_with_tokenizer`]); see
    /// its comment.
    pub(crate) async fn cached_text_index_for(
        &self,
        table: &str,
        column: &str,
    ) -> Result<SharedTextIndex> {
        let (index_id, _) = self.fulltext_record(table, column).ok_or_else(|| {
            Error::Invalid(format!(
                "fulltext index does not exist for column '{column}'"
            ))
        })?;
        self.cached_text_index_of_id(table, index_id, column).await
    }

    /// [`Self::cached_text_index_for`] for **one** catalog record.
    ///
    /// The listed index is reused only while it still describes the visible
    /// layout (`built_epoch == text_epoch` and not older than `text_min_ts`),
    /// which is the same test `usable_text_index` applies; a stale entry is a
    /// miss, not something to rebuild here.
    pub(crate) async fn cached_text_index_of_id(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
    ) -> Result<SharedTextIndex> {
        let tkey = self.table_key(table);
        let cached = {
            let tables = self.tables.lock().unwrap();
            tables.get(&tkey).and_then(|entry| {
                entry
                    .text
                    .get(&index_id)
                    .filter(|_| {
                        entry
                            .text_built
                            .get(&index_id)
                            .is_some_and(|(built_epoch, built_ts)| {
                                *built_epoch == entry.text_epoch && *built_ts >= entry.text_min_ts
                            })
                    })
                    .cloned()
            })
        };
        cached.ok_or_else(|| {
            // `Storage` rather than `Invalid`: the statement is well formed and
            // the index exists, so this is the engine's own state being
            // unexpected. It says where the row would have been loaded, because
            // the reader that hits it has to know it is a bug and not a typo.
            Error::Storage(format!(
                "full-text index of '{table}.{column}' is not loaded; \
                 it is filled at open and after a write, never by a query"
            ))
        })
    }

    /// [`Self::text_index_with_tokenizer`] for **one** catalog record.
    ///
    /// The write path needs this form: a column may carry two `FULLTEXT`
    /// indexes (with different analyzers), and each owns its own cached index.
    /// Resolving by column returned the first record's handle for both, so the
    /// same documents were published into one index twice.
    pub(crate) async fn text_index_with_tokenizer_of_id(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
        tokenizer: TextTokenizer,
    ) -> Result<(SharedTextIndex, TextTokenizer)> {
        let record = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()
            .and_then(|list| list.into_iter().find(|im| im.id == index_id));
        let tokenizer = match &record {
            Some(record) => TextTokenizer::of_record(record, tokenizer),
            None => tokenizer,
        };
        let index = self
            .text_index_for_id(table, index_id, column, tokenizer.clone())
            .await?;
        Ok((index, tokenizer))
    }

    /// The `(id, name)` of the full-text record a plain `MATCH TEXT` or
    /// `filter_fulltext` resolves to on `column`.
    ///
    /// A sparse-gram record is the one `regex()` narrows with (`index=`), not the
    /// one a term search reads, so a column carrying both is answered by the
    /// regular analyzer - the same preference `column_analyzer_name` applies to
    /// the column's tokeniser (`filter_regex_multi_index.slt`).
    fn fulltext_record(&self, table: &str, column: &str) -> Option<(u64, String)> {
        let records: Vec<(u64, String)> = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .filter(|im| im.column == column && im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            .filter(|im| im.id > 0)
            .map(|im| (im.id, im.name))
            .collect();
        records
            .iter()
            .find(|(_, name)| {
                !matches!(
                    self.analyzer_of_index(table, name)
                        .as_deref()
                        .and_then(|name| analyzer::parse_analyzer_name(name).ok()),
                    Some(analyzer::AnalyzerName::SparseGram { .. })
                )
            })
            .or_else(|| records.first())
            .cloned()
    }

    /// The catalog id of the full-text index on `column` - the first one when
    /// the column has several, which is what the reference's
    /// `TableIndexMeta::GetIndexBase` resolves for a plain `MATCH TEXT`.
    pub(crate) fn fulltext_index_id(&self, table: &str, column: &str) -> Option<u64> {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case("FULLTEXT"))
            .map(|im| im.id)
            .filter(|id| *id > 0)
    }

    /// [`Self::text_index_build`] for one specific index id.
    pub(crate) async fn text_index_for_id(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
        tokenizer: TextTokenizer,
    ) -> Result<SharedTextIndex> {
        // Boxed and stated `Send`: the build holds a `std::sync::MutexGuard`
        // in nested scopes, and an auto-inferred `async fn` body cannot prove
        // its own `Send`ness across those (the same cycle `run_select` has).
        // Naming the type as `dyn Future + Send` breaks it.
        let built: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SharedTextIndex>> + Send + '_>,
        > = Box::pin(self.text_index_build(table, index_id, column, tokenizer));
        built.await
    }

    /// Where the documents of `probe` live in the cached index of `index_id`,
    /// for a concurrent test that answered short.
    ///
    /// A `MATCH` that returns fewer rows than the table holds has exactly three
    /// shapes, and they are told apart by looking at one row: the document is
    /// **missing** from every source (a seal wrote a chunk that spans the row
    /// without a document for it, or a rebuild resumed past it), it is **there
    /// but retired** (`overridden`), or it is there and the row could not be
    /// fetched (the block side, not this index). The counts alone cannot say
    /// which: `total_docs` is what decides whether the cache is reused at all.
    #[cfg(debug_assertions)]
    pub(crate) fn text_index_state(&self, table: &str, index_id: u64, probe: &[u64]) -> String {
        let tkey = self.table_key(table);
        let (shared, live_rows, epoch, built) = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return format!("{table}: no table entry");
            };
            (
                entry.text.get(&index_id).cloned(),
                entry.live_rows,
                entry.text_epoch,
                entry.text_built.get(&index_id).copied(),
            )
        };
        let Some(shared) = shared else {
            return format!("{table}#{index_id}: nothing cached (live_rows={live_rows:?})");
        };
        // `try_read`: this is the synchronous debug dump.
        let Ok(index) = shared.try_read() else {
            return format!("{table}#{index_id}: index locked");
        };
        let mut out = format!(
            "{table}#{index_id} epoch={epoch} built={built:?} live_rows={live_rows:?} \
             total_docs={} covered={} overridden={} pending_publish={:?} inflight={}",
            index.total_docs(),
            index.covered_rows(),
            index.overridden.len(),
            index.pending_publish,
            index.inflight.is_some(),
        );
        for (at, segment) in index.reader.segments.iter().enumerate() {
            out.push_str(&format!(
                "\n  seg{at} {} span={} live={} range={:?}",
                segment.reader.base_name(),
                segment.docs,
                segment.live_docs,
                segment.reader.row_range(),
            ));
        }
        for (at, tail) in index.tails().enumerate() {
            out.push_str(&format!(
                "\n  tail{at} docs={} loop_range={:?}",
                tail.pending_docs(),
                tail.row_range,
            ));
        }
        for row in probe {
            let in_tail = index.tails().any(|tail| tail.docs.contains_key(row));
            let chunks: Vec<&str> = index
                .reader
                .segments
                .iter()
                .filter(|segment| segment.reader.doc_len_of_row(*row).is_some())
                .map(|segment| segment.reader.base_name())
                .collect();
            out.push_str(&format!(
                "\n  row {row}: overridden={} in_tail={in_tail} in_chunks={chunks:?}",
                index.overridden.contains(row),
            ));
        }
        out
    }

    /// [`Self::text_index_state`] for an **integration** test.
    ///
    /// Those tests are separate crates, so a `pub(crate)` debug dump is not
    /// reachable from them; this is the one entry point they need to report
    /// what a short `MATCH` answer saw.
    // `debug_assertions`, not `cfg(test)`: an integration test links the
    // library built **without** `cfg(test)`, so only this reaches it (the same
    // reason `storage::mapped::test_guard` is gated this way).
    #[cfg(debug_assertions)]
    pub fn text_index_state_of(&self, table: &str, probe: &[u64]) -> Option<String> {
        let index_id = self.fulltext_index_id(table, "body")?;
        Some(self.text_index_state(table, index_id, probe))
    }

    /// [`Self::spann_state`] for an **integration** test (same gating reason as
    /// [`Self::text_index_state_of`]).
    #[cfg(debug_assertions)]
    pub fn spann_state_of(
        &self,
        table: &str,
        column: &str,
        probe: &[u64],
        query: Option<&[f32]>,
    ) -> Option<String> {
        let index_id = self
            .index_ids_on_column_of_kind(table, column, &["SPANN"])
            .into_iter()
            .next()?;
        Some(self.spann_state(table, index_id, probe, query))
    }

    /// [`Self::hnsw_state`] for an **integration** test (same gating reason as
    /// [`Self::text_index_state_of`]).
    #[cfg(debug_assertions)]
    pub fn hnsw_state_of(&self, table: &str, column: &str, probe: &[u64]) -> Option<String> {
        let index_id = self
            .index_ids_on_column_of_kind(table, column, &["HNSW"])
            .into_iter()
            .next()?;
        Some(self.hnsw_state(table, index_id, probe))
    }

    /// What this HNSW index holds, beside the live row count the query path
    /// compares it against.
    ///
    /// `all_covered` (`knn_scan.rs`) decides from a **count** - "as many labels
    /// as live rows" - that the graph answers for the whole table, and then
    /// returns only what the traversal found. Two things make that count a lie:
    /// labels that name a row twice (a chunk written over a span another chunk
    /// already covers) inflate it, and a graph whose traversal reaches fewer
    /// nodes than it labels answers a short top-k while claiming coverage.
    /// `labelled` / `unique` / `nodes` per chunk are what tell them apart.
    #[cfg(debug_assertions)]
    pub fn hnsw_state(&self, table: &str, index_id: u64, probe: &[u64]) -> String {
        let tkey = self.table_key(table);
        let tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get(&tkey) else {
            return format!("{table}: no table entry");
        };
        let segments = entry.vector.get(&index_id).cloned().unwrap_or_default();
        let mems: Vec<(
            u32,
            std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>,
        )> = entry
            .hnsw_mem
            .iter()
            .filter(|((id, _), _)| *id == index_id)
            .map(|((_, segment), m)| (*segment, std::sync::Arc::clone(m)))
            .collect();
        let mut out = format!(
            "{table}#{index_id} live_rows={:?} chunks={} mems={}",
            entry.live_rows,
            segments.len(),
            mems.len()
        );
        let mut all: std::collections::HashSet<u32> = Default::default();
        let mut labelled = 0usize;
        for (at, seg) in segments.iter().enumerate() {
            let labels: &[u32] = &seg.labels;
            all.extend(labels.iter().copied());
            labelled += labels.len();
            let holds: Vec<u64> = probe
                .iter()
                .copied()
                .filter(|row| labels.contains(&(*row as u32)))
                .collect();
            out.push_str(&format!(
                "\n  seg{at} chunk={} nodes={} labels={} range={:?} stamp={:?} entry={:?} level={} holds={holds:?}",
                seg.chunk_id,
                seg.index.len(),
                labels.len(),
                labels
                    .iter()
                    .copied()
                    .min()
                    .zip(labels.iter().copied().max()),
                seg.stamp,
                seg.index.index().entry_point(),
                seg.index.index().max_level(),
            ));
        }
        for (at, (segment, mem)) in mems.iter().enumerate() {
            match mem.try_lock() {
                Ok(mem) => {
                    labelled += mem.rows().len();
                    all.extend(mem.rows().iter().map(|row| *row as u32));
                    let holds: Vec<u64> = probe
                        .iter()
                        .copied()
                        .filter(|row| mem.rows().contains(row))
                        .collect();
                    out.push_str(&format!(
                        "\n  mem{at} segment={segment} nodes={} rows={} entry={:?} level={} holds={holds:?}",
                        mem.index().len(),
                        mem.rows().len(),
                        mem.index().entry_point(),
                        mem.index().max_level(),
                    ));
                }
                Err(_) => out.push_str(&format!("\n  mem{at} segment={segment} locked")),
            }
        }
        out.push_str(&format!("\n  labelled={labelled} unique={}", all.len()));
        out
    }

    /// What this SPANN index holds, as three numbers a short `MATCH VECTOR`
    /// answer has to be judged against.
    ///
    /// The query path decides "the tree covers the table" from the handle's
    /// **directory count** (`ChunkChain::len`, the `members` of every reachable
    /// leaf) and skips the exact scan for the rows it claims. That count is a
    /// declaration, not a page read: a leaf whose `members` over-claims makes
    /// the tree look complete while the rows behind the claim are in no slot
    /// page - and then nothing answers for them, neither the tree (they are
    /// not in it) nor the exact scan (they are "covered"). So the dump prints
    /// the declaration (`len`) beside the rows the slot pages actually name
    /// (`row_ids` / `coverage`), per chain.
    #[cfg(debug_assertions)]
    pub fn spann_state(
        &self,
        table: &str,
        index_id: u64,
        probe: &[u64],
        query: Option<&[f32]>,
    ) -> String {
        use crate::spann_mem::SpannHandle;
        let tkey = self.table_key(table);
        let (handle, tail, live_rows) = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(&tkey) else {
                return format!("{table}: no table entry");
            };
            (
                entry.spann.get(&index_id).cloned(),
                entry.spann_mem.get(&index_id).cloned(),
                entry.live_rows,
            )
        };
        let mut out = format!(
            "{table}#{index_id} live_rows={live_rows:?} handle={} tail={}",
            handle
                .as_ref()
                .map(|h| h.len().to_string())
                .unwrap_or_else(|| "absent".to_string()),
            tail.as_ref()
                .map(|t| t.len().to_string())
                .unwrap_or_else(|| "absent".to_string()),
        );
        let mut covered: std::collections::HashSet<u64> = Default::default();
        if let Some(handle) = &handle {
            let ids = handle.row_ids();
            covered.extend(ids.iter().copied());
            out.push_str(&format!(
                "\n  handle row_ids={} dim={}",
                ids.len(),
                handle.dim()
            ));
            if let SpannHandle::File(chains) = handle.as_ref() {
                for (at, entry) in chains.iter().enumerate() {
                    let chain = &entry.chain;
                    let cov = chain.coverage();
                    out.push_str(&format!(
                        "\n  chain{at} len={} leaves={} slot_rows={} duplicates={} dangling={} covered={}",
                        chain.len(),
                        chain.tree_meta().len(),
                        cov.rows,
                        cov.duplicates.len(),
                        cov.dangling.len(),
                        entry.covered
                    ));
                    let Some(query) = query else { continue };
                    // Which leaf holds the probe row, and does the descent's
                    // own bound (`|q − centroid| − radius`) already exclude it?
                    // A row inside a leaf whose sphere does not reach it is
                    // invisible no matter how wide the beam is.
                    for meta in chain.tree_meta() {
                        let rows = chain.slot_row_ids(meta.key).unwrap_or_default();
                        if !rows.iter().any(|r| probe.contains(r)) {
                            continue;
                        }
                        let centroid_distance: f32 = query
                            .iter()
                            .zip(&meta.centroid)
                            .map(|(a, b)| (a - b) * (a - b))
                            .sum::<f32>()
                            .sqrt();
                        // `slot_members` reads the codes as well as the ids: a
                        // `None` here means the leaf's ids name the row but its
                        // codes cannot be read, so every scan skips the leaf
                        // while coverage counts the row as held.
                        let members = chain.slot_members(meta.key);
                        // Each member's own declaration, `‖x − c‖` in its code,
                        // against the radius the same page claims. `radius` is
                        // written as the max over the members (`make_leaf`,
                        // `insert`, `merge` all widen it), so a member outside it
                        // says the radius was written short - the one violation
                        // `partition`'s own test forbids and a chunk has no test
                        // for.
                        let (mut worst_norm, mut outside) = (0.0f32, 0usize);
                        for member in members.iter().flatten() {
                            worst_norm = worst_norm.max(member.code.norm);
                            if member.code.norm > meta.radius + 1e-4 {
                                outside += 1;
                            }
                        }
                        // `tree_meta()` lists every key the chain can name,
                        // retired leaves included: a leaf a merge emptied keeps
                        // its old slot page in an older layer and is named there
                        // while no descent from the root reaches it. A row whose
                        // only copy sits in such a leaf is `covered` and
                        // unanswerable at the same time, which is the difference
                        // between "the tree lost it" and "the tree hides it".
                        let reachable = {
                            let mut seen = std::collections::HashSet::new();
                            let mut stack = vec![chain.root()];
                            let mut found = false;
                            while let Some(key) = stack.pop() {
                                if !seen.insert(key) {
                                    continue;
                                }
                                if key == meta.key {
                                    found = true;
                                    break;
                                }
                                stack.extend(chain.children(key));
                            }
                            found
                        };
                        out.push_str(&format!(
                            "\n  chain{at} leaf {} holds the probe: ids={} members={:?} \
                             declared={} level={} radius={:.4} |q−centroid|={:.4} \
                             bounded={} codes_readable={} reachable={} \
                             max_member_norm={:.4} members_outside_radius={}",
                            meta.key,
                            rows.len(),
                            members.as_ref().map(|m| m.len()),
                            meta.members,
                            meta.level,
                            meta.radius,
                            centroid_distance,
                            centroid_distance <= meta.radius + 1e-4,
                            members.is_some(),
                            reachable,
                            worst_norm,
                            outside
                        ));
                    }
                    for topn in [10usize, 1024] {
                        let hits = chain.search(query, topn, Some(usize::MAX));
                        out.push_str(&format!(
                            "\n  chain{at} search(topn={topn}, beam=all) -> {} rows, probe in={}",
                            hits.len(),
                            hits.iter().any(|(id, _)| probe.contains(id))
                        ));
                    }
                }
            }
        }
        if let Some(tail) = &tail {
            covered.extend(tail.row_ids());
        }
        for row in probe {
            out.push_str(&format!("\n  row {row}: covered={}", covered.contains(row)));
        }
        out
    }

    /// The cached index for `index_id`, when it belongs to the current layout and
    /// already holds every one of the `reserved` live rows, plus the table's
    /// `text_epoch` - a build publishes at it.
    ///
    /// Split out of [`Self::text_index_build`] because the build asks twice: on
    /// the fast path, and again under the directory's write gate, where another
    /// build may have published while this one waited for it.
    async fn usable_text_index(
        &self,
        key: &str,
        tkey: &str,
        index_id: u64,
        reserved: usize,
    ) -> (Option<SharedTextIndex>, u64) {
        // Clone the `Arc` and let go of `tables` before the index is locked.
        // A query holds the index's *read* guard while it fetches rows
        // (`search_text_terms`), and that fetch needs `tables`
        // (`visible_block_ids` -> `block_index_for`); taking the index lock
        // under `tables` here closes a cycle as soon as a writer (the appender)
        // is pending: nobody can make progress, and every later statement
        // queues behind the frozen `tables`.
        let (cached, epoch) = {
            let tables = self.tables.lock().unwrap();
            match tables.get(tkey) {
                // A cached index built before the last bump belongs to the
                // layout that bump retired, and one built before the last
                // visible compaction read the source segments: both name row
                // ids nothing owns any more.
                Some(entry) => (
                    entry
                        .text
                        .get(&index_id)
                        .filter(|_| {
                            entry.text_built.get(&index_id).is_some_and(
                                |(built_epoch, built_ts)| {
                                    *built_epoch == entry.text_epoch
                                        && *built_ts >= entry.text_min_ts
                                },
                            )
                        })
                        .cloned(),
                    entry.text_epoch,
                ),
                None => (None, 0),
            }
        };
        let Some(idx) = cached else {
            return (None, epoch);
        };
        let (complete, segments, tail, overridden) = {
            let g = idx.read().await;
            (
                // **Coverage, not BM25's `N`.** A row with no text is a row this
                // index still accounts for; measuring with `total_docs` made an
                // index that covered the table look short whenever any row was
                // text-less, so every statement rebuilt it and nothing past the
                // rebuild's resume point ever answered.
                g.covered_rows(),
                g.reader.segments.len(),
                g.tails().map(|m| m.pending_docs()).sum::<usize>(),
                g.overridden.len(),
            )
        };
        if complete >= reserved {
            if ft_trace_enabled(key) {
                common::log_info!(
                    "[FT] {key} reuse docs={complete} reserved={reserved} segs={segments} tail={tail} overridden={overridden}"
                );
            }
            return (Some(idx), epoch);
        }
        if ft_trace_enabled(key) {
            common::log_info!(
                "[FT] {key} rebuild: cached docs={complete} < reserved={reserved} segs={segments} tail={tail} overridden={overridden}"
            );
        }
        (None, epoch)
    }

    /// Builds the index for one column from the rows (see [`Self::text_index_for`]).
    ///
    /// The build reads once, so its postings describe exactly the snapshot the
    /// statement sees; a merge that commits while it runs therefore invalidates
    /// the *cache*, never the answer - see [`TextPublish`].
    ///
    /// **One of the two places that may fill a gap.** The other is
    /// `recover_mem_index`; a query reads what these left behind
    /// (`cached_text_index_for`) and never builds.
    pub(crate) async fn text_index_build(
        &self,
        table: &str,
        index_id: u64,
        column: &str,
        tokenizer: TextTokenizer,
    ) -> Result<SharedTextIndex> {
        let key = mem_index_key(table, index_id);
        let tkey = self.table_key(table);
        // A bulk load that bypasses the DML hooks would leave the index short of
        // rows; compare against the published row count and rebuild. Prefer the
        // counter the write paths maintain: `row_count` walks the blocks'
        // `version` files, which costs milliseconds on a table of a few blocks
        // and must not run on the query path.
        //
        // `live_rows` is the count an abandoned row set is measured against;
        // `segments` is the layout a catalog chunk has to belong to (the filter
        // below). Both come from the one snapshot of the table.
        let (reserved, live_segments) = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&tkey) {
                Some(entry) => {
                    materialization::reserve_elements::<u64>(entry.segments.len())?;
                    (
                        entry.live_rows,
                        Some(
                            entry
                                .segments
                                .keys()
                                .copied()
                                .collect::<std::collections::HashSet<u32>>(),
                        ),
                    )
                }
                None => (None, None),
            }
        };
        // A zero counter means one of two things, and only one of them makes an
        // empty index complete: the table really is empty, or a reader published
        // `cache_row_set`'s count from a snapshot it took while the rows were
        // still staged in an import (`COPY` writes its blocks when the statement
        // commits, not per batch). In the second case `complete >= reserved` is
        // true for *any* index - an empty one built on the empty table included -
        // and that index is then served to every query until the process
        // restarts, which is the reported "one table returns no full-text rows,
        // `COUNT(*)` is right". Confirm the zero against the blocks (one
        // `version` read on a table that is genuinely empty) and repair the
        // counter with what they say.
        let reserved = match reserved {
            Some(n) if n > 0 => n,
            _ => {
                let published = self.row_count(table).unwrap_or(0);
                if published > 0 {
                    self.tables
                        .lock()
                        .unwrap()
                        .entry(tkey.clone())
                        .or_default()
                        .live_rows = Some(published);
                }
                published
            }
        };
        let (cached, epoch) = self
            .usable_text_index(&key, &tkey, index_id, reserved)
            .await;
        if let Some(idx) = cached {
            return Ok(idx);
        }
        let col = self
            .storage
            .catalog
            .with_cached_table(table, |meta| meta.columns.iter().position(|c| c == column))?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        // The chunk list the catalog holds, in the reference's layout
        // (`idx_{id}/seg_{n}/ft_{base:016x}`). It is the **only** input: the
        // reference's `ColumnIndexReader` walks `SegmentIndexIDs -> ChunkIDs`
        // and never lists a directory, which is what makes a compaction's
        // deprecated segments unreachable the moment their ids are dropped.
        let catalog_chunks = self
            .fulltext_catalog_chunks_of(table, index_id)
            .unwrap_or_default();
        materialization::check_active()?;
        // A chunk is readable only while its `ROW_ID` segment is, and the layout
        // - not the record set - is what says so: a compaction retires the source
        // segments' chunk records in a step of its own, after the merged postings
        // are already recorded, so a build that loaded the list in between mapped
        // postings of row ids the merge had given up on. Those ids are not
        // `DELETE`s, so no tombstone covers them: a `MATCH` fills its top-n with
        // them and answers 0 rows on a table full of matches
        // (`concurrent_churn_never_empties_a_small_top_n`).
        //
        // Filtering here costs nothing when the records are right, and when they
        // are not it turns a refused publish (the build covers a retired segment)
        // into a build the cache can keep. A table whose layout is not known yet
        // is left alone: then there is nothing to compare against.
        let catalog_chunks: Vec<CatalogChunk> = match &live_segments {
            Some(live) if !live.is_empty() => catalog_chunks
                .into_iter()
                .filter(|chunk| live.contains(&((chunk.base_row_id >> 32) as u32)))
                .collect(),
            _ => catalog_chunks,
        };
        // A chunk has no other place to be, so the index root follows the same
        // index the catalog named; the writer/sealer and the reader agree on
        // `idx_{id}/seg_{n}`.
        let dir = match self.fulltext_index_root_of(table, index_id) {
            Some(root) => root.to_string_lossy().into_owned(),
            // No FULLTEXT index record (a column whose index was just dropped,
            // or a bare name the catalog cannot resolve): nothing to read, and
            // the caller's build will publish into record absence anyway.
            None => self
                .dir
                .join("fulltext")
                .join(key.replace('/', "_"))
                .to_string_lossy()
                .into_owned(),
        };
        // Cloned because a rejected publish retries the whole build.
        let build_dir = dir.clone();
        // Every chunk this build writes, and every chunk its load removes, lives
        // in `build_dir` - which a seal, a merge or another build of the same
        // column may be writing at the same time. Two writers of one row range
        // derive the same chunk name (`ft_{base_row_id}`) and the narrower write
        // wins, so the gate serialises them (`dir_gate`). Taken before the index
        // exists, so no index lock is held while waiting, and released before the
        // publish takes `tables`.
        let gate = crate::engine::text_index::dir_gate(&dir);
        let _serial = lock_or_report(&gate, &format!("text build: dir gate {dir}")).await;
        // A build that lost the race for the gate would otherwise rebuild the
        // same column from scratch right after the winner published - six
        // readers that all missed the cache meant six sequential rebuilds.
        let (cached, _) = self
            .usable_text_index(&key, &tkey, index_id, reserved)
            .await;
        if let Some(idx) = cached {
            return Ok(idx);
        }
        // Map the chunks a previous process sealed instead of re-indexing the
        // rows they already cover: a reopened engine pays for the unsealed tail
        // only, not for the whole table.
        let chunk_count = catalog_chunks.len();
        let mut index = TextIndex::new(dir, tokenizer.clone());
        let mut first = index.load_sealed_scoped(&catalog_chunks).await? as usize;
        if ft_trace_enabled(&key) {
            common::log_info!(
                "[FT] {key} build dir={build_dir} segs_loaded={} first={first} catalog_chunks={}",
                index.reader.segments.len(),
                chunk_count
            );
        }
        // `load_sealed_scoped` hands back where the unsealed rows start, which is
        // the largest end any chunk covers. That is the right resume point only
        // while the chunks account for every live row: a chunk that went missing
        // leaves the rows inside its range unindexed, and resuming past them
        // never repairs it. A chunk's file name is derived from its first row
        // id, so two writers publishing one directory can pick the same name and
        // one write replaces the other - exactly one chunk's worth of rows, live
        // in the table and absent from the index, and only after a reopen (the
        // writer's own mmap keeps answering). See
        // `writers_readers_deletes_and_merges_stay_consistent`.
        //
        // A hole alone is legitimate (rows between two seals may have no
        // postings, or may not exist at all), so it only counts as lost rows
        // when the chunks are *also* short of the table's live rows. Then the
        // chunks at and after the hole are dropped and those rows are rebuilt
        // from the blocks, which keeps the count exact.
        let covered = index.covered_rows();
        if covered < reserved {
            if let Some(hole) = index.first_coverage_hole() {
                let dropped = index.drop_chunks_from(hole);
                if ft_trace_enabled(&key) {
                    common::log_info!(
                        "[FT] {key} chunks cover {covered} < reserved {reserved}, hole at row \
                         {hole}: dropped {dropped} chunk(s), rebuilding from there"
                    );
                }
                first = hole as usize;
            }
        }
        // The build's `TextIndex` is not shared yet, so its rows go in
        // directly: `index_row_prepared`'s spill-await needs the handle, and
        // this loop still holds `index` by value.
        // One column, straight from the block and buffer halves: the walk used
        // to take the whole row (`fetch_rows_with_ids_projected_from`) and keep
        // only this cell.
        let fetched = self.fetch_column_from(table, col, first)?;
        if let Some(budget) = crate::engine::index_build::recovery_budget() {
            let capacity = self.memindex_capacity();
            let mut pending = fetched.into_iter();
            loop {
                (index, pending) = crate::scheduler::scheduler()
                    .spawn_blocking(move || {
                        index_text_until_seal(&mut index, &mut pending, capacity)?;
                        Ok::<_, Error>((index, pending))
                    })
                    .await?;
                if index.should_seal(capacity) {
                    let _permit = budget.seal_gate.acquire().await;
                    index.seal_with(Some(budget.encode_workers)).await;
                }
                if pending.len() == 0 {
                    break;
                }
            }
            // Seal a partial tail or retry a failed capacity seal on the last row.
            let _permit = budget.seal_gate.acquire().await;
            index.seal_with(Some(budget.encode_workers)).await;
        } else {
            for (seq, value) in fetched {
                index_text_build_row(&mut index, seq, value)?;
                if index.should_seal(self.memindex_capacity()) {
                    index.seal().await;
                }
            }
            // The final partial chunk must survive a restart too.
            index.seal().await;
        }
        // **No table-wide watermark here.** This build covers one column's
        // index; the other indexes of the table may still be behind, and
        // `built_up_to` is a promise about all of them. The walk that does know
        // - `recover_mem_index`, which visits every index - writes it.
        // The chunks on disk are consistent and complete now; only the publish
        // touches shared state, and it must not run with the gate held (it takes
        // `tables`, which the gate may not nest inside).
        drop(_serial);
        let shared = Arc::new(tokio::sync::RwLock::new(index));
        #[cfg(test)]
        run_text_build_hook(&build_dir).await?;
        let published = self
            .publish_text_index(&tkey, index_id, epoch, shared.clone())
            .await;
        match published {
            TextPublish::Cached => Ok(shared),
            // A compaction committed after the build's read. The build still
            // describes exactly the rows this statement sees (one read, one
            // snapshot), so its postings resolve for **this** statement; it just
            // may not be cached, because a statement above the merge would ask it
            // for ids the merge retired.
            //
            // Retrying here was the wrong answer twice over: the rebuild is fast
            // only when a cache is there to reuse, and while imports keep landing
            // the cache stays short - so a table under write pressure rebuilt the
            // whole column for every query, and a merge landing inside each
            // rebuild could keep one `MATCH` running for the whole gate timeout
            // (`TestParallelFulltextIndexReadWrite`, 15 s window, 427 s case).
            TextPublish::ReadTooOld | TextPublish::Renumbered => Ok(shared),
            // The cache covers documents this build never read (it started
            // before they arrived). Answering from the build would be wrong for
            // **this** statement too, and caching it would be wrong for every
            // later one, so the statement continues on the cached index - the
            // one the writers have been feeding.
            TextPublish::Superseded => {
                let cached = {
                    let tables = self.tables.lock().unwrap();
                    tables
                        .get(&tkey)
                        .and_then(|entry| entry.text.get(&index_id).cloned())
                };
                Ok(cached.unwrap_or(shared))
            }
        }
    }

    /// Publishes a freshly built full-text index for `column`, unless the table's
    /// cached indexes were dropped (or a merge committed after the build's read)
    /// while it ran. See [`TextPublish`] for what the caller may do with it.
    pub(crate) async fn publish_text_index(
        &self,
        tkey: &str,
        index_id: u64,
        epoch: u64,
        index: SharedTextIndex,
    ) -> TextPublish {
        // The `ROW_ID` segments the build indexed, read before the table lock:
        // a query holds the index's read guard while it fetches rows, and that
        // fetch needs `tables`, so the reverse order is the deadlocking one.
        //
        // The await happens **before** `tables` is locked, and the lock is
        // taken in a nested non-async block: a `std::sync::MutexGuard` alive
        // inside an async fn makes the whole future non-`Send` even when no
        // await follows it.
        let covered = index.read().await.covered_row_segments();
        // Coverage, not BM25's `N`: this figure is compared against the cached
        // index's to decide which one describes more of the table, and a row
        // with no text is a row this build still accounts for.
        let built_docs = index.read().await.covered_rows();
        // The count the cache holds right now, taken **between** two short
        // `tables` guards: the index lock may not be taken under `tables` (a
        // reader holds the index while it fetches rows, and that fetch needs
        // `tables`), so the handle is cloned out and measured after the guard
        // is gone.
        let (cached_before, cached_docs) = {
            let cached = {
                let tables = self.tables.lock().unwrap();
                tables
                    .get(tkey)
                    .and_then(|entry| entry.text.get(&index_id).cloned())
            };
            let docs = match cached.as_ref() {
                Some(cached) => Some(cached.read().await.covered_rows()),
                None => None,
            };
            (cached, docs)
        };
        // The publish itself is synchronous: it takes `tables` and decides
        // against the catalog state. Split out so the guard lives in a plain
        // fn - a `std::sync::MutexGuard` inside the async fn would keep the
        // whole future non-`Send`, even with no await after it.
        self.publish_text_index_locked(
            tkey,
            index_id,
            epoch,
            index,
            &covered,
            built_docs,
            &cached_before,
            cached_docs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_text_index_locked(
        &self,
        tkey: &str,
        index_id: u64,
        epoch: u64,
        index: SharedTextIndex,
        covered: &std::collections::BTreeSet<u32>,
        built_docs: usize,
        cached_before: &Option<SharedTextIndex>,
        cached_docs: Option<usize>,
    ) -> TextPublish {
        let mut tables = self.tables.lock().unwrap();
        let entry = tables.entry(tkey.to_string()).or_default();
        // The layout changed under the build: `TableEntry::text_epoch` is bumped
        // by the compaction that renumbers the rows, so the build read ids that
        // now name nothing.
        if entry.text_epoch != epoch {
            return TextPublish::Renumbered;
        }
        // The epoch is not enough: a build can *start* after a compaction bumped
        // it and still read the pre-merge rows, because the merge's drops are
        // not visible until it commits. The read ts does not catch that either -
        // a statement reads at `current_ts() + 1`, and the writers keep
        // committing past a running merge's ts - so what decides is the layout
        // the build actually indexed: every `ROW_ID` segment it holds documents
        // for has to still be listed by the catalog. One that is not is a build
        // of ids the merge retired, and caching it answers `MATCH` with rows no
        // block owns (`TestParallelFulltextIndexReadWrite`, `column "doctitle"
        // is empty`).
        if !entry.segments.is_empty() && !covered.iter().all(|id| entry.segments.contains_key(id)) {
            if ft_trace_enabled(tkey) {
                common::log_warn!(
                    "[FT] {tkey}.{index_id} publish refused: build covers retired segments {covered:?}, live {:?}",
                    entry.segments.keys().collect::<Vec<_>>()
                );
            }
            return TextPublish::Renumbered;
        }
        let read_ts = crate::read_ts();
        // A compaction committed after the build's read: the build still
        // describes the segments this statement sees, but a later statement, at
        // a ts above the merge, would resolve the ids it left behind.
        if read_ts < entry.text_min_ts {
            return TextPublish::ReadTooOld;
        }
        // **The cache is monotonic in coverage.** A build that started before the
        // documents arrived - the index created on the empty table, its build
        // still in flight when the import began appending to that very cache, or
        // a rebuild that overlapped the import - holds fewer documents than the
        // cache does now. Replacing the cache with it drops the rows the writer
        // already indexed: they are in the blocks, but nothing in the query path
        // rebuilds on its own while the coverage counter says the index is
        // complete, so every `MATCH` answers nothing until the process restarts
        // (the reported "one table of three returns no full-text rows after a
        // concurrent import, `COUNT(*)` is right"). Answer this statement from
        // the richer cache and publish nothing.
        let superseded = match (&cached_before, entry.text.get(&index_id)) {
            (Some(before), Some(now)) => {
                // The count was read outside this guard (see above); only trust
                // it while the object it describes is still the cached one.
                Arc::ptr_eq(before, now) && cached_docs.is_some_and(|docs| docs > built_docs)
            }
            _ => false,
        };
        if superseded {
            if ft_trace_enabled(tkey) {
                common::log_warn!(
                    "[FT] {tkey}.{index_id} publish refused: build has {built_docs} doc(s), the \
                     cache has {}",
                    cached_docs.unwrap_or(0)
                );
            }
            return TextPublish::Superseded;
        }
        entry.text.insert(index_id, index);
        entry.text_built.insert(index_id, (epoch, read_ts));
        TextPublish::Cached
    }

    /// Moves a table's full-text caches onto the row ids a compaction just
    /// assigned.
    ///
    /// A merge renumbers every row it takes, so the postings of the kept caches
    /// stop naming live rows the moment it lands. The rows it moved are indexed
    /// here under their new ids - from the row bytes the merge already read, not
    /// from a scan - and the ids they left are marked overridden. Overridden ids
    /// are what the read paths skip while they iterate (`MergeCursor`), i.e.
    /// **before** the top-n cut: leaving them in the postings made `MATCH` fill
    /// its top-n with rows no fetch can resolve and answer "column is empty" on
    /// a table full of matches.
    ///
    /// The caches are not dropped for this. Doing that put a full rebuild of the
    /// column on the query path, and a table that keeps taking writes is
    /// compacted every couple of minutes - the rebuild outlived the next
    /// compaction, its publish was refused and it retried, which is what blocked
    /// one `MATCH` for the whole gate timeout
    /// (`TestParallelFulltextIndexReadWrite`).
    ///
    /// `built_ts` is the merge's commit ts: the caller raises
    /// `TableEntry::text_min_ts` to it, so the cache has to claim it.
    pub(crate) async fn reindex_compacted_text(
        &self,
        table: &str,
        rows: &[(usize, Vec<u8>)],
        base: usize,
        built_ts: u64,
    ) {
        let tkey = self.table_key(table);
        // Clone the handles and let go of `tables` before an index is locked: a
        // query holds the index's read guard while it fetches rows, and that
        // fetch needs `tables`. Waiting for the write lock under it is the
        // reverse order and deadlocks the query.
        let (indexes, epoch) = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&tkey) {
                Some(entry) if !entry.text.is_empty() => {
                    let by_id: std::collections::HashMap<u64, String> = self
                        .storage
                        .catalog
                        .indexes_of_table(&self.qualified_table(table))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|im| (im.id, im.column))
                        .collect();
                    (
                        entry
                            .text
                            .iter()
                            .filter_map(|(id, index)| {
                                Some((*id, by_id.get(id)?.clone(), index.clone()))
                            })
                            .collect::<Vec<_>>(),
                        entry.text_epoch,
                    )
                }
                // Nothing cached: the next query builds the merged layout.
                _ => return,
            }
        };
        let Ok(schema) = self.table_schema(table) else {
            return;
        };
        let types = self.column_types(table).unwrap_or_default();
        let segment = (base as u64) >> 32;
        for (_index_id, column, shared) in &indexes {
            let Some(col) = schema.iter().position(|c| c == column) else {
                continue;
            };
            // Tokenise with no lock held: the analyzer is the expensive half of a
            // write (the DML path is split the same way).
            let prepared: Vec<PreparedDoc> = {
                // `try_read`: this runs inside a synchronous commit callback
                // (no `.await` is allowed there).
                let Ok(tokenizer) = shared.try_read().map(|g| g.tokenizer.clone()) else {
                    continue;
                };
                // Every merged row is re-indexed, an unreadable one as an empty
                // document. Skipping it would leave the cache one document short
                // of `live_rows`, `text_index_build` would see a cache that never
                // catches up and rebuild the whole column on every query.
                rows.iter()
                    .enumerate()
                    .map(|(i, (_, bytes))| {
                        let text = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|row| common::row_text::split(row).into_iter().nth(col))
                            .map(
                                |cell| match self.decode_cell(table, &types, col, cell.as_ref()) {
                                    Ok(Value::Str(text)) => text,
                                    Ok(other) => other.to_slt_string(),
                                    Err(_) => String::new(),
                                },
                            )
                            .unwrap_or_default();
                        crate::engine::text_index::prepare_doc((base + i) as u64, &text, &tokenizer)
                    })
                    .collect()
            };
            // A tail spans one `ROW_ID` segment; the merged rows are a new one, so
            // write out whatever else is still unsealed first (no lock held).
            if rows.is_empty()
                || shared
                    .read()
                    .await
                    .unsealed_segment()
                    .is_some_and(|held| held != segment)
            {
                Self::with_text_dir_gate(shared, async {
                    let _ = crate::engine::state::seal_text_index_gated(shared).await;
                    // `built_ts` is the merge's commit ts, and the chunks this
                    // seal writes belong to that transaction
                    // (`PopulateIndex(…, kCompact)`): recording them under
                    // `current_ts()` (the previous commit) made the merged
                    // segment's chunk claim a ts the reference never uses.
                    crate::engine::with_chunk_ts(built_ts, async {
                        self.record_sealed_text_chunks(table, column).await
                    })
                    .await
                })
                .await;
            }
            crate::engine::state::index_rows_prepared(shared, &prepared).await;
            {
                let mut index = shared.write().await;
                // Every id this merge left behind is retired: nothing names it any
                // more, and the row it described now lives under `base + i`.
                //
                // A move is not a `DELETE`, so `tombstone_set` knows nothing about
                // these ids and the read paths would not drop them: the copy of the
                // posting the merge replaced can still sit in the unsealed tail or
                // in a spilled run (a seal that was in flight when this ran leaves
                // its rows in a chunk this drop cannot see), and there it answers
                // `MATCH` with a row no fetch can resolve - filling a `topn=3`
                // result with rows the merge retired, i.e. an empty answer on a
                // table full of matches. Marking them overridden is what
                // [`MergeCursor`] filters on, **before** the top-n cut.
                crate::engine::state::retire_row_ids(
                    &mut index,
                    rows.iter().map(|(seq, _)| *seq as u64),
                );
                // The reference's reader is built from the catalog's live
                // `SegmentIndexIDs`, so the segments this merge took are simply
                // not there. Drop them whole: the rows they held were renumbered
                // into `prepared` above, so nothing of them is owed.
                let live: std::collections::HashSet<u32> = self
                    .tables
                    .lock()
                    .unwrap()
                    .get(&tkey)
                    .map(|entry| entry.segments.keys().copied().collect())
                    .unwrap_or_default();
                index.drop_segments_not_in(&live);
            }
            // Persist the moved rows: the chunk names the new ids, so the next
            // build maps it instead of re-reading the column, and the chunks of
            // the retired segments are gone from the catalog. Files and record
            // under one gate, or a build loading the list in between re-indexes
            // and rewrites the same chunk name (`Engine::with_text_dir_gate`).
            Self::with_text_dir_gate(shared, async {
                let _ = crate::engine::state::seal_text_index_gated(shared).await;
                self.record_sealed_text_chunks(table, column).await;
            })
            .await;
            if ft_trace_enabled(&self.table_key(table)) {
                let g = shared.read().await;
                // The failure this trace exists for: a row is in the tail (so it
                // counts towards `total_docs`, which is what lets the cache be
                // reused) **and** marked overridden (so `merge` filters it out
                // of every posting). That combination answers 0 rows while the
                // counter says the index is complete.
                let shadowed = g
                    .tails()
                    .flat_map(|m| m.docs.keys().copied())
                    .filter(|row| g.overridden.contains(row))
                    .count();
                common::log_info!(
                    "[FT] {tkey}.{column} reindexed {} rows at base={base} segs={} tail={} overridden={} shadowed_tail_rows={shadowed}",
                    rows.len(),
                    g.reader.segments.len(),
                    g.tails().map(|m| m.pending_docs()).sum::<usize>(),
                    g.overridden.len()
                );
            }
        }
        let mut tables = self.tables.lock().unwrap();
        let Some(entry) = tables.get_mut(&tkey) else {
            return;
        };
        if entry.text_epoch != epoch {
            // Another compaction renumbered the table while this ran; its own
            // pass owns the stamp.
            return;
        }
        for (index_id, _, _) in &indexes {
            entry.text_built.insert(*index_id, (epoch, built_ts));
        }
        drop(tables);
        #[cfg(test)]
        crate::engine::statements::run_compaction_window_hook(table, "reindex");
    }

    /// The sealed chunks the catalog lists for a table's full-text index on
    /// `column`, in the reference's layout.
    ///
    /// C++: `ColumnIndexReader::Open` (`column_index_reader_impl.cpp:71-105`)
    /// walks `TableIndexMeta` → segment ids → chunk ids → `ChunkIndexMetaInfo`,
    /// and the segment's directory comes from `SegmentIndexMeta::
    /// GetSegmentIndexDir()` (`db_{db}/tbl_{tbl}/idx_{idx}/seg_{seg}`). This is
    /// that walk: it is how a directory the reference wrote is read at all, and
    /// it is also the authoritative list for a directory the port wrote.
    /// `idx_{index_id}` for a full-text index - the root the seals write under
    /// and the catalog's `idx_chunk` records name.
    pub(crate) fn fulltext_index_root_of(
        &self,
        table: &str,
        index_id: u64,
    ) -> Option<std::path::PathBuf> {
        let qualified = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&qualified).ok()??;
        Some(self.blocks_root().join(format!(
            "db_{}/tbl_{}/idx_{index_id}",
            self.database_id_of(&qualified),
            meta.id
        )))
    }

    /// The chunks the catalog lists for one **specific** full-text index id,
    /// in the reference's layout.
    pub(crate) fn fulltext_catalog_chunks_of(
        &self,
        table: &str,
        index_id: u64,
    ) -> Result<Vec<CatalogChunk>> {
        // The catalog accepts both spellings depending on which record wrote it
        // (`im.table` is the bare name for an index created without a database,
        // the qualified one for the mirror), so both are tried.
        let qualified = self.qualified_table(table);
        let mut meta = self.storage.catalog.get_table_by_name(&qualified)?;
        if meta.is_none() && qualified != table {
            meta = self.storage.catalog.get_table_by_name(table)?;
        }
        let Some(meta) = meta else {
            return Ok(Vec::new());
        };
        let db_id = self.database_id_of(&qualified);
        let layers = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
        )?;
        let mut chunks = Vec::new();
        for (segment, entries) in layers {
            let dir = self
                .blocks_root()
                .join(format!(
                    "db_{db_id}/tbl_{}/idx_{index_id}/seg_{segment}",
                    meta.id
                ))
                .to_string_lossy()
                .into_owned();
            for (_, info) in entries {
                if info.base_name.is_empty() {
                    continue;
                }
                materialization::reserve_elements::<CatalogChunk>(1)?;
                materialization::reserve_elements::<u8>(
                    dir.len().saturating_add(info.base_name.len()),
                )?;
                chunks.push(CatalogChunk {
                    dir: dir.clone(),
                    base_name: info.base_name,
                    base_row_id: info.base_row_id,
                    row_count: info.row_count,
                });
            }
        }
        // Chunk-id order is dump order; the loader wants row order.
        chunks.sort_by_key(|chunk| chunk.base_row_id);
        Ok(chunks)
    }

    /// Loads the multi-vector index a `MATCH TENSOR` on `column` resolves to.
    ///
    /// **Test-only.** It builds the index when the registry has none, which is
    /// exactly what a query must not do (see `cached_multivector_index`): a
    /// test that wants "the index for this column" without going through a
    /// statement still needs a way to ask, and production has none.
    #[cfg(test)]
    pub(crate) async fn multivector_index_for(
        &self,
        table: &str,
        column: &str,
        dims: usize,
    ) -> Result<Arc<std::sync::RwLock<MultiVectorIndex>>> {
        let index_id = self
            .multivector_index_id(table, column)
            .ok_or_else(|| Error::NotFound(format!("no multi-vector index on '{column}'")))?;
        self.multivector_index_by_id(table, column, index_id, dims)
            .await
    }

    /// Loads a persisted SMVE index from its chunk instead of re-projecting
    /// the tensor column. Only a whole-column chunk matching the live row count
    /// with no tombstones is used; anything else returns `None` and falls back
    /// to the rebuild path.
    #[allow(clippy::too_many_arguments)]
    async fn load_smve_chunk_index(
        &self,
        table: &str,
        index_id: u64,
        index_name: &str,
        dir: &std::path::Path,
        dims: usize,
        ci: usize,
        reserved: usize,
    ) -> Option<Arc<std::sync::RwLock<MultiVectorIndex>>> {
        if reserved == 0 || !self.deleted_set(table).is_empty() {
            return None;
        }
        let cfg = self.mv_smve_config(table, index_name)?;
        let chunks = self.catalog_index_files(table, index_id);
        if chunks.is_empty() {
            return None;
        }
        let width = cfg.width;
        let topk = cfg.topk;
        let paths: Vec<std::path::PathBuf> = chunks.into_iter().map(|(_, _, p)| p).collect();
        let selected = crate::scheduler::scheduler()
            .spawn_blocking(move || {
                let mut files: Vec<(storage::mapped::MappedFile, usize, usize)> = Vec::new();
                let mut first_projection: Option<Vec<u8>> = None;
                let mut projection: Vec<f32> = Vec::new();
                let mut total_count = 0usize;
                let mut total_bytes = 0usize;
                for path in paths {
                    let Ok(map) = storage::chunk_store::chunk_store().open(&path) else {
                        continue;
                    };
                    let bytes: &[u8] = &map;
                    if bytes.len() < 20 {
                        continue;
                    }
                    let w = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                    let k = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                    let embedding_dim = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
                    let count = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
                    let stored_projection_len =
                        u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
                    if w != width || k != topk || embedding_dim != dims as u32 || count == 0 {
                        continue;
                    }
                    let Some(projection_bytes) = (w as usize)
                        .checked_mul(embedding_dim as usize)
                        .and_then(|n| n.checked_mul(4))
                    else {
                        continue;
                    };
                    if stored_projection_len != 0 && stored_projection_len != projection_bytes {
                        continue;
                    }
                    let Some(bmp_offset) = 20usize.checked_add(stored_projection_len) else {
                        continue;
                    };
                    if bmp_offset >= bytes.len() {
                        continue;
                    }
                    if stored_projection_len != 0 {
                        let raw_projection = &bytes[20..20 + stored_projection_len];
                        match &first_projection {
                            Some(first) if first.as_slice() != raw_projection => continue,
                            Some(_) => {}
                            None => {
                                projection = raw_projection
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|b| f32::from_le_bytes(*b))
                                    .collect();
                                first_projection = Some(raw_projection.to_vec());
                            }
                        }
                    }
                    total_count = total_count.saturating_add(count);
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    files.push((map, bmp_offset, count));
                }
                if files.is_empty() || total_count != reserved || first_projection.is_none() {
                    return None;
                }
                if total_bytes.saturating_mul(4) > crate::engine::state::effective_smve_budget() {
                    return None;
                }
                Some((files, projection))
            })
            .await?;
        let (files, projection) = selected;
        let smve = crate::scheduler::scheduler()
            .spawn_blocking(move || -> Option<index::smve::SmveIndex> {
                type SmveDoc = (u32, Vec<(u32, f32)>);
                let mut chunk_docs: Vec<Vec<SmveDoc>> = Vec::with_capacity(files.len());
                for (map, bmp_offset, count) in files {
                    let reader = storage::bmp::BmpReader::open_mapped_at(
                        map,
                        bmp_offset,
                        storage::bmp::IdxWidth::I32,
                    )
                    .ok()?;
                    if reader.doc_count() != count {
                        return None;
                    }
                    let mut local: Vec<SmveDoc> = Vec::with_capacity(count);
                    let mut prev_row: Option<u32> = None;
                    for (row_id, entries) in reader.decode_sparse_docs() {
                        if row_id >= reserved as u64 {
                            return None;
                        }
                        let row = row_id as u32;
                        if prev_row.is_some_and(|prev| row <= prev) {
                            return None;
                        }
                        prev_row = Some(row);
                        let entries = entries
                            .into_iter()
                            .filter(|(term, value)| *term >= 0 && *value != 0.0)
                            .map(|(term, value)| (term as u32, value))
                            .collect();
                        local.push((row, entries));
                    }
                    if local.is_empty() {
                        return None;
                    }
                    chunk_docs.push(local);
                }
                chunk_docs.sort_unstable_by_key(|chunk| chunk[0].0);
                let mut docs: Vec<(u32, Vec<(u32, f32)>)> = Vec::with_capacity(reserved);
                for chunk in chunk_docs {
                    for (row, entries) in chunk {
                        if row != docs.len() as u32 {
                            return None;
                        }
                        docs.push((row, entries));
                    }
                }
                if docs.len() != reserved {
                    return None;
                }
                let smve = index::smve::SmveIndex::from_encoded_docs(
                    width,
                    topk,
                    dims as u32,
                    projection,
                    docs,
                )
                .ok()?;
                if smve.heap_bytes() > crate::engine::state::effective_smve_budget() {
                    return None;
                }
                Some(smve)
            })
            .await?;
        let seqs = self.tensor_row_ids(table, ci)?;
        if seqs.len() != reserved {
            return None;
        }
        let mut index = MultiVectorIndex::new(
            dir.to_path_buf(),
            dims,
            self.mv_plaid_config(table, index_name),
            self.mv_smve_config(table, index_name),
            self.mv_emvb_config(table, index_name),
        );
        index.scanned_rows = reserved;
        index.smve = Some(smve);
        // Restored SMVE covers every row through sealed; the fallback exact
        // path scores from sealed row IDs when the BMP candidate set is short.
        index.sealed.push((Arc::new(seqs.clone()), None));
        index.smve_seqs = seqs;
        #[cfg(test)]
        SMVE_CHUNK_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Arc::new(std::sync::RwLock::new(index)))
    }

    /// [`Self::multivector_index_for`] for one specific catalog record.
    ///
    /// The registry is keyed by the catalog index id: a column may carry
    /// several multi-vector indexes, each with its own tail, chunk list and
    /// options. The index's identity is its record - the reference's `MemIndex`
    /// is keyed by `idx_seg|{db}|{tbl}|{index_id}|{seg}|mem_index` - so a
    /// second `CREATE INDEX` on the same column must not rebuild the first.
    pub(crate) async fn multivector_index_by_id(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
        dims: usize,
    ) -> Result<Arc<std::sync::RwLock<MultiVectorIndex>>> {
        // The catalog and the index directory are keyed by the qualified name, so
        // a bare name (a test, or an SDK call without a database) would register
        // the index under a different key and rebuild it on every call.
        let qualified = self.qualified_table(table);
        let table = qualified.as_str();
        let key = mem_index_key(table, index_id);
        let tkey = self.table_key(table);
        // Prefer the counter the write paths maintain (live_rows): row_count
        // walks every block version file and every slot, which cost 0.67 ms of
        // a 1.6 ms multivector query on a 20k-row table.
        let reserved = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&tkey).and_then(|e| e.live_rows) {
                Some(n) => n,
                None => {
                    drop(tables);
                    self.row_count(table).unwrap_or(0)
                }
            }
        };
        // See `text_index_for`: `tables` is released before the index lock.
        let cached = {
            let tables = self.tables.lock().unwrap();
            tables.get(&tkey).and_then(|e| e.mv.get(&index_id)).cloned()
        };
        if let Some(idx) = cached.clone() {
            // `doc_count` counts parsed documents only: a column with a NULL or
            // unparseable tensor row would then never look complete and every
            // search would rebuild the index (PLAID training included). The
            // index tracks the rows it has *seen* instead.
            let complete = idx
                .read()
                .map(|index| index.is_complete(reserved))
                .unwrap_or(false);
            if complete {
                return Ok(idx);
            }
        }
        let schema = self.table_schema(table)?;
        let ci = schema
            .iter()
            .position(|c| c == column)
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        let dir = self.dir.join("multivector").join(key.replace('/', "_"));
        // The options, the kind and the chunk list all belong to this index's
        // own record: two indexes on one column are two `PlaidIndex`es, and a
        // `SMVE` and a `PLAID` beside each other keep separate configs.
        let record = self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .find(|im| im.id == index_id)
            .ok_or_else(|| Error::NotFound(format!("index {index_id} on '{column}'")))?;
        let index_name = record.name.clone();
        if cached.is_none() && record.index_type.eq_ignore_ascii_case("SMVE") {
            if let Some(shared) = self
                .load_smve_chunk_index(
                    table,
                    index_id,
                    &index_name,
                    &dir,
                    dims,
                    ci,
                    reserved as usize,
                )
                .await
            {
                self.tables
                    .lock()
                    .unwrap()
                    .entry(tkey)
                    .or_default()
                    .mv
                    .insert(index_id, shared.clone());
                return Ok(shared);
            }
        }
        // A previous dump wrote the index out as C++ PLAID chunks; loading them
        // costs O(chunks), while the rebuild below retrains the centroids and
        // re-adds every embedding. The chunk's document order is the row order,
        // so a light column scan recovers the row ids.
        if record.index_type.eq_ignore_ascii_case("PLAID") {
            let mirror_read = self.read_plaid_chunks(table, &index_name);
            if let Ok(loaded) = mirror_read {
                // An **empty** chunk list is not a mirror: no dump ever ran, so
                // there is nothing to load and the rebuild below is the only way
                // to produce the first chunk. Treating it as a zero-document
                // mirror put every row into the tail and marked the index
                // complete, so the optimise/build step never ran and the column
                // was served by the exact scan forever.
                if !loaded.is_empty() {
                    // A chunk that names its own rows (`rows_{id}.bin`, written
                    // by every dump and fold) is loaded as-is. The record's
                    // document offsets describe the table as it was at dump
                    // time, so they stop lining up the moment a row is deleted -
                    // and every cold start then retrained the whole index
                    // (minutes, per launch, on rgrep's 62 k units). The list
                    // does not move when later writes land.
                    if let Some(listed) = self.plaid_chunk_rows(table, &index_name) {
                        let mut index = MultiVectorIndex::new(
                            dir.clone(),
                            dims,
                            self.mv_plaid_config(table, &index_name),
                            self.mv_smve_config(table, &index_name),
                            self.mv_emvb_config(table, &index_name),
                        );
                        index.scanned_rows = reserved;
                        let mut known: std::collections::HashSet<u64> =
                            std::collections::HashSet::new();
                        // `listed` already dropped the chunks a newer chunk
                        // covers (a fold whose deprecation did not land), so a
                        // chunk it does not name is not live.
                        for chunk in loaded {
                            let Some(rows) = listed.get(&chunk.id) else {
                                continue;
                            };
                            if rows.len() != chunk.index.doc_num() as usize {
                                continue;
                            }
                            known.extend(rows.iter().copied());
                            index.plaid_chunks.push(PlaidChunk {
                                row_ids: rows.clone(),
                                index: Arc::new(chunk.index),
                            });
                        }
                        // The rows no chunk names - written after the last dump
                        // - stay in the tail, where the search scores them
                        // exactly. Only those rows are decoded: reading every
                        // row to find them re-rendered the whole tensor column.
                        if let Some(all) = self.tensor_row_ids(table, ci) {
                            let set: std::collections::HashSet<usize> = all
                                .into_iter()
                                .filter(|seq| !known.contains(seq))
                                .map(|seq| seq as usize)
                                .collect();
                            if !set.is_empty() {
                                for (seq, cells) in self
                                    .read_blocks_candidates_values(table, &[ci], &set)
                                    .await?
                                    .1
                                {
                                    let Some(cell) = cells.get(ci) else {
                                        continue;
                                    };
                                    let text = match cell {
                                        Value::Str(s) => s.clone(),
                                        other => other.to_slt_string(),
                                    };
                                    if let Some(doc) = parse_multivector_doc(&text, dims) {
                                        index.insert(seq as u64, doc);
                                    }
                                }
                                for (seq, values) in self.pending_rows_of(table) {
                                    if !set.contains(&seq) {
                                        continue;
                                    }
                                    let Some(Value::Str(text)) = values.get(ci) else {
                                        continue;
                                    };
                                    if let Some(doc) = parse_multivector_doc(text, dims) {
                                        index.insert(seq as u64, doc);
                                    }
                                }
                            }
                        }
                        // Rows written since the last dump live in the registered
                        // index's tail; they are buffered here too, or replacing
                        // the registration without this dropped them from every
                        // answer.
                        if let Some(previous) = cached.as_ref() {
                            let rows = previous.read().map(|p| p.tail_rows()).unwrap_or_default();
                            for (seq, doc) in rows {
                                index.insert(seq, doc);
                            }
                        }
                        let shared = Arc::new(std::sync::RwLock::new(index));
                        self.tables
                            .lock()
                            .unwrap()
                            .entry(tkey)
                            .or_default()
                            .mv
                            .insert(index_id, shared.clone());
                        return Ok(shared);
                    }
                    // Every document the chunk set holds, in chunk order - that
                    // order is the order rows were dumped in, and each chunk's
                    // `base_row_id` is the offset it starts at.
                    let docs = loaded
                        .iter()
                        .map(|chunk| chunk.index.doc_num() as usize)
                        .sum::<usize>();
                    // The row ids those documents came from. With no tombstone and a
                    // document count that matches the live rows, every row is one
                    // document and the ids are `0..docs` - the scan below exists to
                    // recover *which* rows the documents came from, and there is
                    // nothing to recover. Scanning anyway materialised every row's
                    // tensor (204k rows: 3.9 s of a cold first query).
                    let seqs: Vec<u64> =
                        if docs == reserved as usize && self.deleted_set(table).is_empty() {
                            (0..docs as u64).collect()
                        } else {
                            self.multivector_row_ids(table, ci, dims).await?
                        };
                    // A mirror that covers a **prefix** of the rows is usable: the
                    // next dump appends the rows past the ones already mirrored, so
                    // the chunks hold the first `docs` row ids. The rows past them
                    // are buffered exactly as an unbuilt `PlaidIndexInMem` buffers
                    // them - the search scores that range from the column.
                    //
                    // This used to require an exact document count, so a checkpoint
                    // that landed after the last dump made the next open rescan the
                    // table and retrain the centroids - minutes of work on the first
                    // query of a large table (measured on 62 k units: past the 120 s
                    // RPC timeout). Tombstones keep the strict path: `seqs` would no
                    // longer be `0..docs`, and the mirror's order is the row order it
                    // was written in, not the surviving rows.
                    let prefix_ok = self.deleted_set(table).is_empty();
                    if !seqs.is_empty() && (docs == seqs.len() || (prefix_ok && docs < seqs.len()))
                    {
                        let mut index = MultiVectorIndex::new(
                            dir.clone(),
                            dims,
                            self.mv_plaid_config(table, &index_name),
                            self.mv_smve_config(table, &index_name),
                            self.mv_emvb_config(table, &index_name),
                        );
                        index.scanned_rows = reserved;
                        // No `load_sealed` beside PLAID: the chunk the reference
                        // writes for this index is the index itself, and there is no
                        // raw-token file to map.
                        //
                        // The chunks are **not** folded together. `PlaidIndexInMem`
                        // is one object, and the dumps it made are separate objects
                        // that a search probes one by one
                        // (`PhysicalMatchTensorScan`); folding them here decoded every
                        // chunk and rebuilt the IVF on the read path, for a merge the
                        // optimize pass may never need.
                        for chunk in loaded {
                            // `base_row_id` is the **document** offset the dump
                            // started at, and `seqs` is the same document sequence,
                            // so the slice names exactly the rows the chunk holds.
                            let begin = chunk.base_row_id as usize;
                            let n = chunk.index.doc_num() as usize;
                            if begin + n > seqs.len() {
                                break;
                            }
                            index.plaid_chunks.push(PlaidChunk {
                                row_ids: seqs[begin..begin + n].to_vec(),
                                index: Arc::new(chunk.index),
                            });
                        }
                        // The rows the dump has not reached yet stay in the buffer:
                        // `insert` finds no memory index and keeps them in the tail,
                        // where the search scores them exactly.
                        if docs < seqs.len() {
                            for (seq, cells) in self.fetch_rows_with_ids_projected_all(table, ci)? {
                                if seq < docs {
                                    continue;
                                }
                                let Some(cell) = cells.get(ci) else {
                                    continue;
                                };
                                let text = match cell {
                                    Value::Str(s) => s.clone(),
                                    other => other.to_slt_string(),
                                };
                                if let Some(doc) = parse_multivector_doc(&text, dims) {
                                    index.insert(seq as u64, doc);
                                }
                            }
                            index.scanned_rows = reserved;
                        }
                        // Rows written since the last dump live in the registered
                        // index's tail; they are buffered here too, or replacing the
                        // registration without this dropped them from every answer.
                        if let Some(previous) = cached.as_ref() {
                            let rows = previous.read().map(|p| p.tail_rows()).unwrap_or_default();
                            for (seq, doc) in rows {
                                index.insert(seq, doc);
                            }
                        }
                        let shared = Arc::new(std::sync::RwLock::new(index));
                        self.tables
                            .lock()
                            .unwrap()
                            .entry(tkey)
                            .or_default()
                            .mv
                            .insert(index_id, shared.clone());
                        // The appended rows are **not** written back here. A load is
                        // a read; the mirror is published by a dump or a checkpoint
                        // (`write_plaid_index`), the way the reference's
                        // `DumpMemIndex` is the only writer of a chunk. Writing from
                        // the load path made the mirror grow on a query, and the
                        // growth was invisible to the process that wrote it: the
                        // chunk records it created are only visible after the next
                        // checkpoint, so a second cold start read the old mirror and
                        // answered with fewer rows than the first.
                        return Ok(shared);
                    }
                }
            }
        }
        // `seal` writes no segment files any more, so a rebuild leaves nothing
        // of its own behind - but a directory written before that change still
        // holds the raw-token copies (`seg_*.mvec`) and their EMVB companions.
        // Nothing reads them now; sweep them so a rebuild does not leave a
        // second copy of the column on disk.
        let mut roots = vec![dir.clone()];
        if let Some(meta) = self.storage.catalog.get_table_by_name(table).ok().flatten() {
            roots.push(self.blocks_root().join(format!(
                "db_{}/tbl_{}/idx_{index_id}",
                self.database_id_of(table),
                meta.id
            )));
        }
        for root in roots {
            for path in crate::engine::state::files_under(&root) {
                if path.extension().is_some_and(|x| x == "mvec" || x == "emvb") {
                    let _ = storage::chunk_store::remove_file(path);
                }
            }
        }
        let mut index = MultiVectorIndex::new(
            dir,
            dims,
            self.mv_plaid_config(table, &index_name),
            self.mv_smve_config(table, &index_name),
            self.mv_emvb_config(table, &index_name),
        );
        let mut scanned = 0usize;
        for (seq, cells) in self.fetch_rows_with_ids_projected_all(table, ci)? {
            scanned += 1;
            let text = match cells.get(ci) {
                Some(Value::Str(s)) => s.clone(),
                Some(other) => other.to_slt_string(),
                None => continue,
            };
            if let Some(doc) = parse_multivector_doc(&text, dims) {
                index.insert(seq as u64, doc);
            }
        }
        // A row whose tensor does not parse still counts as seen: the reference
        // indexes the rows it is given, and the search falls back to the exact
        // scan for the rest.
        index.scanned_rows = scanned;
        // The reference trains `PlaidGlobalCentroids` and builds
        // `PlaidIndexInMem` while the embeddings are buffered, before the dump.
        index.build_plaid();
        index.build_smve();
        index.seal();
        let shared = Arc::new(std::sync::RwLock::new(index));
        self.tables
            .lock()
            .unwrap()
            .entry(tkey)
            .or_default()
            .mv
            .insert(index_id, shared.clone());
        // Make the rebuild durable. The PLAID chunk is the only artifact here -
        // `seal` writes nothing for this column - and it is what
        // `read_plaid_index` needs to skip the retraining; without it a rebuild
        // left nothing behind and the next process paid it again (248 s, twice,
        // on one 62 k-unit directory). Best effort, and safe if it under-covers:
        // the fast path compares the chunk's document count with the rows it can
        // read and falls back to a rebuild when they disagree.
        if let Ok(Some(index_meta)) = self.storage.catalog.index_by_name(table, &index_name) {
            let _ = self
                .seal_index_tail(table, &index_meta, None, None, false)
                .await;
        }
        Ok(shared)
    }

    /// The in-memory multi-vector index of `(table, index_id)`, if this process
    /// has one. Unlike [`Self::multivector_index_by_id`] it never builds: the
    /// checkpoint publishes what is already there, and a table whose index was
    /// never touched has nothing to publish.
    pub(crate) fn cached_multivector_index(
        &self,
        table: &str,
        index_id: u64,
    ) -> Option<Arc<std::sync::RwLock<MultiVectorIndex>>> {
        let qualified = self.qualified_table(table);
        let tkey = self.table_key(&qualified);
        let tables = self.tables.lock().unwrap();
        tables.get(&tkey).and_then(|e| e.mv.get(&index_id)).cloned()
    }

    /// The rows a `SEARCH MATCH …` filter admits. The reference computes a
    /// per-block bitmask (`CalculateFilterBitmask`) and passes it to the index;
    /// this evaluates the same predicates once over the rows.
    /// The row ids `filters` admit, for an index's candidate mask.
    ///
    /// Columnar when the predicates allow it ([`Self::columnar_mask_rows`]: only
    /// the named columns are decoded, a column at a time), the row path
    /// otherwise. The row path decodes every column of every row, which costs
    /// ~130 ms over 2e5 rows - more than the indexed search the mask guards, so
    /// using it here made a filtered query fifteen times slower than the same
    /// query without a filter.
    async fn filter_row_ids(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Result<std::collections::HashSet<u64>> {
        if filters.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        match self.columnar_mask_rows(table, filters).await? {
            Some(mask) => Ok(mask.iter().collect()),
            None => self.match_filter_rows(table, filters).await,
        }
    }

    async fn match_filter_rows(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Result<std::collections::HashSet<u64>> {
        let mut out = std::collections::HashSet::new();
        if filters.is_empty() {
            return Ok(out);
        }
        for (seq, row) in self.fetch_rows_with_ids(table).await? {
            if filters.iter().all(|filter| filter.eval_predicate(&row)) {
                out.insert(seq as u64);
            }
        }
        Ok(out)
    }

    /// Exact row set for predicates that mix `filter_fulltext` groups with
    /// shapes the columnar evaluator cannot answer (`IN`, `LIKE`, a negated
    /// full-text predicate, ...). Maximal all-fulltext subexpressions are
    /// resolved together so multi-field `__threshold_group` scores are not
    /// split across leaves; the rest of the boolean tree is evaluated per row.
    async fn fulltext_aware_filter_rows(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Result<std::collections::HashSet<u64>> {
        let mut subexpressions: Vec<&Expr> = Vec::new();
        for filter in filters {
            collect_fulltext_subexpressions(filter, &mut subexpressions);
        }
        let mut resolved: Vec<(&Expr, Arc<common::RowBitmap>)> =
            Vec::with_capacity(subexpressions.len());
        for subexpression in subexpressions {
            let rows = self.fulltext_filter_mask(table, subexpression).await?;
            resolved.push((subexpression, rows));
        }
        let mut out = std::collections::HashSet::new();
        for (seq, row) in self.fetch_rows_with_ids(table).await? {
            let seq = seq as u64;
            if filters.iter().all(|filter| {
                matches!(
                    eval_filter_with_fulltext(filter, &row, seq, &resolved),
                    Value::Bool(true)
                )
            }) {
                out.insert(seq);
            }
        }
        Ok(out)
    }

    /// The rows `filters` admit, as a row-id set, or `None` when their shapes
    /// are not columnar-evaluable.
    ///
    /// A secondary index answers first where it can: `lang = ?` is a bitmap
    /// read, a range on an ordered key a slice, and a conjunction of them is
    /// intersected - no row is decoded ([`Self::indexed_filter_rows`]).
    ///
    /// [`Self::match_filter_rows`] decodes every column of every row; this
    /// decodes only the columns the predicates name and evaluates them a column
    /// at a time ([`crate::columnar_filter::predicate_mask`]). That is what
    /// makes the vector index usable under a filter: building the mask must not
    /// cost more than the scan the mask replaces.
    ///
    /// `None` is not "no rows" - it is "use the exact scan", which is the only
    /// safe answer for a shape this module does not evaluate.
    ///
    /// The tombstones are folded in here rather than by the caller, which is
    /// what the reference does: `CommonQueryFilter::NewBuildFilter` ends with
    /// `CheckSegmentRowsVisible` writing the deleted rows into the same bitmap
    /// the predicate produced (`common_query_filter_impl.cpp:234-241`). One
    /// filter reaches the index, so a delete that leaves a row at the top of an
    /// index's ranking hides it instead of making the answer one row short.
    pub(crate) async fn columnar_mask_rows(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Result<Option<Arc<common::RowMask>>> {
        let cache = crate::engine::state::query_cache_handle();
        let key = cache.as_ref().map(|_| format!("{table}\u{0}{filters:?}"));
        if let (Some(cache), Some(key)) = (&cache, key.as_deref()) {
            if let Some(mask) = cache.cached_filter_mask(key) {
                return Ok(Some(mask));
            }
        }
        let out = self.columnar_mask_rows_inner(table, filters).await?;
        if let (Some(cache), Some(key), Some(mask)) = (&cache, key, &out) {
            cache.store_filter_mask(key, Arc::clone(mask));
        }
        Ok(out)
    }

    async fn columnar_mask_rows_inner(
        &self,
        table: &str,
        filters: &[&Expr],
    ) -> Result<Option<Arc<common::RowMask>>> {
        if filters.is_empty() {
            return Ok(None);
        }
        // A secondary index answers a predicate without any column being decoded:
        // `lang = ?` is a bitmap read, a range on an ordered key a slice, and a
        // conjunction of them is intersected. That is the cheap mask; decoding
        // the named columns is the fallback for everything else. The answer has
        // to be the filter's own, not a subset, or a search would lose rows -
        // see `indexed_filter_rows`.
        if let Some(rows) = self.indexed_filter_rows(table, filters) {
            return Ok(Some(Arc::new(common::RowMask::from_rows(
                rows.into_iter().collect(),
            ))));
        }
        // Split the top-level conjunction once. Each conjunct becomes a row
        // bitmap and the conjunction is their intersection. This mirrors the
        // reference's `CommonQueryFilter`: an `IndexFilterEvaluatorAND/OR` tree
        // over per-segment bitmasks, never `Value` rows.
        let mut conjuncts: Vec<&Expr> = Vec::new();
        for filter in filters {
            flatten_and(filter, &mut conjuncts);
        }
        let has_fulltext = conjuncts
            .iter()
            .any(|conjunct| crate::engine::state::fulltext_column(conjunct).is_some());

        // Resolve full-text masks per conjunct so cached conjuncts skip them.
        let mut resolved_fulltext: Vec<(&Expr, Arc<common::RowBitmap>)> = Vec::new();

        // Columns the non-full-text parts read, projected once for the whole
        // filter tree (the old path projected per OR side and again for the
        // remaining conjuncts).
        let mut wanted: Vec<usize> = Vec::new();
        for conjunct in &conjuncts {
            collect_columnar_filter_columns(conjunct, &mut wanted);
        }
        wanted.sort_unstable();
        wanted.dedup();
        let types = self.column_types(table).unwrap_or_default();
        let unsupported_column = wanted.iter().any(|pos| {
            types.get(*pos).is_none_or(|decl| {
                is_embedding_type(decl) || is_tensor_type(decl) || is_sparse_type(decl)
            })
        });
        if unsupported_column {
            // A column the columnar reader cannot decode exactly must not be
            // guessed at. Mixed full-text predicates keep their index-resolved
            // answer through the exact row provider; plain ones fall back to
            // the caller's row scan.
            if has_fulltext {
                let set = self.fulltext_aware_filter_rows(table, filters).await?;
                return Ok(Some(Arc::new(common::RowMask::from_rows(
                    set.into_iter().collect(),
                ))));
            }
            return Ok(None);
        }

        let projected = if wanted.is_empty() {
            // A constant inside a mixed full-text tree (e.g. OR TRUE) still
            // needs one mask bit per live row. Pure postings and standalone
            // constants can skip the visibility walk.
            let needs_rows = conjuncts.iter().any(|expr| {
                crate::engine::state::fulltext_column(expr).is_some() && !pure_fulltext(expr)
            });
            let seqs = if needs_rows {
                self.cached_live_row_ids(table)?
            } else {
                Arc::default()
            };
            let batch = crate::columnar::Batch::new(Vec::new(), Vec::new(), seqs.len());
            Some((seqs, batch))
        } else {
            self.read_columns_batch_with_ids(table, &wanted)?
                .map(|(seqs, batch)| (Arc::new(seqs), batch))
        };
        let Some((seqs, batch)) = projected else {
            if has_fulltext {
                let set = self.fulltext_aware_filter_rows(table, filters).await?;
                return Ok(Some(Arc::new(common::RowMask::from_rows(
                    set.into_iter().collect(),
                ))));
            }
            if self.live_row_ids(table).is_empty() {
                return Ok(Some(Arc::new(common::RowMask::from_rows(
                    common::RowBitmap::new(),
                ))));
            }
            return Ok(None);
        };
        let column_map: Vec<Option<usize>> = {
            let max = wanted.last().copied().unwrap_or(0);
            let mut map = vec![None; max.saturating_add(1)];
            for (index, pos) in wanted.iter().enumerate() {
                if let Some(slot) = map.get_mut(*pos) {
                    *slot = Some(index);
                }
            }
            map
        };
        let column_of = |pos: usize| column_map.get(pos).copied().flatten();
        let mut admitted: Option<common::RowBitmap> = None;
        let mut residual_filters: Vec<&Expr> = Vec::new();
        for conjunct in &conjuncts {
            let cache = crate::engine::state::query_cache_handle();
            let conjunct_key = cache
                .as_ref()
                .map(|_| format!("{table}\u{0}conj\u{0}{conjunct:?}"));
            if let (Some(cache), Some(key)) = (&cache, conjunct_key.as_deref()) {
                if let Some(cached) = cache.cached_filter_mask(key) {
                    if let Some(rows) = cached.rows() {
                        admitted = Some(match admitted {
                            None => rows.clone(),
                            Some(previous) => previous.intersect(rows),
                        });
                        continue;
                    }
                }
            }
            // A predicate that reads no column is a constant: true is a
            // no-op (not a residual row filter), false admits nothing.
            if crate::engine::state::fulltext_column(conjunct).is_none() {
                let mut cols = Vec::new();
                collect_columns(conjunct, &mut cols);
                if cols.is_empty() {
                    if conjunct.eval_predicate(&[]) {
                        continue;
                    }
                    return Ok(Some(Arc::new(common::RowMask::from_rows(
                        common::RowBitmap::new(),
                    ))));
                }
            }
            if crate::engine::state::fulltext_column(conjunct).is_some() {
                let mut needed: Vec<&Expr> = Vec::new();
                collect_fulltext_subexpressions(conjunct, &mut needed);
                for subexpression in needed {
                    if resolved_fulltext
                        .iter()
                        .any(|(resolved, _)| std::ptr::eq(*resolved, subexpression))
                    {
                        continue;
                    }
                    let rows = self.fulltext_filter_mask(table, subexpression).await?;
                    resolved_fulltext.push((subexpression, rows));
                }
            }
            let mask = if crate::engine::state::fulltext_column(conjunct).is_none() {
                eval_columnar_filter_mask(conjunct, &batch, &seqs, &column_of, &resolved_fulltext)
            } else {
                match eval_columnar_filter_mask(
                    conjunct,
                    &batch,
                    &seqs,
                    &column_of,
                    &resolved_fulltext,
                ) {
                    Some(mask) => Some(mask),
                    None => {
                        // A shape the boolean tree does not cover (a negated
                        // full-text predicate, a scalar function over a
                        // full-text column): resolve the maximal full-text
                        // groups and evaluate the rest per row, like the
                        // reference's exact row provider.
                        let set = self.fulltext_aware_filter_rows(table, &[conjunct]).await?;
                        Some(set.into_iter().collect::<common::RowBitmap>())
                    }
                }
            };
            if let (Some(cache), Some(key), Some(mask)) = (&cache, conjunct_key, &mask) {
                cache.store_filter_mask(key, Arc::new(common::RowMask::from_rows(mask.clone())));
            }
            match mask {
                Some(mask) => {
                    admitted = Some(match admitted {
                        None => mask,
                        Some(previous) => previous.intersect(&mask),
                    });
                }
                None => residual_filters.push(conjunct),
            }
        }
        if !residual_filters.is_empty() {
            // A column predicate the columnar evaluator does not model (`LIKE`,
            // a scalar function, ...): evaluate it only over the rows the other
            // conjuncts already admitted, like the old residual mask did.
            let Some(previous) = admitted else {
                return Ok(None);
            };
            let ids: Vec<u64> = previous.iter().collect();
            let mut matched = self.fetch_some_rows_with_ids(table, &ids)?;
            matched.retain(|(_, row)| {
                residual_filters
                    .iter()
                    .all(|filter| filter.eval_predicate(row))
            });
            let kept: common::RowBitmap = matched.into_iter().map(|(seq, _)| seq as u64).collect();
            admitted = Some(previous.intersect(&kept));
        }
        let Some(rows) = admitted else {
            // Only constants that admitted every row: no mask is needed (or
            // possible) for a predicate that reads nothing.
            return Ok(None);
        };
        Ok(Some(Arc::new(common::RowMask::from_rows(rows))))
    }

    /// The rows **one side of an `OR`** admits, exactly.
    ///
    /// Only called for a disjunct that contains a `filter_fulltext`: the other
    /// side is a `filter_fulltext` (a posting set) or a predicate this evaluates
    /// exactly - a secondary index's key range, or a column scan restricted to
    /// the columns it names. `None` means this side has no exact answer, and the
    /// caller then answers the whole statement from the rows.
    ///
    /// "Exactly" is the requirement, not "cheaply": a disjunct is a union, so a
    /// side that answered a **superset** would silently add rows, and one that
    /// answered a subset would drop them. The scan below is therefore the same
    /// `columnar_mask_rows` the conjunctive path uses, over this side alone.
    fn disjunct_rows<'a>(&'a self, table: &'a str, expr: &'a Expr) -> DisjunctFuture<'a> {
        Box::pin(self.disjunct_rows_inner(table, expr))
    }

    async fn disjunct_rows_inner(
        &self,
        table: &str,
        expr: &Expr,
    ) -> Result<Option<std::collections::HashSet<u64>>> {
        // The full-text half of the disjunction, when this side is one.
        if let Some(set) = self.pure_fulltext_rows(table, expr).await? {
            return Ok(Some(set));
        }
        // `a OR b`: both sides must have an exact answer, and the disjunct is
        // their union. One side without one means no answer at all - a union
        // that dropped a side would lose rows.
        if let Expr::Or(a, b) = expr {
            let (left, right) = (
                self.disjunct_rows(table, a).await?,
                self.disjunct_rows(table, b).await?,
            );
            return Ok(match (left, right) {
                (Some(left), Some(right)) => Some(left.union(&right).copied().collect()),
                _ => None,
            });
        }
        // `a AND b` inside a disjunct (`ft(x) AND y` as one side of an `OR`):
        // the full-text part is exact and the other part is a column predicate,
        // so it is their intersection - the `AND` shape the top level uses.
        if let Expr::And(a, b) = expr {
            let (left, right) = (
                self.disjunct_rows(table, a).await?,
                self.disjunct_rows(table, b).await?,
            );
            return Ok(match (left, right) {
                (Some(left), Some(right)) => Some(left.intersection(&right).copied().collect()),
                _ => None,
            });
        }
        // Everything else: the column path, over the columns this side names.
        match self.columnar_mask_rows(table, &[expr]).await? {
            Some(mask) => Ok(Some(mask.iter().collect())),
            None => Ok(None),
        }
    }

    /// [`Self::disjunct_rows`] for a side that is made only of `filter_fulltext`
    /// conjuncts: the intersection of their posting sets.
    async fn pure_fulltext_rows(
        &self,
        table: &str,
        expr: &Expr,
    ) -> Result<Option<std::collections::HashSet<u64>>> {
        if !pure_fulltext(expr) {
            return Ok(None);
        }
        let mut conjuncts: Vec<&Expr> = Vec::new();
        flatten_and(expr, &mut conjuncts);
        let mut out: Option<std::collections::HashSet<u64>> = None;
        for conjunct in conjuncts {
            let set = self.fulltext_filter_rows(table, conjunct).await?;
            out = Some(match out {
                None => set,
                Some(prev) => prev.intersection(&set).copied().collect(),
            });
        }
        Ok(out)
    }

    /// The row ids an index-scan candidate admits, when every part of it can be
    /// answered exactly by an index or by a scan of the columns it names.
    ///
    /// The scan needs this **before** reading rows: its filter is exact over row
    /// ids, so a disjunction (`filter_text(a) OR num > 2`) costs the union of its
    /// two sides instead of the whole table - the full-text side is a posting
    /// set, and the other side is a key range when its column carries a
    /// secondary index, or a scan of that one column when it does not.
    ///
    /// `None` means this candidate has no exact row-set answer; the caller then
    /// reads every row and applies the filter to them, which is the same answer
    /// at the old cost.
    pub(crate) async fn index_filter_row_ids(
        &self,
        table: &str,
        candidate: &planner::index_scan::IndexScanCandidate,
        index_positions: &[usize],
    ) -> Option<Vec<u64>> {
        // The candidate's expression is written against the scan's own column
        // order (`index_positions` maps it onto the table's), so a disjunct is
        // resolved against the same scope the evaluator uses.
        // The candidate's expression is written against the scan's own column
        // order; everything below works in the table's, so remap first.
        let expr = crate::engine::state::remap_columns(&candidate.index_filter, index_positions);
        // `MAX` marks a column the remap could not place, so no index below can
        // resolve it: refuse rather than answer the wrong column.
        if mentions_missing_column(&expr) {
            return None;
        }
        let rows = self.disjunct_rows(table, &expr).await.ok()??;
        // Ascending, which `fetch_rows_by_ids_wanted` and the scan both assume.
        let mut ids: Vec<u64> = rows.into_iter().collect();
        ids.sort_unstable();
        Some(ids)
    }

    /// Exact row-set answer for full-text shapes the postings-only mask cannot
    /// answer (mixed providers, sparse-gram short literals); it evaluates the
    /// push-down against real rows through `RowFulltextProvider`.
    async fn fulltext_filter_rows_exact(
        &self,
        table: &str,
        filter: &Expr,
    ) -> Result<std::collections::HashSet<u64>> {
        use planner::index_scan::{FilterExpressionPushDown, IndexFilterEvaluator};

        let columns = self.table_schema(table)?;
        let mut catalog = self.cached_index_catalog(table, &columns);
        catalog.fulltext_terms = self.fulltext_query_terms(table, &columns, filter)?;
        let pushed = FilterExpressionPushDown::push_down_to_index_scan(filter, &catalog)?;
        if pushed
            .leftover_filter
            .as_ref()
            .is_some_and(|leftover| crate::engine::state::fulltext_column(leftover).is_some())
        {
            return Err(Error::Invalid(
                "fulltext filter could not be pushed down to an index".into(),
            ));
        }

        let mut fulltext_indexes = std::collections::BTreeMap::new();
        for (column_id, index_name) in crate::engine::state::fulltext_columns_with_index(filter) {
            let Some(column) = columns.get(column_id).cloned() else {
                return Err(Error::Invalid(
                    "fulltext filter names no column of the table".into(),
                ));
            };
            let (index, tokenizer) = match index_name.as_deref() {
                Some(name) => {
                    let options = format!("index={name}");
                    let Some((id, tokenizer)) =
                        self.cached_fulltext_filter_record(table, &column, &options)?
                    else {
                        return Err(Error::Invalid(format!(
                            "fulltext index '{name}' on '{table}.{column}' does not exist"
                        )));
                    };
                    let index = self
                        .text_index_for_id(table, id, &column, tokenizer.clone())
                        .await?;
                    (index, tokenizer)
                }
                None => {
                    let tokenizer = self.cached_index_tokenizer(table, &column);
                    self.text_index_with_tokenizer(table, &column, tokenizer)
                        .await?
                }
            };
            fulltext_indexes.insert((column_id, index_name), (index, tokenizer));
        }

        let fetched = self.fetch_rows_with_ids(table).await?;
        if fetched.is_empty() {
            return Ok(Default::default());
        }
        let mut rows: Vec<Vec<Value>> = Vec::with_capacity(fetched.len());
        let mut row_ids: Vec<usize> = Vec::with_capacity(fetched.len());
        for (row_id, row) in fetched {
            row_ids.push(row_id);
            rows.push(row);
        }
        let row_count = u32::try_from(row_ids.len())
            .map_err(|_| Error::ResourceLimit("full-text filter has too many rows".into()))?;
        let positions: Vec<usize> = (0..columns.len()).collect();
        let row_positions: std::collections::HashMap<usize, u32> = row_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i as u32))
            .collect();
        let locked = if pushed.index_filter_evaluator.fulltext_needs_score()
            && !fulltext_indexes.is_empty()
        {
            Some(
                crate::engine::text_query::LockedTextIndexes::read(
                    fulltext_indexes.values().map(|(index, _)| index),
                )
                .await,
            )
        } else {
            None
        };
        let locked_views: Option<
            std::collections::BTreeMap<(usize, Option<String>), &crate::TextIndex>,
        > = locked.as_ref().map(|locked| {
            fulltext_indexes
                .iter()
                .map(|(key, (index, _))| (key.clone(), locked.get(index)))
                .collect()
        });
        let functional = match &pushed.index_filter_evaluator {
            IndexFilterEvaluator::Secondary(secondary) => {
                self.functional_expression_for(table, &secondary.src_expr, &columns)
            }
            _ => None,
        };
        let secondary = crate::engine::state::RowSecondaryProvider {
            rows: &rows,
            positions: &positions,
            columns: Some(&columns),
            functional,
            engine: Some(self),
            table,
            row_positions: Some(&row_positions),
        };
        let fulltext = crate::engine::state::RowFulltextProvider {
            rows: &rows,
            positions: &positions,
            row_ids: Some(&row_ids),
            indexes: &fulltext_indexes,
            substring: false,
            locked: locked_views.as_ref(),
        };
        let ctx = planner::index_scan::IndexEvalContext::new(row_count)
            .with_secondary(&secondary)
            .with_fulltext(&fulltext);
        let mask = pushed.index_filter_evaluator.evaluate(&ctx)?;
        if mask.count_true() == 0 {
            return Ok(Default::default());
        }
        materialization::reserve_elements::<u64>(mask.count_true() as usize)?;
        let leftover = pushed.leftover_filter.as_ref();
        Ok((0..row_count)
            .filter(|i| mask.is_true(*i))
            .filter(|i| leftover.is_none_or(|expr| expr.eval_predicate(&rows[*i as usize])))
            .map(|i| row_ids[i as usize] as u64)
            .collect())
    }

    /// The tokenizer a column's full-text index uses, cached per statement.
    pub(crate) fn cached_index_tokenizer(&self, table: &str, column: &str) -> TextTokenizer {
        let Some(cache) = crate::engine::state::query_cache_handle() else {
            return self.index_tokenizer(table, column);
        };
        let key = format!("{table}\u{0}{column}");
        if let Some(tokenizer) = cache.cached_column_tokenizer(&key) {
            return tokenizer;
        }
        let tokenizer = self.index_tokenizer(table, column);
        cache.store_column_tokenizer(key, tokenizer.clone());
        tokenizer
    }

    pub(crate) fn cached_fulltext_filter_record(
        &self,
        table: &str,
        column: &str,
        options: &str,
    ) -> Result<Option<(u64, TextTokenizer)>> {
        let Some(cache) = crate::engine::state::query_cache_handle() else {
            return self.fulltext_filter_record(table, column, options);
        };
        let key = format!("{table}\u{0}{column}\u{0}{options}");
        if let Some(record) = cache.cached_fulltext_record(&key) {
            return Ok(Some(record));
        }
        let record = self.fulltext_filter_record(table, column, options)?;
        if let Some(record) = &record {
            cache.store_fulltext_record(key, record.clone());
        }
        Ok(record)
    }

    async fn cached_text_index_for_selection(
        &self,
        table: &str,
        column: &str,
        index_name: Option<&str>,
    ) -> Result<(SharedTextIndex, TextTokenizer)> {
        let cache = crate::engine::state::query_cache_handle();
        let key = cache
            .as_ref()
            .map(|_| format!("{table}\u{0}{column}\u{0}{index_name:?}"));
        if let (Some(cache), Some(key)) = (&cache, key.as_deref()) {
            if let Some(entry) = cache.cached_text_index(key) {
                return Ok(entry);
            }
        }
        let entry = match index_name {
            Some(name) => {
                let options = format!("index={name}");
                let Some((id, tokenizer)) =
                    self.cached_fulltext_filter_record(table, column, &options)?
                else {
                    return Err(Error::Invalid(format!(
                        "fulltext index '{name}' on '{table}.{column}' does not exist"
                    )));
                };
                let index = self
                    .text_index_for_id(table, id, column, tokenizer.clone())
                    .await?;
                (index, tokenizer)
            }
            None => {
                let tokenizer = self.cached_index_tokenizer(table, column);
                self.text_index_with_tokenizer(table, column, tokenizer)
                    .await?
            }
        };
        if let (Some(cache), Some(key)) = (&cache, key) {
            cache.store_text_index(key, entry.clone());
        }
        Ok(entry)
    }

    /// The rows a `filter_fulltext` predicate admits from the column's inverted
    /// index, as a `HashSet`.
    pub(crate) async fn fulltext_filter_rows(
        &self,
        table: &str,
        filter: &Expr,
    ) -> Result<std::collections::HashSet<u64>> {
        Ok(self
            .fulltext_filter_mask(table, filter)
            .await?
            .iter()
            .collect())
    }

    /// The rows `filter` admits, as a shared bitmap. Cache hits return the
    /// cached `Arc`; callers that combine bitmaps use this directly instead of
    /// round-tripping through a `HashSet`.
    pub(crate) async fn fulltext_filter_mask(
        &self,
        table: &str,
        filter: &Expr,
    ) -> Result<Arc<common::RowBitmap>> {
        let Some(cache) = crate::engine::state::query_cache_handle() else {
            return Ok(Arc::new(
                self.fulltext_filter_rows_inner(table, filter).await?,
            ));
        };
        let key = format!("{table}\u{0}{filter:?}");
        let cell = cache.fulltext_mask_cell(&key);
        {
            let guard = cell.lock().await;
            if let Some(mask) = guard.as_ref() {
                return Ok(Arc::clone(mask));
            }
        }
        // Compute without holding the cell lock so concurrent children don't serialize on it.
        let mask = Arc::new(self.fulltext_filter_rows_inner(table, filter).await?);
        {
            let mut guard = cell.lock().await;
            if guard.is_none() {
                *guard = Some(Arc::clone(&mask));
            }
        }
        Ok(mask)
    }

    async fn fulltext_filter_rows_inner(
        &self,
        table: &str,
        filter: &Expr,
    ) -> Result<common::RowBitmap> {
        use planner::index_scan::IndexFilterEvaluator;

        let columns = self.table_schema(table)?;
        let Some(column) = crate::engine::state::fulltext_column(filter)
            .and_then(|pos| columns.get(pos))
            .cloned()
        else {
            return Err(Error::Invalid(
                "fulltext filter names no column of the table".into(),
            ));
        };
        // Query terms must be analyzed with the index tokenizer. `named` keeps
        // a named index's record so the mask reads the same index as the scan;
        // empty analysis stays bound to that index instead of falling back to
        // the column's default index.
        let named = if matches!(filter, Expr::FullText(..)) {
            crate::engine::state::fulltext_options(filter)
                .map(|options| self.cached_fulltext_filter_record(table, &column, options))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let mut catalog = self.cached_index_catalog(table, &columns);
        catalog.fulltext_terms = self.fulltext_query_terms(table, &columns, filter)?;
        if let (Some((_, tokenizer)), Expr::FullText(_, text, _)) = (&named, filter) {
            for terms in &mut catalog.fulltext_terms {
                if terms.column == column && &terms.text == text {
                    terms.terms = crate::engine::state::tokenize_text(text, tokenizer);
                }
            }
        }
        let pushed = planner::index_scan::FilterExpressionPushDown::push_down_to_index_scan(
            filter, &catalog,
        )?;
        let evaluator = &pushed.index_filter_evaluator;
        // Only pure full-text evaluators take the postings fast path; mixed
        // trees or a leftover residual keep the exact fallback.
        if pushed.leftover_filter.is_some() || !evaluator_uses_only_fulltext(evaluator) {
            return self
                .fulltext_filter_rows_exact(table, filter)
                .await
                .map(|rows| rows.into_iter().collect());
        }
        // Load every index by the evaluator's effective (column, index) pair;
        // a column can carry multiple FULLTEXT records with different analyzers.
        let mut loaded: Vec<((usize, Option<String>), SharedTextIndex, TextTokenizer)> = Vec::new();
        for (column_id, index_name) in evaluator.fulltext_selections() {
            let Some(column) = columns.get(column_id).cloned() else {
                return Err(Error::Invalid(
                    "fulltext filter names no column of the table".into(),
                ));
            };
            let (index, tokenizer) = self
                .cached_text_index_for_selection(table, &column, index_name.as_deref())
                .await?;
            loaded.push(((column_id, index_name), index, tokenizer));
        }
        // Hold the read guards across evaluation: a busy index would otherwise
        // fall back to per-row text matching against empty placeholder rows.
        let mut guards = Vec::with_capacity(loaded.len());
        let mut tokenizers = std::collections::BTreeMap::new();
        for (key, index, tokenizer) in &loaded {
            let guard = index.read().await;
            if guard.tokenizer != *tokenizer {
                let column = columns.get(key.0).map(String::as_str).unwrap_or("");
                return Err(Error::Invalid(format!(
                    "fulltext index of '{table}.{column}' was built with a different analyzer"
                )));
            }
            tokenizers.insert(key.clone(), tokenizer.clone());
            guards.push((key.clone(), guard));
        }
        // A sparse-gram index stores grams, so a literal run shorter than its
        // minimum has no postings to read. Leave that filter to the exact scan,
        // where `RowFulltextProvider` tests the literal against the row.
        let mut fields = Vec::new();
        collect_evaluator_fulltext_fields(evaluator, &mut fields);
        let sparsegram_fallback = fields.iter().any(|field| {
            let key = (field.column, field.index.clone());
            let Some(tokenizer) = tokenizers.get(&key) else {
                return false;
            };
            tokenizer_is_sparsegram(tokenizer)
                && field
                    .query_tree
                    .terms()
                    .iter()
                    .any(|term| crate::engine::state::tokenize_text(term, tokenizer).is_empty())
        });
        if sparsegram_fallback {
            // Drop before `.await`: the exact path may relock these indexes and
            // deadlock behind a queued writer.
            drop(guards);
            return self
                .fulltext_filter_rows_exact(table, filter)
                .await
                .map(|rows| rows.into_iter().collect());
        }
        // The live population, from the block layer's own set (blocks plus the
        // append buffer, tombstones removed) - not a full row read of the table,
        // which is exactly the cost this mask exists to avoid.
        let live = self.cached_live_row_ids(table)?;
        let row_count = u32::try_from(live.len())
            .map_err(|_| Error::ResourceLimit("full-text filter has too many live rows".into()))?;
        let views: Vec<((usize, Option<String>), &crate::TextIndex)> = guards
            .iter()
            .map(|(key, guard)| (key.clone(), &**guard))
            .collect();
        let provider = LockedFulltexts {
            views: &views,
            live: live.as_slice(),
        };
        let ctx = planner::index_scan::IndexEvalContext::new(row_count).with_fulltext(&provider);
        let mask = match evaluator {
            IndexFilterEvaluator::Fulltext(e) => {
                e.evaluate_with_budget(&ctx, materialization::reserve)?
            }
            IndexFilterEvaluator::FulltextGroup(g) => {
                g.evaluate_with_budget(&ctx, materialization::reserve)?
            }
            other => other.evaluate(&ctx)?,
        };
        materialization::reserve_elements::<u64>(mask.count_true() as usize)?;
        Ok((0..row_count)
            .filter(|i| mask.is_true(*i))
            .map(|i| live[i as usize] as u64)
            .collect())
    }

    /// The row ids whose tensor parses, ascending: the document order a PLAID
    /// chunk was written in (`plaid_chunk` -> `for_each_tensor_doc`).
    ///
    /// `fetch_rows_with_ids` is the *live* population, which is what the chunk
    /// writer reads: a tombstoned row is not in a chunk, so listing it here
    /// would make the count disagree with `doc_num()` and every reopen would
    /// retrain the index instead of mapping it.
    async fn multivector_row_ids(&self, table: &str, ci: usize, dims: usize) -> Result<Vec<u64>> {
        let _ = dims;
        // A tensor column answers the question from its null bitmap without
        // rendering a single tensor: `fetch_rows_with_ids` below builds every
        // row of the table as `Value`s, and that decodes a MULTIVECTOR cell by
        // formatting each float it holds (~1.4 GB of text, 66 s, on rgrep's
        // 62 k rows) only to look at the first and last byte of it.
        if let Some(ids) = self.tensor_row_ids(table, ci) {
            return Ok(ids);
        }
        let mut out = Vec::new();
        for (seq, row) in self.fetch_rows_with_ids(table).await? {
            let text = match row.get(ci) {
                Some(Value::Str(s)) => s.as_str(),
                Some(other) => {
                    // A non-string cell in a tensor column reaches the parser as
                    // its text form; it cannot be a document either way.
                    let _ = other;
                    continue;
                }
                None => continue,
            };
            // Only the *shape* is asked for here: this list exists to line row
            // ids up with the chunk's documents, and parsing the tensor to prove
            // it holds a document decoded ~12 k floats per row - 9.7 s of a
            // 9.7 s query at 1.6 k units, all of it conversion. A cell that
            // merely looks like a tensor but does not parse makes the count
            // disagree with `doc_num()`, which sends the caller to the exact
            // rebuild rather than to a wrong answer.
            let trimmed = text.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                out.push(seq as u64);
            }
        }
        Ok(out)
    }

    /// `CREATE INDEX … USING PLAID WITH (nbits=…, n_centroids=…)`: the options
    /// of **that** index record.
    ///
    /// Keyed by the index, not the column: the reference's `MemIndex` holds one
    /// object per index, so `index3` on `col3` and a later `index7` on the same
    /// column are two different `PlaidIndex`es with their own options. The
    /// configs of the other kinds stay `None` - an index is exactly one kind.
    pub(crate) fn mv_plaid_config(&self, table: &str, index: &str) -> Option<PlaidConfig> {
        let im = self
            .storage
            .catalog
            .index_by_name(&self.qualified_table(table), index)
            .ok()??;
        if !im.index_type.eq_ignore_ascii_case("PLAID") {
            return None;
        }
        let mut cfg = PlaidConfig {
            nbits: 4,
            n_centroids: 0,
            colbertsar: false,
        };
        for (key, value) in &im.options {
            if key.eq_ignore_ascii_case("nbits") {
                if let Ok(v) = value.trim().parse() {
                    cfg.nbits = v;
                }
            } else if key.eq_ignore_ascii_case("n_centroids") {
                if let Ok(v) = value.trim().parse() {
                    cfg.n_centroids = v;
                }
            } else if key.eq_ignore_ascii_case("colbertsar_mode") {
                let v = value.trim();
                cfg.colbertsar = v.eq_ignore_ascii_case("true") || v == "1";
            }
        }
        Some(cfg)
    }

    /// Whether `table.column` carries an ANN index that the tensor scan can
    /// answer from (`PLAID`/`SMVE`; `EMVB` uses the same multi-vector path).
    pub(crate) fn tensor_has_ann_index(&self, table: &str, column: &str) -> bool {
        self.storage
            .catalog
            .indexes_of_table(table)
            .unwrap_or_default()
            .into_iter()
            .any(|im| {
                im.column == column
                    && (im.index_type.eq_ignore_ascii_case("PLAID")
                        || im.index_type.eq_ignore_ascii_case("SMVE")
                        || im.index_type.eq_ignore_ascii_case("EMVB"))
            })
    }

    /// `CREATE INDEX … USING EMVB WITH (pq_subspace_num=…, pq_subspace_bits=…)`
    /// on `table.column`.
    pub(crate) fn mv_emvb_config(&self, table: &str, index: &str) -> Option<EmvbConfig> {
        let im = self
            .storage
            .catalog
            .index_by_name(&self.qualified_table(table), index)
            .ok()??;
        if !im.index_type.eq_ignore_ascii_case("EMVB") {
            return None;
        }
        let mut cfg = EmvbConfig {
            subspace_num: 1,
            subspace_bits: 8,
        };
        for (key, value) in &im.options {
            if key.eq_ignore_ascii_case("pq_subspace_num") {
                if let Ok(v) = value.trim().parse() {
                    cfg.subspace_num = v;
                }
            } else if key.eq_ignore_ascii_case("pq_subspace_bits") {
                if let Ok(v) = value.trim().parse() {
                    cfg.subspace_bits = v;
                }
            }
        }
        Some(cfg)
    }

    /// `CREATE INDEX … USING SMVE WITH (width=…, topk=…)` on `table.column`.
    pub(crate) fn mv_smve_config(&self, table: &str, index: &str) -> Option<SmveConfig> {
        let im = self
            .storage
            .catalog
            .index_by_name(&self.qualified_table(table), index)
            .ok()??;
        if !im.index_type.eq_ignore_ascii_case("SMVE") {
            return None;
        }
        let mut cfg = SmveConfig {
            width: 2048,
            topk: 8,
        };
        for (key, value) in &im.options {
            if key.eq_ignore_ascii_case("width") {
                if let Ok(v) = value.trim().parse() {
                    cfg.width = v;
                }
            } else if key.eq_ignore_ascii_case("topk") {
                if let Ok(v) = value.trim().parse() {
                    cfg.topk = v;
                }
            }
        }
        Some(cfg)
    }

    /// Exact MaxSim for `seqs`, read from the column's blocks.
    ///
    /// One block decode per block the rows touch and a `&[f32]` borrow per
    /// token: this is the scoring path the multi-vector index uses for
    /// everything it published, and the SMVE re-rank.
    pub(crate) fn tensor_scores(
        &self,
        table: &str,
        column: &str,
        dims: usize,
        query: &[Vec<f32>],
        seqs: &[u64],
    ) -> Result<Vec<(u64, f32)>> {
        if seqs.is_empty() {
            return Ok(Vec::new());
        }
        let schema = self.table_schema(table)?;
        let ci = schema
            .iter()
            .position(|c| c == column)
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        let mut cursor = crate::blocks::BlockCursor::new(self, table)?;
        materialization::reserve_elements::<(u64, f32)>(seqs.len())?;
        let mut out = Vec::with_capacity(seqs.len());
        cursor.tensor_scores(ci, dims, query, seqs, &mut out)?;
        Ok(out)
    }

    /// Test-only: the id of the **first secondary** index on `column`.
    ///
    /// The registries are keyed by index id; a test names the column, so this
    /// resolves the one secondary record the test created.
    #[cfg(test)]
    pub(crate) fn test_secondary_id(&self, table: &str, column: &str) -> u64 {
        self.secondary_index_ids_on_column(table, column)
            .into_iter()
            .next()
            .unwrap_or(0)
    }

    /// Test-only: the id of the index on `column` whose type is `kind`.
    ///
    /// The registries are keyed by index id; a test names the column, so this
    /// resolves the one index of that kind the test created. A column can carry
    /// several indexes (`col3` holds both an IVF and an HNSW one), so the kind
    /// disambiguates.
    #[cfg(test)]
    pub(crate) fn test_index_id(&self, table: &str, column: &str, kind: &str) -> u64 {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case(kind))
            .map(|im| im.id)
            .unwrap_or(0)
    }

    /// Every multi-vector index id on `column`.
    fn multivector_index_ids(&self, table: &str, column: &str) -> Vec<u64> {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .filter(|im| {
                im.column == column
                    && (im.index_type.eq_ignore_ascii_case("PLAID")
                        || im.index_type.eq_ignore_ascii_case("SMVE")
                        || im.index_type.eq_ignore_ascii_case("EMVB")
                        || im.index_type.eq_ignore_ascii_case("MULTIVECTOR"))
            })
            .map(|im| im.id)
            .filter(|id| *id > 0)
            .collect()
    }

    /// The first multi-vector index id on `column` (what a plain
    /// `MATCH TENSOR` resolves to).
    fn multivector_index_id(&self, table: &str, column: &str) -> Option<u64> {
        self.multivector_index_ids(table, column).into_iter().next()
    }

    /// The catalog id of the BMP index on `column` (a column carries one).
    fn sparse_index_id(&self, table: &str, column: &str) -> Option<u64> {
        self.storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case("BMP"))
            .map(|im| im.id)
            .filter(|id| *id > 0)
    }

    /// Builds (once) the sparse BMP index of a column, dumping every segment so
    /// later queries only map the chunk files. Inserts append to the memory
    /// tail and `flush()` seals it.
    /// Points a sparse index at its catalog chunk directory and takes its chunk
    /// counter from the catalog (`GetAndSetNextChunkID`).
    fn attach_sparse_chunk_root(&self, table: &str, index_id: u64, index: &mut SparseIndex) {
        let qualified = self.qualified_table(table);
        let Some(meta) = self
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .ok()
            .flatten()
        else {
            return;
        };
        if index_id == 0 {
            return;
        }
        let db_id = self.database_id_of(&qualified);
        index.chunk_root = Some(
            self.blocks_root()
                .join(format!("db_{db_id}/tbl_{}/idx_{index_id}", meta.id)),
        );
        let mut next = 0u32;
        let Ok(layers) = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id.to_string(),
            &meta.id.to_string(),
            &index_id.to_string(),
        ) else {
            return;
        };
        for (segment, chunks) in layers {
            let from_tag = self
                .storage
                .catalog
                .next_chunk_id(&db_id.to_string(), &meta.id.to_string(), index_id, segment)
                .unwrap_or(0);
            let from_records = chunks
                .iter()
                .map(|(id, _)| *id as u32 + 1)
                .max()
                .unwrap_or(0);
            next = next.max(from_tag).max(from_records);
        }
        index.next_chunk = u64::from(next);
    }

    /// The BMP index a `MATCH SPARSE` on `column` resolves to: the column's
    /// `USING BMP` record, or an error when it has none
    /// (`PhysicalMatchSparseScan::PlanWithIndex` leaves such a column to the
    /// block scan).
    pub(crate) fn sparse_index_for(
        &self,
        table: &str,
        column: &str,
        width: storage::bmp::IdxWidth,
    ) -> Result<Arc<std::sync::RwLock<SparseIndex>>> {
        let index_id = self
            .sparse_index_id(table, column)
            .ok_or_else(|| Error::NotFound(format!("no BMP index on '{column}'")))?;
        self.sparse_index_by_id(table, column, index_id, width)
    }

    /// [`Self::sparse_index_for`] for one specific catalog record, so two BMP
    /// indexes on a column keep their own tails (the reference's per-`MemIndex`
    /// object).
    pub(crate) fn sparse_index_by_id(
        &self,
        table: &str,
        column: &str,
        index_id: u64,
        width: storage::bmp::IdxWidth,
    ) -> Result<Arc<std::sync::RwLock<SparseIndex>>> {
        let tkey = self.table_key(table);
        // The counter the write paths maintain, like `multivector_index_for`:
        // `row_count` walks every block version file and slot, which is a
        // visible slice of a small query's latency.
        let reserved = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&tkey).and_then(|e| e.live_rows) {
                Some(n) => n,
                None if materialization::active() => {
                    return Err(Error::NotFound(format!("ready BMP reader for '{column}'")));
                }
                None => {
                    drop(tables);
                    self.row_count(table).unwrap_or(0)
                }
            }
        };
        let schema = self.table_schema(table)?;
        let ci = schema
            .iter()
            .position(|c| c == column)
            .ok_or_else(|| Error::NotFound(format!("column '{column}'")))?;
        let store = self
            .storage
            .catalog
            .get_table_by_name(table)?
            .and_then(|m| m.sparse_stores.get(ci).copied().flatten())
            .unwrap_or(CatalogSparseStore::Sort);
        // See `text_index_for`: `tables` is released before the index lock.
        let cached = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&tkey)
                .and_then(|e| e.sparse.get(&index_id))
                .cloned()
        };
        if let Some(idx) = cached {
            // A changed catalog hint invalidates the cached index even though
            // the BMP bytes are identical. Coverage is measured by the rows the
            // index has *seen*, not by `doc_count`: a NULL sparse cell writes
            // no postings, so a table holding one never looked complete and was
            // rebuilt on every query.
            let reusable = idx
                .read()
                .map(|g| g.is_complete(reserved) && g.store == store)
                .unwrap_or(false);
            if reusable {
                return Ok(idx);
            }
        }
        if materialization::active() {
            // A cold PG probe uses the bounded query-local scan below.
            // Recovery and native index maintenance build the shared reader.
            return Err(Error::NotFound(format!("ready BMP reader for '{column}'")));
        }
        let block_size = self
            .storage
            .catalog
            .indexes_of_table(table)?
            .into_iter()
            .find(|im| im.id == index_id)
            .map(|im| index_block_size(&im))
            .unwrap_or(index::sparse::BMP_BLOCK_SIZE);
        let mut index = SparseIndex::new(width, store, block_size);
        self.attach_sparse_chunk_root(table, index_id, &mut index);
        // The column type carries the declared bound (`SPARSE(float,int8,8)`);
        // the reference uses it as the index's term space.
        index.terms = self
            .column_types(table)
            .ok()
            .and_then(|t| t.get(ci).cloned())
            .and_then(|text| sparse_declared_bound(&text))
            .unwrap_or(0);
        // Map the chunks the catalog lists, and index only the rows they do not
        // cover. Re-sealing every row wrote a second chunk on top of the ones on
        // disk: the segment then held overlapping generations, and a search
        // scored one row several times with different normalisations
        // (`test_mem_bmp`).
        // `catalog_index_files` is the record list (`GetChunkIDs1`); each entry
        // names the chunk file the writer put on disk.
        let db_id = self.database_id_of(table).to_string();
        let table_id = self
            .storage
            .catalog
            .get_table_by_name(table)
            .ok()
            .flatten()
            .map(|m| m.id.to_string())
            .unwrap_or_default();
        let mut catalog_chunks: Vec<(u64, std::path::PathBuf, u64, u64)> = Vec::new();
        // A segment a compaction deprecated is **not** coverage: its rows were
        // renumbered into the merged segment, so counting its chunks made the
        // merged segment's rows look sealed and the rebuild left the tail empty
        // - the merged segment then got no chunk at all.
        let mut dropped: std::collections::HashSet<u32> = self
            .storage
            .catalog
            .dropped_segments(&db_id, &table_id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        if let (Ok(db), Ok(id)) = (db_id.parse(), table_id.parse()) {
            dropped.extend(self.deferred_import_segments(db, id));
        }
        if let Ok(layers) = catalog::layout::read_index_chunks(
            self.storage.catalog.store().as_ref(),
            &db_id,
            &table_id,
            &index_id.to_string(),
        ) {
            for (segment, chunk_id, path) in self.catalog_index_files(table, index_id) {
                let Some(info) =
                    layers
                        .iter()
                        .find(|(s, _)| *s == segment)
                        .and_then(|(_, chunks)| {
                            chunks
                                .iter()
                                .find(|(id, _)| *id == chunk_id)
                                .map(|(_, i)| i)
                        })
                else {
                    continue;
                };
                if dropped.contains(&segment) {
                    continue;
                }
                catalog_chunks.push((u64::from(segment), path, info.base_row_id, info.row_count));
            }
        }
        let (covered, all_loaded) = index.load_sealed(&catalog_chunks)?;
        // Every row is sealed already: the gap this rebuild exists for is empty,
        // and the scan below would only rediscover that by decoding the whole
        // column again - which is what made a reopen of a fully dumped table
        // read every row of a sparse column. `scanned_rows` still reports the
        // table, because `is_complete` asks whether this index saw it, not how
        // many postings it holds.
        //
        // The count is of the ids the chunks hold, deleted ones included, so the
        // sum only proves coverage when the table has no holes; the live row
        // count is the yardstick, and the slot count says whether it can be
        // trusted. Both halves matter: comparing against the *blocks'* row count
        // read "25 of 25 covered" on a table whose last ten rows were still in
        // the WAL (`test_mem_bmp` kept five `4`s where the index covers seven),
        // and comparing against the live count alone would let rows deleted
        // inside the covered set stand in for live rows nobody indexed.
        let covered_rows: u64 = covered.values().map(|ids| ids.len() as u64).sum();
        let live_rows = reserved as u64;
        let slot_rows: u64 = self
            .segment_row_counts(table)
            .iter()
            .map(|(_, rows)| *rows)
            .sum();
        let holeless = slot_rows == live_rows;
        if all_loaded && holeless && live_rows > 0 && covered_rows >= live_rows {
            index.scanned_rows = reserved;
            let shared = Arc::new(std::sync::RwLock::new(index));
            self.tables
                .lock()
                .unwrap()
                .entry(tkey)
                .or_default()
                .sparse
                .insert(index_id, shared.clone());
            return Ok(shared);
        }
        let mut scanned = 0usize;
        for (seq, cells) in self.fetch_rows_with_ids_projected_all(table, ci)? {
            scanned += 1;
            // A NULL sparse cell has no postings; only stored values are indexed.
            let Some(Value::Str(text)) = cells.get(ci) else {
                continue;
            };
            let segment = (seq as u64) >> 32;
            let offset = seq as u64 & 0xffff_ffff;
            if covered
                .get(&segment)
                .is_some_and(|ids| ids.binary_search(&offset).is_ok())
            {
                continue;
            }
            if materialization::active() {
                let terms = text.split(',').count();
                materialization::reserve_elements::<(usize, f64)>(terms)?;
                materialization::reserve_elements::<(i32, f32)>(terms)?;
                materialization::reserve_elements::<(u64, storage::bmp::SparseDoc)>(1)?;
            }
            let entries: Vec<(i32, f32)> = parse_sparse_str(text)
                .into_iter()
                .map(|(i, x)| (i as i32, x as f32))
                .collect();
            index.insert(seq as u64, entries);
        }
        // A row with no postings still counts as covered: the check above asks
        // whether this index saw the table, not how many documents it holds.
        index.scanned_rows = scanned;
        index.seal()?;
        let shared = Arc::new(std::sync::RwLock::new(index));
        self.tables
            .lock()
            .unwrap()
            .entry(tkey)
            .or_default()
            .sparse
            .insert(index_id, shared.clone());
        Ok(shared)
    }

    /// Tombstoned sequence ids of a table; index hits are validated against it.
    ///
    /// Shared, not copied: the caller hands it to the index probe, the filter
    /// mask and the exact scan in turn, and a copy per read was the largest
    /// avoidable allocation on the read path of a table with many deletes.
    pub(crate) fn tombstone_set(&self, table: &str) -> Result<Arc<common::RowBitmap>> {
        // A delete the checkpoint has not written yet is in the table's delete
        // log (`note_deleted_ids`, `DeleteInBlock`); the block's `version`
        // carries it after the flush. The bitmap is the one the journal keeps
        // for single-row lookups, so building it is not repeated per query.
        Ok(self.deleted_set(table))
    }

    /// [`Self::tombstone_set`] as of `read_ts`: a delete that committed after
    /// it has not happened yet for this reader.
    pub(crate) fn tombstone_set_at(
        &self,
        table: &str,
        read_ts: u64,
    ) -> Result<Arc<common::RowBitmap>> {
        if read_ts == u64::MAX {
            return self.tombstone_set(table);
        }
        let tkey = self.table_key(table);
        if self
            .tables
            .lock()
            .unwrap()
            .get(&tkey)
            .and_then(|entry| entry.deleted_ids.as_ref())
            .is_some_and(Vec::is_empty)
        {
            return Ok(Arc::new(common::RowBitmap::new()));
        }
        // Both journal halves in one load: each `deleted_ids`/`delete_ts` call
        // clones the whole journal, and this is the read path of every query.
        let (ids, ts) = self.load_deletes(table);
        let mut dead = common::RowBitmap::new();
        for (at, id) in ids.iter().enumerate() {
            let deleted = ts.get(at).copied().unwrap_or(0);
            // An unsettled entry is a delete the commit already accepted but
            // has not stamped; it counts, exactly as `tombstone_set` does.
            if deleted == 0 || deleted <= read_ts {
                dead.insert(*id);
            }
        }
        dead.run_optimize();
        Ok(Arc::new(dead))
    }

    /// Like `fetch_rows_with_ids_projected_from`, but including tombstoned rows.
    /// Corpus statistics keep counting deleted documents (as the reference's
    /// segments do until compaction), so the index must see them too.
    pub(crate) fn fetch_rows_with_ids_projected_all(
        &self,
        table: &str,
        idx: usize,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        self.fetch_rows_with_ids_projected_from(table, idx, 0)
    }

    /// [`Self::fetch_rows_with_ids_projected_all`] from row id `first` on.
    ///
    /// The projection reaches the block reader (`wanted`), so the columns this
    /// caller does not name are never decoded - `cells.get(idx)` below used to
    /// be the only thing keeping a whole-table decode, tensor column included,
    /// alive.
    pub(crate) fn fetch_rows_with_ids_projected_from(
        &self,
        table: &str,
        idx: usize,
        first: usize,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        self.fetch_rows_with_ids_projected_in(table, idx, first..usize::MAX)
    }

    pub(crate) fn fetch_rows_with_ids_projected_in(
        &self,
        table: &str,
        idx: usize,
        range: std::ops::Range<usize>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        Ok(self
            .fetch_rows_including_deleted_wanted(table, range, Some(&[idx]))?
            .into_iter()
            .map(|(seq, cells)| {
                let value = cells.get(idx).cloned().unwrap_or(Value::Null);
                let mut out = vec![Value::Null; idx + 1];
                out[idx] = value;
                (seq, out)
            })
            .collect())
    }

    /// Rows matched by an equality on an indexed column, or the whole table
    /// when no such index applies. Point deletes/updates over a big table must
    /// not materialise every row.
    pub(crate) async fn rows_for_predicate(
        &self,
        table: &str,
        where_pred: Option<&Predicate>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        if let Some((col, CmpOp::Eq, val)) = where_pred.and_then(|p| p.as_column_literal()) {
            if let Some(ids) = self.index_lookup(table, col, val) {
                return self.fetch_some_rows_with_ids(table, &ids);
            }
        }
        // No index answered, but the predicate still names its rows: a
        // comparison on one column is checked against the block's bytes, so
        // only the matching rows are ever decoded (this is the scan half of an
        // `UPDATE`/`DELETE`, which materialised the whole table before).
        if let Some(bounds) = where_pred.and_then(|p| {
            let schema = self.table_schema(table).ok()?;
            crate::blocks::ColumnBounds::from_predicate(&schema, p)
        }) {
            if let Some(ids) = self.row_ids_in_bounds(table, &bounds) {
                let ids: Vec<u64> = ids.into_iter().map(|id| id as u64).collect();
                return self.fetch_some_rows_with_ids(table, &ids);
            }
        }
        self.fetch_rows_with_ids(table).await
    }

    /// Parses a stored row, padding trailing cells from the column defaults.
    ///
    /// `types` are the table's declared column types: the stored text is
    /// re-read with them so a text column's cell stays text. Inferring the cell
    /// type instead rewrote the value - `str::parse::<f64>` accepts `inf`,
    /// `infinity` and `nan` in any case, so a stored `iNF` came back as `inf`
    /// (and `007` as `7`, `1.50` as `1.5`).
    pub(crate) fn parse_stored_row(
        &self,
        table: &str,
        defaults: &[Option<String>],
        types: &[String],
        v: &[u8],
    ) -> Result<Vec<Value>> {
        // The stored form is written from a `String` and read straight back, so
        // the bytes are already valid UTF-8: a lossy conversion here allocated
        // a `Cow` per row for 8.4 M rows.
        let text = match std::str::from_utf8(v) {
            Ok(t) => t,
            Err(_) => return self.parse_stored_row_lossy(table, defaults, types, v),
        };
        let mut cells: Vec<Value> = Vec::new();
        if types.len() == 1 {
            // A one-column row cannot hold a separator: its whole text is the
            // cell, escapes included.
            let cell = common::row_text::decode_single(text);
            cells.push(self.decode_cell(table, types, 0, cell.as_ref())?);
        } else {
            for cell in common::row_text::split(text) {
                let at = cells.len();
                cells.push(self.decode_cell(table, types, at, cell.as_ref())?);
            }
        }
        while cells.len() < defaults.len() {
            let i = cells.len();
            cells.push(match defaults.get(i).and_then(|d| d.as_deref()) {
                Some(d) => Value::from_literal(&default_literal(d)),
                None => Value::Null,
            });
        }
        Ok(cells)
    }

    /// [`Self::parse_stored_row`] for bytes that are not valid UTF-8 (a replay
    /// of a file written by an older build).
    fn parse_stored_row_lossy(
        &self,
        table: &str,
        defaults: &[Option<String>],
        types: &[String],
        v: &[u8],
    ) -> Result<Vec<Value>> {
        let text = String::from_utf8_lossy(v);
        let mut cells: Vec<Value> = Vec::new();
        for cell in common::row_text::split(&text) {
            let at = cells.len();
            cells.push(self.decode_cell(table, types, at, cell.as_ref())?);
        }
        while cells.len() < defaults.len() {
            let i = cells.len();
            cells.push(match defaults.get(i).and_then(|d| d.as_deref()) {
                Some(d) => Value::from_literal(&default_literal(d)),
                None => Value::Null,
            });
        }
        Ok(cells)
    }

    /// Per-column declared type text for `table`.
    pub(crate) fn column_types(&self, table: &str) -> Result<Vec<String>> {
        Ok(self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?
            .types)
    }

    /// The names of the stored snapshots (`CREATE SNAPSHOT`).
    /// C++ `NewTxnManager::CurrentTS`: the timestamp of the last commit.
    pub fn current_ts(&self) -> u64 {
        self.txn.current_ts()
    }

    /// Takes the transaction id the reference's `BeginTxnShared` would take for
    /// one statement.
    ///
    /// Every statement spends an id, read-only ones included (`SELECT`, `USE`,
    /// `SHOW …`), and the WAL frame the statement writes carries it. The
    /// session handshake (`Connect`/`Disconnect`) is not a statement.
    pub fn begin_statement(&self) {
        self.txn.ensure_statement_id();
    }

    /// Ends the statement scope opened by [`Self::begin_statement`].
    pub fn end_statement(&self) {
        self.txn.end_statement();
    }

    /// Runs one request inside a statement scope.
    ///
    /// The id [`Self::begin_statement`] takes has to survive the statement's
    /// awaits, which resume it on whichever worker is free; the scope keeps it
    /// on the task, so the write path reuses the id instead of spending a
    /// second one (`txn::TxnManager::with_pending_txn`).
    pub async fn with_pending_txn<F: std::future::Future>(future: F) -> F::Output {
        txn::TxnManager::with_pending_txn(future).await
    }

    /// C++ `NewTxnManager::PrepareCommitTS`: the high-water mark committers
    /// take from.
    pub fn prepare_commit_ts(&self) -> u64 {
        self.txn.prepare_commit_ts()
    }

    /// True unless `result_cache` is explicitly `off`.
    /// Rows a single imported segment can hold (`1024 * 8192`).
    pub const SEGMENT_ROW_CAPACITY: usize = 1024 * 8192;

    /// `MAX_BLOCK_CAPACITY` (`default_values.cppm:49`): the largest single
    /// append the allocator accepts.
    ///
    /// The reference refuses anything larger (`TableCache::PrepareAppendNolock`:
    /// `if (row_count > MAX_BLOCK_CAPACITY or row_count == 0) UnrecoverableError`),
    /// which is also what keeps one statement's row range inside a segment under
    /// any realistic segment offset - but not unconditionally, so the split
    /// below is still needed.
    pub const MAX_APPEND_ROWS: usize = 65536;

    /// Rows committed per block while streaming a `COPY … FROM`.
    pub(crate) const COPY_BATCH_ROWS: usize = 8192;

    /// `Self::SEGMENT_CAPACITY` (`table_meta.cppm`): the rows one segment
    /// holds. A `COPY` that reaches it seals the segment and opens the next.
    pub(crate) const SEGMENT_CAPACITY: usize = 1024 * 8192;

    /// Number of segments `table` has: at least one per write batch, and more
    /// when a single import exceeds the segment capacity.
    /// The table's segments with their row counts, for `SHOW SEGMENTS`. A table
    /// restored from disk has no allocator history yet, so its rows report as
    /// segment 0.
    pub fn segments(&self, table: &str) -> Vec<(u32, u32)> {
        let key = self.table_key(table);
        let mut out: Vec<(u32, u32)> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.segments.values().map(|s| (s.id, s.rows)).collect())
            .unwrap_or_default();
        if out.is_empty() {
            let rows = self.row_count(table).unwrap_or(0);
            if rows > 0 {
                out.push((0, rows as u32));
            }
        }
        out
    }

    pub fn segment_count(&self, table: &str) -> usize {
        let key = self.table_key(table);
        let rows = self.row_count(table).unwrap_or(0);
        let batches = match self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.write_batches)
        {
            Some(b) => b.max(1),
            // Never written in this process: an empty table has no segment,
            // a table loaded from disk has at least one.
            None => usize::from(rows > 0),
        };
        batches.max(rows.div_ceil(Self::SEGMENT_ROW_CAPACITY).max(1))
    }

    /// C++ `TableMeta::GetSegmentIDs1`: the ids of the segments holding rows.
    ///
    /// The allocator's registry is authoritative after a write; a table that
    /// was restored from a snapshot has no allocator history, so its segment
    /// ids are derived from the stored row ids (`segment_id << 32 | offset`).
    pub async fn segment_ids(&self, table: &str) -> Vec<u32> {
        let key = self.table_key(table);
        // A table the catalog no longer knows has no segments: the allocator's
        // in-memory counters outlive a `DROP`, so asking them would report the
        // segments of a dropped table.
        if self
            .storage
            .catalog
            .get_table_by_name(&key)
            .ok()
            .flatten()
            .is_none()
        {
            return Vec::new();
        }
        let ids: Vec<u32> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.segments.keys().copied().collect())
            .unwrap_or_default();
        if !ids.is_empty() {
            return ids;
        }
        let mut ids: Vec<u32> = self
            .fetch_rows_with_ids(&key)
            .await
            .unwrap_or_default()
            .iter()
            .map(|(seq, _)| (seq >> 32) as u32)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Rows reserved in each of `table`'s segments, in segment id order.
    ///
    /// Deleted rows are included: the reference's index chunks keep them (a
    /// block is append-only), so the chunk's `row_count` counts every row the
    /// segment ever held, not the live ones.
    /// The next segment id for `table`: one past **every** id it has ever used.
    ///
    /// A compaction deprecates its source segments (`drop|seg|…`) and `Cleanup`
    /// later removes the records, so the newest live id alone is not a
    /// watermark: reusing a retired id would give a fresh segment the row ids,
    /// chunk names and block directories of a dead one. The reference reads the
    /// same set - its segment map keeps an entry until cleanup, and
    /// `MetaTableObject::GetNextSegmentID` takes the map's maximum.
    pub(crate) fn next_segment_id(&self, table: &str) -> u32 {
        let qualified = self.qualified_table(table);
        let live = self
            .segment_row_counts(&qualified)
            .into_iter()
            .map(|(id, _)| id)
            .max();
        let dropped = self
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .ok()
            .flatten()
            .map(|meta| {
                let db = self.database_id_of(&qualified);
                let mut unavailable = self
                    .storage
                    .catalog
                    .dropped_segments(&db.to_string(), &meta.id.to_string())
                    .unwrap_or_default();
                unavailable.extend_from_slice(self.deferred_import_segments(db, meta.id));
                unavailable
            })
            .unwrap_or_default()
            .into_iter()
            .max();
        match live.max(dropped) {
            // A table that has not written a row yet opens segment **0**
            // (`TableMeta::InitSet` starts the map empty and the first append
            // takes id 0).
            None => 0,
            Some(id) => id + 1,
        }
    }

    pub fn segment_row_counts(&self, table: &str) -> Vec<(u32, u64)> {
        let key = self.table_key(table);
        let tracked: Vec<(u32, u64)> = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| {
                e.segments
                    .values()
                    .map(|s| (s.id, u64::from(s.rows)))
                    .collect()
            })
            .unwrap_or_default();
        if !tracked.is_empty() {
            let mut tracked = tracked;
            tracked.sort_unstable();
            return tracked;
        }
        // No allocator history (a directory loaded from disk): derive the
        // per-segment counts from the stored row ids, deleted rows included.
        let mut counts: std::collections::BTreeMap<u32, u64> = Default::default();
        for (seq, _) in self.fetch_rows_including_deleted(&key).unwrap_or_default() {
            *counts.entry((seq >> 32) as u32).or_default() += 1;
        }
        if counts.is_empty() {
            // Neither the allocator nor the journal has the layout (the rows
            // live in the blocks): the blocks say how far each segment was
            // written, which is the same number the allocator would.
            return self.block_segment_row_counts(&key);
        }
        counts.into_iter().collect()
    }

    /// C++ `SegmentMeta::GetBlockIDs1`: the block ids of `segment`, in order.
    /// Blocks exist once the C++-format mirror has been written
    /// ([`Self::write_blocks`] / [`Self::flush`]).
    ///
    /// A deprecated segment has no visible block: a compaction keeps its files
    /// until `Cleanup` and hides it with `drop|seg|…` only, so listing its
    /// blocks here would make this reader disagree with the scan.
    pub fn block_ids(&self, table: &str, segment: u32) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .visible_block_ids(table)
            .into_iter()
            .filter(|id| id.segment_id == segment)
            .map(|id| u32::from(id.block_id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// C++ `BlockMeta::GetRowCnt1`.
    pub fn block_row_count(&self, table: &str, segment: u32, block: u16) -> Option<usize> {
        if !self
            .visible_block_ids(table)
            .iter()
            .any(|id| id.segment_id == segment && u32::from(id.block_id) == u32::from(block))
        {
            return None;
        }
        let index = self.block_index_for(table)?;
        let index = index.lock().unwrap();
        index
            .get_block_meta(segment, block)
            .map(|meta| meta.row_count)
    }

    /// Every file under the database's C++ data directory
    /// (C++ `NewTxn::GetDBFilePaths`).
    pub fn db_files(&self, db: &str) -> Vec<PathBuf> {
        let dir = self
            .dir
            .join("data")
            .join(format!("db_{}", self.database_id(db)));
        files_under(&dir)
    }

    /// Every file under the table's C++ data directory
    /// (C++ `NewTxn::GetTableFilePaths`).
    pub fn table_files(&self, table: &str) -> Vec<PathBuf> {
        let table = self.table_key(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Vec::new();
        };
        let dir = self.blocks_root().join(format!(
            "db_{}/tbl_{}",
            self.database_id_of(&table),
            meta.id
        ));
        files_under(&dir)
    }

    /// C++ `NewTxn::GetColumnFilePaths`: the block-mirror files that belong to
    /// one column (`<column_id>.col`, one per block). Columns are packed into
    /// these per-column files inside the table's mirror directory; a column
    /// dropped after a checkpoint leaves them behind for cleanup to reclaim.
    pub fn column_files(&self, table: &str, column: &str) -> Vec<PathBuf> {
        let table = self.table_key(table);
        let Ok(Some(meta)) = self.storage.catalog.get_table_by_name(&table) else {
            return Vec::new();
        };
        let Some(idx) = meta.columns.iter().position(|c| c == column) else {
            return Vec::new();
        };
        let Some(column_id) = meta.ids.get(idx) else {
            return Vec::new();
        };
        let file_name = format!("{column_id}.col");
        let outline_name = format!("col_{column_id}_out");
        let dir = self.blocks_root().join(format!(
            "db_{}/tbl_{}",
            self.database_id_of(&table),
            meta.id
        ));
        files_under(&dir)
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n == file_name.as_str() || n == outline_name.as_str())
            })
            .collect()
    }

    /// Number of rows in the in-memory HNSW segment of `column`
    /// (C++ `SegmentIndexMeta::GetMemIndex() != nullptr` plus its size).
    pub fn mem_index_len(&self, table: &str, column: &str) -> Option<usize> {
        let key = self.table_key(table);
        // Every HNSW index on `column` keeps its own graph; the answer is the
        // one a plain `MATCH VECTOR` resolves to (the first by id).
        let index_id = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .ok()?
            .into_iter()
            .find(|im| im.column == column && im.index_type.eq_ignore_ascii_case("HNSW"))
            .map(|im| im.id)?;
        // The handle is cloned and `tables` released before it is locked (see
        // `text_index_for`).
        // Every segment of the index contributes its own labels.
        let mems: Vec<_> = {
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&key)?;
            entry
                .hnsw_mem
                .iter()
                .filter(|((id, _), _)| *id == index_id)
                .map(|(_, m)| Arc::clone(m))
                .collect()
        };
        let len: usize = mems
            .iter()
            .filter_map(|m| m.try_lock().ok().map(|m| m.len()))
            .sum();
        Some(len)
    }

    /// Configured byte budget of the in-memory index buffers: the reference's
    /// `[buffer] buffer_manager_size` when the config sets it, the built-in
    /// 8 GiB when it does not (`Engine::set_buffer_budget`).
    pub fn buffer_memory_limit(&self) -> usize {
        self.context
            .buffer_budget
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Begins a table restore that is only applied by
    /// [`PendingRestore::commit`].
    pub fn begin_restore_table_snapshot(&self, name: &str) -> Result<PendingRestore<'_>> {
        self.begin_restore(RestoreScope::Table, name)
    }

    /// Begins a database restore that is only applied by
    /// [`PendingRestore::commit`].
    pub fn begin_restore_database_snapshot(&self, name: &str) -> Result<PendingRestore<'_>> {
        self.begin_restore(RestoreScope::Database, name)
    }

    /// Begins a system restore that is only applied by
    /// [`PendingRestore::commit`].
    pub fn begin_restore_system_snapshot(&self, name: &str) -> Result<PendingRestore<'_>> {
        self.begin_restore(RestoreScope::System, name)
    }

    pub(crate) fn begin_restore(
        &self,
        scope: RestoreScope,
        name: &str,
    ) -> Result<PendingRestore<'_>> {
        let pin = self.pin_snapshot(name)?;
        if !self.snapshot_names()?.iter().any(|n| n == name) {
            return Err(Error::NotFound(format!("Snapshot: {name} not found")));
        }
        Ok(PendingRestore {
            engine: self,
            _pin: pin,
            scope,
            name: name.to_string(),
        })
    }

    /// C++ `CompactionProcessor::NewNotifyCompact`
    /// (`compaction_process_impl.cpp:86`): walk every database and table and
    /// merge the segments `NewCompactionAlg` selects. Returns how many tables
    /// were compacted.
    ///    /// The reference lists the tables in a read transaction and then compacts
    /// each one in its own compact transaction; here the catalog read is the
    /// listing and [`Self::compact_table`] opens the compaction.
    pub async fn notify_compact(&self) -> usize {
        let databases = self.storage.catalog.list_databases().unwrap_or_default();
        let tables = self.storage.catalog.list_tables().unwrap_or_default();
        let mut compacted = 0;
        for meta in tables {
            // The catalog keys a table by the name it was created with: a
            // qualified `db.t` when the DDL named the database, the bare name
            // otherwise (then the session's current database is the one it
            // lives in, as in `qualified_table`). Prefer the database whose
            // lookup returns this very table.
            let qualified = databases.iter().find_map(|db| {
                let candidate = format!("{db}.{}", meta.name);
                self.storage
                    .catalog
                    .get_table_by_name(&candidate)
                    .ok()
                    .flatten()
                    .filter(|found| found.id == meta.id)
                    .map(|_| candidate)
            });
            let target = qualified.unwrap_or_else(|| meta.name.clone());
            if self.compaction_candidates(&target).is_empty() {
                continue;
            }
            if self.compact_table(&target).await.is_ok() {
                compacted += 1;
            }
        }
        compacted
    }

    /// `NewCompactionAlg` (`DBTCompactionAlg`): the segments a manual or
    /// periodic compaction would merge.
    ///
    /// Each segment lands in `layer(row_count) = max(0, ln(row_count / 8192) /
    /// ln(4))`; the first layer holding at least `DBT_COMPACTION_M` (4)
    /// segments donates its first four, unless they together exceed a
    /// segment's capacity (`new_compaction_alg_impl.cpp:44-79`,
    /// `DBT_COMPACTION_M/C/S` in `default_values.cppm:190-192`).
    ///
    /// Three tiny segments therefore compact to nothing while four compact to
    /// one - which is why the gate that exercises compaction imports four
    /// times.
    pub(crate) fn compaction_candidates(&self, table: &str) -> Vec<u32> {
        const M: usize = 4;
        const S: u64 = storage::format::DEFAULT_BLOCK_CAPACITY as u64;
        // `CompactionProcessor` drops the table's **unsealed** segment from the
        // candidate list before asking the algorithm
        // (`compaction_process_impl.cpp:176`): the reference only seals a
        // segment when a `COPY` writes it or it reaches the capacity, so the
        // segment an `INSERT` is still appending to must not be merged.
        let unsealed = self
            .tables
            .lock()
            .unwrap()
            .get(&self.table_key(table))
            .and_then(|e| e.row_counter)
            .filter(|(_, _, sealed)| !*sealed)
            .map(|(segment, _, _)| segment);
        let mut layers: std::collections::BTreeMap<i32, Vec<(u32, u64)>> = Default::default();
        for (segment, rows) in self.segment_row_counts(table) {
            if Some(segment) == unsealed {
                continue;
            }
            // `DBTConfig::CalculateLayer`: `log(row_cnt / s_) / log(c)` with
            // **integer** division inside the log, truncated to `int` and
            // floored at 0 (`-inf` for a segment smaller than one block casts
            // to `INT_MIN` and floors to 0).
            let blocks = rows / S;
            let layer = if blocks <= 1 {
                0
            } else {
                ((blocks as f64).ln() / 4f64.ln()) as i32
            };
            layers
                .entry(layer.max(0))
                .or_default()
                .push((segment, rows));
        }
        for layer in layers.values() {
            if layer.len() < M {
                continue;
            }
            let picked = &layer[..M];
            if picked.iter().map(|(_, rows)| *rows).sum::<u64>() > Self::SEGMENT_ROW_CAPACITY as u64
            {
                return Vec::new();
            }
            return picked.iter().map(|(segment, _)| *segment).collect();
        }
        Vec::new()
    }

    /// C++ `WalSegmentInfo` (`wal_entry_impl.cpp:135`): one block per
    /// `DEFAULT_BLOCK_CAPACITY` rows, `outline_infos` = `(1, 0)` per column,
    /// `row_capacity` = the segment's capacity.
    pub(crate) fn wal_segment_info(
        &self,
        segment_id: u32,
        rows: usize,
        columns: usize,
        row_counts: bool,
    ) -> storage::wal_entry::WalSegmentInfo {
        let block_capacity = storage::format::DEFAULT_BLOCK_CAPACITY;
        let mut block_infos = Vec::new();
        let mut block_id = 0u16;
        let mut left = rows;
        while left > 0 {
            let in_block = left.min(block_capacity);
            block_infos.push(storage::wal_entry::WalBlockInfo {
                block_id,
                row_count: if row_counts { in_block as u16 } else { 0 },
                row_capacity: block_capacity as u16,
                outline_infos: vec![(1u32, 0u64); columns],
            });
            left -= in_block;
            block_id += 1;
        }
        storage::wal_entry::WalSegmentInfo {
            segment_id,
            column_count: columns as u64,
            row_count: if row_counts { rows as u64 } else { 0 },
            actual_row_count: 0,
            row_capacity: Self::SEGMENT_ROW_CAPACITY as u64,
            block_infos,
        }
    }

    /// Rows held by `segment` of `table` (used by `ShowBlocks`).
    pub fn segment_rows(&self, table: &str, segment: usize) -> usize {
        // Prefer the allocator's per-segment counts: several write batches can
        if let Some((_, rows)) = self
            .segments(table)
            .into_iter()
            .find(|(id, _)| *id as usize == segment)
        {
            return rows as usize;
        }
        let rows = self.row_count(table).unwrap_or(0);
        let by_size = rows.div_ceil(Self::SEGMENT_ROW_CAPACITY).max(1);
        if by_size == self.segment_count(table) {
            rows.saturating_sub(segment * Self::SEGMENT_ROW_CAPACITY)
                .min(Self::SEGMENT_ROW_CAPACITY)
        } else {
            rows / self.segment_count(table).max(1)
        }
    }

    /// The current value of a configuration knob, for the `ShowConfig` RPC.
    ///
    /// One map answers this: `Engine::seed_config` fills it from the resolved
    /// config file at startup and `SET CONFIG` overwrites entries in it, so a
    /// file entry and a runtime setting are the same kind of value. Knobs that
    /// have no entry in the config file are read from the component that owns
    /// them instead, because the file never names them.
    pub fn config_get(&self, key: &str) -> Option<String> {
        let key = key.to_ascii_lowercase();
        if let Some(v) = self.context.config.lock().unwrap().get(&key) {
            return Some(v.clone());
        }
        // `mem_index_capacity` is an `IntegerOption` in the reference and its
        // value comes from the running engine, not from the config map.
        if key == "mem_index_capacity" {
            return Some(self.memindex_capacity().to_string());
        }
        // `wal_flush` is not a `SET CONFIG` knob in this port either: it comes
        // from `[wal] wal_flush` at startup, so the live value is the one the
        // transaction manager holds. It is rendered with `as_str`, the same
        // spelling the config file and `SET CONFIG` accept, so a value read
        // back can be written again unchanged.
        if key == "wal_flush" {
            return Some(self.wal_flush().as_str().to_string());
        }
        // A bare engine - `cargo test`, the embedded FFI, anything that never
        // called `seed_config` - has an empty map. Report the same defaults the
        // CLI's `Config` starts from, so every queryable knob answers in every
        // deployment instead of only in a served one.
        let default = match key.as_str() {
            "cache_result_capacity" => "10000",
            "checkpoint_interval" => "10",
            "cleanup_interval" => "60",
            "compact_interval" => "10",
            "log_level" => "info",
            "optimize_interval" => "30",
            "result_cache" => "off",
            _ => return None,
        };
        Some(default.to_string())
    }

    /// Every configuration knob's current value.
    pub fn config_all(&self) -> Vec<(String, String)> {
        self.context
            .config
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub(crate) fn result_cache_enabled(&self) -> bool {
        match self.context.config.lock().unwrap().get("result_cache") {
            Some(v) => !v.eq_ignore_ascii_case("off"),
            None => true,
        }
    }

    /// Whether new results are being cached (`off`/`suspend` disable it).
    pub(crate) fn result_cache_active(&self) -> bool {
        // C++ `DEFAULT_RESULT_CACHE = "off"` (`default_values.cppm:211`): the
        // result cache is opt-in, so an unset configuration means "do not
        // cache". This port used to default to on, which made the engine cache
        // results the reference would recompute.
        match self.context.config.lock().unwrap().get("result_cache") {
            Some(v) => !(v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("suspend")),
            None => false,
        }
    }

    /// `cache_result_capacity` as `SHOW VARIABLES` reports it.
    ///
    /// [`Self::result_cache_capacity`] returns `usize::MAX` as the internal
    /// "unbounded" sentinel, which used to leak into the variable table as
    /// 18446744073709551615. The reference reports the configured capacity
    /// (`ResultCacheManager::cache_num_capacity`, default
    /// `DEFAULT_CACHE_RESULT_CAPACITY`), so the sentinel must not be visible.
    pub(crate) fn reported_result_cache_capacity(&self) -> usize {
        self.context
            .config
            .lock()
            .unwrap()
            .get("cache_result_capacity")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024)
    }

    /// Maximum cached entries (`cache_result_capacity`); `usize::MAX` means
    /// unbounded. Only the internal cache check uses this sentinel — see
    /// [`Self::reported_result_cache_capacity`] for what a client sees.
    pub(crate) fn result_cache_capacity(&self) -> usize {
        self.context
            .config
            .lock()
            .unwrap()
            .get("cache_result_capacity")
            .and_then(|v| v.parse().ok())
            .unwrap_or(usize::MAX)
    }

    /// Validates `CREATE INDEX … USING <kind> WITH (…)`: the index kind must
    /// suit the column type and the options must be in range.
    pub(crate) fn validate_index(
        &self,
        table: &str,
        column: &str,
        index_type: &str,
        opts: &[(String, String)],
    ) -> Result<()> {
        let col_type = self
            .storage
            .catalog
            .with_cached_table(table, |meta| {
                meta.columns
                    .iter()
                    .position(|c| c == column)
                    .map(|ci| meta.types.get(ci).cloned().unwrap_or_default())
            })?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let Some(ty) = col_type else {
            // A functional-index target must be a call to a known scalar.
            // A plain arithmetic target (`c1 + 5`) is a valid functional index;
            // only a call `fn(...)` has to name a known scalar.
            let fname = column
                .split('(')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !column.contains('(') {
                return Ok(());
            }
            const KNOWN: &[&str] = &[
                "abs",
                "ceil",
                "char_length",
                "character_length",
                "datepart",
                "day",
                "exp",
                "floor",
                "length",
                "ln",
                "log",
                "log10",
                "log2",
                "lower",
                "ltrim",
                "md5",
                "month",
                "pow",
                "power",
                "reverse",
                "round",
                "rtrim",
                "sqrt",
                "substr",
                "substring",
                "trim",
                "trunc",
                "upper",
                "year",
            ];
            if !KNOWN.contains(&fname.as_str()) {
                return Err(Error::Invalid(format!(
                    "invalid function '{fname}' in an index expression"
                )));
            }
            return Ok(());
        };
        let ty = ty.to_ascii_uppercase();
        match index_type.to_ascii_uppercase().as_str() {
            "" => {}
            "BMP" => {
                if !is_sparse_type(&ty) {
                    return Err(Error::Invalid(format!(
                        "BMP index requires a sparse column, got '{ty}'"
                    )));
                }
                for (k, v) in opts {
                    match k.as_str() {
                        "BLOCK_SIZE" => {
                            let n: i64 = v.parse().unwrap_or(-1);
                            if !(1..=256).contains(&n) {
                                return Err(Error::Invalid(format!(
                                    "block_size {v} is out of range 1..=256"
                                )));
                            }
                        }
                        "COMPRESS_TYPE" => {
                            let v = v.to_ascii_uppercase();
                            if v != "COMPRESS" && v != "RAWW" {
                                return Err(Error::Invalid(format!(
                                    "unsupported compress_type '{v}'"
                                )));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "HNSW" => {
                if !is_embedding_type(&ty) && !is_tensor_type(&ty) {
                    return Err(Error::Invalid(format!(
                        "{index_type} index requires a vector column, got '{ty}'"
                    )));
                }
                // LVQ encoding is unsupported for integer element types
                let int_elem = matches!(
                    tensor_elem_type(&ty),
                    ElemType::Int8
                        | ElemType::UInt8
                        | ElemType::Int16
                        | ElemType::Int32
                        | ElemType::Int64
                );
                let bit_elem = tensor_elem_type(&ty) == ElemType::Bit;
                for (k, v) in opts {
                    if !matches!(
                        k.as_str(),
                        "M" | "EF_CONSTRUCTION"
                            | "METRIC"
                            | "ENCODE"
                            | "BUILD_TYPE"
                            | "LSG_CONFIG"
                            | "BLOCK_SIZE"
                    ) {
                        return Err(Error::Invalid(format!(
                            "invalid index parameter: unsupported HNSW option '{k}'"
                        )));
                    }
                    if k == "ENCODE" && v.eq_ignore_ascii_case("lvq") && int_elem {
                        return Err(Error::Invalid(
                            "LVQ encoding is not supported for integer embeddings".into(),
                        ));
                    }
                    // `hamming` is only defined on bit vectors.
                    if k == "METRIC" && v.eq_ignore_ascii_case("hamming") && !bit_elem {
                        return Err(Error::Invalid(format!(
                            "invalid index parameter: metric 'hamming' requires a bit embedding, got '{ty}'"
                        )));
                    }
                }
            }
            "SPANN" => {
                if !is_embedding_type(&ty) && !is_tensor_type(&ty) {
                    return Err(Error::Invalid(format!(
                        "{index_type} index requires a vector column, got '{ty}'"
                    )));
                }
                for (k, _) in opts {
                    if !crate::spann_mem::OPTION_KEYS
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(k))
                    {
                        return Err(Error::Invalid(format!(
                            "invalid index parameter: unsupported SPANN option '{k}'"
                        )));
                    }
                }
                // The builder owns the value checks (ranges, metric spellings,
                // encode names), so the DDL and the build agree by construction.
                crate::spann_mem::options_from(opts)?;
            }
            "PLAID" => {
                if !is_embedding_type(&ty) && !is_tensor_type(&ty) {
                    return Err(Error::Invalid(format!(
                        "{index_type} index requires a vector column, got '{ty}'"
                    )));
                }
                // `IndexPLAID::Make` (`index_plaid_impl.cpp:68-105`): the mode
                // flag takes `true`/`1`/`false`/`0` and nothing else, and a
                // ColBERTSaR index stores no residual, so its `nbits` is not
                // validated (it is unused).
                let mut colbertsar = false;
                for (k, v) in opts {
                    // `IndexPLAID::Make` rejects any parameter it does not know.
                    if !matches!(
                        k.to_ascii_uppercase().as_str(),
                        "NBITS" | "N_CENTROIDS" | "CENTROIDS" | "COLBERTSAR_MODE"
                    ) {
                        return Err(Error::Invalid(format!("Invalid index parameter type: {k}")));
                    }
                    if k.eq_ignore_ascii_case("COLBERTSAR_MODE") {
                        match v.trim().to_ascii_lowercase().as_str() {
                            "true" | "1" => colbertsar = true,
                            "false" | "0" => colbertsar = false,
                            _ => {
                                return Err(Error::Invalid(
                                    "colbertsar_mode must be 'true' or 'false'".into(),
                                ))
                            }
                        }
                    }
                }
                if !colbertsar {
                    for (k, v) in opts {
                        if k.eq_ignore_ascii_case("NBITS") {
                            let n: i64 = v.parse().unwrap_or(0);
                            if n != 2 && n != 4 {
                                return Err(Error::Invalid(format!("nbits {n} must be 2 or 4")));
                            }
                        }
                    }
                }
            }
            "IVF" | "FLAT" | "EMVB" => {
                if !is_embedding_type(&ty) && !is_tensor_type(&ty) {
                    return Err(Error::Invalid(format!(
                        "{index_type} index requires a vector column, got '{ty}'"
                    )));
                }
                if index_type.eq_ignore_ascii_case("EMVB") {
                    // `IndexEMVB::ValidateColumnDataType` + `GetEMVBOPQ`:
                    // tensor-of-float only, both PQ options required, and the
                    // subspace count has to divide the dimension
                    // (`index_emvb_impl.cpp:36-53`, `product_quantizer_impl.cpp:447`).
                    if !ty.starts_with("TENSOR") || tensor_elem_type(&ty) != ElemType::Float32 {
                        return Err(Error::Invalid(format!(
                            "Attempt to create index on column: {column}, data type: {ty}."
                        )));
                    }
                    // `IndexEMVB::Make` checks the parameter *names* and their
                    // value sets only; the "dimension must divide the subspace
                    // count" test lives in `GetEMVBOPQ` (the PQ constructor,
                    // i.e. index-build time), so a DDL like
                    // `TENSOR(FLOAT,4) … pq_subspace_num = 8` is accepted by the
                    // reference and only blows up when the index is built.
                    let mut subspaces = None;
                    let mut bits = None;
                    for (k, v) in opts {
                        if k.eq_ignore_ascii_case("pq_subspace_num") {
                            let n: usize = v.trim().parse().unwrap_or(0);
                            if !matches!(n, 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128) {
                                return Err(Error::Invalid(
                                    "Invalid index parameter type: pq_subspace_num".into(),
                                ));
                            }
                            subspaces = Some(n);
                        } else if k.eq_ignore_ascii_case("pq_subspace_bits") {
                            let n: u32 = v.trim().parse().unwrap_or(0);
                            if n != 8 && n != 16 {
                                return Err(Error::Invalid(
                                    "Invalid index parameter type: pq_subspace_bits".into(),
                                ));
                            }
                            bits = Some(n);
                        } else {
                            return Err(Error::Invalid(format!(
                                "Invalid index parameter type: {k}"
                            )));
                        }
                    }
                    // The reference defaults both to 0 and then rejects them
                    // (`0` is not in either acceptable set), so the two options
                    // are effectively mandatory.
                    if subspaces.is_none() {
                        return Err(Error::Invalid(
                            "Invalid index parameter type: pq_subspace_num".into(),
                        ));
                    }
                    if bits.is_none() {
                        return Err(Error::Invalid(
                            "Invalid index parameter type: pq_subspace_bits".into(),
                        ));
                    }
                }
                if index_type.eq_ignore_ascii_case("IVF") {
                    // C++ `IndexIVF::Make`: `metric` is mandatory and the
                    // storage option decides which quantization parameters are
                    // required. Reject what the reference rejects.
                    let lowered: Vec<(String, String)> = opts
                        .iter()
                        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
                        .collect();
                    let params: Vec<(&str, &str)> = lowered
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    index::ivf_def::IndexIvf::make(
                        column,
                        "",
                        "",
                        vec![column.to_string()],
                        &params,
                    )
                    .map_err(|e| Error::Invalid(e.to_string()))?;
                }
            }
            "SECONDARY" | "SECONDARYFUNCTIONAL" => {
                // `DataType::CanBuildSecondaryIndex` (`data_type.h:99`) narrowed
                // to what the factories actually instantiate
                // (`secondary_index_data_impl.cpp:808-902`): every other type
                // - ARRAY, BLOB, UUID, FLOAT16, DECIMAL - has no ordered key and
                // the reference fails the index definition.
                const SECONDARY_TYPES: [&str; 13] = [
                    "BOOL",
                    "TINYINT",
                    "SMALLINT",
                    "INT",
                    "BIGINT",
                    "FLOAT",
                    "DOUBLE",
                    "DATE",
                    "TIME",
                    "DATETIME",
                    "TIMESTAMP",
                    "VARCHAR",
                    "JSON",
                ];
                if !SECONDARY_TYPES.iter().any(|t| ty.starts_with(t)) {
                    return Err(Error::Invalid(format!(
                        "Cannot build secondary index on data type: {ty}"
                    )));
                }
                // `IndexSecondary::ValidateColumnDataType`: a JSON index is
                // always low cardinality, so `cardinality = high` is an invalid
                // definition while `low` is accepted (and redundant).
                if is_json_type(&ty) {
                    if let Some((_, value)) = opts
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("CARDINALITY"))
                    {
                        let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
                        if !value.eq_ignore_ascii_case("low") {
                            return Err(Error::Invalid(
                                "cardinality is always low for JSON column".into(),
                            ));
                        }
                    }
                }
            }
            "FULLTEXT" => {
                // A full-text index can only invert a text column.
                if !ty.starts_with("VARCHAR") {
                    return Err(Error::Invalid(format!(
                        "FULLTEXT index requires a varchar column, got '{ty}'"
                    )));
                }
                for (k, v) in opts {
                    if k.eq_ignore_ascii_case("ANALYZER") {
                        // C++ `IndexFullText::Make` hands the raw parameter to
                        // `AnalyzerPool::GetAnalyzer` and fails on its status,
                        // so the name is validated case sensitively and with
                        // the same per-family suffix rules (including the
                        // `strtol` prefix of `ngram-<n>`).
                        let a = v.trim().trim_matches(|c| c == '\'' || c == '"');
                        if let Err(error) = analyzer::parse_analyzer_name(a) {
                            return Err(match error {
                                analyzer::AnalyzerNameError::NotFound(why) => Error::Invalid(why),
                                analyzer::AnalyzerNameError::Invalid(why) => {
                                    Error::InvalidAnalyzerName(why)
                                }
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The rows a `SEARCH MATCH TEXT` may score, ascending: the `WHERE`, the
    /// `FILTER (…)` clause and the `filter=…` option evaluated once over the
    /// table ([`Self::filter_row_ids`]: from a secondary index where it answers
    /// them, from the named columns otherwise), minus the tombstones. `None`
    /// when the query carries no filter.
    ///
    /// The result travels to the scorers as row ids rather than as a predicate
    /// closure because both of them **seek** with it: the block-max WAND moves
    /// every cursor past a rejected row and the streaming path advances every
    /// merge cursor, instead of scoring/fetching the row and dropping it.
    async fn allowed_rows(
        &self,
        table: &str,
        pred: Option<&Expr>,
        in_filter: Option<&Expr>,
        opt_filter: Option<&Expr>,
        dead: &common::RowBitmap,
    ) -> Result<Option<wand::DocFilter>> {
        if pred.is_none() && in_filter.is_none() && opt_filter.is_none() {
            return Ok(None);
        }
        // One implementation of "which rows do the predicates admit": a
        // secondary index answers them where it can (a probe or a key range, no
        // row decoded), the columnar mask decodes only the named columns
        // otherwise, and only a shape neither handles falls back to the row
        // path. This used to decode every column of every row here.
        let filters: Vec<&Expr> = [pred, in_filter, opt_filter]
            .into_iter()
            .flatten()
            .collect();
        // A tombstone can never be scored, so it is not an admitted row either:
        // leaving it out makes the seek skip deletes too.
        let mut rows: Vec<u64> = self
            .filter_row_ids(table, &filters)
            .await?
            .into_iter()
            .filter(|row_id| !dead.contains(*row_id))
            .collect();
        // The row cache the fetch may answer from is not ordered by row id, and
        // the pushdown needs `partition_point` to work.
        rows.sort_unstable();
        rows.dedup();
        Ok(Some(wand::DocFilter::new(rows)))
    }

    /// Selects rows for `SEARCH MATCH TEXT` by term presence. This reproduces
    /// the *row set* (any query term, `minimum_should_match`, `topn`); the exact
    /// BM25 ordering/threshold needs the iresearch scorer, so a query carrying
    /// `threshold` yields no rows rather than wrong ones.
    pub(crate) async fn search_text_terms(
        &self,
        table: &str,
        m: &MatchClause,
        pred: Option<&Expr>,
        hidden: &[String],
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let out = self
            .search_text_terms_inner(table, m, pred, hidden, columns)
            .await?;
        // An empty answer on a table full of matches is the failure this trace
        // exists for: record what the index held when it answered.
        if out.0.is_empty() {
            let tkey = self.table_key(table);
            if ft_trace_enabled(&tkey) {
                let Some(col) = match_columns(&m.column).first().cloned() else {
                    return Ok(out);
                };
                let Some(index_id) = self.fulltext_index_id(table, &col) else {
                    return Ok(out);
                };
                let shared = self
                    .tables
                    .lock()
                    .unwrap()
                    .get(&tkey)
                    .and_then(|e| e.text.get(&index_id).cloned());
                match shared {
                    Some(shared) => {
                        let g = shared.read().await;
                        common::log_info!(
                            "[FT] {tkey}.{} MATCH {:?} -> 0 rows; docs={} segs={} tail={} overridden={}",
                            m.column,
                            m.args.first().map(|a| format!("{a:?}")).unwrap_or_default(),
                            g.total_docs(),
                            g.reader.segments.len(),
                            g.tails().map(|x| x.pending_docs()).sum::<usize>(),
                            g.overridden.len()
                        );
                    }
                    None => common::log_info!(
                        "[FT] {tkey}.{} MATCH -> 0 rows; no cached index",
                        m.column
                    ),
                }
            }
        }
        Ok(out)
    }

    /// The body of [`Self::search_text_terms`].
    ///
    /// Separate from its caller because the `default_field` fallback re-enters
    /// with the field filled in, and the entry point traces an empty answer;
    /// keeping the recursion here means the fallback does not pay for the trace.
    async fn search_text_terms_inner(
        &self,
        table: &str,
        m: &MatchClause,
        pred: Option<&Expr>,
        hidden: &[String],
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let schema = self.table_schema(table)?;
        // A full-text search runs through an index; without one the C++ engine
        // refuses the statement.
        if m.kind.eq_ignore_ascii_case("text") {
            // Per table, not `list_indexes()`: that call scans the whole index
            // catalog (every table's records) on every text query, and it has no
            // cache. `indexes_of_table` is one bounded prefix scan cached per
            // table, so a warm query pays a hash lookup.
            let indexes = self
                .storage
                .catalog
                .indexes_of_table(&self.qualified_table(table))
                .unwrap_or_default();
            for col in match_columns(&m.column) {
                let has = indexes
                    .iter()
                    .any(|im| im.column == col && im.index_type.eq_ignore_ascii_case("FULLTEXT"));
                if !has {
                    return Err(Error::Invalid(format!(
                        "fulltext index does not exist for column '{col}'"
                    )));
                }
            }
            // The analyzer maps, read here once and fallibly for every form of
            // the search (plain, field query, boolean field query): a reader
            // below that found them unfilled analyzed the query with the
            // default analyzer.
            self.try_hydrate_analyzers(table)?;
        }
        // `SEARCH MATCH TEXT (col, query [, topn] [, options])`: the reference
        // puts the row count in the third slot and the option string in the
        // fourth, so the arguments after the query are told apart by type.
        // Reading `args[1]` unconditionally used to take `topn` as the option
        // string, which silently disabled every option (`operator`,
        // `threshold`, `block_max`, `filter`, `similarity`, `rank_features`,
        // `minimum_should_match`, `bm25_param_*`).
        let mut topn_positional: Option<usize> = None;
        let mut options: Option<String> = None;
        for arg in m.args.iter().skip(1) {
            if let Some(n) = super::state::arg_usize(arg) {
                topn_positional = Some(n);
                continue;
            }
            if let ExprAst::Literal(Literal::Str(text)) = arg {
                options = Some(text.clone());
            }
        }
        let params = options.unwrap_or_default();
        // `threshold=<f>` keeps only documents scoring at least `f`
        let threshold: Option<f64> = params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("threshold"))
            .and_then(|(_, v)| v.trim().parse().ok())
            // The reference's `threshold_ <= 0.0f` shortcut
            // (`term_doc_iterator_impl.cpp:118`): a non-positive threshold
            // filters nothing.
            .filter(|t| *t > 0.0);
        // `bm25_param_delta_term` / `bm25_param_delta_phrase` add
        // `idf * delta` to each matching unit: `TermDocIterator::InitBM25Info`
        // folds them into `f4 = delta / (k1 + 1)` which is added to the
        // frequency term and then scaled by `idf * (k1 + 1) * weight`.
        let bm25_param_opt = |name: &str| -> Option<f64> {
            params
                .split(';')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.trim().parse().ok())
        };
        let bm25_param = |name: &str| -> f64 { bm25_param_opt(name).unwrap_or(0.0) };
        let (bm25_k1, bm25_b) = parse_bm25_k1_b(&params)?;
        // `bm25_param_delta` is a shorthand that sets both
        // (`bound_select_statement_impl.cpp:256-257`).
        let delta_both = bm25_param("bm25_param_delta");
        let delta_term = bm25_param("bm25_param_delta_term") + delta_both;
        let delta_phrase = bm25_param("bm25_param_delta_phrase") + delta_both;
        // `operator=and` requires every query term (`or` is the default)
        let require_all = params.split(';').any(|p| {
            p.split_once('=')
                .map(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("operator")
                        && v.trim().eq_ignore_ascii_case("and")
                })
                .unwrap_or(false)
        });
        let query = arg_str(m.args.first()).unwrap_or_default();
        // An explicit `operator=` selects the term-list grammar (`kAnd`/`kOr`),
        // which is what decides whether the query string is parsed as a boolean
        // expression at all.
        let has_operator_opt = params.split(';').any(|p| {
            p.split_once('=')
                .map(|(k, _)| k.trim().eq_ignore_ascii_case("operator"))
                .unwrap_or(false)
        });
        // A query that ends in a boolean keyword is **not** an error here. The
        // reference's grammar reads `query clause` (juxtaposition) as an `Or`, so
        // `revolution and` is two clauses and returns hits; only a *dangling*
        // uppercase `AND`/`OR`/`NOT` reaches its parser and fails there, with its
        // own message. This port used to reject on a case-insensitive match
        // before parsing, which turned the very common trailing English word
        // "and"/"or" into an error - 35 of 1000 enwiki queries - where the
        // reference returned rows.
        let in_filter = match m.filter.as_ref() {
            Some(p) => Some(planner::predicate_expr(p, &schema)?),
            None => None,
        };
        // `filter=…` in the MATCH TEXT options narrows the candidates.
        let opt_filter = match params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("filter"))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(f) => Some(planner::predicate_expr(
                &parse_filter_predicate(&f)?,
                &schema,
            )?),
            None => None,
        };
        for filter in [pred, in_filter.as_ref(), opt_filter.as_ref()]
            .into_iter()
            .flatten()
        {
            self.validate_fulltext_filter_indexes(table, filter)?;
        }
        let cols: Vec<usize> = match_columns(&m.column)
            .iter()
            .filter_map(|c| schema.iter().position(|s| s == c))
            .collect();
        if cols.is_empty() {
            // A column-less clause may still name fields inside the query.
            if let Some(groups) = parse_field_query(&query) {
                return self
                    .search_field_query(
                        table,
                        &groups,
                        &query,
                        pred,
                        in_filter.as_ref(),
                        opt_filter.as_ref(),
                        &params,
                        hidden,
                        columns,
                    )
                    .await;
            }
            // ...and otherwise falls back to `default_field=<col>`, which is
            // what the SDK's `match_text("", q, n, {"default_field": "body"})`
            // sends: an empty field list means "the default field", not "no
            // field". Without this the plain keyword below has nothing to be
            // searched in and the statement silently returned no rows.
            let fallback = super::state::search_option(&params, "default_field");
            match fallback.and_then(|name| schema.iter().position(|s| s == &name)) {
                Some(ci) => {
                    let name = schema[ci].clone();
                    // Re-dispatch with the field filled in, so the single-field
                    // path below does the tokenising, scoring and boosting.
                    let mut m2 = m.clone();
                    m2.column = name;
                    // The re-dispatch is recursive, so the future is boxed.
                    return Box::pin(
                        self.search_text_terms_inner(table, &m2, pred, hidden, columns),
                    )
                    .await;
                }
                None => return Ok((Vec::new(), hidden.to_vec())),
            }
        }
        let topn = parse_topn_param(&params).or(topn_positional).unwrap_or(10);
        // `block_max=…`: the reference's `EarlyTermAlgo` switch
        // (`bound_select_statement_impl.cpp:168-183`). The port has one block-max
        // iterator, so every accepted value selects it except the no-pruning
        // ones (`false` / `batch`), which score every candidate. `compare` is the
        // reference's diagnostic three-way run; here it is the normal path.
        let naive_scan = match params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("block_max"))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") | Some("auto") | Some("heap") | Some("heap_bmw") | Some("true")
            | Some("bmw") | Some("compare") => false,
            Some("false") | Some("batch") => true,
            Some(other) => {
                return Err(Error::Syntax(format!(
                    "block_max option must be empty, auto, heap_bmw, bmw, true, batch, false, or compare, got '{other}'"
                )))
            }
        };
        let boolean = params.split(';').any(|p| {
            p.split_once('=')
                .map(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("similarity")
                        && v.trim().eq_ignore_ascii_case("boolean")
                })
                .unwrap_or(false)
        });
        // The query-string grammar (`a AND b`, `a OR b`, `a AND NOT b`,
        // `(a OR b) AND c`, `column:term`, `"a b"~2`): build the reference's
        // query tree and evaluate it (`QueryBuilder::CreateSearch`). A plain
        // term list keeps the block-max WAND path below. The branch sits after the
        // option parsing so the predicate, `filter=` and `similarity` are known.
        // An explicit `operator=` selects the **term-list** grammar: the
        // reference's `FulltextQueryOperatorOption` is `kAnd`/`kOr` there and
        // `kInfinitySyntax` only when the option is absent
        // (`bound_select_statement_impl.cpp:200-210`), so the query string is
        // analysed into terms instead of being parsed. `TO BE OR NOT` with
        // `operator=and` is four ANDed terms, not a boolean expression.
        let msm_spec = super::state::search_option(&params, "minimum_should_match");
        // Parse once per field with its own analyzer. Both the percentage and
        // the matching clauses must refer to the same expanded query tree.
        let multi_field_msm = !boolean && cols.len() > 1 && msm_spec.is_some();
        if query.trim().is_empty() {
            return Ok((Vec::new(), hidden.to_vec()));
        }
        if multi_field_msm || (!has_operator_opt && super::text_query::has_query_syntax(&query)) {
            // `similarity=boolean` has no definition on the tree path (it scores
            // each field separately and counts matched terms, which is the WAND
            // path's channel), so it stays an error instead of being silently
            // dropped.
            if boolean {
                return Err(Error::Invalid(
                    "similarity=boolean is not supported with the query-string grammar \
                     (a AND b / a OR b / column:term)"
                        .into(),
                ));
            }
            // `minimum_should_match` is a count of matched root clauses, which
            // `MinimumShouldMatchIterator` answers over the query tree
            // (`minimum_should_match_iterator_impl.cpp`); `rank_features` is
            // added to each hit's score from the tag payloads, as the WAND path
            // does. `block_max` only picks an early-termination algorithm
            // (`bound_select_statement_impl.cpp:169-190`), so every value
            // yields the same rows; the tree path scores every candidate.
            let rank_features = self.parse_rank_features(table, &schema, &params)?;
            // The predicate / `filter=` / `IN (…)` narrow the candidates before
            // the tree ranks and truncates, exactly like the WAND path.
            let dead = self.tombstone_set(table)?;
            let allowed = self
                .allowed_rows(table, pred, in_filter.as_ref(), opt_filter.as_ref(), &dead)
                .await?;
            use crate::invertedindex::search::query_builder::OperatorOption;
            let operator = if require_all {
                OperatorOption::And
            } else if has_operator_opt {
                OperatorOption::Or
            } else {
                OperatorOption::InfinitySyntax
            };
            if let Some(hits) = self
                .search_text_query_tree(TextQueryArgs {
                    table,
                    columns: &m.column,
                    query: &query,
                    topn,
                    delta_term,
                    delta_phrase,
                    threshold,
                    bm25: (bm25_k1, bm25_b),
                    allowed: allowed.as_ref(),
                    minimum_should_match: msm_spec.as_deref(),
                    rank_features: &rank_features,
                    operator,
                    naive_scan,
                })
                .await?
            {
                materialization::reserve_elements::<u64>(hits.len())?;
                materialization::reserve_elements::<(usize, Vec<Value>)>(hits.len())?;
                let wanted: Vec<u64> = hits.iter().map(|(seq, _)| *seq).collect();
                let read_cols = search_output_columns(columns, &schema);
                let mut by_id: HashMap<usize, Vec<Value>> = self
                    .fetch_some_rows_with_ids_wanted(table, &wanted, Some(&read_cols))?
                    .into_iter()
                    .collect();
                let mut out = Vec::new();
                for (seq, score) in hits {
                    let Some(row) = by_id.remove(&(seq as usize)) else {
                        continue;
                    };
                    materialization::reserve_row(&row)?;
                    materialization::reserve_elements::<Value>(columns.len())?;
                    let mut row = Self::project_search_row(row, columns, &schema);
                    Self::layout_search_row(&mut row, columns, seq as usize, score, 0.0, true);
                    out.push(row);
                }
                // An empty tree result is the answer: falling through to the
                // plain-term path would answer a different question.
                return Ok((out, hidden.to_vec()));
            }
        }
        // `whitespace`/`keyword` split only on whitespace (so `2023-01-01` stays
        // one token); `whitespace-<chars>` splits **only** on the listed
        // delimiters (the C++ `WhitespaceAnalyzer` does not also split on
        // whitespace — see `whitespace_analyzer_impl.cpp`); a column indexed
        // with a real analyzer (`ik`, `rag-chinese`, `ngram`, …) tokenises with
        // that analyzer; anything else uses the standard tokenizer.
        //
        // The `stemmer` is a third setting to look for. `standard-<language>`
        // keeps the default delimiters and analyzer (so `delims` and `analyzer`
        // both stay `None`) and differs from plain `standard` solely by that
        // field. A tokeniser chosen on the first two alone therefore stayed on
        // the default English stemmer while the query-tree path analysed the
        // same word with the column's language (`analyzer_of_index`), so one
        // query had two spellings: under `standard-french` a bare `manger`
        // searched the English stem and missed the rows `mangé`/`mangeais` that
        // the parenthesized form found through the French stem.
        let tokenizer: TextTokenizer = match_columns(&m.column)
            .iter()
            .map(|c| self.index_tokenizer(table, c))
            .find(|tok| tok.has_settings())
            .unwrap_or_default();
        // One unit per quoted phrase / bare word. The analyzer decides what a
        // `"a b"` group tokenises to, so quotes are stripped first.
        let units: Vec<(bool, Vec<String>, f64, u32)> = query_units(&query)
            .into_iter()
            .map(|(phrase, text, boost, slop)| {
                (phrase, tokenize_text(&text, &tokenizer), boost, slop)
            })
            .filter(|(_, toks, _, _)| !toks.is_empty())
            .collect();
        // One entry per matched column: `(schema index, field boost, tokeniser)`.
        // `similarity=boolean` scores each field on its own, so a `keyword`
        // column next to a `standard` one must not share the other's analyzer.
        let field_specs: Vec<(usize, f64, TextTokenizer)> = m
            .column
            .split(',')
            .filter_map(|spec| {
                let name = spec
                    .split('^')
                    .next()
                    .unwrap_or(spec)
                    .split('@')
                    .next()
                    .unwrap_or(spec)
                    .trim();
                let boost = spec
                    .split('^')
                    .nth(1)
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .unwrap_or(1.0);
                let ci = schema.iter().position(|s| s == name)?;
                Some((ci, boost, self.index_tokenizer(table, name)))
            })
            .collect();
        let terms: Vec<String> = units
            .iter()
            .flat_map(|(_, u, _, _)| u.iter().cloned())
            .collect();
        if terms.is_empty() {
            return Ok((Vec::new(), hidden.to_vec()));
        }
        let min_should = if require_all {
            units.len()
        } else {
            msm_spec
                .as_deref()
                .map_or(1, |spec| minimum_should_match(spec, terms.len()))
        };
        // `rank_features`: the WAND loop below adds the per-document bonus.
        let rank_features = self.parse_rank_features(table, &schema, &params)?;
        // Block-max WAND: an OR query over one or more fields never needs a
        // row's token vectors — the posting lists alone answer it. Filters
        // become a dead set, and `minimum_should_match` / `delta_term` /
        // boolean similarity are applied inside the scoring loop. BM25 scores
        // each field separately and sums, like `BM25Ranker`.
        if rank_features.is_empty()
            && !tokenizer.keyword()
            && !field_specs.is_empty()
            && units.iter().all(|(_, toks, _, _)| !toks.is_empty())
        {
            // The one `await` of this branch, taken **before** any index guard:
            // the guards below are `RwLockReadGuard`s (not `Send`), so an
            // `.await` after them would make this future non-`Send`.
            //
            // Tombstones still feed the corpus statistics (as the reference's
            // segments do until compaction) but never rank.
            let dead = self.tombstone_set(table)?;
            // A filter removes documents before ranking. Its answer is a row list
            // the iterator can seek with (`DocFilter`), which is what turns a
            // rejected candidate from "decode the block bound, score, drop" into
            // "hop every cursor past it".
            let filter = self
                .allowed_rows(table, pred, in_filter.as_ref(), opt_filter.as_ref(), &dead)
                .await?;
            // One lazy posting stream per (field, term): nothing is materialised,
            // so the WAND cursors pay only for the documents they visit. The
            // guards stay alive for the whole scan because the streams borrow
            // the indexes.
            let mut indexes = Vec::with_capacity(field_specs.len());
            for (ci, boost, _) in &field_specs {
                let name = schema[*ci].clone();
                // Read the cache: a query does not build an index (see
                // `cached_text_index_for`).
                indexes.push((*boost, self.cached_text_index_for(table, &name).await?));
            }
            let held =
                super::text_query::LockedTextIndexes::read(indexes.iter().map(|(_, index)| index))
                    .await;
            let mut fields: Vec<WandField<'_>> = Vec::with_capacity(indexes.len());
            for (boost, index) in &indexes {
                let text = held.get(index);
                // `TermDocIterator::InitBM25Info` (`term_doc_iterator_impl.cpp:
                // 62-71`): `total_df_` is the document count, the division is
                // `float`, and the result is stored back into a `float`.
                let n = text.total_docs().max(1) as f32;
                let idf_of = |term: &str| {
                    let df = text.term_df(term).max(1) as f32;
                    let ratio = ((n - df) + 0.5) / (df + 0.5);
                    (1.0f64 + f64::from(ratio)).ln() as f32
                };
                // One cursor per token of a bare word, so this is a lower bound:
                // the same word may contribute more than one. It only sizes the
                // allocation.
                let mut wand_units: Vec<WandUnit<'_>> = Vec::with_capacity(units.len());
                // The field boost, rounded once: the reference pushes every
                // factor down as a `float` and multiplies `float *= float`
                // (`query_node.cppm:87`, `PushDownWeight(float)`), and the
                // streaming arms below read this same `f32` value. Multiplying
                // the two in `f64` first and rounding the product gave a
                // different weight for the same query (`1.00000004` squared is
                // `1.0000001192` that way and `1.0` the other), so the two
                // paths could score one document differently.
                let field_boost = *boost as f32;
                for (phrase, toks, uboost, slop) in &units {
                    // Boolean similarity ignores per-term boosts (one point per
                    // matched unit, weighted by the field boost).
                    // `weight_` is a `float` on every iterator
                    // (`term_doc_iterator_impl.cpp:106`).
                    let weight: f32 = if boolean {
                        field_boost
                    } else {
                        field_boost * (*uboost as f32)
                    };
                    if boolean {
                        // `similarity=boolean` counts matched *terms*, not units:
                        // a phrase contributes one cursor per term, and the
                        // adjacency requirement does not apply.
                        for term in toks {
                            let cursor = text.term_stream(term);
                            if cursor.df() == 0 {
                                continue;
                            }
                            wand_units.push(WandUnit {
                                stream: WandStream::Term(cursor),
                                weight: *boost as f32,
                                idf: 0.0,
                                delta: None,
                            });
                        }
                        continue;
                    }
                    if *phrase && toks.len() > 1 {
                        // One cursor per phrase: it lands only on documents
                        // where the terms are consecutive, and its block bound
                        // is the minimum over the terms' (BlockMaxPhraseScore).
                        let children: Vec<TermStream<'_>> = toks
                            .iter()
                            .map(|t| text.term_stream_capture(t, true))
                            .collect();
                        let cursor = PhraseCursor::new(children, *slop);
                        // `PhraseDocIterator::InitBM25Info` sums the terms'
                        // idf in `float` (`phrase_doc_iterator_impl.cpp:48`).
                        let idf: f32 = toks.iter().map(|t| idf_of(t)).sum();
                        wand_units.push(WandUnit {
                            stream: WandStream::Phrase(cursor),
                            weight,
                            idf,
                            delta: Some(delta_phrase as f32),
                        });
                        continue;
                    }
                    // One cursor per token: a bare word the analyzer splits
                    // (`e-mail`) is an `OR` of its tokens in the reference
                    // (`SearchDriver::AnalyzeAndBuildQueryNode`). A token this
                    // column lacks still gets its cursor: `BlockMaxWandIterator`
                    // drops the empty stream but keeps its position, and the
                    // position is what names the token in every column when
                    // `operator=and` counts the matched tokens.
                    for term in toks {
                        let cursor = text.term_stream(term);
                        wand_units.push(WandUnit {
                            stream: WandStream::Term(cursor),
                            weight,
                            idf: idf_of(term),
                            delta: None,
                        });
                    }
                }
                fields.push(WandField {
                    n_docs: text.total_docs(),
                    total_len: text.corpus_len(),
                    units: wand_units,
                });
            }
            let mode = if boolean {
                wand::WandMode::Boolean
            } else {
                wand::WandMode::Bm25
            };
            // Under `operator=and` the reference ANDs every analysed term, so
            // each token cursor of a bare word is a required clause. A quoted
            // phrase is one cursor here, so it counts once; `similarity=boolean`
            // gives a phrase one cursor per token, so there each token counts.
            //
            // The count comes from `units`, not from the cursors pushed above,
            // and that is deliberate. The boolean branch drops a token whose
            // `df` is zero; counting only what it pushed would lower the bar and
            // let a query with an absent token match, where the reference's
            // `PhraseQueryNode`/`AndQueryNode` return a null iterator (no rows)
            // when any child term has no postings. Deriving the clause from the
            // word's token count keeps that "a missing token requires the whole
            // clause" behaviour, so it must not be re-based on `cursors.len()`.
            let wand_min_should = if require_all {
                units
                    .iter()
                    .map(|(phrase, toks, _, _)| {
                        if *phrase && toks.len() > 1 && !boolean {
                            1
                        } else {
                            toks.len()
                        }
                    })
                    .sum()
            } else {
                min_should
            };
            wand::BlockMaxWandIterator::reserve_workspace(&fields)?;
            let mut iterator = wand::BlockMaxWandIterator::new(
                fields,
                topn.max(1),
                &dead,
                delta_term as f32,
                wand_min_should,
                mode,
            );
            if let Some(filter) = filter.as_ref() {
                iterator = iterator.with_filter(filter);
            }
            if bm25_k1 != 1.2 || bm25_b != 0.75 {
                iterator = iterator.with_bm25_params(bm25_k1 as f32, bm25_b as f32);
            }
            // `threshold=` raises the pruning bar, like the reference's
            // `UpdateScoreThreshold` (`blockmax_wand_iterator_impl.cpp:233`).
            // The iterator, its scores and the reference's `threshold_` are all
            // `f32`, so the bar is rounded to `f32` **once** and that same value
            // is what the final filter uses. Two bars for one query make
            // `block_max` decide the answer: `threshold=0.99999999` rounds to
            // `1.0`, so a document scoring exactly `1.0` clears the pruning bar
            // and was then dropped by the `f64` comparison, while
            // `block_max=false` - which applies only that comparison - kept it.
            let threshold_f32 = threshold.map(|t| t as f32);
            if let Some(t) = threshold_f32 {
                iterator = iterator.with_threshold(t);
            }
            if naive_scan {
                iterator = iterator.with_naive();
            }
            let hits = iterator.run_bounded()?;
            materialization::reserve_elements::<(usize, f64)>(hits.len())?;
            let scored: Vec<(usize, f64)> = hits
                .into_iter()
                .map(|(seq, score)| (seq as usize, score))
                .filter(|(_, score)| threshold_f32.map(|t| *score > f64::from(t)).unwrap_or(true))
                .collect();
            // For plain OR terms this path is the whole answer: an empty result
            // is empty, and falling through would redo the same work on the
            // generic posting path.
            if scored.is_empty() {
                return Ok((Vec::new(), hidden.to_vec()));
            }
            {
                materialization::reserve_elements::<u64>(scored.len())?;
                materialization::reserve_elements::<(usize, Vec<Value>)>(scored.len())?;
                let wanted: Vec<u64> = scored.iter().map(|(seq, _)| *seq as u64).collect();
                let read_cols = search_output_columns(columns, &schema);
                let mut by_id: HashMap<usize, Vec<Value>> = self
                    .fetch_some_rows_with_ids_wanted(table, &wanted, Some(&read_cols))?
                    .into_iter()
                    .collect();
                {
                    // A hit whose row cannot be resolved ate a top-n slot: the
                    // postings name an id no block owns (a retired id left in a
                    // chunk, a cache of a layout the merge moved). The query
                    // answers short without saying why, so print what would let
                    // a run be read back (`INF_FT_TRACE`).
                    let key = index_key(table, &schema[field_specs[0].0]);
                    if by_id.len() < wanted.len() && ft_trace_enabled(&key) {
                        let missing: Vec<u64> = wanted
                            .iter()
                            .copied()
                            .filter(|id| !by_id.contains_key(&(*id as usize)))
                            .collect();
                        let (segs, built, min_ts, epoch) = {
                            // `text_built` is keyed by the record's id, not by the
                            // column: resolve the same record `MATCH` used above.
                            let index_id = self
                                .fulltext_record(table, &schema[field_specs[0].0])
                                .map(|(id, _)| id);
                            let tables = self.tables.lock().unwrap();
                            match tables.get(&self.table_key(table)) {
                                Some(entry) => (
                                    entry.segments.keys().copied().collect::<Vec<_>>(),
                                    index_id.and_then(|id| entry.text_built.get(&id)).copied(),
                                    entry.text_min_ts,
                                    entry.text_epoch,
                                ),
                                None => (Vec::new(), None, 0, 0),
                            }
                        };
                        common::log_warn!(
                            "[FT] {key} MATCH unfetchable: topn={} missing={missing:?} read_ts={} epoch={epoch} min_ts={min_ts} built={built:?} live={segs:?}",
                            wanted.len(),
                            crate::read_ts()
                        );
                    }
                }
                let mut out = Vec::new();
                for (seq, score) in scored {
                    let Some(row) = by_id.remove(&seq) else {
                        continue;
                    };
                    materialization::reserve_row(&row)?;
                    materialization::reserve_elements::<Value>(columns.len())?;
                    let mut row = Self::project_search_row(row, columns, &schema);
                    Self::layout_search_row(&mut row, columns, seq, score, 0.0, true);
                    out.push(row);
                }
                // An empty tree result is the answer: falling through to the
                // plain-term path would answer a different question.
                return Ok((out, hidden.to_vec()));
            }
        }
        // Everything below runs off the inverted index. The postings give the
        // candidate documents, each document's term frequency per field, the
        // corpus statistics (`n_docs`, average field length, df) and - through
        // the position lists - the phrase frequencies, so a multi-word or
        // phrase query never re-tokenises a row. A row is read only when the
        // query needs a value from it: a filter, or `rank_features`.
        let query_terms: Vec<String> = {
            let mut out: Vec<String> = Vec::new();
            for (_, unit, _, _) in &units {
                for term in unit {
                    if !out.contains(term) {
                        out.push(term.clone());
                    }
                }
            }
            out
        };
        // Deleted rows keep contributing to the corpus statistics (as the
        // reference's segments do until compaction) but never rank.
        let dead = self.tombstone_set(table)?;
        // The filters are evaluated once, into the row list the cursors seek
        // with; only `rank_features` still needs a row per candidate.
        //
        // This is the **only** `await` left in this function, and it has to
        // happen here: the index read guards taken below are `RwLockReadGuard`s,
        // which are not `Send`, so holding one across an `.await` would make the
        // whole future non-`Send` and a SELECT could not run on a runtime
        // worker.
        let filter = self
            .allowed_rows(table, pred, in_filter.as_ref(), opt_filter.as_ref(), &dead)
            .await?;
        // Streaming scoring: one merge cursor per (field, query term). A
        // cursor walks its term's postings in document order and serves the
        // positions of the document it is parked on, so neither the posting
        // lists nor a per-document position map is ever materialised.
        let mut indexes = Vec::with_capacity(field_specs.len());
        for (ci, boost, _) in &field_specs {
            let name = schema[*ci].clone();
            // Read the cache: a query does not build an index (see
            // `cached_text_index_for`).
            indexes.push((*boost, self.cached_text_index_for(table, &name).await?));
        }
        let rank_scores = self
            .rank_feature_scores(table, &schema, &rank_features)
            .await?;
        let held =
            super::text_query::LockedTextIndexes::read(indexes.iter().map(|(_, index)| index))
                .await;
        let mut field_texts: Vec<&TextIndex> = Vec::with_capacity(indexes.len());
        let mut field_cursors: Vec<Vec<MergeCursor<'_>>> = Vec::with_capacity(indexes.len());
        let mut field_stats: Vec<(usize, f64)> = Vec::with_capacity(indexes.len());
        let mut dfs: Vec<Vec<usize>> = Vec::with_capacity(indexes.len());
        for (_, index) in &indexes {
            let text = held.get(index);
            let cursors: Vec<MergeCursor<'_>> =
                query_terms.iter().map(|t| text.term_cursor(t)).collect();
            let n = text.total_docs();
            let avg = if n == 0 {
                1.0
            } else {
                let a = text.corpus_len() as f64 / n as f64;
                if a <= 0.0 {
                    1.0
                } else {
                    a
                }
            };
            dfs.push(cursors.iter().map(|c| c.df()).collect());
            field_cursors.push(cursors);
            field_stats.push((n, avg));
            field_texts.push(text);
        }
        let n_docs = field_stats.first().map(|(n, _)| *n).unwrap_or(1).max(1);
        let avg_lens: Vec<f64> = field_stats.iter().map(|(_, a)| *a).collect();
        // A `keyword`/`whitespace` field scores constantly: one field-boost
        // point per matching document (not per query term).
        let keyword_field = tokenizer.keyword();
        let mut scored: Vec<(usize, f64)> = Vec::new();
        // Reused per document: each phrase unit's terms' positions.
        let mut phrase_positions: Vec<Vec<u32>> = Vec::new();
        loop {
            let mut doc: Option<u64> = None;
            for field in field_cursors.iter_mut() {
                for cursor in field.iter_mut() {
                    if let Some(d) = cursor.doc() {
                        doc = Some(doc.map_or(d, |best: u64| best.min(d)));
                    }
                }
            }
            let Some(doc) = doc else { break };
            // A row the filter rejects can never be scored: push every cursor
            // past it instead of fetching and evaluating it one at a time.
            if let Some(filter) = filter.as_ref() {
                if !filter.contains(doc) {
                    let Some(next) = filter.next_ge(doc + 1) else {
                        break;
                    };
                    for field in field_cursors.iter_mut() {
                        for cursor in field.iter_mut() {
                            if cursor.doc().is_some_and(|d| d < next) {
                                cursor.advance(next);
                            }
                        }
                    }
                    continue;
                }
            }
            if !dead.contains(doc) {
                // `rank_features=<col>^<tag>^<weight>` adds `weight_of_tag * weight`,
                // where `weight_of_tag` is the posting's doc payload decoded with
                // `SmallFloat::UInt16ToFloat122`.
                let rank_bonus = rank_scores.bonus(doc);
                // `similarity=boolean` scores each field on its own: a
                // `keyword`/`whitespace` field contributes its boost once, a
                // standard field one boost per matching term.
                if boolean {
                    let (mut bhits, mut bscore) = (0usize, 0.0f64);
                    for (f, (_, boost, d)) in field_specs.iter().enumerate() {
                        let mut matched = 0usize;
                        for cursor in field_cursors[f].iter_mut() {
                            if cursor.doc() == Some(doc) {
                                matched += 1;
                            }
                        }
                        if matched > 0 {
                            bhits += matched;
                            bscore += boost * if d.keyword() { 1.0 } else { matched as f64 };
                        }
                    }
                    let bscore = bscore + rank_bonus;
                    if bhits >= min_should
                        && bhits > 0
                        && threshold.map(|t| bscore > t).unwrap_or(true)
                    {
                        materialization::reserve_elements::<(usize, f64)>(1)?;
                        scored.push((doc as usize, bscore));
                    }
                } else {
                    // `float sum_score` in the reference
                    // (`blockmax_wand_iterator_impl.cpp:402`).
                    let mut score = 0.0f32;
                    // Units matched in *any* field, for `minimum_should_match`.
                    let mut unit_hits = vec![false; units.len()];
                    for (f, (_, boost, _)) in field_specs.iter().enumerate() {
                        let boost = *boost as f32;
                        let len = field_texts[f].doc_len_opt(doc).unwrap_or(0) as f32;
                        let avg_len = avg_lens[f] as f32;
                        let idf_of = |ti: usize| -> f32 {
                            let df = dfs[f].get(ti).copied().unwrap_or(0).max(1) as f32;
                            let ratio = ((n_docs as f32 - df) + 0.5) / (df + 0.5);
                            (1.0f64 + f64::from(ratio)).ln() as f32
                        };
                        let bm25_k1 = bm25_k1 as f32;
                        let bm25_b = bm25_b as f32;
                        let delta_term = delta_term as f32;
                        let delta_phrase = delta_phrase as f32;
                        let cursors = &mut field_cursors[f];
                        let tf_of =
                            |cursors: &mut Vec<MergeCursor<'_>>, ti: usize| -> Option<u32> {
                                let c = cursors.get_mut(ti)?;
                                (c.doc() == Some(doc)).then(|| c.tf())
                            };
                        if keyword_field {
                            let mut any = false;
                            for (ui, (_, unit, _, _)) in units.iter().enumerate() {
                                let hit = unit.iter().any(|t| {
                                    query_terms
                                        .iter()
                                        .position(|q| q == t)
                                        .is_some_and(|ti| tf_of(cursors, ti).is_some())
                                });
                                if hit {
                                    unit_hits[ui] = true;
                                    any = true;
                                }
                            }
                            if any {
                                score += boost;
                            }
                            continue;
                        }
                        for (ui, (phrase, unit, uboost, slop)) in units.iter().enumerate() {
                            let uboost = *uboost;
                            if (*phrase || require_all) && unit.len() > 1 {
                                // A phrase scores like one term whose `tf` is the phrase
                                // frequency and whose `idf` is the sum over its terms
                                // (Lucene `PhraseWeight`); the frequency comes from the
                                // index's position lists, not from the row's text.
                                if phrase_positions.len() < unit.len() {
                                    phrase_positions.resize(unit.len(), Vec::new());
                                }
                                for (k, term) in unit.iter().enumerate() {
                                    phrase_positions[k].clear();
                                    let Some(ti) = query_terms.iter().position(|q| q == term)
                                    else {
                                        continue;
                                    };
                                    let Some(cursor) = cursors.get_mut(ti) else {
                                        continue;
                                    };
                                    if cursor.doc() == Some(doc) {
                                        materialization::reserve_elements::<u32>(
                                            (cursor.tf() as usize).saturating_mul(2),
                                        )?;
                                        phrase_positions[k].extend_from_slice(cursor.positions());
                                    }
                                }
                                // `"a b"~N`: a sloppy phrase scores with the
                                // fractional frequency the reference's
                                // `GetSloppyPhraseMatchData` produces.
                                let freq: f32 = if *slop == 0 {
                                    phrase_freq_lists(&phrase_positions[..unit.len()], unit.len())
                                        as f32
                                } else {
                                    phrase_freq_lists_sloppy(
                                        &phrase_positions[..unit.len()],
                                        unit.len(),
                                        *slop,
                                    )
                                };
                                if freq <= 0.0 {
                                    continue;
                                }
                                unit_hits[ui] = true;
                                // `PhraseDocIterator::InitBM25Info` sums the
                                // terms' idf in `float`
                                // (`phrase_doc_iterator_impl.cpp:48`).
                                let idf_sum: f32 = unit
                                    .iter()
                                    .map(|t| {
                                        let ti = query_terms
                                            .iter()
                                            .position(|q| q == t)
                                            .unwrap_or(usize::MAX);
                                        if ti == usize::MAX {
                                            0.0
                                        } else {
                                            idf_of(ti)
                                        }
                                    })
                                    .sum();
                                let norm = (bm25_k1 + 1.0) * freq
                                    / (freq + bm25_k1 * (1.0 - bm25_b + bm25_b * len / avg_len));
                                score += idf_sum * (norm + delta_phrase) * (boost * uboost as f32);
                                continue;
                            }
                            for term in unit {
                                let Some(ti) = query_terms.iter().position(|q| q == term) else {
                                    continue;
                                };
                                let Some(tf) = tf_of(cursors, ti) else {
                                    continue;
                                };
                                unit_hits[ui] = true;
                                let idf = idf_of(ti);
                                let tf = tf as f32;
                                let norm = (bm25_k1 + 1.0) * tf
                                    / (tf + bm25_k1 * (1.0 - bm25_b + bm25_b * len / avg_len));
                                score += idf * (norm + delta_term) * (boost * uboost as f32);
                            }
                        }
                    }
                    let hits: usize = if require_all {
                        // one count per required clause
                        unit_hits.iter().filter(|m| **m).count()
                    } else {
                        units
                            .iter()
                            .zip(unit_hits.iter())
                            .filter(|(_, m)| **m)
                            .map(|((_, u, _, _), _)| u.len())
                            .sum()
                    };
                    score += rank_bonus as f32;
                    if hits >= min_should
                        && hits > 0
                        && threshold.map(|t| score > t as f32).unwrap_or(true)
                    {
                        materialization::reserve_elements::<(usize, f64)>(1)?;
                        scored.push((doc as usize, f64::from(score)));
                    }
                }
            }
            // Every cursor parked on this document moves past it.
            for field in field_cursors.iter_mut() {
                for cursor in field.iter_mut() {
                    if cursor.doc() == Some(doc) {
                        cursor.advance(doc + 1);
                    }
                }
            }
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        scored.truncate(topn);
        materialization::reserve_elements::<u64>(scored.len())?;
        materialization::reserve_elements::<(usize, Vec<Value>)>(scored.len())?;
        let wanted: Vec<u64> = scored.iter().map(|(seq, _)| *seq as u64).collect();
        let read_cols = search_output_columns(columns, &schema);
        let mut by_id: HashMap<usize, Vec<Value>> = self
            .fetch_some_rows_with_ids_wanted(table, &wanted, Some(&read_cols))?
            .into_iter()
            .collect();
        let mut out = Vec::new();
        for (seq, score) in scored {
            let row = by_id.remove(&seq).unwrap_or_default();
            materialization::reserve_row(&row)?;
            materialization::reserve_elements::<Value>(columns.len())?;
            let mut row = Self::project_search_row(row, columns, &schema);
            Self::layout_search_row(&mut row, columns, seq, score, 0.0, true);
            out.push(row);
        }
        Ok((out, hidden.to_vec()))
    }

    /// `rank_features=<col>^<tag>^<weight>,…`: each document's `<col>` value is a
    /// JSON array of `{"<tag>": <number>}` objects (its index uses the
    /// `rankfeatures` analyzer), and the score gains `number * weight` for every
    /// listed tag. Returns one group per column with its `(tag, weight)` list.
    fn parse_rank_features(
        &self,
        table: &str,
        schema: &[String],
        params: &str,
    ) -> Result<RankFeatureGroups> {
        let mut groups: RankFeatureGroups = Vec::new();
        let Some(spec) = super::state::search_option(params, "rank_features") else {
            return Ok(groups);
        };
        for item in spec.split(',') {
            let parts: Vec<&str> = item.split('^').map(str::trim).collect();
            let (Some(col), Some(tag)) = (parts.first(), parts.get(1)) else {
                continue;
            };
            // The scoring column needs a `rankfeatures` full-text index. The
            // record comes from the catalog: the in-memory analyzer maps are only
            // filled once the table's indexes are open, so a cold process (the
            // CLI, a restarted server) would otherwise reject a valid column.
            let rankfeatures_index = self
                .storage
                .catalog
                .indexes_of_table(&self.qualified_table(table))
                .unwrap_or_default()
                .into_iter()
                .any(|im| {
                    im.column == *col
                        && im.index_type.eq_ignore_ascii_case("FULLTEXT")
                        && im.options.iter().any(|(key, value)| {
                            key.eq_ignore_ascii_case("analyzer")
                                && value.eq_ignore_ascii_case("rankfeatures")
                        })
                });
            if !rankfeatures_index {
                return Err(Error::Invalid(format!(
                    "rank_features requires a rankfeatures index on '{col}'"
                )));
            }
            let Some(ci) = schema.iter().position(|c| c == col) else {
                continue;
            };
            let weight = parts.get(2).and_then(|w| w.parse().ok()).unwrap_or(1.0);
            match groups.iter_mut().find(|(c, _)| *c == ci) {
                Some((_, list)) => list.push(((*tag).to_string(), weight)),
                None => groups.push((ci, vec![((*tag).to_string(), weight)])),
            }
        }
        Ok(groups)
    }

    /// The per-row `rank_features` bonus: every listed tag's index payload,
    /// decoded with `SmallFloat::UInt16ToFloat122` and multiplied by its weight.
    async fn rank_feature_scores(
        &self,
        table: &str,
        schema: &[String],
        rank_features: &[(usize, Vec<(String, f64)>)],
    ) -> Result<super::text_query::RankFeatureScores> {
        let mut tags = Vec::new();
        for (ci, per_tag) in rank_features {
            let name = schema[*ci].clone();
            let index = self.cached_text_index_for(table, &name).await?;
            let guard = index.read().await;
            for (tag, weight) in per_tag {
                tags.push((*weight, guard.doc_payloads(tag)?));
            }
        }
        Ok(super::text_query::RankFeatureScores::new(tags))
    }

    /// Scores a column-less `MATCH TEXT ('', '(doc:…)^w …')` clause. With
    /// `similarity=boolean` each group multiplies its boost by the sum of its
    /// fields' boolean scores (a `keyword`/`whitespace` field counts once, a
    /// standard field once per matching term); otherwise the query is parsed
    /// into a normal query tree and scored with BM25, like a named column.
    #[allow(clippy::type_complexity)]
    /// Evaluates a query-string query (`a AND b`, `a OR b`, `a AND NOT b`,
    /// `(a OR b) AND c`, `column:term`, `"a b"~2`) through the reference's
    /// `QueryNode` tree (`query_builder_impl.cpp`).
    ///
    /// `Ok(None)` when the text does not build a tree (a `:` that is not a
    /// field qualifier, an empty analysis), in which case the caller keeps its
    /// plain-term fast path.
    async fn search_text_query_tree(
        &self,
        args: TextQueryArgs<'_>,
    ) -> Result<Option<Vec<(u64, f64)>>> {
        let TextQueryArgs {
            table,
            columns,
            query,
            topn,
            delta_term,
            delta_phrase,
            threshold,
            bm25,
            allowed,
            minimum_should_match,
            rank_features,
            operator,
            naive_scan,
        } = args;
        use crate::invertedindex::search::query_builder::{QueryParseError, SearchDriver};
        let qualified = self.qualified_table(table);
        let fields = match_columns(columns);
        let Some(default_field) = fields.first() else {
            return Ok(None);
        };
        let mut field2analyzer: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut bindings = HashMap::new();
        let (analyzers_by_index, column_analyzers) = self.analyzer_maps_snapshot(table);
        for record in self.storage.catalog.indexes_of_table(&qualified)? {
            if record.id == 0
                || !record.index_type.eq_ignore_ascii_case("FULLTEXT")
                || !fields.contains(&record.column)
            {
                continue;
            }
            let analyzer = analyzers_by_index
                .get(&record.name)
                .or_else(|| column_analyzers.get(&record.column))
                .cloned()
                .unwrap_or_else(|| "standard".to_owned());
            // Same default as fulltext_record: prefer the first regular index
            // over a sparse-gram index. Keep its id and analyzer together.
            let names = field2analyzer.entry(record.column.clone()).or_default();
            if names.get("").is_none_or(|default| {
                default.starts_with("sparsegram") && !analyzer.starts_with("sparsegram")
            }) {
                bindings.insert(record.column.clone(), record.id);
                names.insert(String::new(), analyzer.clone());
            }
            bindings.insert(format!("{}@{}", record.column, record.name), record.id);
            names.insert(record.name, analyzer);
        }
        for spec in columns.split(',') {
            let field = spec.split('^').next().unwrap_or(spec).trim();
            if !field.is_empty() && !bindings.contains_key(field) {
                return Err(Error::Invalid(format!(
                    "fulltext index does not exist for '{field}'"
                )));
            }
        }
        let aliases = bindings
            .iter()
            .filter_map(|(spec, id)| {
                let (column, _) = spec.split_once('@')?;
                (bindings.get(column) == Some(id)).then(|| spec.clone())
            })
            .collect();
        let driver = SearchDriver::new(field2analyzer, default_field)
            .with_operator(operator)
            .with_default_index_aliases(aliases);
        let tree = match driver.parse_single_with_fields(columns, query) {
            Ok(tree) => tree,
            Err(QueryParseError::EmptyQuery) if !super::text_query::has_query_syntax(query) => {
                return Ok(Some(Vec::new()));
            }
            Err(err) => {
                // A `column:term` naming a column outside `columns` is not "no
                // syntax": falling back would search `title:foo` as ordinary text and
                // answer a different question. The reference resolves field names
                // against every index of the table, so such a leaf finds no postings -
                // match nothing instead of guessing.
                let outside = query_field_qualifiers(query)
                    .into_iter()
                    .any(|field| !columns.split(',').any(|spec| column_of(spec) == field));
                if outside {
                    return Ok(Some(Vec::new()));
                }
                return Err(Error::Invalid(format!("parser: {err}")));
            }
        };
        let mut used = Vec::new();
        collect_query_columns(&tree, &mut used);
        let mut lookup = HashMap::new();
        for field in used {
            let column = column_of(&field);
            let Some(&id) = bindings.get(&field) else {
                continue;
            };
            let index = self.cached_text_index_of_id(&qualified, id, column).await?;
            lookup.insert(field, index);
        }
        let dead = self.tombstone_set(table)?;
        let schema = self.table_schema(table)?;
        let rank_scores = self
            .rank_feature_scores(table, &schema, rank_features)
            .await?;
        let reader =
            super::text_query::TextTermLookup::new(&lookup, delta_term, delta_phrase, bm25).await;
        if let Some(msm) =
            minimum_should_match.filter(|_| lookup.len() > 1 && rank_features.is_empty())
        {
            if let Some(hits) = super::text_query::flat_or_hits(
                &tree, &reader, msm, topn, &dead, allowed, threshold, bm25, delta_term, naive_scan,
            )? {
                return Ok(Some(hits));
            }
        }
        let Some(hits) = super::text_query::run_query_tree(
            tree,
            reader,
            topn,
            &dead,
            allowed,
            threshold,
            minimum_should_match,
            Some(&rank_scores),
        )?
        else {
            return Ok(None);
        };
        // `run_query_tree` already dropped the rows below `threshold`, before its
        // sort and `topn` cut; filtering again here would only re-check them.
        Ok(Some(hits))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn search_field_query(
        &self,
        table: &str,
        groups: &[(f64, Vec<(String, String)>)],
        query: &str,
        pred: Option<&Expr>,
        in_filter: Option<&Expr>,
        opt_filter: Option<&Expr>,
        params: &str,
        hidden: &[String],
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let boolean = params.split(';').any(|p| {
            p.split_once('=')
                .map(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("similarity")
                        && v.trim().eq_ignore_ascii_case("boolean")
                })
                .unwrap_or(false)
        });
        if !boolean {
            return self
                .search_field_query_bm25(
                    table, query, pred, in_filter, opt_filter, params, hidden, columns,
                )
                .await;
        }
        let schema = self.table_schema(table)?;
        let mut fields: Vec<(String, usize, TextTokenizer)> = Vec::new();
        for (_, terms) in groups {
            for (f, _) in terms {
                if f.is_empty() || fields.iter().any(|(n, _, _)| n == f) {
                    continue;
                }
                if let Some(ci) = schema.iter().position(|s| s == f) {
                    let d = self.index_tokenizer(table, f);
                    fields.push((f.clone(), ci, d));
                }
            }
        }
        // `minimum_should_match` counts *matched clauses*, where a quoted phrase
        // (`doc:"a b"`) is one clause that matches only when all of its tokens
        // are present.
        let units_total: usize = groups.iter().map(|(_, terms)| terms.len()).sum();
        let min_should = params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("minimum_should_match"))
            .map(|(_, v)| minimum_should_match(v.trim(), units_total))
            .unwrap_or(1);
        let topn = parse_topn_param(params).unwrap_or(10);
        let dead = self.tombstone_set(table)?;
        let allowed = self
            .allowed_rows(table, pred, in_filter, opt_filter, &dead)
            .await?;
        // The index decides which documents can hold one of the group's terms;
        // only those rows are read and tokenised. This syntax has no negation
        // (`parse_field_query` keeps a `-term` as a literal term), so the union
        // of the leaves' postings cannot drop a matching document.
        let mut candidates: std::collections::BTreeSet<u64> = Default::default();
        for (_, terms) in groups {
            for (name, text) in terms {
                let Some((field_name, _, d)) =
                    fields.iter().find(|(n, _, _)| n == name || name.is_empty())
                else {
                    continue;
                };
                let toks = tokenize_index_text(text, d);
                if toks.is_empty() {
                    continue;
                }
                let index = self.cached_text_index_for(table, field_name).await?;
                let guard = index.read().await;
                for term in &toks {
                    super::text_query::add_term_candidates(&guard, term, &mut candidates)?;
                }
            }
        }
        let mut scored: Vec<(usize, f64)> = Vec::new();
        materialization::reserve_elements::<u64>(candidates.len())?;
        let candidate_ids: Vec<u64> = candidates
            .into_iter()
            .filter(|id| allowed.as_ref().is_none_or(|filter| filter.contains(*id)))
            .collect();
        let field_cols: Vec<usize> = fields.iter().map(|(_, ci, _)| *ci).collect();
        // One cursor over the blocks: a candidate the index still lists but the
        // table no longer shows (a tombstoned row) simply has no text.
        for (seq, row) in
            self.fetch_some_rows_with_ids_wanted(table, &candidate_ids, Some(&field_cols))?
        {
            #[cfg(test)]
            MATCH_ROWS_TOKENIZED.with(|n| n.set(n.get() + 1));
            materialization::reserve_elements::<std::collections::HashSet<String>>(fields.len())?;
            let tokens: Vec<std::collections::HashSet<String>> = fields
                .iter()
                .map(|(_, ci, d)| {
                    let text = match row.get(*ci) {
                        Some(Value::Str(s)) => std::borrow::Cow::Borrowed(s.as_str()),
                        Some(o) => std::borrow::Cow::Owned(o.to_slt_string()),
                        None => std::borrow::Cow::Borrowed(""),
                    };
                    let positions = tokenize_field_positions(&text, d)?;
                    materialization::reserve_elements::<String>(positions.len())?;
                    Ok(positions.into_iter().map(|(term, _)| term).collect())
                })
                .collect::<Result<_>>()?;
            let mut score = 0.0f64;
            // `units_matched` drives `minimum_should_match`: a phrase clause
            // counts only when every token it expands to is present.
            let mut units_matched = 0usize;
            for (boost, terms) in groups {
                let mut gscore = 0.0f64;
                for (f, t) in terms {
                    let Some(fi) = fields
                        .iter()
                        .position(|(name, _, _)| f == name || f.is_empty())
                    else {
                        continue;
                    };
                    let d = &fields[fi].2;
                    let sub = tokenize_text(t, d);
                    if !sub.is_empty() && sub.iter().all(|x| tokens[fi].contains(x)) {
                        units_matched += 1;
                    }
                }
                for (fi, (name, _, d)) in fields.iter().enumerate() {
                    let kw = d.keyword();
                    let mut matched = 0usize;
                    for (f, t) in terms {
                        if f == name || f.is_empty() {
                            // A quoted phrase is split by the field's own
                            // analyzer (one token for `keyword`).
                            matched += tokenize_text(t, d)
                                .iter()
                                .filter(|x| tokens[fi].contains(*x))
                                .count();
                        }
                    }
                    if matched > 0 {
                        gscore += if kw { 1.0 } else { matched as f64 };
                    }
                }
                score += boost * gscore;
            }
            if units_matched >= min_should && units_matched > 0 {
                materialization::reserve_elements::<(usize, f64)>(1)?;
                scored.push((seq, score));
            }
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        scored.truncate(topn);
        Ok((
            self.field_search_hits(table, scored, columns, &schema)?,
            hidden.to_vec(),
        ))
    }

    fn field_search_hits(
        &self,
        table: &str,
        scored: Vec<(usize, f64)>,
        columns: &[String],
        schema: &[String],
    ) -> Result<Vec<Vec<Value>>> {
        materialization::reserve_elements::<u64>(scored.len())?;
        materialization::reserve_elements::<(usize, Vec<Value>)>(scored.len())?;
        let wanted: Vec<u64> = scored.iter().map(|(seq, _)| *seq as u64).collect();
        let read_cols = search_output_columns(columns, schema);
        let mut by_id: HashMap<usize, Vec<Value>> = self
            .fetch_some_rows_with_ids_wanted(table, &wanted, Some(&read_cols))?
            .into_iter()
            .collect();
        let mut out = Vec::new();
        for (seq, score) in scored {
            let row = by_id.remove(&seq).unwrap_or_default();
            materialization::reserve_row(&row)?;
            materialization::reserve_elements::<Value>(columns.len())?;
            let mut row = Self::project_search_row(row, columns, schema);
            Self::layout_search_row(&mut row, columns, seq, score, 0.0, true);
            out.push(row);
        }
        Ok(out)
    }

    /// BM25 path for a column-less field-qualified query. The query string is
    /// parsed by the shared [`SearchDriver`] into the same query tree the
    /// reference builds, then every leaf is scored with the named-column
    /// formula: per-field corpus statistics (document count, sum of token
    /// counts, per-term document frequency) and per-document term frequency
    /// and length, `k1 = 1.2`, `b = 0.75`, and the leaf's `^boost` weight.
    #[allow(clippy::type_complexity)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn search_field_query_bm25(
        &self,
        table: &str,
        query: &str,
        pred: Option<&Expr>,
        in_filter: Option<&Expr>,
        opt_filter: Option<&Expr>,
        params: &str,
        hidden: &[String],
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let schema = self.table_schema(table)?;
        // `column2analyzer`: the driver only needs the column's analyzer name.
        // It is the one a plain `MATCH` on the column resolves to, as each
        // leaf is scored against that index with that tokenizer below. The
        // column's entry in `analyzers` is its first index by name, which may
        // be a sparse-gram one a plain `MATCH` skips: `doc:famili` was then
        // analyzed into n-grams the scored index does not hold and matched no
        // row.
        self.hydrate_analyzers(table);
        let analyzed_columns: Vec<String> = {
            let key = self.table_key(table);
            let guard = self.tables.lock().unwrap();
            guard
                .get(&key)
                .map(|entry| entry.analyzers.keys().cloned().collect())
                .unwrap_or_default()
        };
        let field2analyzer: HashMap<String, HashMap<String, String>> = analyzed_columns
            .into_iter()
            .filter_map(|column| {
                let analyzer = self.column_analyzer_name(table, &column)?;
                Some((column, HashMap::from([(String::new(), analyzer)])))
            })
            .collect();
        let default_field = params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("default_field"))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default();
        let tree = SearchDriver::new(field2analyzer, default_field)
            .parse_single(query)
            .map_err(|error| Error::Invalid(format!("{error}")))?;
        let mut query_columns: Vec<String> = Vec::new();
        collect_query_columns(&tree, &mut query_columns);
        let mut fields: Vec<FieldGroupField> = query_columns
            .iter()
            .filter_map(|name| {
                Some(FieldGroupField {
                    ci: schema.iter().position(|s| s == name)?,
                    name: name.clone(),
                    tokenizer: self.index_tokenizer(table, name),
                    df: HashMap::new(),
                    avg_len: 1.0,
                })
            })
            .collect();
        // Corpus statistics come from the inverted index and the index also
        // says which documents can possibly match, so only those are tokenised.
        // A tree that negates (`NOT doc:x` selects documents without a term)
        // constrains nothing and keeps the full scan.
        let leaves = query_leaf_terms(&tree);
        let mut candidates: Option<std::collections::BTreeSet<u64>> = None;
        let mut n_docs = 0usize;
        for field in fields.iter_mut() {
            let terms: Vec<String> = leaves
                .as_ref()
                .map(|leaves| {
                    leaves
                        .iter()
                        .filter(|(column, _)| column == &field.name)
                        .map(|(_, term)| term.clone())
                        .collect()
                })
                .unwrap_or_default();
            let index = self.cached_text_index_for(table, &field.name).await?;
            let guard = index.read().await;
            let docs = guard.total_docs();
            n_docs = n_docs.max(docs);
            field.avg_len = if docs == 0 {
                1.0
            } else {
                let avg = guard.corpus_len() as f64 / docs as f64;
                if avg <= 0.0 {
                    1.0
                } else {
                    avg
                }
            };
            if leaves.is_some() {
                let set = candidates.get_or_insert_with(Default::default);
                for term in terms {
                    let frequency = super::text_query::add_term_candidates(&guard, &term, set)?;
                    materialization::reserve_elements::<(String, usize)>(1)?;
                    field.df.insert(term, frequency);
                }
            }
        }
        let n_docs = n_docs.max(1);
        let bm25_param = |name: &str| -> f64 {
            params
                .split(';')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.trim().parse().ok())
                .unwrap_or(0.0)
        };
        let (bm25_k1, bm25_b) = parse_bm25_k1_b(params)?;
        // `bm25_param_delta` is shorthand for both, as in
        // `bound_select_statement_impl.cpp:256-257`.
        let delta_both = bm25_param("bm25_param_delta");
        let delta_term = bm25_param("bm25_param_delta_term") + delta_both;
        let delta_phrase = bm25_param("bm25_param_delta_phrase") + delta_both;
        let threshold: Option<f64> = params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("threshold"))
            .and_then(|(_, v)| v.trim().parse().ok())
            // The reference's `threshold_ <= 0.0f` shortcut
            // (`term_doc_iterator_impl.cpp:118`): a non-positive threshold
            // filters nothing.
            .filter(|t| *t > 0.0);
        let total_terms = query_term_count(&tree);
        let min_should = params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("minimum_should_match"))
            .map(|(_, v)| minimum_should_match(v.trim(), total_terms))
            .unwrap_or(0);
        let topn = parse_topn_param(params).unwrap_or(10);
        let dead = self.tombstone_set(table)?;
        let allowed = self
            .allowed_rows(table, pred, in_filter, opt_filter, &dead)
            .await?;
        // Corpus statistics above still include tombstoned postings. Only
        // live rows need decoding and scoring. Keep one row's token positions
        // at a time, including when negation requires an unrestricted scan.
        let scan = match candidates {
            Some(ids) => {
                materialization::reserve_elements::<u64>(ids.len())?;
                let ids: Vec<u64> = ids.into_iter().collect();
                self.fetch_some_rows_with_ids(table, &ids)?
            }
            None => self.fetch_rows_with_ids(table).await?,
        };
        let mut scored: Vec<(usize, f64)> = Vec::new();
        for (seq, row) in scan {
            if allowed
                .as_ref()
                .is_some_and(|filter| !filter.contains(seq as u64))
            {
                continue;
            }
            #[cfg(test)]
            MATCH_ROWS_TOKENIZED.with(|n| n.set(n.get() + 1));
            materialization::reserve_elements::<Vec<(String, u32)>>(fields.len())?;
            let tokens: Vec<_> = fields
                .iter()
                .map(|field| {
                    let text = match row.get(field.ci) {
                        Some(Value::Str(s)) => std::borrow::Cow::Borrowed(s.as_str()),
                        Some(other) => std::borrow::Cow::Owned(other.to_slt_string()),
                        None => std::borrow::Cow::Borrowed(""),
                    };
                    tokenize_field_positions(&text, &field.tokenizer)
                })
                .collect::<Result<_>>()?;
            let Some((score, units)) = eval_field_query_node(
                &tree,
                &fields,
                &tokens,
                n_docs,
                delta_term,
                delta_phrase,
                (bm25_k1, bm25_b),
            ) else {
                continue;
            };
            if units >= min_should && threshold.map(|t| score > t).unwrap_or(true) {
                materialization::reserve_elements::<(usize, f64)>(1)?;
                scored.push((seq, score));
            }
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        scored.truncate(topn);
        Ok((
            self.field_search_hits(table, scored, columns, &schema)?,
            hidden.to_vec(),
        ))
    }

    /// Rejects `SUM`/`AVG` over a non-numeric column.
    /// A WHERE term used on its own (`WHERE c1`) must itself be boolean; the
    /// reference rejects a numeric column or an arithmetic expression there.
    pub(crate) fn validate_where_predicate(
        &self,
        table: &str,
        p: &parser::Predicate,
    ) -> Result<()> {
        use parser::Predicate;
        let schema = self.table_schema(table)?;
        let types = self.column_types(table)?;
        fn bool_column(schema: &[String], types: &[String], name: &str) -> bool {
            schema
                .iter()
                .position(|c| c == name)
                .and_then(|i| types.get(i))
                .map(|t| t.trim().to_ascii_uppercase().starts_with("BOOL"))
                .unwrap_or(false)
        }
        match p {
            Predicate::Bool(a, _, b) => {
                self.validate_where_predicate(table, a)?;
                self.validate_where_predicate(table, b)
            }
            Predicate::Not(a) => self.validate_where_predicate(table, a),
            Predicate::IsTrue(e) => match e {
                ExprAst::Column(c) if bool_column(&schema, &types, c) => Ok(()),
                ExprAst::Column(_) => Err(Error::Invalid(
                    "filter requires a boolean expression".into(),
                )),
                // A boolean-valued literal is a predicate on its own:
                // `WHERE TRUE`, and the NULL that `NULL OR a = 1` puts on the
                // left of a connective. NULL means UNKNOWN, which the
                // evaluation already turns into "row does not match".
                ExprAst::Literal(parser::Literal::Null) => Ok(()),
                ExprAst::Literal(parser::Literal::Str(s))
                    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") =>
                {
                    Ok(())
                }
                // A function call may yield a boolean (CONTAINS, FILTER_TEXT…);
                // its own validation applies. The numeric pseudo-columns do not.
                ExprAst::Func { name, .. }
                    if ["ROW_ID", "SCORE", "DISTANCE", "SIMILARITY"]
                        .iter()
                        .any(|n| name.eq_ignore_ascii_case(n)) =>
                {
                    Err(Error::Invalid(
                        "filter requires a boolean expression".into(),
                    ))
                }
                ExprAst::Func { .. } => Ok(()),
                _ => Err(Error::Invalid(
                    "filter requires a boolean expression".into(),
                )),
            },
            _ => Ok(()),
        }
    }

    pub(crate) fn validate_aggregate_args(&self, table: &str, items: &[SelectItem]) -> Result<()> {
        let schema = self.table_schema(table)?;
        let types = self.column_types(table)?;
        for it in items {
            let SelectItem::Aggregate(a) = it else {
                continue;
            };
            if !matches!(a.func, AggFunc::Sum | AggFunc::Avg) {
                continue;
            }
            for (j, name) in a.args.iter().enumerate() {
                // a computed argument is validated by its own expression path
                if a.arg_exprs.get(j).map(|o| o.is_some()).unwrap_or(false) {
                    continue;
                }
                let Some(ci) = schema.iter().position(|c| c == name) else {
                    continue;
                };
                let ty = types
                    .get(ci)
                    .cloned()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                let numeric = matches!(
                    ty.as_str(),
                    "TINYINT"
                        | "SMALLINT"
                        | "INT"
                        | "INTEGER"
                        | "BIGINT"
                        | "FLOAT"
                        | "DOUBLE"
                        | "REAL"
                        | "TINYINT8"
                        | "UINT8"
                        | "FLOAT16"
                        | "BFLOAT16"
                );
                if !numeric {
                    return Err(Error::Invalid(format!(
                        "{}({name}): argument type '{ty}' is not numeric",
                        a.func.as_str()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Per-column defaults (as `.slt` text) for `table`.
    pub(crate) fn table_defaults(&self, table: &str) -> Result<Vec<Option<String>>> {
        Ok(self
            .storage
            .catalog
            .get_table_by_name(table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?
            .defaults)
    }

    /// Writes the chunk files of every secondary index on `table`, the way
    /// `NewTxn::Import` populates them (`PopulateIndex(…, DumpIndexCause::
    /// kImport)` per segment). A `COPY` is an import to the reference, so it
    /// must leave the index readable without a later dump.
    pub(crate) fn populate_secondary_indexes(&self, table: &str) {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return;
        };
        for im in indexes {
            if im.table != table && im.table != self.qualified_table(table) {
                continue;
            }
            if !im.index_type.eq_ignore_ascii_case("SECONDARY") {
                continue;
            }
            let _ = self.build_index(&im.table, &im.column);
        }
    }

    /// The postings the in-memory full-text segment of `column` holds — what
    /// `ChunkIndexMetaInfo::term_count_` reports for a dump of it (it counts
    /// `(term, row)` pairs, not distinct terms: 100 rows of `aaa bbb` is 200).
    pub(crate) async fn text_term_count(&self, table: &str, column: &str) -> u32 {
        let key = self.table_key(table);
        let Some(index_id) = self.fulltext_index_id(table, column) else {
            return 0;
        };
        let shared = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|e| e.text.get(&index_id).cloned());
        let Some(shared) = shared else {
            return 0;
        };
        let text = shared.read().await;
        // Spilled runs keep their postings on disk; their term dictionary is
        // loaded with the reader, so `postings` covers the memory tail only.
        text.mem
            .postings
            .iter()
            .map(|postings| postings.list.len())
            .sum::<usize>() as u32
    }

    /// Runs `SEARCH …`. A single `MATCH` clause ranks its own column; several
    /// clauses combined with `FUSION(…)` return the union of the sub-searches.
    /// Returns the rows plus the hidden column names the search appends.
    ///
    /// `columns` is the scan's column list after the pruner narrowed it: the
    /// table columns the plan reads plus whichever hidden columns it reads, in
    /// scan order. The rows are laid out in exactly that order, so they line up
    /// with the `Scan` node. When no table column is named the search skips
    /// reading the ranked rows out of the blocks altogether.
    pub(crate) async fn run_search(
        &self,
        table: &str,
        s: &SearchClause,
        pred: Option<&Expr>,
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let hidden: Vec<String> = planner::SEARCH_HIDDEN_NAMES
            .iter()
            .map(|x| x.to_string())
            .collect();
        // A `FUSION(…)` tail always routes through the fusion operator, even
        // when it has a single child (e.g. `FUSION('match_tensor', …)` re-ranks
        // the one sub-search's candidates).
        if s.matches.len() > 1 || s.fusion.is_some() {
            return self.fuse_matches(table, s, pred, hidden, columns).await;
        }
        match s.matches.first() {
            Some(m) => {
                self.run_one_match(
                    table,
                    m,
                    s.using_index.as_deref(),
                    s.with_opts.as_deref(),
                    pred,
                    columns,
                )
                .await
            }
            None => Ok((Vec::new(), hidden)),
        }
    }

    /// `FUSION(…)`: runs every sub-search and combines the per-document child
    /// scores. Reproduces `PhysicalFusion::ExecuteRRFWeighted`
    /// (`physical_fusion_impl.cpp`): `rrf` is rank-based with a rank constant of
    /// 60, `weighted_sum`/`max` combine scores normalised by `none` (default for
    /// ...), `minmax` (the default), `l2` or `atan`, with per-child weights.
    pub(crate) async fn fuse_matches(
        &self,
        table: &str,
        s: &SearchClause,
        pred: Option<&Expr>,
        hidden: Vec<String>,
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let chain: Vec<(String, String)> = if !s.fusions.is_empty() {
            s.fusions.clone()
        } else if let Some(name) = &s.fusion {
            vec![(name.clone(), s.fusion_params.clone().unwrap_or_default())]
        } else {
            vec![(String::new(), String::new())]
        };
        let first_method = chain[0].0.trim().to_ascii_lowercase();
        // Mirrors C++ PhysicalFusion::ExecuteNotFirstOp: after a fusion only
        // `match_tensor` is accepted, and it consumes the previous fusion's output.
        for (m, _) in chain.iter().skip(1) {
            if !m.trim().eq_ignore_ascii_case("match_tensor") {
                return Err(Error::Invalid(format!(
                    "FUSION('{m}') cannot follow another FUSION; only FUSION('match_tensor', ...) is supported after a fusion"
                )));
            }
        }

        let first_params = chain[0].1.as_str();
        // A Float32 TENSOR/MULTIVECTOR column is scored straight from the block
        // outlines by `self.tensor_scores` (block-grouped + SIMD f32), so child
        // searches must not materialise its values as text. Only fallback types
        // (TENSORARRAY / non-Float32 elements) need the cell in child rows.
        let need_tensor_cell = if first_method == "match_tensor" {
            let column = fusion_param(first_params, "column_name").unwrap_or_default();
            let schema = self.table_schema(table)?;
            let types = self.column_types(table)?;
            let idx = schema
                .iter()
                .position(|c| *c == column)
                .ok_or_else(|| Error::Invalid(format!("no column '{column}' for match_tensor")))?;
            let type_text = types.get(idx).map(String::as_str).unwrap_or("");
            let tensor_array = type_text.to_ascii_uppercase().starts_with("TENSORARRAY");
            tensor_array || tensor_elem_type(type_text) != ElemType::Float32
        } else {
            false
        };

        let mut child_columns = columns.to_vec();
        if first_method == "match_tensor" && need_tensor_cell {
            if let Some(col) = fusion_param(first_params, "column_name") {
                if !col.is_empty() && !child_columns.contains(&col) {
                    child_columns.push(col);
                }
            }
        }
        for extra in ["#_score", "#_row_id"] {
            if !child_columns.iter().any(|c| c == extra) {
                child_columns.push(extra.to_string());
            }
        }
        materialization::reserve_elements::<String>(child_columns.len())?;
        let child_table_columns: Vec<String> = child_columns
            .iter()
            .filter(|c| !crate::is_search_hidden(c))
            .cloned()
            .collect();
        let out_positions: Vec<usize> = columns
            .iter()
            .filter(|c| !crate::is_search_hidden(c))
            .map(|col| {
                child_table_columns
                    .iter()
                    .position(|cc| cc == col)
                    .ok_or_else(|| {
                        Error::Invalid(format!("fusion column '{col}' missing from child"))
                    })
            })
            .collect::<Result<Vec<_>>>()?;

        let num_children = s.matches.len();
        materialization::reserve_elements::<(Vec<Vec<Value>>, bool)>(num_children)?;
        // Run each sub-search concurrently (the reference splits the fusion
        // children into sibling fragments scheduled on the worker pool) and
        // note whether its score is a similarity (higher is better) or a
        // distance (lower is better).
        let min_heap: Vec<bool> = s.matches.iter().map(match_is_min_heap).collect();
        // A spawned task does not inherit the statement's task-local context,
        // so carry the read timestamp, the total-hits flag, the shared
        // statement cache and the PostgreSQL memory/cancellation scopes into
        // each child explicitly. A single child (e.g. `FUSION('match_tensor')`)
        // runs inline so it keeps the caller's context and pays no spawn cost.
        let read_ts = crate::engine::state::read_ts();
        let total_hits = crate::engine::state::total_hits_enabled();
        let query_cache = crate::engine::state::query_cache_handle();
        let pg_memory = crate::engine::pg_compat::materialization::current();
        let pg_cancel = crate::engine::pg_compat::cancellation::current();
        let active_session = ACTIVE_SESSION.try_get().ok();
        let can_spawn = num_children > 1
            && tokio::runtime::Handle::try_current().is_ok()
            && !force_serial_fusion();
        let mut children: Vec<Vec<Vec<Value>>> = Vec::with_capacity(num_children);
        if !can_spawn {
            for m in &s.matches {
                let built: BoxedMatch<'_> = Box::pin(self.run_one_match(
                    table,
                    m,
                    s.using_index.as_deref(),
                    s.with_opts.as_deref(),
                    pred,
                    &child_columns,
                ));
                let (rows, _) = built.await?;
                children.push(rows);
            }
        } else {
            // JoinSet aborts remaining child tasks on drop, so a cancelled query
            // or an early error does not leave detached searches running.
            let mut tasks = tokio::task::JoinSet::new();
            for (index, m) in s.matches.iter().enumerate() {
                let engine = self.clone_owned();
                let table_owned = table.to_owned();
                let m_owned = m.clone();
                let using_index = s.using_index.clone();
                let with_opts = s.with_opts.clone();
                let pred_owned = pred.cloned();
                let child_columns = child_columns.clone();
                let query_cache = query_cache.clone();
                let pg_memory = pg_memory.clone();
                let pg_cancel = pg_cancel.clone();
                tasks.spawn(async move {
                    let run = async move {
                        let built: BoxedMatch<'_> = Box::pin(engine.run_one_match(
                            &table_owned,
                            &m_owned,
                            using_index.as_deref(),
                            with_opts.as_deref(),
                            pred_owned.as_ref(),
                            &child_columns,
                        ));
                        let out = built.await;
                        (m_owned.kind, out)
                    };
                    let run = async move {
                        match query_cache {
                            Some(cache) => {
                                crate::engine::state::with_query_cache_handle(cache, run).await
                            }
                            None => run.await,
                        }
                    };
                    let run = async move {
                        match pg_memory {
                            Some(memory) => {
                                crate::engine::pg_compat::materialization::scope(memory, run).await
                            }
                            None => run.await,
                        }
                    };
                    let run = async move {
                        match pg_cancel {
                            Some(cancel) => {
                                crate::engine::pg_compat::with_cancellation(cancel, run).await
                            }
                            None => run.await,
                        }
                    };
                    let run = async move {
                        match active_session {
                            Some(session) => ACTIVE_SESSION.scope(session, run).await,
                            None => run.await,
                        }
                    };
                    let out = crate::engine::state::with_read_ts(
                        read_ts,
                        crate::engine::state::with_total_hits(total_hits, run),
                    )
                    .await;
                    (index, out.0, out.1)
                });
            }
            type ChildSlot = (String, Result<(Vec<Vec<Value>>, Vec<String>)>);
            let mut by_index: Vec<Option<ChildSlot>> = (0..num_children).map(|_| None).collect();
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((index, kind, out)) => {
                        by_index[index] = Some((kind, out));
                    }
                    Err(join_error) => {
                        tasks.abort_all();
                        return Err(Error::Unknown(format!(
                            "search child task failed: {join_error}"
                        )));
                    }
                }
            }
            for slot in by_index {
                let Some((_, out)) = slot else {
                    return Err(Error::Unknown(
                        "search child task did not report a result".into(),
                    ));
                };
                let (rows, _) = out?;
                children.push(rows);
            }
        }

        let mut previous: Vec<(i64, f64, Vec<Value>)> = Vec::new();
        for (stage_idx, (method_raw, params)) in chain.iter().enumerate() {
            let method = method_raw.trim().to_ascii_lowercase();
            let opt = |key: &str| fusion_param(params, key);
            if method == "match_tensor" {
                let mut candidates: Vec<(i64, f64, Vec<Value>)> = Vec::new();
                let mut seen: HashMap<i64, usize> = HashMap::new();
                if stage_idx > 0 {
                    // Previous stage's output is already unique and ordered by its score.
                    candidates = previous;
                } else if children.len() == 1 {
                    for r in &children[0] {
                        let Some(Value::Int(id)) = r.last() else {
                            continue;
                        };
                        if seen.contains_key(id) {
                            continue;
                        }
                        // `match_is_min_heap` is true for similarities and false for
                        // distances (L2/Hamming). Budget selection sorts and applies
                        // alpha on maximize scores, so convert distance `d` to `-d`:
                        // descending `-d` is nearest-first and `s_k - |s_k|*alpha`
                        // becomes `d <= d_k * (1 + alpha)` for non-negative distances.
                        let raw = row_score(r);
                        let coarse = if min_heap[0] { raw } else { -raw };
                        let values = Self::fusion_make_values(
                            r,
                            &out_positions,
                            columns,
                            *id,
                            raw,
                            raw,
                            -raw,
                        );
                        seen.insert(*id, candidates.len());
                        candidates.push((*id, coarse, values));
                    }
                } else {
                    // Multi-branch first stage: scores have different scales (BM25 vs IP).
                    // Plain mode ignores coarse scores; budget mode ranks candidates by RRF.
                    let rank_constant: f64 = opt("rank_constant")
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| *v >= 1.0)
                        .unwrap_or(60.0);
                    let mut coarse: HashMap<i64, f64> = HashMap::new();
                    for rows in &children {
                        for (rank, r) in rows.iter().enumerate() {
                            let Some(Value::Int(id)) = r.last() else {
                                continue;
                            };
                            let contribution = 1.0 / (rank_constant + (rank as f64) + 1.0);
                            *coarse.entry(*id).or_insert(0.0) += contribution;
                            if !seen.contains_key(id) {
                                let values = Self::fusion_make_values(
                                    r,
                                    &out_positions,
                                    columns,
                                    *id,
                                    contribution,
                                    contribution,
                                    -contribution,
                                );
                                seen.insert(*id, candidates.len());
                                candidates.push((*id, 0.0, values));
                            }
                        }
                    }
                    for c in &mut candidates {
                        c.1 = coarse.get(&c.0).copied().unwrap_or(0.0);
                    }
                }
                previous = self.run_match_tensor_stage(table, &opt, candidates, columns)?;
            } else {
                // Score-based fusions (`rrf` / `weighted_sum` / `max`), stage 0 only.
                let doc_count_hint: usize = children.iter().map(|rows| rows.len()).sum();
                materialization::reserve_elements::<(i64, Vec<f64>)>(doc_count_hint)?;
                let mut scores: HashMap<i64, Vec<f64>> = HashMap::new();
                let mut masks: HashMap<i64, Vec<bool>> = HashMap::new();
                let mut values_map: HashMap<i64, Vec<Value>> = HashMap::new();
                let mut order: Vec<i64> = Vec::new();
                for (ci, rows) in children.iter().enumerate() {
                    for (rank, row) in rows.iter().enumerate() {
                        let Some(Value::Int(id)) = row.last() else {
                            continue;
                        };
                        if !scores.contains_key(id) {
                            scores.insert(*id, vec![0.0; num_children]);
                            masks.insert(*id, vec![false; num_children]);
                            let values = Self::fusion_make_values(
                                row,
                                &out_positions,
                                columns,
                                *id,
                                row_score(row),
                                row_score(row),
                                -row_score(row),
                            );
                            values_map.insert(*id, values);
                            order.push(*id);
                        }
                        scores.get_mut(id).unwrap()[ci] = if method == "rrf" {
                            (rank + 1) as f64
                        } else {
                            row_score(row)
                        };
                        masks.get_mut(id).unwrap()[ci] = true;
                    }
                }
                let topn: usize = opt("topn")
                    .or_else(|| opt("window_size"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n >= 1)
                    .unwrap_or(100);
                let mut fused: Vec<(i64, f64, Vec<Value>)> = Vec::with_capacity(order.len());
                if method == "rrf" {
                    let rank_constant: f64 = opt("rank_constant")
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|n| *n >= 1.0)
                        .unwrap_or(60.0);
                    for id in &order {
                        let s = scores
                            .get(id)
                            .map(|sc| {
                                sc.iter()
                                    .enumerate()
                                    .filter(|(ci, r)| {
                                        masks.get(id).is_some_and(|m| m[*ci]) && **r >= 1.0
                                    })
                                    .map(|(_, r)| 1.0 / (rank_constant + *r))
                                    .sum::<f64>()
                            })
                            .unwrap_or(0.0);
                        let mut values = values_map.get(id).cloned().unwrap_or_default();
                        set_fusion_score(&mut values, columns, s, s, -s);
                        fused.push((*id, s, values));
                    }
                } else {
                    let supplied = opt("weights");
                    let mut weights: Vec<f64> = supplied
                        .as_ref()
                        .map(|w| {
                            w.split(',')
                                .filter_map(|x| x.trim().parse::<f64>().ok())
                                .collect()
                        })
                        .unwrap_or_default();
                    weights.resize(num_children, 1.0);
                    let normalize = opt("normalize")
                        .map(|v| v.to_ascii_lowercase())
                        .unwrap_or_else(|| "minmax".into());
                    let mut min_scores = vec![f64::INFINITY; num_children];
                    let mut max_scores = vec![f64::NEG_INFINITY; num_children];
                    let mut l2_sums = vec![0.0f64; num_children];
                    for (ci, rows) in children.iter().enumerate() {
                        for row in rows {
                            let s = row_score(row);
                            min_scores[ci] = min_scores[ci].min(s);
                            max_scores[ci] = max_scores[ci].max(s);
                            l2_sums[ci] += s * s;
                        }
                    }
                    for id in &order {
                        let mut fusion = if method == "max" {
                            f64::NEG_INFINITY
                        } else {
                            0.0
                        };
                        if let (Some(sc), Some(mk)) = (scores.get(id), masks.get(id)) {
                            for ci in 0..num_children {
                                if !mk[ci] {
                                    continue;
                                }
                                let mut s = sc[ci];
                                match normalize.as_str() {
                                    "atan" => s = s.atan() / std::f64::consts::PI + 0.5,
                                    "minmax" => {
                                        s = if max_scores[ci] != min_scores[ci] {
                                            (s - min_scores[ci]) / (max_scores[ci] - min_scores[ci])
                                        } else {
                                            0.0
                                        }
                                    }
                                    "l2" | "l2_norm" => {
                                        let norm = l2_sums[ci].sqrt();
                                        if norm > 0.0 {
                                            s /= norm;
                                        }
                                    }
                                    _ => {}
                                }
                                if !min_heap[ci] {
                                    if normalize == "none" {
                                        s = -s;
                                    } else {
                                        s = 1.0 - s;
                                    }
                                }
                                if method == "max" {
                                    fusion = fusion.max(s);
                                } else {
                                    fusion += weights[ci] * s;
                                }
                            }
                        }
                        let mut values = values_map.get(id).cloned().unwrap_or_default();
                        set_fusion_score(&mut values, columns, fusion, fusion, -fusion);
                        fused.push((*id, fusion, values));
                    }
                }
                fused.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                fused.truncate(topn);
                previous = fused;
            }
        }

        let out: Vec<Vec<Value>> = previous.into_iter().map(|(_, _, v)| v).collect();
        Ok((out, hidden))
    }

    fn fusion_make_values(
        row: &[Value],
        out_positions: &[usize],
        columns: &[String],
        id: i64,
        score: f64,
        sim: f64,
        dist: f64,
    ) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::with_capacity(columns.len());
        for &pos in out_positions {
            out.push(row.get(pos).cloned().unwrap_or(Value::Null));
        }
        for c in columns.iter().filter(|c| crate::is_search_hidden(c)) {
            out.push(match c.as_str() {
                "#_similarity" => Value::Float(sim),
                "#_distance" => Value::Float(dist),
                "#_score" => Value::Float(score),
                "#_row_id" => Value::Int(id),
                _ => Value::Null,
            });
        }
        out
    }

    /// One `FUSION('match_tensor', ...)` stage over `(id, coarse_score, values)`.
    ///
    /// Options (in the params string):
    /// - `column_name`, `search_tensor`, `tensor_data_type`, `match_method` (optional here:
    ///   `MaxSim` / `max_sim` when given; omitted means `MaxSim` for HTTP/PG callers),
    ///   `topn` (default 10).
    /// - `budget_rerank` (bool, default `false`): when `true`, enables budgeted reranking
    ///   inspired by kANNolo's `RerankIndex` instead of scoring every candidate exactly.
    /// - `alpha` (float, default `0.2` when `budget_rerank=true`): relative coarse-score
    ///   threshold against the k-th candidate (`score >= s_k - |s_k| * alpha`); `<= 0` disables.
    /// - `beta` (usize, default `max(topn, 32)` when `budget_rerank=true`): stop reranking after
    ///   `beta` consecutive candidates fail to enter the top-`topn` heap; `0` disables early exit.
    /// - `k_candidates` (usize, default 0 = uncapped beyond upstream): hard cap on the
    ///   coarse-ordered candidate pool before `alpha`/rerank.
    pub(crate) fn run_match_tensor_stage(
        &self,
        table: &str,
        opt: &impl Fn(&str) -> Option<String>,
        candidates: Vec<(i64, f64, Vec<Value>)>,
        columns: &[String],
    ) -> Result<Vec<(i64, f64, Vec<Value>)>> {
        // Thrift/SQL spell `match_method=MaxSim`; HTTP/PG callers omit it and get MaxSim.
        // Reject explicit unsupported values rather than silently running MaxSim.
        if let Some(raw_method) = opt("match_method") {
            let method = raw_method.trim().to_ascii_lowercase();
            if !method.is_empty() && method != "maxsim" && method != "max_sim" {
                return Err(Error::Invalid(
                    "Fusion MatchTensor match_method option is invalid.".into(),
                ));
            }
        }
        let column = opt("column_name").unwrap_or_default();
        let search_tensor = opt("search_tensor").unwrap_or_default();
        let data_type = opt("tensor_data_type").unwrap_or_else(|| "float".into());
        let topn: usize = opt("topn")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(10);
        let budget_rerank = match opt("budget_rerank") {
            None => false,
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                other => {
                    return Err(Error::Invalid(format!(
                        "invalid budget_rerank value '{other}', expected true or false"
                    )));
                }
            },
        };
        let schema = self.table_schema(table)?;
        let types = self.column_types(table)?;
        let col_idx = schema
            .iter()
            .position(|c| *c == column)
            .ok_or_else(|| Error::Invalid(format!("no column '{column}' for match_tensor")))?;
        let type_text = types.get(col_idx).map(String::as_str).unwrap_or("");
        let type_up = type_text.to_ascii_uppercase();
        if !type_up.starts_with("TENSOR") && !type_up.starts_with("MULTIVECTOR") {
            return Err(Error::Invalid(format!(
                "Fusion MatchTensor column_name {column} is not a Tensor or TensorArray column. column type is : {type_text}."
            )));
        }
        let dims = type_dim(type_text);
        if materialization::active() {
            let text = search_tensor.trim();
            let values = text
                .split([',', '[', ']', ' ', '\t', '\n'])
                .filter(|part| !part.is_empty())
                .count();
            materialization::reserve_elements::<(f64, Vec<f64>)>(values)?;
            if dims.is_some_and(|dim| dim > 0) && text.starts_with('[') && !text.starts_with("[[") {
                struct TextLength(usize);
                impl std::fmt::Write for TextLength {
                    fn write_str(&mut self, part: &str) -> std::fmt::Result {
                        self.0 = self.0.saturating_add(part.len());
                        Ok(())
                    }
                }
                use std::fmt::Write;
                let mut rendered = TextLength(2);
                for value in text[1..]
                    .trim_end_matches(']')
                    .split(',')
                    .filter_map(|value| value.trim().parse::<f64>().ok())
                {
                    write!(rendered, "[{value}],").expect("counting a string cannot fail");
                }
                materialization::reserve(rendered.0.saturating_mul(4))?;
                materialization::reserve_elements::<(String, String, f64)>(values)?;
            } else {
                materialization::reserve_elements::<u8>(text.len())?;
            }
        }
        let qtext = match dims {
            Some(d) => reshape_tensor(&search_tensor, d),
            None => search_tensor.clone(),
        };
        let q_f64 = parse_tensor_leaves(&qtext);
        let col_elem = tensor_elem_type(type_text);
        let qry_elem = elem_type_of(&data_type);
        let tensor_array = type_up.starts_with("TENSORARRAY");
        if let Some(width) = dims {
            if width > 0 && q_f64.iter().any(|v| v.len() != width) {
                return Err(Error::Invalid(
                    "Dimension of column and query tensor mismatch!".into(),
                ));
            }
        }

        // Deduplicate by row id, keeping the first occurrence's values and coarse score.
        let mut seen: std::collections::HashSet<i64> = Default::default();
        let mut uniq: Vec<(i64, f64, Vec<Value>)> = Vec::with_capacity(candidates.len());
        materialization::reserve_elements::<(i64, f64, Vec<Value>)>(candidates.len())?;
        for item in candidates {
            if seen.insert(item.0) {
                uniq.push(item);
            }
        }

        let use_fast =
            !tensor_array && col_elem == ElemType::Float32 && dims.is_some_and(|d| d > 0);
        let q_f32: Vec<Vec<f32>> = q_f64
            .iter()
            .map(|v| v.iter().map(|x| quantize_elem(*x, qry_elem)).collect())
            .collect();
        let mut fast_cursor = if use_fast {
            crate::blocks::BlockCursor::new(self, table).ok()
        } else {
            None
        };
        let mut fast_scratch: Vec<(u64, f32)> = Vec::new();
        let mut score_many = |ids: &[i64]| -> Result<HashMap<i64, f64>> {
            if ids.is_empty() {
                return Ok(HashMap::new());
            }
            if use_fast {
                if fast_cursor.is_none() {
                    fast_cursor = Some(crate::blocks::BlockCursor::new(self, table)?);
                }
                let seqs: Vec<u64> = ids.iter().map(|&id| id as u64).collect();
                materialization::reserve_elements::<(u64, f32)>(seqs.len())?;
                fast_scratch.clear();
                fast_cursor.as_mut().unwrap().tensor_scores(
                    col_idx,
                    dims.unwrap_or(0),
                    &q_f32,
                    &seqs,
                    &mut fast_scratch,
                )?;
                let mut out = HashMap::with_capacity(fast_scratch.len());
                for &(id, s) in &fast_scratch {
                    out.insert(id as i64, f64::from(s));
                }
                Ok(out)
            } else {
                let seqs: Vec<u64> = ids.iter().map(|&id| id as u64).collect();
                let pairs = self.fetch_some_rows_with_ids_wanted(table, &seqs, Some(&[col_idx]))?;
                let mut by_id: HashMap<usize, Vec<Value>> = pairs.into_iter().collect();
                let mut out = HashMap::with_capacity(ids.len());
                let query_values: usize = q_f64.iter().map(Vec::len).sum();
                for &id in ids {
                    if let Some(row) = by_id.remove(&(id as usize)) {
                        if let Some(cell_val) = row.get(col_idx) {
                            let cell = match cell_val {
                                Value::Str(s) => std::borrow::Cow::Borrowed(s.as_str()),
                                v => std::borrow::Cow::Owned(v.to_slt_string()),
                            };
                            if materialization::active() {
                                let values = cell.split([',', '[', ']', ' ', '\t', '\n']).count();
                                materialization::reserve_elements::<(f64, [f32; 2])>(values)?;
                                let groups =
                                    cell.bytes().filter(|byte| *byte == b']').count().max(1);
                                materialization::reserve_elements::<(Vec<f64>, Vec<f32>, String)>(
                                    groups,
                                )?;
                                materialization::reserve_elements::<[f32; 2]>(query_values)?;
                                materialization::reserve_elements::<Vec<f32>>(q_f64.len())?;
                                materialization::reserve_elements::<u8>(cell.len())?;
                            }
                            out.insert(
                                id,
                                tensor_score(&q_f64, &cell, col_elem, qry_elem, tensor_array),
                            );
                        }
                    }
                }
                Ok(out)
            }
        };

        let mut values_by_id: HashMap<i64, Vec<Value>> = HashMap::with_capacity(uniq.len());
        for (id, _, values) in &uniq {
            values_by_id.insert(*id, values.clone());
        }
        let build_out = |scored: Vec<(i64, f64)>,
                         values_by_id: &HashMap<i64, Vec<Value>>|
         -> Vec<(i64, f64, Vec<Value>)> {
            let mut out = Vec::with_capacity(scored.len());
            for (id, sc) in scored {
                if let Some(mut values) = values_by_id.get(&id).cloned() {
                    set_fusion_score(&mut values, columns, sc, sc, -sc);
                    out.push((id, sc, values));
                }
            }
            out
        };

        if !budget_rerank {
            // Exact path: score every deduplicated candidate from the tensor column.
            let ids: Vec<i64> = uniq.iter().map(|x| x.0).collect();
            let mut scored: Vec<(i64, f64)> = score_many(&ids)?.into_iter().collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            });
            scored.truncate(topn);
            return Ok(build_out(scored, &values_by_id));
        }

        // Budgeted path: coarse-score order + optional hard cap + alpha relative
        // pruning + beta consecutive non-improving early exit.
        let mut coarse: Vec<(i64, f64)> = uniq.iter().map(|x| (x.0, x.1)).collect();
        coarse.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        if let Some(n) = opt("k_candidates").and_then(|v| v.parse::<usize>().ok()) {
            if n > 0 {
                coarse.truncate(n);
            }
        }
        let alpha: f64 = opt("alpha")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.2);
        let beta: usize = opt("beta")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| topn.max(32));
        let scored = budget_rerank_select(coarse, topn, alpha, beta, score_many)?;
        Ok(build_out(scored, &values_by_id))
    }

    /// Runs a single `MATCH` clause by brute force, returning the matching rows
    /// with hidden `ROW_ID/SIMILARITY/DISTANCE/SCORE` columns.
    /// Lays a search hit's row out the way the plan's scan declares it: the
    /// table columns first (already in `row`, in the scan's order), then
    /// whichever hidden columns the scan names.
    ///
    /// The pruner narrows the scan's column list, so a projection that reads
    /// only `SCORE()` gets a row of one cell - the other hidden values are not
    /// computed at all. `is_sim` says whether `sim` is the score (a similarity)
    /// or `dist` is (`SCORE()` returns the similarity for a similarity metric,
    /// the distance otherwise).
    ///
    /// Cuts a stored row down to the table columns the scan names, in the scan's
    /// order. `fetch_some_rows_with_ids` returns the table's whole row; a
    /// `SEARCH` row is laid out as the pruned scan list, so the unread columns
    /// have to go before the hidden values are appended.
    ///
    /// `schema` is the table's column list, which is the order the stored row is
    /// in.
    fn project_search_row(row: Vec<Value>, columns: &[String], schema: &[String]) -> Vec<Value> {
        let positions: Vec<Option<usize>> = columns
            .iter()
            .filter(|c| !crate::is_search_hidden(c))
            .map(|c| schema.iter().position(|s| s == c))
            .collect();
        if positions.iter().any(Option::is_none) {
            // The row is already in the scan's layout (the caller materialised
            // it that way); leave it.
            return row;
        }
        positions
            .iter()
            .map(|i| row.get(i.expect("checked")).cloned().unwrap_or(Value::Null))
            .collect()
    }

    fn layout_search_row(
        row: &mut Vec<Value>,
        columns: &[String],
        seq: usize,
        sim: f64,
        dist: f64,
        is_sim: bool,
    ) {
        for column in columns.iter().filter(|c| crate::is_search_hidden(c)) {
            match column.as_str() {
                "#_row_id" => row.push(Value::Int(seq as i64)),
                "#_similarity" => row.push(Value::Float(sim)),
                "#_distance" => row.push(Value::Float(dist)),
                "#_score" => row.push(Value::Float(if is_sim { sim } else { dist })),
                _ => {}
            }
        }
    }

    fn materialize_index_hits(
        &self,
        table: &str,
        hits: &[(u64, f32)],
        threshold: Option<f64>,
        columns: &[String],
        schema: &[String],
    ) -> Result<Vec<Vec<Value>>> {
        let kept = || {
            hits.iter()
                .copied()
                .map(|(seq, score)| (seq, f64::from(score)))
                .filter(move |(_, score)| threshold.is_none_or(|min| *score >= min))
        };
        let mut wanted = Vec::new();
        for (seq, _) in kept() {
            materialization::reserve_elements::<u64>(1)?;
            wanted.push(seq);
        }
        materialization::reserve_elements::<(usize, Vec<Value>)>(wanted.len())?;
        let mut by_id: HashMap<usize, Vec<Value>> = self
            .fetch_some_rows_with_ids(table, &wanted)?
            .into_iter()
            .collect();
        let mut out = Vec::new();
        for (seq, score) in kept() {
            let Some(row) = by_id.remove(&(seq as usize)) else {
                continue;
            };
            materialization::reserve_row(&row)?;
            materialization::reserve_elements::<Value>(columns.len())?;
            let mut row = Self::project_search_row(row, columns, schema);
            Self::layout_search_row(&mut row, columns, seq as usize, score, -score, true);
            out.push(row);
        }
        Ok(out)
    }

    pub(crate) async fn run_one_match(
        &self,
        table: &str,
        m: &MatchClause,
        using_index: Option<&str>,
        with_opts: Option<&str>,
        pred: Option<&Expr>,
        columns: &[String],
    ) -> Result<(Vec<Vec<Value>>, Vec<String>)> {
        let hidden: Vec<String> = planner::SEARCH_HIDDEN_NAMES
            .iter()
            .map(|x| x.to_string())
            .collect();
        let is_sparse = m.kind.eq_ignore_ascii_case("SPARSE");
        let is_tensor = m.kind.eq_ignore_ascii_case("TENSOR");
        if m.kind.eq_ignore_ascii_case("TEXT") {
            let out = self
                .search_text_terms(table, m, pred, &hidden, columns)
                .await?;
            return Ok(out);
        }
        if !m.kind.eq_ignore_ascii_case("VECTOR") && !is_sparse && !is_tensor {
            return Ok((Vec::new(), hidden));
        }
        // A trailing index name in `MATCH VECTOR (col, vec, 'float', 'l2', k,
        // 'idx')` must reference an existing index.
        if !is_tensor && !is_sparse {
            if let Some(parser::ExprAst::Literal(parser::Literal::Str(name))) = m.args.get(4) {
                let name = name.trim();
                // A bare identifier is an index hint; anything with `=` is a
                // search option (`threshold=200`).
                //
                // Per table, not `list_indexes()`: the hint names an index on
                // *this* table, and the whole-catalog scan it used to do read
                // every table's records with no cache.
                if !name.is_empty()
                    && !name.contains('=')
                    && !name.contains(';')
                    && !self
                        .storage
                        .catalog
                        .indexes_of_table(&self.qualified_table(table))?
                        .iter()
                        .any(|im| im.name == name)
                {
                    return Err(Error::NotFound(format!("index '{name}'")));
                }
            }
        }
        // `USING INDEX (name)` must reference an existing index on `table`
        if let Some(list) = using_index {
            for name in list
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .split(',')
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
            {
                if !self
                    .storage
                    .catalog
                    .indexes_of_table(&self.qualified_table(table))?
                    .iter()
                    .any(|im| im.name == name)
                {
                    return Err(Error::Invalid(format!("index '{name}' does not exist")));
                }
            }
        }
        let schema = self.table_schema(table)?;
        let types = self.column_types(table)?;
        // §11.3 item 4: the end-to-end latency a sampled query reports.
        let query_started = std::time::Instant::now();
        // The index whose recall monitor decides the search width, set below
        // once the statement has picked an index.
        let mut recall_key: Option<crate::engine::recall::RecallKey> = None;
        // An in-parenthesis `WHERE` filter also prunes candidates before ranking.
        let in_filter = match m.filter.as_ref() {
            Some(p) => Some(planner::predicate_expr(p, &schema)?),
            None => None,
        };
        let col_idx = match match_columns(&m.column)
            .iter()
            .find_map(|c| schema.iter().position(|s| s == c))
        {
            Some(i) => i,
            None => return Ok((Vec::new(), hidden)),
        };
        let decl = types.get(col_idx).map(String::as_str).unwrap_or("");
        if !is_embedding_type(decl) && !is_tensor_type(decl) && !is_sparse_type(decl) {
            return Err(Error::Invalid(format!(
                "syntax: column '{}' is not a vector column",
                m.column
            )));
        }
        // A structured Thrift request carries a vector as numbers
        // (`Literal::Vector`); keep them numeric through the dense path. The
        // string spelling is only materialised for sparse/tensor branches,
        // which still consume the legacy item list.
        let query_array_items: Option<&[String]> = match m.args.first() {
            Some(ExprAst::Literal(Literal::Array(items))) => Some(items.as_slice()),
            _ => None,
        };
        let query_vector_items: Option<&[f64]> = match m.args.first() {
            Some(ExprAst::Literal(Literal::Vector(items))) => Some(items.as_slice()),
            _ => None,
        };
        let query_len = query_array_items
            .map(|items| items.len())
            .or_else(|| query_vector_items.map(|items| items.len()))
            .unwrap_or(0);
        let query_items_storage: Vec<String>;
        let query_items: &[String] = if let Some(items) = query_array_items {
            items
        } else if let Some(items) = query_vector_items {
            if is_sparse || is_tensor {
                query_items_storage = items
                    .iter()
                    .map(|x| crate::engine::state::fmt_float_literal(*x))
                    .collect();
                query_items_storage.as_slice()
            } else {
                &[]
            }
        } else {
            &[]
        };
        // A plain (multi-)vector column only accepts a query vector of its own
        // dimension; a `MULTIVECTOR` compares against each sub-vector.
        if !is_sparse && !is_tensor {
            let decl = types.get(col_idx).map(String::as_str).unwrap_or("");
            let is_multi = decl.to_ascii_uppercase().starts_with("MULTIVECTOR");
            if !is_multi {
                if let Some(d) = type_dim(decl) {
                    // A bit vector accepts either one bit per item or a packed
                    // form with eight bits per item.
                    let bit_col = tensor_elem_type(decl) == ElemType::Bit;
                    let n = query_len;
                    let ok = n != 0 && (n == d || (bit_col && n * 8 == d));
                    if !ok {
                        return Err(Error::Invalid(format!(
                            "query embedding has {} dimensions, but column '{}' expects {}",
                            n, m.column, d
                        )));
                    }
                }
            }
        }
        // A VECTOR column only accepts a query of its own element type; a bit
        // column also accepts a float query (the bits are read as 0/1). A
        // tensor query is cast to the stored element type, so it is exempt.
        if !is_sparse && !is_tensor {
            let col_elem = tensor_elem_type(decl);
            let q_elem = elem_type_of_optional(m.args.get(1)).unwrap_or(ElemType::Float32);
            let ok = if col_elem == ElemType::Bit {
                matches!(q_elem, ElemType::Bit | ElemType::Float32)
            } else {
                q_elem == col_elem
            };
            if !ok {
                return Err(Error::Invalid(
                    "query element type does not match the column's".into(),
                ));
            }
        }
        let metric = arg_str(m.args.get(if is_sparse { 1 } else { 2 }))
            .unwrap_or_else(|| if is_sparse { "ip".into() } else { "l2".into() })
            .to_ascii_lowercase();
        // A zero-dimension sparse column cannot be searched.
        if is_sparse {
            let up = decl.to_ascii_uppercase();
            if up.contains(", 0)") || up.contains(",0)") {
                return Err(Error::Invalid(format!(
                    "invalid sparse dimension for column '{}'",
                    m.column
                )));
            }
        }
        // Sparse vectors only support inner product.
        if is_sparse && metric != "ip" {
            return Err(Error::Invalid(format!(
                "invalid distance type '{metric}' for a sparse column"
            )));
        }
        // A `MATCH VECTOR` names the query element type; an unknown one is an
        // error (the reference reports `INVALID_EMBEDDING_DATA_TYPE`).
        if !is_tensor && !is_sparse {
            if let Some(s) = arg_str(m.args.get(1)) {
                if elem_type_named(&s).is_none() {
                    return Err(Error::Invalid(format!("invalid embedding data type '{s}'")));
                }
            }
        }
        // `hamming` is defined on bit vectors only.
        if metric == "hamming" && tensor_elem_type(decl) != ElemType::Bit {
            return Err(Error::Invalid(
                "not supported: hamming distance requires a bit vector".into(),
            ));
        }
        let topn = if is_tensor {
            // topn lives in the trailing parameter string; the default is 10.
            // The reference multiplies it by 100 into a u32, so anything
            // above `u32::MAX / 100` would wrap; it is rejected.
            let raw = arg_str(m.args.get(3)).unwrap_or_default();
            let value = raw
                .split(';')
                .filter_map(|part| {
                    let (k, v) = part.split_once('=')?;
                    k.trim().eq_ignore_ascii_case("topn").then_some(v.trim())
                })
                .next_back();
            // The SDK sends the count positionally; `WITH (topn=…)` is the
            // option spelling. Default 10.
            let bare = raw.trim();
            match value {
                None => match bare.parse::<i64>() {
                    Ok(n) if n > 0 => n as usize,
                    _ => 10,
                },
                Some(v) => match v.parse::<i64>() {
                    Ok(n) if n > 0 && n <= i64::from(u32::MAX / 100) => n as usize,
                    Ok(_) => {
                        return Err(Error::Invalid(
                            "invalid parameter: topn must be a positive integer".into(),
                        ))
                    }
                    Err(_) => {
                        return Err(Error::Invalid(
                            "invalid parameter: topn must be a positive integer".into(),
                        ))
                    }
                },
            }
        } else {
            let n = m.args.iter().rev().find_map(arg_int).unwrap_or(10);
            if n <= 0 {
                return Err(Error::Invalid(
                    "invalid parameter: topn must be a positive integer".into(),
                ));
            }
            n as usize
        };
        // `MATCH VECTOR` carries its options after `topn`; `SPARSE`/`TENSOR`
        // carry them in the last argument (the reference's `opt_params` list).
        // The SQL form may omit `topn`, in which case the options are the final
        // string — a bare `'ip'` has no `=` and is not an option bag.
        let params_idx = if is_tensor || is_sparse { 3 } else { 4 };
        let params = arg_str(m.args.get(params_idx)).unwrap_or_else(|| {
            if is_tensor || is_sparse {
                m.args
                    .iter()
                    .rev()
                    .find_map(|arg| match arg {
                        ExprAst::Literal(Literal::Str(s)) if s.contains('=') => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            }
        });
        // `MATCH SPARSE` accepts exactly the names `ExpressionBinder::BuildSearchExpr`
        // allows (`expression_binder_impl.cpp:1140-1146`): `alpha`, `beta`,
        // `tail`, `threshold`. `index_name` / `ignore_index` are consumed by the
        // service layer and `filter` is a separate field, so the port's string
        // transport may carry them too. Note `tail` is accepted and **ignored**
        // by the reference — `BMPUtil::ParseBmpSearchOptions` only reads
        // `use_tail`, which never gets past the binder.
        let sparse_known = |key: &str| {
            matches!(
                key,
                // The reference's `opt_params` names.
                "alpha"
                    | "beta"
                    | "tail"
                    | "threshold"
                    // Consumed by its service layer / separate fields.
                    | "index_name"
                    | "ignore_index"
                    | "filter"
                    // The port's SQL form may carry `topn` in the option bag
                    // (`MATCH SPARSE (col, vec, 'ip', 'topn=5;alpha=0.5')`); the
                    // reference takes it as the positional 4th argument.
                    | "topn"
            )
        };
        let sources: Vec<&str> = if is_sparse {
            [Some(params.as_str()), with_opts]
                .into_iter()
                .flatten()
                .collect()
        } else {
            vec![params.as_str()]
        };
        for source in sources {
            for part in source.split(';').filter(|p| !p.trim().is_empty()) {
                let key = part
                    .split('=')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                if is_sparse {
                    if !sparse_known(&key) {
                        return Err(Error::Syntax(format!(
                            "Unsupported optional parameter: {key}"
                        )));
                    }
                    continue;
                }
                let known = matches!(
                    key.as_str(),
                    "topn"
                        | "block_max"
                        | "threshold"
                        | "ef"
                        | "ef_search"
                        | "nprobe"
                        | "io_limit"
                        | "distance"
                        | "similarity"
                        | "alpha"
                        | "beta"
                        // `BMPUtil::ParseBmpSearchOptions`'s tail switch.
                        | "use_tail"
                        // index hints the SDK passes through; the planner picks the
                        // index itself, so they are accepted and ignored.
                        | "index_name"
                        | "ignore_index"
                        | "index_type"
                        // `MATCH TEXT`/`MATCH SPARSE` carry a per-search filter.
                        | "filter"
                        // `ParseMatchTensorExpr`'s EMVB pruning thresholds; the
                        // port's EMVB search scores candidates exactly and does
                        // not prune on them yet.
                        | "emvb_threshold_first"
                        | "emvb_threshold_final"
                        // `plaid_search_options` reads these four; an override
                        // the reference would reject keeps the default, so they
                        // have to reach it instead of failing here.
                        | "plaid_n_ivf_probe"
                        | "plaid_centroid_score_threshold"
                        | "plaid_n_doc_to_score"
                        | "plaid_n_full_scores"
                        // rust_engine-only PLAID Gather coarse-scoring options (C++ planner does not accept them).
                        | "plaid_gather"
                        | "plaid_gather_pool"
                        | "plaid_gather_alpha"
                );
                if !known {
                    return Err(Error::Invalid(format!(
                        "invalid parameter: unknown option '{key}'"
                    )));
                }
            }
        }
        // `index_name=…` selects a specific index; naming one that does not
        // exist is an error, and combining it with `ignore_index=true` is
        // contradictory.
        let option_value = |name: &str| {
            params.split(';').find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
        };
        if option_value("index_name").is_some()
            && option_value("ignore_index")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
        {
            return Err(Error::Invalid(
                "syntax: cannot combine index_name with ignore_index".into(),
            ));
        }
        if let Some(want) = option_value("index_name") {
            let exists = self.storage.catalog.index_by_name(table, &want)?.is_some();
            if !exists {
                return Err(Error::NotFound(format!("index '{want}'")));
            }
        }
        // C++ `KnnScanSharedData` / `KnnSearchOption`: one object for the
        // `WITH` and legacy option strings.
        let knn_opts = knn_scan::KnnScanOptions::parse(with_opts, &params);
        let threshold = knn_opts.threshold;
        // `filter=…` narrows the candidates of this search (the SDK passes the
        // same expression it would put in WHERE).
        let search_filter = match option_value("filter") {
            Some(f) if !f.is_empty() => {
                let p = parse_filter_predicate(&f)?;
                Some(planner::predicate_expr(&p, &self.table_schema(table)?)?)
            }
            _ => None,
        };
        // A per-search `filter=` and an outer WHERE are mutually exclusive (the
        // reference rejects the combination).
        if search_filter.is_some() && pred.is_some() {
            return Err(Error::Invalid(
                "cannot have both a filter option and a where clause".into(),
            ));
        }
        for filter in [pred, in_filter.as_ref(), search_filter.as_ref()]
            .into_iter()
            .flatten()
        {
            self.validate_fulltext_filter_indexes(table, filter)?;
        }
        // Multi-vector: answer from the write-time index (sealed chunks + the
        // memory tail) when no predicate needs the other columns. The index
        // covers every live row, so this path does not scan the table.
        // A `filter=` option or an in-parenthesis `WHERE` narrows the candidates
        // before ranking; the reference bakes it into the search bitmask
        // (`CalculateFilterBitmask`) instead of scanning, so the index answers it
        // here too. The outer `WHERE` still takes the scan path: it may hold
        // constructs this evaluator does not model.
        if is_tensor && pred.is_none() {
            let decl_up = types
                .get(col_idx)
                .map(|t| t.to_ascii_uppercase())
                .unwrap_or_default();
            let column = match_columns(&m.column)
                .first()
                .cloned()
                .unwrap_or_default();
            let ann_indexed = self.tensor_has_ann_index(table, &column);
            if (decl_up.starts_with("MULTIVECTOR") || ann_indexed)
                && tensor_elem_type(&decl_up) != ElemType::Bit
            {
                if let Some(dims) = type_dim(&decl_up) {
                    if let Some(query) = query_multivector_rows(query_items, dims)? {
                        // **Only the registered memory index**, which is what
                        // holds this process's mapped chunks plus its unsealed
                        // tail. A query does not load one: the chunks are
                        // mapped and the tail is filled at open
                        // (`recover_mem_index`) and after a write
                        // (`apply_index_batch`). No index registered means no
                        // answer from it, and the reference's `PlanWithIndex`
                        // does the same - it leaves the index out and the scan
                        // reads the blocks.
                        let index = self
                            .multivector_index_id(table, &column)
                            .and_then(|id| self.cached_multivector_index(table, id));
                        // Does the index hold anything to answer from? A PLAID
                        // index below its build threshold holds no document at
                        // all - the reference's `PlaidIndexInMem::SearchWithBitmask`
                        // returns its row range for the caller to score from the
                        // column, and the operator does exactly that. Falling
                        // through to the exact scan below is that path; without
                        // it a small column whose index never got enough
                        // embeddings answered nothing.
                        let usable = index
                            .as_ref()
                            .and_then(|index| {
                                index.read().ok().map(|guard| {
                                    guard.plaid.is_some()
                                        || !guard.plaid_chunks.is_empty()
                                        || !guard.tail.is_empty()
                                        || !guard.sealed.is_empty()
                                })
                            })
                            .unwrap_or(false);
                        if let Some(index) = index.filter(|_| usable) {
                            let dead = self.tombstone_set(table)?;
                            let mut rank = |seqs: &[u64]| {
                                let scores = self.tensor_scores(table, &column, dims, &query, seqs);
                                materialization::check_active()?;
                                Ok(scores.unwrap_or_default())
                            };
                            let plaid_options = crate::engine::state::plaid_search_options(
                                |key| option_value(key),
                                topn,
                            );
                            let filters: Vec<&Expr> = [in_filter.as_ref(), search_filter.as_ref()]
                                .into_iter()
                                .flatten()
                                .collect();
                            let allowed: Option<std::collections::HashSet<u64>> =
                                if filters.is_empty() {
                                    None
                                } else {
                                    Some(self.filter_row_ids(table, &filters).await?)
                                };
                            let hits = index.read().unwrap().search(
                                &query,
                                topn.max(1),
                                &dead,
                                Some(&mut rank),
                                &plaid_options,
                                allowed.as_ref(),
                            )?;
                            let out = self.materialize_index_hits(
                                table, &hits, threshold, columns, &schema,
                            )?;
                            return Ok((out, hidden));
                        }
                    }
                }
            }
        }

        // Multi-vector: answer from the write-time EMVB index (sealed chunks
        // plus the memory tail) when no predicate needs the other columns.
        // C++: `PhysicalMatchTensorScan` over `EMVBIndexInMem`/segment readers.
        if is_tensor
            && types
                .get(col_idx)
                .map(|t| t.to_ascii_uppercase().starts_with("MULTIVECTOR"))
                .unwrap_or(false)
            && pred.is_none()
        {
            let dims = types.get(col_idx).and_then(|t| type_dim(t));
            if let Some(dims) = dims.filter(|d| *d > 0) {
                if let Some(query) = query_multivector_rows(query_items, dims)? {
                    let column = match_columns(&m.column)
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    let tkey = self.table_key(table);
                    let index_id = self.multivector_index_id(table, &column);
                    let index = index_id.and_then(|id| {
                        self.tables
                            .lock()
                            .unwrap()
                            .get(&tkey)
                            .and_then(|e| e.mv.get(&id))
                            .cloned()
                    });
                    let usable = index
                        .as_ref()
                        .and_then(|index| {
                            index.read().ok().map(|guard| {
                                guard.plaid.is_some()
                                    || !guard.plaid_chunks.is_empty()
                                    || !guard.tail.is_empty()
                                    || !guard.sealed.is_empty()
                                    || guard.smve.is_some()
                            })
                        })
                        .unwrap_or(false);
                    if let Some(index) = index.filter(|_| usable) {
                        let dead = self.tombstone_set(table)?;
                        // The index names the candidates; their score is the
                        // column's. One batch per query, so the blocks are
                        // mapped once instead of once per candidate.
                        let mut rank = |seqs: &[u64]| {
                            let scores = self.tensor_scores(table, &column, dims, &query, seqs);
                            materialization::check_active()?;
                            Ok(scores.unwrap_or_default())
                        };
                        let plaid_options = crate::engine::state::plaid_search_options(
                            |key| option_value(key),
                            topn,
                        );
                        let filters: Vec<&Expr> = [in_filter.as_ref(), search_filter.as_ref()]
                            .into_iter()
                            .flatten()
                            .collect();
                        let allowed: Option<std::collections::HashSet<u64>> = if filters.is_empty()
                        {
                            None
                        } else {
                            Some(self.filter_row_ids(table, &filters).await?)
                        };
                        let hits = index.read().unwrap().search(
                            &query,
                            topn.max(1),
                            &dead,
                            Some(&mut rank),
                            &plaid_options,
                            allowed.as_ref(),
                        )?;
                        let out =
                            self.materialize_index_hits(table, &hits, threshold, columns, &schema)?;
                        return Ok((out, hidden));
                    }
                }
            }
        }

        // Rows come from whichever consumer needs them: an index answers with a
        // candidate set and only those rows are decoded; the exact scan needs
        // the table. `rows` therefore starts empty and is filled once the
        // candidate set is known.
        let has_filter = pred.is_some() || in_filter.is_some() || search_filter.is_some();
        let mut rows: Vec<(usize, Vec<Value>)> = Vec::new();
        // The predicates a scored row must pass. Defined here rather than next
        // to the scan because the streamed rerank below scores one batch at a
        // time, before that scan exists.
        let raw_keep = |row: &[Value]| {
            pred.is_none_or(|p| p.eval_predicate(row))
                && in_filter.as_ref().is_none_or(|p| p.eval_predicate(row))
                && search_filter.as_ref().is_none_or(|p| p.eval_predicate(row))
        };
        // The cache path scores from `score_cache` and never touches `rows`.
        // A `bit` sparse column scores and renders as an integer.
        let bit_sparse = is_sparse && types.get(col_idx).map(|t| is_bit_type(t)).unwrap_or(false);
        // The rows the statement's predicates admit, as a row-id set.
        //
        // This is the reference's `CommonQueryFilter` bitmask built the cheap
        // way: only the columns the predicate names are decoded, so a filter on
        // `id` never reads the embedding or the text column. `None` means the
        // shapes are not columnar-evaluable (LIKE, IN, a function, a column
        // compared to a column), and then a filtered query keeps the exact scan
        // - an index whose candidates the mask cannot prune would answer a short
        // top-k (`docs/SPANN_DESIGN.md` §12.5).
        //
        // The tombstones are part of this mask even when there is no predicate:
        // the reference folds them into `filter_result_` unconditionally
        // (`common_query_filter_impl.cpp:234-241`), which is why an index with
        // no filter still hides a deleted row instead of returning it. Skipping
        // that here is what made a mostly-deleted table answer a short - or
        // empty - top-k: the beam and the candidate pool were sized for
        // `topn`, and every row they reached had been deleted.
        let (tombstones, tombstones_ok) = match self.tombstone_set_at(table, crate::read_ts()) {
            Ok(dead) => (Some(dead), true),
            Err(_) => (None, false),
        };
        let allowed: Option<Arc<common::RowMask>> = match (has_filter, &tombstones) {
            (true, Some(dead)) => {
                let filters: Vec<&Expr> = pred
                    .into_iter()
                    .chain(in_filter.as_ref())
                    .chain(search_filter.as_ref())
                    .collect();
                // The analyzer maps, read fallibly before the mask: the error
                // the mask would return is not one the exact scan below can
                // answer, since it matches `filter_fulltext` on the words as
                // written. With a vector index, a failed read then answered
                // rows the full-text index does not hold.
                if filters
                    .iter()
                    .any(|f| crate::engine::state::fulltext_column(f).is_some())
                {
                    self.try_hydrate_analyzers(table)?;
                }
                match self.columnar_mask_rows(table, &filters).await {
                    Ok(mask) => mask.map(|mask| {
                        if dead.is_empty() {
                            mask
                        } else {
                            Arc::new((*mask).clone().with_excluded(Some((**dead).clone())))
                        }
                    }),
                    // The filter names an index the engine cannot answer from;
                    // there is no row set to hand the search.
                    Err(_) => None,
                }
            }
            (true, None) => None,
            (false, Some(dead)) if !dead.is_empty() => Some(Arc::new(
                common::RowMask::all_true().with_excluded(Some((**dead).clone())),
            )),
            (false, _) => None,
        };
        // An empty filter can match no row; return before index probing or the
        // exact scan decodes every row only to reject it.
        if allowed.as_ref().is_some_and(|mask| mask.is_empty()) {
            return Ok((Vec::new(), hidden));
        }
        // When `allowed` exists, every row path below prefilters its rows by
        // the mask, which already carries the index-aware full-text semantics
        // (thresholds, named analyzers, literal runs). Keep then must not
        // re-evaluate `filter_fulltext` through the raw tokenizer fallback.
        let keep = |row: &[Value]| {
            if has_filter && allowed.is_some() {
                return true;
            }
            raw_keep(row)
        };
        let filter_allowed_rows = |rows: &mut Vec<(usize, Vec<Value>)>| {
            if has_filter {
                if let Some(mask) = &allowed {
                    rows.retain(|(seq, _)| mask.contains(*seq as u64));
                }
            }
        };
        // Sparse: answer from the write-time BMP index when there is no
        // filter or `allowed` covers every predicate (C++ `BMPAlgBase::SearchKnn`
        // with `BitmaskFilter`).
        if is_sparse && !bit_sparse && (!has_filter || allowed.is_some()) {
            let width = sparse_idx_width(types.get(col_idx).map(String::as_str).unwrap_or(""));
            materialization::reserve_elements::<(usize, f64)>(query_items.len())?;
            materialization::reserve_elements::<(i32, f32)>(query_items.len())?;
            let qv: Vec<(i32, f32)> = parse_sparse(query_items)
                .into_iter()
                .map(|(i, v)| (i as i32, v as f32))
                .collect();
            if !qv.is_empty() {
                let column = match_columns(&m.column)
                    .first()
                    .cloned()
                    .unwrap_or_default();
                let pg_engine = materialization::active()
                    .then(|| self.engine_handle())
                    .flatten();
                let index = if let Some(engine) = pg_engine {
                    let table = table.to_owned();
                    // PG lookups only admit an existing reader. The blocking
                    // job resolves its catalog metadata and never rebuilds it.
                    crate::scheduler()
                        .spawn_blocking(move || engine.sparse_index_for(&table, &column, width))
                        .await
                } else {
                    self.sparse_index_for(table, &column, width)
                }
                .ok();
                if let Some(index) = index {
                    let empty_dead = common::RowBitmap::new();
                    let dead = tombstones.as_deref().unwrap_or(&empty_dead);
                    let bmp_options = parse_bmp_search_options(with_opts, &params);
                    let hits = index.read().unwrap().search(
                        &qv,
                        topn.max(1),
                        dead,
                        bmp_options,
                        allowed.as_deref(),
                    )?;
                    let out =
                        self.materialize_index_hits(table, &hits, threshold, columns, &schema)?;
                    return Ok((out, hidden));
                }
            }
        }
        // Walk a persisted HNSW graph instead of every row when one is loaded
        // for this column (plan #70). The candidates are still scored exactly
        // below, so the ranking equals the exhaustive scan whenever the graph
        // yields the whole top-`k` — `k` is generous and capped by the row
        // count, which fully covers a small table.
        // The query as `f32`, parsed **once**. The probe, the exact rescoring of
        // its candidates and the exact scan all want the numbers, and each used
        // to parse the literal again - at 1536d that is ~27 us a time.
        let query_f32: Vec<f32> = if let Some(values) = query_vector_items {
            values.iter().map(|x| *x as f32).collect()
        } else {
            query_items
                .iter()
                .filter_map(|x| x.parse::<f32>().ok())
                .collect()
        };
        // An `async` block: the probe awaits its spann fan-out. Everything it
        // touches before the first `await` is synchronous, so the readers'
        // locks are released before the future can be parked (§7.6).
        enum VectorProbe {
            None,
            Scored(Vec<(usize, f64, f64)>),
            Candidates(std::collections::HashSet<usize>),
        }
        let vector_probe = (async {
            if is_sparse || is_tensor {
                return VectorProbe::None;
            }
            let col_name = match match_columns(&m.column).first() {
                Some(name) => name.clone(),
                None => return VectorProbe::None,
            };
            let col_type = match types.get(col_idx) {
                Some(t) => t.to_ascii_uppercase(),
                None => return VectorProbe::None,
            };
            if col_type.starts_with("MULTIVECTOR") || is_bit_type(&col_type) {
                return VectorProbe::None; // a single-vector index
            }
            let qv = &query_f32;
            if qv.is_empty() {
                return VectorProbe::None;
            }
            // A filtered query whose predicate the columnar evaluator does not
            // cover has no mask to push down; the index would then return rows
            // the filter rejects and the top-k could come out short.
            if has_filter && allowed.is_none() {
                return VectorProbe::None;
            }
            // The index this scan reads: the one the statement named, else the
            // column's first HNSW/IVF/SPANN index.
            let meta = self
                .storage
                .catalog
                .indexes_of_table(&self.qualified_table(table))
                .unwrap_or_default()
                .into_iter()
                .find(|im| {
                    im.column == col_name
                        && (im.index_type.eq_ignore_ascii_case("HNSW")
                            || im.index_type.eq_ignore_ascii_case("IVF")
                            || im.index_type.eq_ignore_ascii_case("SPANN"))
                });
            let index_id = meta.as_ref().map(|im| im.id);
            // §11.3 items 4/5: the monitor's beam is the search width, and a
            // `WITH (recall_target = …)` on this statement overrides its target.
            let beam = index_id.map(|id| {
                // §15 writes `WITH (nprobe = 32)` for spann, and the SDK sends
                // `nprobe` to every index type; for spann it *is* the search
                // width (the number of partitions probed per level), so it is
                // honoured as the same override `beam` is - only for spann, where
                // the two words mean one thing.
                let width_override = knn_opts.beam.or_else(|| {
                    let spann = meta
                        .as_ref()
                        .is_some_and(|im| im.index_type.eq_ignore_ascii_case("SPANN"));
                    if spann {
                        knn_opts.nprobe.filter(|n| *n > 0)
                    } else {
                        None
                    }
                });
                let base = meta
                    .as_ref()
                    .and_then(|im| {
                        im.options
                            .iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case("beam"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                    })
                    // The statement path defaults to the reference's *search*
                    // width (32), not the index's build beam (8): the two are
                    // different knobs in Cockroach
                    // (`vector_search_beam_size` vs `IndexOptions.BaseBeamSize`).
                    .unwrap_or(crate::spann_mem::DEFAULT_SEARCH_BEAM);
                // A monitor belongs to one table's index: the id alone is unique only
                // within the table, and a shared monitor handed a second table the
                // first one's target, latency budget and width.
                let monitor_key = (self.table_key(table), id);
                let mut monitors = self.context.recall.lock().unwrap();
                let monitor = monitors
                    .entry(monitor_key.clone())
                    .or_insert_with(|| RecallMonitor::new(base));
                if let Some(target) = knn_opts.recall_target {
                    monitor.set_target(target);
                }
                if let Some(budget) = knn_opts.latency_budget_ms {
                    monitor.set_budget(budget);
                }
                recall_key = Some(monitor_key);
                // `WITH (beam = …)` is a hard override (§11.3 item 5): the
                // monitor still learns from the query, it just does not set the
                // width for it.
                //
                // `adaptive_beam = false` on a spann index is the same override
                // as a DDL-level policy (§15's example): the monitor keeps
                // sampling - that is what `SHOW INDEX`'s recall estimate needs -
                // but the width stays the index's own. Index types that have no
                // such option keep the monitor's width.
                // SPANN defaults to the shape-derived width (`leaf_share`)
                // below; `adaptive_beam = true` explicitly lets the recall
                // monitor widen it further (the `Options` default is false,
                // and a `WITH (beam = …)` override skips both). Other index
                // kinds keep the monitor's width as their beam.
                let is_spann = meta
                    .as_ref()
                    .is_some_and(|im| im.index_type.eq_ignore_ascii_case("SPANN"));
                let spann_adaptive = is_spann
                    && meta.as_ref().is_some_and(|im| {
                        im.options.iter().any(|(key, value)| {
                            key.eq_ignore_ascii_case("adaptive_beam")
                                && value.trim().eq_ignore_ascii_case("true")
                        })
                    });
                let adaptive = !is_spann || spann_adaptive;
                // The width also has to follow the tree's shape.
                //
                // CockroachDB's C-SPANN keeps `BaseBeamSize` an absolute count of
                // partitions per level (32, halved per level up to the root) and
                // leaves recall to a deployment-level figure; its adaptive z-score
                // pass is off for ordinary SQL queries. An absolute count works
                // there because their partition size is a build-wide constant in
                // practice. Ours is capped by `max_partition_size`, so the leaf
                // count grows with the table and a fixed 32 probes a *shrinking
                // share* of the leaves:
                //
                //   961 leaves (40k x 1536d):   32 = 3.3% -> recall@10 0.973
                //   4033 leaves (200k x 1536d):  32 = 0.79% -> 0.918
                //   4033 leaves (200k x 1536d): 121 = 3.0% -> 0.948
                //
                // So the width is the base raised to `LEAF_SHARE` percent of the
                // leaves, capped at `LEAF_SHARE_CAP` to bound the probe: a share of
                // the table is O(rows), and past the cap recall decays with size
                // again - `WITH (beam = …)` / `nprobe` still name an exact width.
                let partitions = {
                    let tables = self.tables.lock().unwrap();
                    tables
                        .get(&self.table_key(table))
                        .and_then(|entry| entry.spann.get(&id))
                        .map(|handle| handle.shape().0)
                        .unwrap_or(0)
                };
                let leaf_share = (partitions * crate::spann_mem::LEAF_SHARE)
                    .div_ceil(100)
                    .clamp(base, crate::spann_mem::LEAF_SHARE_CAP.max(base));
                width_override.unwrap_or_else(|| {
                    let shape_width = if is_spann { leaf_share } else { base };
                    if adaptive {
                        monitor.beam().max(shape_width)
                    } else {
                        shape_width
                    }
                })
            });
            // How many rows the graph has to cover for its answer to be
            // complete. The cache knows it when it is warm; otherwise it is the
            // count the write paths publish. Without either, the coverage test
            // cannot be made and the exact scan runs - which is what
            // `Some(usize)` here avoids (an indexed query must never fall back
            // to the table just because nothing was cached yet).
            let live_count = index_id.and_then(|_| {
                // The count the write paths publish; without one the first
                // query walks the block versions (bounded, done once per
                // table) rather than guessing at the coverage.
                //
                // The guard must be dropped **before** `row_count` runs: it
                // locks `tables` itself, and a temporary `MutexGuard` in this
                // chain would live to the end of the statement - a
                // self-deadlock on a non-reentrant lock.
                let published = self
                    .tables
                    .lock()
                    .unwrap()
                    .get(&self.table_key(table))
                    .and_then(|e| e.live_rows);
                published
                    .or_else(|| self.row_count(table).ok())
                    .filter(|rows| *rows > 0)
            });
            // `candidates ∪ uncovered`: the rows the index can win plus the rows
            // it does not cover (`§9.7`). Both are scored exactly, so a partly
            // covered table costs the uncovered rows instead of every row.
            let elem_is_f32 = crate::blocks::embedding_shape(&col_type)
                .is_some_and(|(dim, element_type)| dim == query_f32.len() && element_type == 6);
            let probe = self
                .knn_candidates(&knn_scan::KnnCandidateScan {
                    table,
                    index_id,
                    query: qv,
                    rows: &rows,
                    live_rows: None,
                    live_count,
                    topn,
                    metric: &metric,
                    options: &knn_opts,
                    allowed: allowed.as_deref(),
                    beam,
                    elem_is_f32,
                })
                .await;
            let read_ts = crate::read_ts();
            let no_newer_commit = read_ts == u64::MAX || self.txn.current_ts() < read_ts;
            match probe {
                Some(probe)
                    // When `has_filter` is true, `allowed` is `Some` (guarded above) and
                    // `probe.scored` is only populated when `uncovered` is empty, so every
                    // hit was already admitted by `allowed` inside the index search.
                    if (!has_filter || allowed.is_some())
                        && tombstones_ok
                        && no_newer_commit
                        && probe.scored.is_some()
                        && crate::blocks::embedding_shape(&col_type).is_some_and(
                            |(dim, element_type)| dim == query_f32.len() && element_type == 6,
                        ) =>
                {
                    VectorProbe::Scored(probe.scored.unwrap_or_default())
                }
                Some(probe) => match probe.into_rows() {
                    Ok(rows) => VectorProbe::Candidates(rows),
                    Err(_) => VectorProbe::None,
                },
                None => VectorProbe::None,
            }
        })
        .await;
        materialization::check_active()?;
        let (pre_scored, vector_candidates) = match vector_probe {
            VectorProbe::None => (None, None),
            VectorProbe::Scored(scored) => (Some(scored), None),
            VectorProbe::Candidates(cands) => (None, Some(cands)),
        };
        // An index answered: its candidates carry the vectors to score, so the
        // column is never read whole. Without one the exact scan wants the
        // parsed column, and building the cache is what makes a repeated exact
        // query cheap.
        // The scan's own metadata, needed by the streamed per-batch scans below.
        let column_decl = types
            .get(col_idx)
            .map(|t| t.to_ascii_uppercase())
            .unwrap_or_default();
        let query_elem_arg = arg_str(m.args.get(1));
        // A dense candidate list is decoded and scored **one batch at a time**.
        //
        // The rerank pool is sized by the beam (hundreds of rows at 1 bit), and
        // holding every decoded row at once is precisely the memory spann
        // exists to save: 812 rows × 1536d × 4 B is 5 MB per concurrent query,
        // plus the block pages they pull into the page cache. Each batch is
        // reduced to its own top-n - a superset of the global top-n within that
        // batch - so the union stays exact while the peak is O(batch · dim).
        let mut streamed: Option<Vec<(usize, f64, f64)>> = None;
        // 64 rows: one batch is ~400 KB at 1536d, small enough that the
        // per-query working set stops mattering next to the index itself.
        const RERANK_BATCH: usize = 64;
        // The candidate set is known: decode only the rows it kept, or the whole
        // table when no index answered. There is no vector cache to consult -
        // the mapped blocks are the cache (the pages stay in the OS page cache
        // and the mapping is shared), and a heap copy of the column would only
        // duplicate what the mapping already hands out.
        {
            // No index answered: there is no candidate list to decode, and
            // materializing the table (a full-width `Vec<Value>` per row) is
            // exactly the allocation the old cache made. Score the visible
            // vectors one batch at a time and keep each batch's top-n; the
            // output rows are fetched afterwards, for the final hits only.
            // Sparse and tensor scans still take the whole column: their scores
            // are built from it before ranking (the BMP index and MaxSim read
            // `rows`).
            rows = if let Some(pre) = pre_scored {
                streamed = Some(pre);
                Vec::new()
            } else {
                match &vector_candidates {
                    // The fast path: a dense embedding whose declared shape matches
                    // the query (including filtered probes, since both index hits and
                    // `uncovered_rows` already passed `allowed`). The row is decoded as
                    // `f32` out of its block (`BlockCursor::vectors`) instead of being
                    // rendered into the text form and parsed back - on 1536d that round
                    // trip was ~240 us of rendering plus ~27 us of parsing per candidate,
                    // which made the pool the entire query (`spann_query_profile_1536d`).
                    Some(cands)
                        if !cands.is_empty()
                        && (!has_filter || allowed.is_some())
                        && !is_sparse
                        && !is_tensor
                        // `f32` only: `cursor.vectors` below decodes the block
                        // as `f32`, so an integer or double column has to take
                        // the row path.
                        && crate::blocks::embedding_shape(&column_decl)
                            .is_some_and(|(dim, element_type)| {
                                dim == query_f32.len() && element_type == 6
                            }) =>
                    {
                        let (dim, element_type) =
                            crate::blocks::embedding_shape(&column_decl).expect("guard checked it");
                        materialization::reserve_elements::<u64>(cands.len())?;
                        materialization::reserve_elements::<(usize, f64, f64)>(cands.len())?;
                        let mut ids: Vec<u64> = cands
                            .iter()
                            .map(|seq| *seq as u64)
                            .filter(|seq| allowed.as_ref().is_none_or(|mask| mask.contains(*seq)))
                            .collect();
                        ids.sort_unstable();
                        let mut merged: Vec<(usize, f64, f64)> = Vec::with_capacity(ids.len());
                        let mut cursor = self.block_cursor(table)?;
                        for chunk in ids.chunks(RERANK_BATCH) {
                            materialization::reserve_elements::<f32>(
                                chunk.len().saturating_mul(dim),
                            )?;
                            for (seq, stored) in
                                cursor.vectors(col_idx, dim, element_type, chunk)?
                            {
                                let (sim, dist) =
                                    crate::vector_score_f32(&query_f32, &stored, &metric);
                                merged.push((seq, sim, dist));
                            }
                        }
                        streamed = Some(merged);
                        Vec::new()
                    }
                    Some(cands) if !cands.is_empty() && !is_sparse && !is_tensor => {
                        materialization::reserve_elements::<u64>(cands.len())?;
                        let mut ids: Vec<u64> = cands.iter().map(|seq| *seq as u64).collect();
                        ids.sort_unstable();
                        let none: HashMap<usize, f64> = HashMap::new();
                        let mut merged: Vec<(usize, f64, f64)> = Vec::new();
                        for chunk in ids.chunks(RERANK_BATCH) {
                            let mut got = self.fetch_some_rows_with_ids(table, chunk)?;
                            filter_allowed_rows(&mut got);
                            if !has_filter {
                                for (_, row) in got.iter_mut() {
                                    let value = row.get(col_idx).cloned().unwrap_or(Value::Null);
                                    *row = vec![Value::Null; col_idx + 1];
                                    row[col_idx] = value;
                                }
                            }
                            let batch = knn_scan::PhysicalKnnScan {
                                column_index: col_idx,
                                column_type: &column_decl,
                                is_sparse,
                                is_tensor,
                                is_bit_sparse: bit_sparse,
                                query_items,
                                query_values: query_vector_items,
                                query_elem_type: query_elem_arg.as_deref(),
                                topn,
                                metric: &metric,
                                threshold,
                                rows: &got,
                                vector_candidates: None,
                            };
                            let scored = batch
                                .finish(batch.execute(&keep, &none, &none).await?)
                                .scored;
                            materialization::reserve_elements::<(usize, f64, f64)>(scored.len())?;
                            merged.extend(scored);
                        }
                        streamed = Some(merged);
                        Vec::new()
                    }
                    // A predicate reads other columns, so a filtered query needs the
                    // whole row; an unfiltered one is scored from the vector column
                    // alone and gets its output rows from the block pass below.
                    //
                    // A point read here, not a block pass: the uncovered rows are
                    // the ones written after the index was built, and those live in
                    // the append buffer as often as in a block - a block-only read
                    // silently dropped them (`§12.6`).
                    Some(cands) if !cands.is_empty() => {
                        materialization::reserve_elements::<u64>(cands.len())?;
                        let ids: Vec<u64> = cands.iter().map(|seq| *seq as u64).collect();
                        let mut got = self.fetch_some_rows_with_ids(table, &ids)?;
                        filter_allowed_rows(&mut got);
                        if !has_filter {
                            for (_, row) in got.iter_mut() {
                                let value = row.get(col_idx).cloned().unwrap_or(Value::Null);
                                *row = vec![Value::Null; col_idx + 1];
                                row[col_idx] = value;
                            }
                        }
                        got
                    }
                    Some(_) => Vec::new(),
                    None if !is_sparse && !is_tensor => {
                        // The in-place `f32` decode the indexed path uses, when the
                        // query and the column's declared element agree on it; a
                        // filtered query needs the whole row, so it takes the row
                        // batches below.
                        //
                        // The element has to be `f32` (code 6): `for_each_block_f32`
                        // walks the block's bytes as `f32` and returns immediately
                        // for anything else, so a `TINYINT`/`UINT8`/`DOUBLE` column
                        // would take the dense branch and produce no rows at all -
                        // `test_knn_hnsw_u8` read that as an empty result.
                        let dense = if has_filter {
                            None
                        } else {
                            crate::blocks::embedding_shape(&column_decl).filter(
                                |(dim, element_type)| *dim == query_f32.len() && *element_type == 6,
                            )
                        };
                        // The row-id list is only for the fallback that decodes
                        // rows; the dense path walks the blocks themselves. Building
                        // it costs a `HashSet` of every row, which the profile put at
                        // ~45% of a SIFT 1M scan.
                        let ids: Vec<u64> = if dense.is_some() {
                            Vec::new()
                        } else {
                            let live = self.live_row_ids(table);
                            materialization::reserve_elements::<u64>(live.len())?;
                            let mut ids: Vec<u64> =
                                live.into_iter().map(|seq| seq as u64).collect();
                            ids.sort_unstable();
                            ids
                        };
                        let mut cursor = match dense {
                            Some(_) => Some(self.block_cursor(table)?),
                            None => None,
                        };
                        // Reads only the ranking parameters, so one is enough for the
                        // per-batch truncation.
                        let truncate = knn_scan::PhysicalKnnScan {
                            column_index: col_idx,
                            column_type: &column_decl,
                            is_sparse,
                            is_tensor,
                            is_bit_sparse: bit_sparse,
                            query_items,
                            query_values: query_vector_items,
                            query_elem_type: query_elem_arg.as_deref(),
                            topn,
                            metric: &metric,
                            threshold,
                            rows: &[],
                            vector_candidates: None,
                        };
                        let none: HashMap<usize, f64> = HashMap::new();
                        let mut merged: Vec<(usize, f64, f64)> = Vec::new();
                        if let (Some((dim, element_type)), Some(cursor)) = (dense, cursor.as_mut())
                        {
                            // The dense full scan reads the mapped `f32` bytes and
                            // scores straight out of them - no `Vec<f32>` per row
                            // (that copy was 64% of this query on SIFT 1M), no
                            // per-batch set, no sort.
                            // The reference keeps a top-k heap and reduces it as it
                            // scans; this reduces per block instead of collecting
                            // every row, so the working set is `topn` per block
                            // rather than 1M `(id, sim, dist)` triples.
                            // One running top-n for the whole scan: each row is
                            // compared against the set's current cutoff, so the
                            // 122 per-block `select_nth_unstable_by` calls (16% of
                            // this query) are gone.
                            let mut top = truncate.topn_collector();
                            cursor.for_each_block_f32(
                                col_idx,
                                dim,
                                element_type,
                                // The whole block at once: one call per block, and
                                // the row slices come straight out of the mapping.
                                &mut |base, floats, slots| {
                                    for slot in slots.iter().copied() {
                                        let at = slot * dim;
                                        let Some(row) = floats.get(at..at + dim) else {
                                            continue;
                                        };
                                        let (sim, dist) =
                                            crate::vector_score_f32(&query_f32, row, &metric);
                                        if top.push((base + slot, sim, dist)).is_err() {
                                            return false;
                                        }
                                    }
                                    true
                                },
                            )?;
                            materialization::check_active()?;
                            merged = top.into_rows();
                        } else {
                            // Sparse, tensor, non-f32/dimension-mismatch or an
                            // unresolved filter: the row path, one batch at a time,
                            // because the score is built from other columns too.
                            for chunk in ids.chunks(RERANK_BATCH) {
                                let mut got = self.fetch_some_rows_with_ids(table, chunk)?;
                                filter_allowed_rows(&mut got);
                                if !has_filter {
                                    for (_, row) in got.iter_mut() {
                                        let value =
                                            row.get(col_idx).cloned().unwrap_or(Value::Null);
                                        *row = vec![Value::Null; col_idx + 1];
                                        row[col_idx] = value;
                                    }
                                }
                                let batch = knn_scan::PhysicalKnnScan {
                                    column_index: col_idx,
                                    column_type: &column_decl,
                                    is_sparse,
                                    is_tensor,
                                    is_bit_sparse: bit_sparse,
                                    query_items,
                                    query_values: query_vector_items,
                                    query_elem_type: query_elem_arg.as_deref(),
                                    topn,
                                    metric: &metric,
                                    threshold,
                                    rows: &got,
                                    vector_candidates: None,
                                };
                                let scored = batch.execute(&keep, &none, &none).await?.scored;
                                // The union of per-batch top-n is a superset of the
                                // global top-n for a monotone ranking key.
                                let scored = truncate
                                    .finish(knn_scan::KnnScanOperatorState {
                                        scored,
                                        use_sim: truncate.is_knn_min_heap(),
                                    })
                                    .scored;
                                materialization::reserve_elements::<(usize, f64, f64)>(
                                    scored.len(),
                                )?;
                                merged.extend(scored);
                            }
                        }
                        streamed = Some(merged);
                        Vec::new()
                    }
                    None => {
                        let mut fetched = self.fetch_rows_with_ids(table).await?;
                        filter_allowed_rows(&mut fetched);
                        fetched
                    }
                }
            };
        }
        // One BMP index per query over the scanned rows: sparse vectors use the
        // ported block-max scoring; other kinds leave this empty.
        let bmp_scores: HashMap<usize, f64> = async {
            if !is_sparse || bit_sparse || (has_filter && allowed.is_none()) {
                return Ok::<_, Error>(HashMap::new());
            }
            materialization::reserve_elements::<(usize, f64)>(query_items.len())?;
            materialization::reserve_elements::<(i32, f32)>(query_items.len())?;
            let query_i32: Vec<(i32, f32)> = parse_sparse(query_items)
                .into_iter()
                .map(|(i, v)| (i as i32, v as f32))
                .collect();
            // The fallback builds a per-query BMP image for each segment in memory.
            let width = sparse_idx_width(types.get(col_idx).map(String::as_str).unwrap_or(""));
            #[allow(clippy::type_complexity)]
            let mut segments: HashMap<u64, Vec<(u64, Vec<(i32, f32)>)>> = HashMap::new();
            for (seq, row) in &rows {
                let Some(Value::Str(v)) = row.get(col_idx) else {
                    continue;
                };
                if materialization::active() {
                    let terms = v.split(',').count();
                    materialization::reserve_elements::<(usize, f64)>(terms)?;
                    materialization::reserve_elements::<(i32, f32)>(terms)?;
                    materialization::reserve_elements::<(u64, Vec<storage::bmp::SparseDoc>)>(1)?;
                    materialization::reserve_elements::<storage::bmp::SparseDoc>(1)?;
                }
                let entries: Vec<(i32, f32)> = parse_sparse_str(v)
                    .into_iter()
                    .map(|(i, x)| (i as i32, x as f32))
                    .collect();
                let segment = (*seq as u64) >> 32;
                segments
                    .entry(segment)
                    .or_default()
                    .push((*seq as u64 & 0xffff_ffff, entries));
            }
            let mut best: HashMap<usize, f64> = HashMap::new();
            let bmp_options = parse_bmp_search_options(with_opts, &params);
            let block_size = index::sparse::BMP_BLOCK_SIZE;
            for (segment, mut docs) in segments {
                // Each physical row id is unique within a segment.
                docs.sort_unstable_by_key(|(row, _)| *row);
                let term_num = docs
                    .iter()
                    .flat_map(|(_, entries)| entries)
                    .filter_map(|(term, _)| usize::try_from(*term).ok())
                    .max()
                    .map_or(1, |term| term + 1);
                if materialization::active() {
                    // A dimension-sized temporary index can exceed the query
                    // budget even when a single row matches.
                    materialization::reserve(storage::bmp::temporary_index_bytes(
                        block_size, &docs, term_num,
                    ))?;
                }
                let reader = crate::scheduler()
                    .spawn_blocking(move || {
                        let bytes = storage::bmp::encode_bmp(block_size, width, &docs, term_num);
                        storage::bmp::BmpReader::from_bytes(&bytes, width)
                    })
                    .await;
                let Ok(reader) = reader else {
                    continue;
                };
                materialization::reserve(reader.search_workspace_bytes(query_i32.len(), topn))?;
                materialization::reserve_elements::<(usize, f64)>(topn.min(reader.doc_count()))?;
                for (row, score) in
                    reader.search_filtered(&query_i32, topn.max(1), bmp_options, |row| {
                        let id = (segment << 32) | row as u64;
                        allowed.as_ref().is_none_or(|mask| mask.contains(id))
                    })
                {
                    let id = ((segment << 32) | row as u64) as usize;
                    let score = score as f64;
                    best.entry(id)
                        .and_modify(|s| {
                            if score > *s {
                                *s = score
                            }
                        })
                        .or_insert(score);
                }
            }
            Ok(best)
        }
        .await?;
        // Multi-vector: one `MultiVectorIndex` per segment, MaxSim + inner
        // top-n, merged across segments (the reference's handler shape).
        let mv_scores: HashMap<usize, f64> = (|| -> Result<_> {
            if !is_tensor || bit_sparse {
                return Ok(HashMap::new());
            }
            let Some(decl) = types.get(col_idx).map(|t| t.to_ascii_uppercase()) else {
                return Ok(HashMap::new());
            };
            if !decl.starts_with("MULTIVECTOR") {
                return Ok(HashMap::new());
            }
            let Some(dims) = type_dim(&decl) else {
                return Ok(HashMap::new());
            };
            let Some(query) = query_multivector_rows(query_items, dims)? else {
                return Ok(HashMap::new());
            };
            // Exact MaxSim over the scanned rows. The persisted segments and
            // residual codes are built at write/seal time (`MultiVectorIndex`);
            // a scan never writes index files.
            let mut best: HashMap<usize, f64> = HashMap::new();
            for (seq, row) in &rows {
                let Some(Value::Str(v)) = row.get(col_idx) else {
                    continue;
                };
                if let Some(doc) = parse_multivector_query_doc(v, dims)? {
                    materialization::reserve_elements::<(usize, f64)>(1)?;
                    best.insert(*seq, f64::from(maxsim_tokens(&query, &doc)));
                }
            }
            Ok(best)
        })()?;
        // C++ `PhysicalKnnScan`: exact scoring/ranking of the scanned rows
        // (filters live in the filter-scan base; the index probe above is
        // `KnnCandidateScan`).
        let scan = knn_scan::PhysicalKnnScan {
            column_index: col_idx,
            column_type: &column_decl,
            is_sparse,
            is_tensor,
            is_bit_sparse: bit_sparse,
            query_items,
            query_values: query_vector_items,
            query_elem_type: query_elem_arg.as_deref(),
            topn,
            metric: &metric,
            threshold,
            rows: &rows,
            vector_candidates,
        };
        // Scoring only ever reads the vector column, so the rows it decoded are
        // projections of it. The result rows are read separately (all columns),
        // which is why this scan cannot reuse them.
        //
        // A streamed rerank has already scored every batch and kept each
        // batch's top-n; `finish` then orders that union and truncates it,
        // which is the same answer for a monotone ranking key.
        let state = match streamed {
            Some(scored) => scan.finish(knn_scan::KnnScanOperatorState {
                scored,
                use_sim: scan.is_knn_min_heap(),
            }),
            None => scan.finish(scan.execute(&keep, &bmp_scores, &mv_scores).await?),
        };
        let use_sim = state.use_sim;
        let scored = state.scored;
        // §11.3 item 4: one query in `DEFAULT_SAMPLE_RATE` is also answered
        // exactly (from the warm vector cache, never by decoding the table), and
        // the gap between the two answers is what adapts the search width.
        if let Some(key) = &recall_key {
            self.observe_recall(
                key,
                scan,
                &keep,
                &bmp_scores,
                &mv_scores,
                &scored,
                query_started.elapsed(),
            )
            .await;
        }

        // The result rows are read from the blocks in one pass. The scoring pass
        // decoded only the vector column (a projection), so it cannot supply
        // them, and a point read per row took the journal/KV path at ~3 ms a
        // row - ten result rows spent 28 ms after the query had finished in
        // 0.2 ms.
        // The table columns the scan names, in scan order. The hidden columns
        // are appended by this function, so they are not read here.
        let table_columns: Vec<&String> = columns
            .iter()
            .filter(|c| !crate::is_search_hidden(c))
            .collect();
        let mut by_id: HashMap<usize, Vec<Value>> = HashMap::new();
        // No table column is named: the projection reads only the hidden ones,
        // so the ranked rows are never read out of the blocks. That is the whole
        // point of letting the pruner decide the shape - `SELECT ROW_ID()` pays
        // for the ranking and nothing else.
        let missing: Vec<u64> = if table_columns.is_empty() {
            Vec::new()
        } else {
            scored.iter().map(|(seq, _, _)| *seq as u64).collect()
        };
        if !missing.is_empty() {
            let set: std::collections::HashSet<usize> =
                missing.iter().map(|seq| *seq as usize).collect();
            // The columns the plan reads: scoring already finished above, so
            // `col_idx` is only read here if the query itself projects it.
            let schema = self.table_schema(table).unwrap_or_default();
            let read: Vec<usize> = table_columns
                .iter()
                .filter_map(|c| schema.iter().position(|s| *s == **c))
                .collect();
            // One pass over the blocks that hold any of the wanted rows, not a
            // point read per row: a point read took the journal/KV path and cost
            // ~3 ms per row on this table, so ten result rows spent 28 ms after
            // the query itself had finished in 0.2 ms.
            // The reader returns a full-width row with the columns it did not
            // decode as `Null`, so each row is projected down to `read` here.
            let fetched = self
                .read_blocks_candidates_values(table, &read, &set)
                .await?
                .1;
            for (seq, cells) in fetched {
                let row: Vec<Value> = read
                    .iter()
                    .take(table_columns.len())
                    .map(|i| cells.get(*i).cloned().unwrap_or(Value::Null))
                    .collect();
                by_id.insert(seq, row);
            }
        }
        let num = |f: f64| {
            if bit_sparse {
                Value::Int(f as i64)
            } else {
                Value::Float(f)
            }
        };
        let mut out = Vec::new();
        for (seq, sim, dist) in scored {
            // A stale sequence id (a row re-keyed by DROP COLUMN or compacted)
            // has no stored row; emitting an empty row would add a phantom hit.
            let Some(mut row) = by_id.remove(&seq).or_else(|| {
                // Hidden-only projections never read the stored row, but the
                // row still has to exist: a stale id must not become a hit.
                if table_columns.is_empty() {
                    Some(Vec::new())
                } else {
                    None
                }
            }) else {
                continue;
            };
            let score = num(if use_sim { sim } else { dist });
            let sim_value = num(sim);
            // `#_score` is `num(..)`: a bit sparse column renders as an integer.
            let mut row = std::mem::take(&mut row);
            for column in columns.iter().filter(|c| crate::is_search_hidden(c)) {
                match column.as_str() {
                    "#_row_id" => row.push(Value::Int(seq as i64)),
                    "#_similarity" => row.push(sim_value.clone()),
                    "#_distance" => row.push(Value::Float(dist)),
                    "#_score" => row.push(score.clone()),
                    _ => {}
                }
            }
            out.push(row);
        }
        Ok((out, hidden))
    }

    pub fn catalog(&self) -> &Catalog {
        &self.storage.catalog
    }

    /// The underlying row/meta store (exposed for tests and tooling that need to
    /// inspect the on-disk key space).
    pub fn store(&self) -> &std::sync::Arc<dyn MetaStore> {
        self.storage.catalog.store()
    }

    /// TRUE when `table` exists (the name is qualified with the session's
    /// database when unqualified).
    pub fn table_exists(&self, table: &str) -> bool {
        let db = self.db();
        let name = if table.contains('.') {
            table.to_ascii_lowercase()
        } else {
            format!("{db}.{}", table.to_ascii_lowercase())
        };
        matches!(self.storage.catalog.get_table_by_name(&name), Ok(Some(_)))
    }

    /// Number of live (non-deleted) rows in `table`.
    pub fn row_count(&self, table: &str) -> Result<usize> {
        let db = self.db();
        let name = if table.contains('.') {
            table.to_string()
        } else {
            format!("{db}.{table}")
        };
        // A table the catalog does not know counts as empty: the reference
        // answers `count(*)` = 0 after a `DROP TABLE` (its
        // `visible_range_state` has no rows), so this stays a count rather
        // than an error.
        let key = self.table_key(&name);
        let dirty = self
            .tables
            .lock()
            .unwrap()
            .get(&key)
            .map(|entry| entry.mirror_dirty)
            .unwrap_or(false);
        // The blocks are the table when a mirror exists and nothing has touched
        // it since it was written; counted from the same `version` files a scan
        // reads (an incremental counter misses an UPDATE's re-inserted rows).
        if !dirty && self.has_block_mirror(&name) {
            let rows = self.block_visible_row_count(&name)?;
            self.tables
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .live_rows = Some(rows);
            return Ok(rows);
        }
        // A table the block format covers is counted from the blocks: they are
        // the only row copy there is.
        if self.has_block_layout(&name) {
            let rows = self.block_visible_row_count(&name)?;
            self.tables
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .live_rows = Some(rows);
            return Ok(rows);
        }
        // No block layout means no row files either; the count is nothing.
        Ok(0)
    }

    /// The storage's lifecycle mode (C++ `Storage::GetStorageMode`).
    pub fn storage_mode(&self) -> StorageMode {
        self.storage.get_storage_mode()
    }

    /// Whether every column of `table` has a C++ block layout.
    ///
    /// A table it does not cover (a bit tensor array, say) has no block files at
    /// all, so its rows keep the journal as their home - the only tables that
    /// still write `row:` keys.
    pub(crate) fn has_block_layout(&self, table: &str) -> bool {
        match self.storage.catalog.get_table_by_name(table) {
            Ok(Some(meta)) => meta
                .types
                .iter()
                .all(|t| crate::blocks::column_type_of(t).is_some()),
            _ => false,
        }
    }

    /// Rejects a user write unless the storage is `kWritable`.
    ///
    /// The reference gates every write operator on the mode: an
    /// `kUnInitialized` storage is `UnrecoverableError("Uninitialized storage
    /// mode")`, anything but `kWritable` is
    /// `Status::InvalidNodeRole("Attempt to write on non-writable node")`
    /// (8007, e.g. `physical_insert_impl.cpp:117-128`).
    pub(crate) fn ensure_writable(&self) -> Result<()> {
        match self.storage_mode() {
            StorageMode::Writable => Ok(()),
            StorageMode::UnInitialized => {
                Err(Error::Unrecoverable("Uninitialized storage mode".into()))
            }
            _ => Err(Error::InvalidNodeRole(
                "Attempt to write on non-writable node".into(),
            )),
        }
    }

    /// Rejects a cleanup unless the storage is `kWritable` or `kReadable`
    /// (`background_process_impl.cpp:109`).
    pub(crate) fn ensure_cleanup_allowed(&self) -> Result<()> {
        match self.storage_mode() {
            StorageMode::UnInitialized => {
                Err(Error::Unrecoverable("Uninitialized storage mode".into()))
            }
            mode if mode.accepts_cleanup() => Ok(()),
            _ => Err(Error::InvalidNodeRole(
                "Attempt to write on non-writable node".into(),
            )),
        }
    }

    /// A checkpoint (`PhysicalFlush`). The reference only serves it from a
    /// writable node (`physical_flush_impl.cpp:42-52`).
    ///
    /// With `[storage] flush_dumps_mem_index = true` this also releases every
    /// memory index: after the checkpoint (which must finish first - a dump
    /// takes `flush_lock` internally, and the lock is not re-entrant) each
    /// index is sealed and published by its own `DumpMemIndex` transaction.
    /// That spends a commit ts per non-empty tail, which is why it is off by
    /// default: the reference's flush leaves the tails in memory.
    pub async fn flush(&self) -> Result<()> {
        self.checkpoint().await?;
        if self
            .context
            .flush_dumps_mem_index
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.dump_all_memory_indexes().await;
            // The dumps wrote new chunk files; drop their mappings and reload
            // the readers so the released memory actually leaves RSS.
            self.drop_index_caches();
            self.reload_vector_indexes();
        }
        Ok(())
    }

    /// The checkpoint alone: `flush_storage` and nothing else.
    ///
    /// A checkpoint and a memory-index dump are **independent transactions** -
    /// blocks versus chunks - so this stays single-purpose and the caller
    /// composes them. That is what the periodic trigger does
    /// ([`Self::dump_unsealed_all`] right after), and what `FLUSH DATA` must
    /// *not* do by default: the reference's `PhysicalFlush` only checkpoints, so
    /// `[storage] flush_dumps_mem_index` remains the sole switch for it
    /// ([`Self::flush`]), and the cross-engine byte gates - which compare
    /// directories after `flush_data()` - keep matching.
    pub async fn checkpoint(&self) -> Result<()> {
        self.ensure_writable()?;
        self.flush_storage().await
    }

    /// Dumps every table's unsealed data: the append buffers plus every
    /// in-memory index tail, concurrently.
    ///
    /// This is the bound on the **gap a restart rebuilds** into each memory
    /// index (`recover_mem_index`). The periodic trigger runs it after each
    /// checkpoint, so the gap is what one checkpoint interval wrote rather than
    /// what the process's whole lifetime wrote.
    ///
    /// It must be called **outside** a checkpoint: `flush_storage` holds
    /// `flush_lock` for writing and `dump_index_transaction` takes the same lock
    /// for reading, which the guard is not re-entrant for. A separate call also
    /// makes the two transactions independent, which they are.
    pub async fn dump_unsealed_all(&self) -> usize {
        let keys = self.tables_with_unsealed();
        // **Trim even when there is nothing to dump.** A round with an empty
        // candidate set used to return here, and a checkpoint that ran while the
        // process was holding free arenas then left them held: `mi_collect` is
        // the only lever that returns them, and `dumped > 0` gated it. The
        // pressure pass does not have this hole (`memory.rs` trims on every
        // entry), so the two rounds disagreed about the same allocator.
        //
        // The cost is one `mi_collect` per checkpoint, which the pass pays
        // either way; skipping it saved a walk whose result was "nothing to
        // free" only when the arenas were already empty.
        let dumped = if keys.is_empty() {
            0
        } else {
            // One trim for the whole round: `mi_collect` walks every arena, so
            // it belongs here rather than inside each dump.
            self.dump_all_in_parallel(keys).await
        };
        crate::engine::reclaim::trim_allocator_async().await;
        dumped
    }

    /// True when the log holds commits the newest checkpoint frame does not
    /// cover.
    ///
    /// A host that checkpoints on the way down (`inf_embedded_stop`) asks this
    /// first, so a read-only session does not pay a block-mirror rewrite just
    /// to say goodbye.
    pub async fn has_work_since_checkpoint(&self) -> bool {
        match self.txn.applied_ts().await {
            Ok(applied) => self.txn.current_ts() > applied,
            Err(_) => true,
        }
    }

    /// Attaches a `BGTaskProcessor` (`Storage::dump_index_processor`). While
    /// attached, exceeding the memindex quota queues a real
    /// [`DumpMemIndexTask`] instead of dumping synchronously.
    pub fn attach_bg_task_processor(self: &Arc<Self>, processor: Arc<BGTaskProcessor>) {
        *self.self_weak.lock().unwrap() = Arc::downgrade(&self.inner);
        *self.bg_processor.lock().unwrap() = Some(processor);
    }

    /// Waits for every queued background dump to finish.
    pub async fn drain_background_tasks(&self) {
        let processor = self.bg_processor.lock().unwrap().clone();
        if let Some(processor) = processor {
            processor.drain().await;
        }
    }

    /// Shuts the engine down: stops the background processor after the tasks it
    /// already queued have run, then checkpoints.
    ///
    /// Hosts use [`Self::shutdown`] to permanently close write admission.
    /// This method waits for admitted work and allows subsequent checkpoints.
    /// `Drop` cannot wait for background work to finish. A
    /// destructor that parks a runtime worker to wait is exactly what §7.2
    /// forbids - so dropping an `Engine` closes the processor's queue without
    /// waiting for the tasks already running (see `BGTaskProcessor::drop`).
    /// A caller that needs those tasks complete - a test that inspects their
    /// result, a binary on its way out - awaits this instead.
    ///
    /// Idempotent: a second call finds the processor already stopped and only
    /// re-runs the checkpoint.
    pub async fn close(&self) -> Result<()> {
        drop(self.write_admission.write().await);
        self.stop_background_tasks().await;
        self.flush_storage().await
    }

    async fn stop_background_tasks(&self) {
        let processor = self.bg_processor.lock().unwrap().clone();
        if let Some(processor) = processor {
            processor.stop().await;
        }
    }

    /// Queues a [`CleanupTask`]. Returns `false` when no processor is attached
    /// or it is shutting down.
    pub fn submit_cleanup(&self) -> bool {
        self.submit_task(|engine| Box::new(CleanupTask { engine }))
    }

    /// Queues an [`OptimizeTask`]. Returns `false` when no processor is
    /// attached or it is shutting down.
    pub fn submit_optimize_indexes(&self) -> bool {
        // **The tick only decides, the task rewrites.** An optimize pass opens a
        // transaction and, when a mirror is over the fold threshold, rewrites it;
        // firing that unconditionally on a timer is what made a 10s interval
        // rewrite the whole index every 10s. This check reads chunk headers and
        // the merge manifest and nothing else, so an idle interval costs a few
        // directory reads.
        if !self.needs_index_optimize() {
            return false;
        }
        self.submit_task(|engine| Box::new(OptimizeTask { engine }))
    }

    /// Whether an optimize pass has anything to fold, decided without decoding a
    /// chunk.
    ///
    /// PLAID and HNSW are decided from their chunk lists; any other kind
    /// (`FULLTEXT`, secondary, sparse) still asks for the pass, because their
    /// merges derive their records from the files and a wrong "nothing to do"
    /// there would keep a merge waiting forever.
    pub(crate) fn needs_index_optimize(&self) -> bool {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return true;
        };
        for im in indexes {
            if im.index_type.eq_ignore_ascii_case("PLAID") {
                if self
                    .plaid_fold_candidates(&im.table, &im.name)
                    .map(|candidates| !candidates.plan.is_empty())
                    .unwrap_or(true)
                {
                    return true;
                }
                continue;
            }
            if im.index_type.eq_ignore_ascii_case("HNSW") {
                let Some(dir) = self.hnsw_dir(&im.table, &im.name) else {
                    return true;
                };
                if self.live_chunk_files(&im.table, &im.name, 0, &dir).len() > 1 {
                    return true;
                }
                continue;
            }
            if im.index_type.eq_ignore_ascii_case("BMP") {
                let mut per_segment: std::collections::HashMap<u32, usize> = Default::default();
                for (segment, _, _) in self.catalog_index_files(&im.table, im.id) {
                    let count = per_segment.entry(segment).or_default();
                    *count += 1;
                    if *count > 1 {
                        return true;
                    }
                }
                continue;
            }
            return true;
        }
        false
    }

    /// Queues the rebuild of one spann segment. Returns `false` when no
    /// processor is attached (the checkpoint then rebuilds on its own thread
    /// instead of leaving the segment stale).
    ///
    /// Returns `true` for a build that is already queued or running: the caller
    /// wanted the segment out of its hands, and it is.
    pub(crate) fn submit_spann_rebuild(
        &self,
        table: &str,
        table_id: u64,
        index: &str,
        ts: u64,
    ) -> bool {
        let key = (table_id, index.to_string());
        {
            let mut inflight = self.spann_builds_inflight.lock().unwrap();
            if !inflight.insert(key.clone()) {
                return true;
            }
        }
        let table = table.to_string();
        let index = index.to_string();
        let queued = self.submit_task(move |engine| {
            Box::new(SpannRebuildTask {
                engine,
                table,
                table_id,
                index,
                ts,
            })
        });
        if !queued {
            // Shutting down: the caller must not read this as "handed off".
            self.spann_builds_inflight.lock().unwrap().remove(&key);
        }
        queued
    }

    pub(crate) fn submit_task(&self, make: impl FnOnce(EngineRef) -> Box<dyn BgTask>) -> bool {
        let Some(processor) = self.bg_processor.lock().unwrap().clone() else {
            return false;
        };
        processor.submit(make(self.weak_ref()))
    }

    /// Whether a transaction committed since the last cleanup.
    ///
    /// C++ `CleanupPeriodicTrigger::CreateCleanupTask`
    /// (`periodic_trigger_impl.cpp:48-59`): the trigger only builds a cleanup
    /// task when the oldest alive timestamp moved past the last cleanup
    /// timestamp, so an idle server does not checkpoint on every tick.
    pub fn needs_cleanup(&self) -> bool {
        self.txn.current_ts()
            > self
                .context
                .last_cleanup_ts
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Starts the background task processor and the periodic trigger thread.
    ///
    /// C++: `Storage::AdminToWriter` starts `BGTaskProcessor`, the compaction /
    /// optimization / dump-index processors and `PeriodicTriggerThread`
    /// (`src/storage/storage_impl.cpp:357-430`); the trigger thread then wakes
    /// every second and fires each trigger whose interval has elapsed
    /// (`periodic_trigger_thread_impl.cpp:49-74`).
    ///
    /// Only the CLI calls this: the synchronous [`Self::open`] stays
    /// deterministic for tests and embedded callers.
    ///
    /// `compact_interval` drives [`Self::notify_compact`], the reference's
    /// periodic compaction (`compaction_process_impl.cpp:86`): every database
    /// and table is visited, and the segments `NewCompactionAlg` picks are
    /// merged. `Duration::ZERO` disables a trigger.
    pub async fn start_background_tasks(
        self: &Arc<Self>,
        checkpoint_interval: std::time::Duration,
        cleanup_interval: std::time::Duration,
        compact_interval: std::time::Duration,
        optimize_interval: std::time::Duration,
    ) {
        {
            let mut config = self.context.config.lock().unwrap();
            for (key, interval) in [
                ("checkpoint_interval", checkpoint_interval),
                ("cleanup_interval", cleanup_interval),
                ("compact_interval", compact_interval),
                ("optimize_interval", optimize_interval),
            ] {
                if interval.subsec_nanos() == 0 {
                    config
                        .entry(key.into())
                        .or_insert_with(|| interval.as_secs().to_string());
                }
            }
        }
        let processor = Arc::new(BGTaskProcessor::new(1));
        processor.start().await;
        self.attach_bg_task_processor(processor);
        self.attach_bottom_pool();
        // The bottom halves run on the shared blocking pool, one job per table
        // at a time (`Engine::submit_bottom`): the reference's fixed pool with
        // `crc32(table_id) % n` routing serialises any two tables that hash
        // alike, which is the wrong limit for a directory of 100k tables.
        // `Storage::Start` also starts the memory-index appender
        // (`storage_impl.cpp` / `mem_index_appender_impl.cpp:52`).
        // The trigger is a **task**, not a thread: every step it performs is an
        // `.await` or a pure enqueue, so between ticks it costs a future
        // instead of a parked OS thread. It runs on the engine's own runtime,
        // which is the same one the statements and the fan-outs use.
        let mut tasks = self.trigger_tasks.lock().unwrap();
        if !*self.shutdown_requested.borrow() {
            tasks.extend(trigger_loop(
                self.weak_ref(),
                checkpoint_interval,
                cleanup_interval,
                compact_interval,
                optimize_interval,
            ));
        }
    }

    /// `ChunkIndexMetaInfo` of the sealed secondary chunks: `(base row id,
    /// row count)` in dump order.
    #[allow(dead_code)]
    pub(crate) fn secondary_chunk_meta(&self, table: &str, column: &str) -> Vec<(u64, usize)> {
        let key = self.table_key(table);
        let id = self
            .secondary_index_ids_on_column(table, column)
            .into_iter()
            .next();
        let Some(id) = id else {
            return Vec::new();
        };
        self.tables
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|entry| entry.secondary.chunk_meta.get(&id))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn query_count(&self) -> u64 {
        self.context
            .query_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One session variable's value; the names come from
    /// `PhysicalShow::ExecuteShowSessionVariable`. `None` for a variable the
    /// reference does not register.
    pub(crate) fn session_variable_value(&self, var: variables::SessionVariable) -> Option<String> {
        Some(match var {
            variables::SessionVariable::QueryCount => self.query_count().to_string(),
            variables::SessionVariable::TotalCommitCount => self.total_commit_count(),
            variables::SessionVariable::TotalRollbackCount => {
                self.txn.total_rollbacked_txn_count().to_string()
            }
            variables::SessionVariable::ConnectedTime => self.context.connected_at.clone(),
        })
    }

    pub(crate) fn total_commit_count(&self) -> String {
        self.txn.total_committed_txn_count().to_string()
    }

    /// One global variable's value; the names come from
    /// `PhysicalShow::ExecuteShowGlobalVariable`.
    ///
    /// Every value is read from the subsystem that owns it — the buffer cache,
    /// the transaction manager, the background processor, the query registry,
    /// `/proc` — so `SHOW VARIABLE` and `GET /variables/*` report engine state
    /// instead of a constant. The two variables this port cannot answer are
    /// `running_compact_task` / `running_optimize_task`: the reference runs them
    /// on the compaction/optimization processors, and this engine has one
    /// [`BGTaskProcessor`] and no compact/optimize processor at all, so no task
    /// of those kinds can be running.
    pub(crate) fn global_variable_value(&self, var: variables::GlobalVariable) -> Result<String> {
        use crate::variables::GlobalVariable as G;
        Ok(match var {
            G::QueryCount => self.query_count().to_string(),
            G::SessionCount => "1".to_string(),
            // Mapped bytes over the configured budget: the reference reports
            // what its buffer objects charge the pool, the port reports what
            // the mappings cover (nothing is copied out of them). This is the
            // process's whole mapping footprint - every block and index chunk,
            // deduped by file identity - not just what the block symbol cache
            // happens to hold (`docs/MAP_MANAGER_PLAN.md` §3.2).
            G::BufferPoolUsage => format!(
                "{}/{}",
                storage::mapped::mapped_bytes(),
                self.buffer_memory_limit()
            ),
            G::SchedulePolicy => "round robin".to_string(),
            G::NextTxnId => self.txn.current_transaction_id().to_string(),
            // C++ `BufferManager::BufferedObjectCount`: the reference reports
            // `buffer_map_.size()` - the objects its buffer manager holds. The
            // equivalent here is the mapping table: one entry per distinct file
            // the process has mapped, blocks and index chunks alike. Counting
            // only the block symbols would undercount by every index chunk, and
            // those are the mappings a search actually keeps resident.
            G::BufferedObjectCount => storage::mapped::mapping_count().to_string(),
            // C++ `BufferManager::WaitingGCObjectCount`: a mapping is either in
            // use or gone, so nothing waits for the GC.
            G::UnusedBufferObjectCount => "0".to_string(),
            G::ActiveTxnCount => self.txn.active_txn_count().to_string(),
            G::CurrentTs => self.txn.current_ts().to_string(),
            G::TotalCommitCount => self.total_commit_count(),
            G::TotalRollbackCount => self.txn.total_rollbacked_txn_count().to_string(),
            G::ActiveWalFilename => self
                .txn
                .wal_path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            G::ProfileRecordCapacity => self.profile_capacity().to_string(),
            // C++ `BGTaskProcessor::RunningTaskCount` for the dump-index
            // processor. Both names report it: `bg_task_count` is the
            // aggregate (the reference sums its four processors) and
            // `running_bg_task` the dump-index one.
            G::BackgroundTaskCount | G::RunningBgTask => self.bg_task_count().to_string(),
            // No compaction/optimization processor exists in this port, so
            // neither can have a running task (see the doc comment).
            G::RunningCompactTask | G::RunningOptimizeTask => "0".to_string(),
            G::SystemMemoryUsage => process_rss_bytes().to_string(),
            G::OpenFileCount => open_file_count().to_string(),
            // C++ `SystemInfo::CPUUsage() * 100` (see `Self::cpu_usage`).
            G::CpuUsage => format!("{}", self.cpu_usage() * 100.0),
            G::JeProf => "on".to_string(),
            G::FollowerNum => "0".to_string(),
            G::ResultCache => self
                .context
                .config
                .lock()
                .unwrap()
                .get("result_cache")
                .cloned()
                .unwrap_or_else(|| "off".to_string()),
            G::CacheResultCapacity => self.reported_result_cache_capacity().to_string(),
            G::CacheResultNum => self.result_cache.lock().unwrap().len().to_string(),
            // C++ reads the same two counters from the buffer manager; both
            // names report `misses/requests` over the block mappings.
            G::MemoryCacheMiss | G::DiskCacheMiss => {
                use std::sync::atomic::Ordering;
                let misses = self.context.block_map_misses.load(Ordering::Relaxed);
                let hits = self.context.block_map_hits.load(Ordering::Relaxed);
                format!("{}/{}", misses, hits + misses)
            }
            G::EnableProfile => self
                .profile_enabled
                .load(std::sync::atomic::Ordering::Relaxed)
                .to_string(),
        })
    }

    /// Size of the finished-statement history (`profile_record_capacity`).
    pub(crate) fn profile_capacity(&self) -> usize {
        self.queries.lock().unwrap().capacity()
    }

    /// Process CPU usage since the previous call, as a fraction of one CPU.
    ///
    /// C++ `SystemInfo::CPUUsage` (`src/metrics/system_info_impl.cpp:335`)
    /// samples `utime + stime` (fields 14/15 of `/proc/self/stat`) and the
    /// machine's total CPU time 200 ms apart and returns
    /// `Δprocess / Δtotal * hardware_concurrency`. Blocking the caller for
    /// 200 ms is not acceptable for an accessor, so the denominator is the
    /// wall clock since the previous call instead:
    ///
    /// ```text
    /// cpu_usage = (Δticks / CLOCK_TCK) / Δseconds / online_cpus
    /// ```
    ///
    /// i.e. the share of the machine's CPUs this process used over the
    /// interval, on the same 0..1 scale. The first call has no previous sample
    /// and returns 0.
    pub(crate) fn cpu_usage(&self) -> f64 {
        let Some(ticks) = process_cpu_ticks() else {
            return 0.0;
        };
        let now = std::time::Instant::now();
        let mut sample = self.cpu_sample.lock().unwrap();
        let previous = sample.replace(CpuSample { ticks, at: now });
        let Some(previous) = previous else {
            return 0.0;
        };
        let elapsed = now.duration_since(previous.at).as_secs_f64();
        if elapsed <= 0.0 {
            return 0.0;
        }
        let cpu_seconds = ticks.saturating_sub(previous.ticks) as f64 / CLOCK_TICKS_PER_SEC;
        (cpu_seconds / elapsed / online_cpu_count() as f64).clamp(0.0, 1.0)
    }

    /// Every variable at `scope`, as `SHOW VARIABLES` lists it.
    ///
    /// C++: `PhysicalShow::ExecuteShowGlobalVariables` /
    /// `ExecuteShowSessionVariables` (`physical_show_*variables_impl.cpp`),
    /// which walk `VarUtil::global_name_map_` / `session_name_map_`. The rows
    /// are `(name, value)`; the reference's third column (a description) is
    /// not part of the HTTP envelope, which reads only the first two.
    ///
    /// Session scope is per-`Engine`: this engine serves one session, so its
    /// session counters are the engine's own `query_count` and transaction
    /// counters rather than a per-connection record.
    pub fn variables(&self, scope: Scope) -> Vec<(String, String)> {
        match scope {
            Scope::Global => {
                // C++ `ExecuteShowGlobalVariables` breaks out of the
                // `cache_result_capacity` arm when the cache is off
                // (`physical_show_global_variables_impl.cpp:56-60`), so the row
                // is absent rather than zero.
                let skip_capacity = !self.result_cache_active();
                variables::ALL_GLOBAL_NAMES
                    .iter()
                    .filter_map(|name| {
                        if skip_capacity && name.eq_ignore_ascii_case("cache_result_capacity") {
                            return None;
                        }
                        let var = variables::GlobalVariable::from_name(name)?;
                        let value = self.global_variable_value(var).ok()?;
                        Some(((*name).to_string(), value))
                    })
                    .collect()
            }
            Scope::Session => variables::ALL_SESSION_NAMES
                .iter()
                .filter_map(|name| {
                    let var = variables::SessionVariable::from_name(name)?;
                    let value = self.session_variable_value(var)?;
                    Some(((*name).to_string(), value))
                })
                .collect(),
        }
    }

    /// `SHOW BUFFERS`: one row per sealed block this process has mapped.
    ///
    /// C++: `PhysicalShow::ExecuteShowBuffer` (`physical_show_buffer_impl.cpp`)
    /// over `BufferManager::GetBufferObjectsInfo`. A reference row describes an
    /// owned buffer object; here the sealed blocks are mapped and shared, so a
    /// row describes one mapping: the block directory as the path, the bytes
    /// its files cover, and `Loaded`/`Mmap`/`data` for the state fields.
    pub fn buffer_objects(&self) -> Vec<storage::mapped_block::BufferObjectInfo> {
        use storage::mapped_block::{BufferObjectInfo, BufferStatus, BufferType, FileWorkerType};
        let root = self.blocks_root();
        let mut rows: Vec<BufferObjectInfo> = self
            .context
            .block_maps
            .lock()
            .unwrap()
            .blocks()
            .map(|block| BufferObjectInfo {
                object_path: block.dir(&root),
                buffered_status: BufferStatus::Loaded,
                buffered_type: BufferType::Mmap,
                file_type: FileWorkerType::DataFile,
                object_size: block.bytes(),
            })
            .collect();
        rows.sort_by(|a, b| a.object_path.cmp(&b.object_path));
        rows
    }

    /// `SHOW OBJECT <name>`: the mapped block whose path is `name`.
    pub fn buffer_object(&self, name: &str) -> Option<storage::mapped_block::BufferObjectInfo> {
        self.buffer_objects()
            .into_iter()
            .find(|row| row.object_path.to_string_lossy() == name)
    }

    /// `SHOW FILES`: every file under the engine directory with its size.
    ///
    /// C++: `PhysicalShow::ExecuteShowPersistenceFiles`
    /// (`physical_show_persistence_files_impl.cpp`) over
    /// `PersistenceManager::GetAllFiles`. The port keeps its files on the local
    /// disk and has no persistence manager, so the walk over the data directory
    /// is the equivalent source: each row is `(absolute path, size in bytes)`,
    /// sorted for a stable response.
    pub fn all_files(&self) -> Vec<(PathBuf, usize)> {
        let mut out = Vec::new();
        let mut stack = vec![self.dir.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(path),
                    Ok(t) if t.is_file() => {
                        let size = entry.metadata().map(|m| m.len() as usize).unwrap_or(0);
                        out.push((path, size));
                    }
                    _ => {}
                }
            }
        }
        out.sort();
        out
    }

    /// `SHOW MEMINDEX`: the in-memory part of each index, with its row count.
    ///
    /// C++: `PhysicalShow::ExecuteShowMemIndex`
    /// (`physical_show_mem_index_impl.cpp`) over
    /// `MemIndexTracer::GetMemIndexTracerInfo`. The reference lists its HNSW
    /// tracer only (and returns `NotSupport` under the new catalog); this port
    /// walks the catalog's indexes and reports the rows each index family keeps
    /// unsealed in memory, which is the same information for a superset of
    /// index types.
    pub fn memory_indexes(&self) -> Vec<diagnostics::MemoryIndexRow> {
        let Ok(indexes) = self.storage.catalog.list_indexes() else {
            return Vec::new();
        };
        /// The cached index of one column, cloned out of `tables` so it can be
        /// read once the table lock is released (a scan holds one of these
        /// guards while it waits for `tables`).
        enum Handle {
            Hnsw(Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>),
            Text(SharedTextIndex),
            Sparse(Arc<std::sync::RwLock<SparseIndex>>),
            Mv(Arc<std::sync::RwLock<MultiVectorIndex>>),
            Ivf(usize),
        }
        let mut out = Vec::new();
        for meta in indexes {
            let kind = meta.index_type.to_ascii_uppercase();
            let handle = {
                let tables = self.tables.lock().unwrap();
                let Some(entry) = tables.get(&meta.table) else {
                    continue;
                };
                match kind.as_str() {
                    "HNSW" => entry
                        .hnsw_mem
                        .iter()
                        .find(|((id, _), _)| *id == meta.id)
                        .map(|(_, h)| Handle::Hnsw(Arc::clone(h))),
                    "FULLTEXT" => entry.text.get(&meta.id).map(|t| Handle::Text(t.clone())),
                    "SPARSE" | "BMP" => entry
                        .sparse
                        .get(&meta.id)
                        .map(|s| Handle::Sparse(s.clone())),
                    "MULTIVECTOR" => entry.mv.get(&meta.id).map(|m| Handle::Mv(m.clone())),
                    "IVF" => entry
                        .ivf_mem
                        .get(&meta.id)
                        .map(|rows| Handle::Ivf(rows.len())),
                    _ => None,
                }
            };
            let (row_count, mem_used) = match handle {
                Some(Handle::Hnsw(h)) => {
                    // `try_lock`: this is the synchronous `SHOW INDEX` report.
                    // A graph a build is filling reads as empty here, which is
                    // the state its charge has not been published for yet.
                    let Ok(h) = h.try_lock() else {
                        continue;
                    };
                    (h.len(), h.mem_usage())
                }
                Some(Handle::Text(t)) => {
                    let Ok(t) = t.try_read() else { continue };
                    // The rows still unsealed: the resident tail plus the one a
                    // seal is writing right now (it keeps answering from memory,
                    // so it must not disappear from the report mid-seal).
                    let inflight = t
                        .inflight
                        .as_ref()
                        .map(|inflight| inflight.mem.doc_count())
                        .unwrap_or(0);
                    (t.mem.doc_count() + inflight, t.mem.mem_used())
                }
                Some(Handle::Sparse(s)) => {
                    let s = s.read().unwrap();
                    (s.doc_count(), 0)
                }
                Some(Handle::Mv(m)) => {
                    let m = m.read().unwrap();
                    (m.doc_count(), 0)
                }
                Some(Handle::Ivf(n)) => (n, 0),
                None => (0, 0),
            };
            // A secondary index keeps no in-memory rows in this port: its rows
            // are written straight into the sealed chunk.
            if row_count == 0 && mem_used == 0 {
                continue;
            }
            out.push(diagnostics::MemoryIndexRow {
                table: meta.table.clone(),
                index: meta.name.clone(),
                index_type: kind,
                row_count,
                mem_used,
            });
        }
        out.sort_by(|a, b| (&a.table, &a.index).cmp(&(&b.table, &b.index)));
        out
    }

    /// Health of the full-text indexes of `table`: chunk count, unsealed tail,
    /// spill runs, rows a seal is writing right now, stale copies, and the last
    /// seal's duration ([`diagnostics::FulltextStats`]).
    ///
    /// This is the data a slow full-text query is diagnosed with. It reads the
    /// column under its **read** guard, which a seal never holds while writing,
    /// so asking for stats cannot be blocked behind an fsync.
    pub async fn fulltext_stats(&self, table: &str) -> Vec<diagnostics::FulltextStats> {
        let key = self.table_key(table);
        // Clone the handles out of `tables`, then drop the guard: the index lock
        // is taken after it everywhere (see `dml::batch_gate`).
        // The stats name the column each index was built on, so the id-keyed
        // registry is joined with the catalog once.
        let by_id: std::collections::HashMap<u64, String> = self
            .storage
            .catalog
            .indexes_of_table(&self.qualified_table(table))
            .unwrap_or_default()
            .into_iter()
            .map(|im| (im.id, im.column))
            .collect();
        let handles: Vec<(String, SharedTextIndex)> = {
            let tables = self.tables.lock().unwrap();
            match tables.get(&key) {
                Some(entry) => entry
                    .text
                    .iter()
                    .filter_map(|(id, shared)| Some((by_id.get(id)?.clone(), shared.clone())))
                    .collect(),
                None => Vec::new(),
            }
        };
        // A loop, not `map`: the body awaits the index's read lock, and a
        // closure cannot.
        let mut out: Vec<diagnostics::FulltextStats> = Vec::with_capacity(handles.len());
        for (column, shared) in handles {
            let index = shared.read().await;
            out.push(diagnostics::FulltextStats {
                table: table.to_string(),
                index: column,
                chunks: index.reader.segments.len(),
                chunk_rows: index
                    .reader
                    .segments
                    .iter()
                    .map(|segment| segment.docs as usize)
                    .sum(),
                tail_rows: index.mem.pending_docs(),
                spill_runs: index.mem.runs.len(),
                inflight_rows: index
                    .inflight
                    .as_ref()
                    .map(|inflight| inflight.mem.pending_docs())
                    .unwrap_or(0),
                overridden_rows: index.overridden.len(),
                tail_bytes: index.mem.mem_used(),
                last_seal_us: index.last_seal_us,
            });
        }
        out.sort_by(|a, b| a.index.cmp(&b.index));
        out
    }

    /// `SHOW TRANSACTIONS`: the live transactions, ordered by id.
    ///
    /// C++: `PhysicalShow::ExecuteShowTransactions` over
    /// `NewTxnManager::GetTxnInfoArray`.
    pub fn active_transactions(&self) -> Vec<txn::TxnInfo> {
        self.txn.get_txn_info_array()
    }

    /// `SHOW TRANSACTION <id>`.
    ///
    /// C++: `NewTxnManager::GetTxnInfoByID`; `None` when no such transaction is
    /// live (the reference's `SessionNotFound`/not-found path).
    pub fn transaction_detail(&self, id: u64) -> Option<txn::TxnInfo> {
        self.txn.get_txn_info_by_id(id)
    }

    /// `SHOW QUERIES`: the statements executing right now.
    ///
    /// C++: `PhysicalShow::ExecuteShowQueries` over
    /// `SessionManager::QueryRecords`.
    pub fn running_queries(&self) -> Vec<diagnostics::QueryRow> {
        self.queries.lock().unwrap().running()
    }

    /// `SHOW QUERY <id>`: a running or just-finished statement.
    pub fn query_profile(&self, id: u64) -> Option<diagnostics::QueryRow> {
        self.queries.lock().unwrap().query(id)
    }

    /// `SHOW PROFILES`: the finished statements recorded while `profile` is on.
    ///
    /// C++: `PhysicalShow::ExecuteShowProfiles` over
    /// `NewCatalog::GetProfileRecords`. The reference keeps one row per query
    /// phase; this port records the statement's wall-clock duration, the only
    /// phase timing that exists here.
    pub fn profiles(&self) -> Vec<diagnostics::ProfileRow> {
        self.queries.lock().unwrap().profiles()
    }

    /// `Cleanup`: drops the files a previous drop or optimize made garbage,
    /// matching what the reference's cleanup command removes.
    ///
    /// **No checkpoint.** `PhysicalCommand::Execute` for `kCleanup` runs
    /// `new_txn->Cleanup()` and nothing else (`physical_command_impl.cpp:390`),
    /// so a cleanup is one transaction - one commit ts, one `CLEANUP` entry.
    /// Flushing here made it two (a checkpoint frame plus the cleanup entry),
    /// which shifted every later statement's ts by one checkpoint.
    pub async fn cleanup(&self) -> Result<()> {
        self.run_admitted(|engine| Box::pin(engine.cleanup_owned()))
            .await
    }

    async fn cleanup_owned(&self) -> Result<()> {
        // The cleanup task runs in `kWritable` and `kReadable`
        // (`background_process_impl.cpp:109`); only `kAdmin` is rejected.
        self.ensure_cleanup_allowed()?;
        // `WalManager::Cleanup`: the sealed `wal.log.<ts>` segments whose
        // records both floors hold are reclaimed here, not at a checkpoint.
        //
        // The frame covers the KV store, not the rows: a segment may hold an
        // `INSERT` the crash left there, replayed into the buffer at open and
        // not in any block until the next mirror writes it. Pruning by the frame
        // alone dropped those segments, so a second crash lost rows this process
        // had already answered from (`Engine::mirrored_ts`).
        if let Ok(applied) = self.txn.applied_ts().await {
            let mirrored = self.mirrored_ts.load(std::sync::atomic::Ordering::Relaxed);
            // A persisted/in-memory patch replay floor also caps the prune:
            // sealed segments may hold a Patch frame not yet folded into the
            // block files, and deleting it would lose the update on restart.
            let patch_floor = self.min_table_patch_floor().unwrap_or(u64::MAX);
            let _ = self
                .txn
                .drop_sealed_wal_up_to(applied.min(mirrored).min(patch_floor))
                .await;
        }
        // The newest `Checkpoint { max_commit_ts }` in the WAL: how far a reopen
        // can trust the store, and therefore the only bound under which a
        // dropped entity's files may go.
        //
        // **A read failure must not become "no bound".** `unwrap_or(0)` read a
        // transient WAL error as a checkpoint of 0, and `0` means "nothing is
        // old enough to keep" - so one failed read released every pending
        // drop's files, including a drop the reopen was still going to undo.
        // A failed read instead skips the whole reclaim pass: leaving garbage
        // for the next tick is cheap, and deleting a table a crash can restore
        // is not.
        //
        // `0` from a **successful** read is different and does mean no bound:
        // the WAL holds no checkpoint frame, so a reopen replays from the
        // beginning, no drop can be undone, and every drop is reclaimable. (An
        // absent bound read as "nothing is old enough" would stop `Cleanup`
        // from ever removing anything on a fresh directory.)
        let Ok(checkpoint) = self.txn.applied_ts().await else {
            common::log_warn!(
                "cleanup: the checkpoint frame could not be read; skipping the drop reclaim this round"
            );
            return self.finish_cleanup().await;
        };
        self.reclaim_deprecated_segments(checkpoint).await?;
        self.finish_cleanup().await
    }

    /// The half of [`Self::cleanup`] that does not depend on the checkpoint
    /// bound: index chunks, the trigger's timestamp and the
    /// `CLEANUP` frame.
    async fn finish_cleanup(&self) -> Result<()> {
        let cleaned = self.cleanup_index_chunks().await;
        // `BGTaskProcessor` records the cleanup timestamp so the trigger can
        // skip ticks with nothing new to reclaim
        // (`background_process_impl.cpp:126-138`, `last_cleanup_ts_`).
        self.context
            .last_cleanup_ts
            .store(self.txn.current_ts(), std::sync::atomic::Ordering::Relaxed);
        // `NewTxn::Cleanup` is a transaction: its commit writes one `CLEANUP`
        // command carrying the begin ts (`CleanupTxnStore::ToWalEntry`), which
        // the reference's replay ignores. Without it a directory that ran a
        // cleanup has one frame less than the reference's.
        self.txn.append_cleanup().await?;
        cleaned
    }
}

/// Schema column indices needed by `plan` (plus `candidate` if an index scan
/// will still evaluate over the materialised rows). `None` means all schema
/// columns are needed.
fn plan_wanted_schema_cols(
    schema: &[String],
    plan: &LogicalPlan,
    candidate: Option<(&planner::index_scan::IndexScanCandidate, &[String])>,
) -> Option<Vec<usize>> {
    let loads = planner::column::LazyLoad::collect(plan);
    if loads.is_empty() {
        return None;
    }
    let mut wanted = Vec::new();
    for load in &loads {
        for col in &load.columns {
            if crate::is_search_hidden(col) {
                continue;
            }
            let idx = schema.iter().position(|s| s == col)?;
            wanted.push(idx);
        }
    }
    if let Some((cand, scan_columns)) = candidate {
        let mut expr_cols = std::collections::BTreeSet::new();
        planner::column::collect_expr_columns(&cand.index_filter, &mut expr_cols);
        if let planner::index_scan::IndexFilterEvaluator::Secondary(sec) = &cand.evaluator {
            expr_cols.insert(sec.column_id);
        }
        for ci in expr_cols {
            let name = scan_columns.get(ci)?;
            if !crate::is_search_hidden(name) {
                let idx = schema.iter().position(|s| s == name)?;
                wanted.push(idx);
            }
        }
    }
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.len() == schema.len() {
        return None;
    }
    Some(wanted)
}

/// `bm25_param_k1` / `bm25_param_b`, validated the way
/// `bound_select_statement_impl.cpp:239-252` validates them before writing the
/// values into `BM25Params`. Defaults: k1 = 1.2, b = 0.75.
fn parse_bm25_k1_b(params: &str) -> Result<(f64, f64)> {
    let get = |name: &str| -> Option<f64> {
        params
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .and_then(|(_, v)| v.trim().parse().ok())
    };
    let k1 = match get("bm25_param_k1") {
        Some(v) if v < 0.0 => {
            return Err(Error::Syntax(
                "bm25_param_k1 must be a non-negative float. default value: 1.2".into(),
            ))
        }
        Some(v) => v,
        None => 1.2,
    };
    let b = match get("bm25_param_b") {
        Some(v) if !(0.0..=1.0).contains(&v) => {
            return Err(Error::Syntax(
                "bm25_param_b must be in the range [0.0f, 1.0f]. default value: 0.75".into(),
            ))
        }
        Some(v) => v,
        None => 0.75,
    };
    Ok((k1, b))
}

/// Schema positions of the non-hidden table columns a search scan projects,
/// sorted and deduplicated.
fn search_output_columns(columns: &[String], schema: &[String]) -> Vec<usize> {
    let mut wanted: Vec<usize> = columns
        .iter()
        .filter(|c| !crate::is_search_hidden(c))
        .filter_map(|c| schema.iter().position(|s| s == c))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    wanted
}

/// The column a `MATCH TEXT` column spec names: `col`, `col^2`, `col@index`.
fn column_of(spec: &str) -> &str {
    spec.split('^')
        .next()
        .unwrap_or(spec)
        .split('@')
        .next()
        .unwrap_or(spec)
        .trim()
}

/// One stored cell as a value. A cell of a `VARCHAR` column (`keeps_text`,
/// [`crate::blocks::keeps_cell_text`]) is the text it was stored as; every other
/// cell goes through [`crate::blocks::parse_owned_value`], whose inference would
/// read `'007'` as the integer 7 and `iNF` as the float `inf`.
///
/// The stored form spells a NULL cell `null` and has no other way to say it, so
/// that one spelling still decodes as NULL.
pub(crate) fn decode_owned_cell(keeps_text: bool, cell: String) -> Value {
    if !keeps_text {
        return crate::blocks::parse_owned_value(cell);
    }
    if cell.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    Value::Str(cell)
}

/// The field qualifiers (`col:term`) a query string names, in order.
///
/// Used to tell "the grammar did not parse" apart from "the grammar parsed but
/// named a column outside the searched ones": the first is a reason to fall back
/// to the plain-term path, the second must not be, because the fallback would
/// search `title:foo` as ordinary text.
fn query_field_qualifiers(query: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for token in query.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
        let token = token.trim_matches('"');
        let Some((field, _)) = token.split_once(':') else {
            continue;
        };
        if field.is_empty()
            || !field.chars().all(|c| c.is_alphanumeric() || c == '_')
            || field.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        out.push(field);
    }
    out
}

/// [`planner::index_scan::FulltextIndex`] answered from a `TextIndex` the
/// caller already holds a read guard on.
///
/// `RowFulltextProvider` opens the index itself and, on a writer holding it,
/// falls back to matching each row's text - which needs the text column
/// decoded. A caller that only has row ids (the candidate-mask path) cannot
/// afford that and must not turn a busy index into "nothing matches"; it holds
/// the guard and passes it here instead.
struct LockedFulltexts<'a> {
    views: &'a [((usize, Option<String>), &'a crate::TextIndex)],
    /// Ascending live ids. Their positions are the evaluator's row ordinals.
    live: &'a [usize],
}

impl<'a> LockedFulltexts<'a> {
    fn view(&self, column: usize, index: Option<&str>) -> Option<&'a crate::TextIndex> {
        self.views
            .iter()
            .find(|((c, i), _)| *c == column && i.as_deref() == index)
            .map(|(_, guard)| *guard)
    }
}

impl planner::index_scan::FulltextIndex for LockedFulltexts<'_> {
    fn postings(&self, column: usize, index: Option<&str>, term: &str) -> Vec<u32> {
        let Some(guard) = self.view(column, index) else {
            return Vec::new();
        };
        let mut cursor = guard.term_cursor(term);
        let mut positions = Vec::new();
        // Postings and `live` are both ascending: walk them together instead
        // of binary-searching `live` for every posting.
        let mut live_at = 0usize;
        while let Some(doc) = cursor.doc() {
            let row = doc as usize;
            while live_at < self.live.len() && self.live[live_at] < row {
                live_at += 1;
            }
            if live_at < self.live.len() && self.live[live_at] == row {
                if materialization::reserve_elements::<u32>(1).is_err() {
                    // The evaluator checks the request budget before using
                    // this list, even if the interface reports no postings.
                    return Vec::new();
                }
                positions.push(live_at as u32);
            }
            cursor.advance(doc + 1);
        }
        positions
    }

    fn for_each_posting(
        &self,
        column: usize,
        index: Option<&str>,
        term: &str,
        visit: &mut dyn FnMut(u32),
    ) {
        let Some(guard) = self.view(column, index) else {
            return;
        };
        let mut cursor = guard.term_cursor(term);
        let mut live_at = 0usize;
        while let Some(doc) = cursor.doc() {
            let row = doc as usize;
            while live_at < self.live.len() && self.live[live_at] < row {
                live_at += 1;
            }
            if live_at < self.live.len() && self.live[live_at] == row {
                if materialization::reserve_elements::<u32>(1).is_err() {
                    return;
                }
                visit(live_at as u32);
            }
            cursor.advance(doc + 1);
        }
    }

    fn score(&self, column: usize, index: Option<&str>, doc: u32, terms: &[String]) -> f32 {
        let Some(doc_id) = self.live.get(doc as usize) else {
            return 0.0;
        };
        let Some(guard) = self.view(column, index) else {
            return 0.0;
        };
        crate::engine::state::bm25_score(guard, *doc_id as u64, terms)
    }
}

/// Whether a full-text index provider alone can evaluate `evaluator`.
fn evaluator_uses_only_fulltext(evaluator: &planner::index_scan::IndexFilterEvaluator) -> bool {
    use planner::index_scan::IndexFilterEvaluator;
    match evaluator {
        IndexFilterEvaluator::AllTrue
        | IndexFilterEvaluator::AllFalse
        | IndexFilterEvaluator::Fulltext(_)
        | IndexFilterEvaluator::FulltextGroup(_) => true,
        IndexFilterEvaluator::Secondary(_) => false,
        IndexFilterEvaluator::And(children) | IndexFilterEvaluator::Or(children) => {
            children.secondary.is_empty() && children.other.iter().all(evaluator_uses_only_fulltext)
        }
    }
}

/// Every `IndexFilterEvaluatorFulltext` leaf inside `evaluator`, in tree order.
fn collect_evaluator_fulltext_fields<'a>(
    evaluator: &'a planner::index_scan::IndexFilterEvaluator,
    out: &mut Vec<&'a planner::index_scan::IndexFilterEvaluatorFulltext>,
) {
    use planner::index_scan::IndexFilterEvaluator;
    match evaluator {
        IndexFilterEvaluator::Fulltext(field) => out.push(field),
        IndexFilterEvaluator::FulltextGroup(group) => out.extend(group.fields.iter()),
        IndexFilterEvaluator::And(children) | IndexFilterEvaluator::Or(children) => {
            if let Some(field) = &children.fulltext {
                out.push(field);
            }
            for child in &children.other {
                collect_evaluator_fulltext_fields(child, out);
            }
        }
        _ => {}
    }
}

/// Splits a top-level conjunction into its conjuncts, leaving anything that is
/// not an `AND` at that level whole.
///
/// A filter tree from a vector search is an `AND` of independent predicates
/// (`available_int = 1 AND filter_fulltext(…)`), and the mask builder answers
/// each one from a different source. Splitting them is what lets the full-text
/// side go to the inverted index instead of forcing the columnar evaluator to
/// handle a shape it does not have.
fn flatten_and<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::And(a, b) => {
            flatten_and(a, out);
            flatten_and(b, out);
        }
        other => out.push(other),
    }
}

/// Whether `expr` is nothing but `filter_fulltext` predicates joined by `AND`.
///
/// `Or` over a full-text predicate is not: the index can only say which rows a
/// term matches, and an `OR` with a plain predicate would need the union, not
/// the intersection, of two different sources.
/// A boxed future for [`Engine::disjunct_rows`].
///
/// The helper recurses through `AND` to intersect a disjunct's two sides, and a
/// self-referential `async fn` cannot prove its own `Send` - naming the boxed
/// form breaks the cycle (AGENTS.md §7.7/§7.9).
type DisjunctFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<std::collections::HashSet<u64>>>>
            + Send
            + 'a,
    >,
>;

/// The columns a filter needs projected for its non-full-text parts. Full-text
/// leaves are answered from their inverted index, so their text columns are not
/// read.
fn collect_columnar_filter_columns(expr: &Expr, out: &mut Vec<usize>) {
    match expr {
        Expr::FullText(..) => {}
        Expr::And(a, b) | Expr::Or(a, b) => {
            collect_columnar_filter_columns(a, out);
            collect_columnar_filter_columns(b, out);
        }
        Expr::Not(a) => collect_columnar_filter_columns(a, out),
        _ => collect_columns(expr, out),
    }
}

/// Evaluate one conjunct of a filter to a row bitmap over the projected batch.
///
/// Full-text subexpressions come from `resolved_fulltext` (their posting masks,
/// already resolved through the inverted index); every other part is evaluated
/// column-at-a-time by [`crate::columnar_filter::predicate_mask`]. `None` means
/// the shape needs the exact row provider.
fn eval_columnar_filter_mask(
    expr: &Expr,
    batch: &crate::columnar::Batch,
    seqs: &[usize],
    column_of: &dyn Fn(usize) -> Option<usize>,
    resolved_fulltext: &[(&Expr, Arc<common::RowBitmap>)],
) -> Option<common::RowBitmap> {
    // No full-text leaf in this subtree: evaluate the whole tree over columns.
    if crate::engine::state::fulltext_column(expr).is_none() {
        let mask = crate::columnar_filter::predicate_mask(expr, batch, column_of)?;
        let mut out = common::RowBitmap::new();
        for (row, keep) in mask.into_iter().enumerate() {
            if keep == Some(true) {
                if let Some(seq) = seqs.get(row) {
                    out.insert(*seq as u64);
                }
            }
        }
        return Some(out);
    }
    if pure_fulltext(expr) {
        return resolved_fulltext
            .iter()
            .find(|(resolved, _)| std::ptr::eq(*resolved, expr))
            .map(|(_, rows)| (**rows).clone());
    }
    match expr {
        Expr::And(a, b) => {
            let left = eval_columnar_filter_mask(a, batch, seqs, column_of, resolved_fulltext)?;
            let right = eval_columnar_filter_mask(b, batch, seqs, column_of, resolved_fulltext)?;
            Some(left.intersect(&right))
        }
        Expr::Or(a, b) => {
            let left = eval_columnar_filter_mask(a, batch, seqs, column_of, resolved_fulltext)?;
            let right = eval_columnar_filter_mask(b, batch, seqs, column_of, resolved_fulltext)?;
            Some(left.union(&right))
        }
        // A negated full-text predicate is left to the exact row provider: its
        // SQL three-valued logic over mixed children is not a bitmap complement.
        Expr::Not(_) => None,
        _ => None,
    }
}

fn pure_fulltext(expr: &Expr) -> bool {
    match expr {
        Expr::FullText(..) => true,
        Expr::And(a, b) | Expr::Or(a, b) => pure_fulltext(a) && pure_fulltext(b),
        _ => false,
    }
}

fn collect_fulltext_subexpressions<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if pure_fulltext(expr) {
        out.push(expr);
        return;
    }
    match expr {
        Expr::And(a, b) | Expr::Or(a, b) => {
            collect_fulltext_subexpressions(a, out);
            collect_fulltext_subexpressions(b, out);
        }
        Expr::Not(a) => collect_fulltext_subexpressions(a, out),
        _ => {}
    }
}

/// `Expr::eval` with each resolved full-text subexpression answered by its
/// exact index row set, preserving three-valued boolean logic for the remaining
/// tree.
fn eval_filter_with_fulltext(
    expr: &Expr,
    row: &[Value],
    row_id: u64,
    resolved: &[(&Expr, Arc<common::RowBitmap>)],
) -> Value {
    if let Some((_, rows)) = resolved
        .iter()
        .find(|(resolved_expr, _)| std::ptr::eq(*resolved_expr, expr))
    {
        return Value::Bool(rows.contains(row_id));
    }
    match expr {
        Expr::And(a, b) => {
            let (x, y) = (
                eval_filter_with_fulltext(a, row, row_id, resolved),
                eval_filter_with_fulltext(b, row, row_id, resolved),
            );
            match (x, y) {
                (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                _ => Value::Null,
            }
        }
        Expr::Or(a, b) => {
            let (x, y) = (
                eval_filter_with_fulltext(a, row, row_id, resolved),
                eval_filter_with_fulltext(b, row, row_id, resolved),
            );
            match (x, y) {
                (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                _ => Value::Null,
            }
        }
        Expr::Not(a) => match eval_filter_with_fulltext(a, row, row_id, resolved) {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        _ => expr.eval(row),
    }
}

fn tokenizer_is_sparsegram(tokenizer: &TextTokenizer) -> bool {
    tokenizer
        .analyzer()
        .is_some_and(|analyzer| analyzer.to_ascii_lowercase().starts_with("sparsegram"))
}

/// Whether any `Expr::FullText` leaf in `expr` resolves to a sparse-gram index.
/// Only decides the whole-scan cache bypass; per-leaf matching uses its tokenizer.
fn fulltext_has_sparsegram(engine: &Engine, table: &str, columns: &[String], expr: &Expr) -> bool {
    match expr {
        Expr::FullText(column, _, options) => {
            let Some(name) = columns.get(*column) else {
                return false;
            };
            if let Some(index_name) = planner::fulltext_index_option(options) {
                let options = format!("index={index_name}");
                match engine.fulltext_filter_record(table, name, &options) {
                    Ok(Some((_, tokenizer))) => tokenizer_is_sparsegram(&tokenizer),
                    _ => false,
                }
            } else {
                tokenizer_is_sparsegram(&engine.index_tokenizer(table, name))
            }
        }
        Expr::And(a, b) | Expr::Or(a, b) => {
            fulltext_has_sparsegram(engine, table, columns, a)
                || fulltext_has_sparsegram(engine, table, columns, b)
        }
        Expr::Not(a) => fulltext_has_sparsegram(engine, table, columns, a),
        _ => false,
    }
}

/// Every column position `expr` reads, appended to `out`.
///
/// Used to project a filtered scan onto the columns its predicate names: a
/// `WHERE id < 10` must not decode the embedding or the text column
/// (`docs/SPANN_DESIGN.md` §12.5).
/// Whether any column position `expr` names is the remap's "missing" marker.
///
/// [`crate::engine::state::remap_columns`] answers `usize::MAX` for a position
/// the scan's projection does not carry. An index lookup on that position would
/// silently read the wrong column, so the caller refuses instead.
fn mentions_missing_column(expr: &Expr) -> bool {
    let mut positions = Vec::new();
    collect_columns(expr, &mut positions);
    positions.contains(&usize::MAX)
}

fn collect_columns(expr: &Expr, out: &mut Vec<usize>) {
    match expr {
        Expr::Column(pos) => out.push(*pos),
        Expr::FullText(pos, _, _) | Expr::Regex(pos, _) => out.push(*pos),
        Expr::Literal(_) => {}
        Expr::Cmp(a, _, b) | Expr::And(a, b) | Expr::Or(a, b) | Expr::Binary(a, _, b) => {
            collect_columns(a, out);
            collect_columns(b, out);
        }
        Expr::Not(a) | Expr::IsNull(a, _) => collect_columns(a, out),
        Expr::Like(a, b, _, _) => {
            collect_columns(a, out);
            collect_columns(b, out);
        }
        Expr::In(a, list, _) => {
            collect_columns(a, out);
            for item in list {
                collect_columns(item, out);
            }
        }
        Expr::Func { args, .. } => {
            for arg in args {
                collect_columns(arg, out);
            }
        }
    }
}

/// Relative coarse-score pruning (`alpha`) + coarse-order early exit (`beta`),
/// mirroring kANNolo's `RerankIndex` with `residuals = false`.
///
/// `candidates` must be in coarse-score order (best first) and deduplicated.
/// Scoring is done in small batches so a batch-read column scorer keeps block
/// locality; early exit is checked after each candidate inside an already-fetched
/// batch. Returns `(row_id, rerank_score)` best-first.
pub(crate) fn budget_rerank_select(
    candidates: Vec<(i64, f64)>,
    topn: usize,
    alpha: f64,
    beta: usize,
    mut score_many: impl FnMut(&[i64]) -> Result<HashMap<i64, f64>>,
) -> Result<Vec<(i64, f64)>> {
    if candidates.is_empty() || topn == 0 {
        return Ok(Vec::new());
    }
    let mut cands = candidates;
    if alpha > 0.0 {
        let kth = topn.min(cands.len()) - 1;
        let reference = cands[kth].1;
        let threshold = reference - reference.abs() * alpha;
        cands.retain(|&(_, s)| s >= threshold);
    }
    if cands.is_empty() {
        return Ok(Vec::new());
    }
    if beta == 0 || cands.len() <= topn {
        let ids: Vec<i64> = cands.iter().map(|x| x.0).collect();
        let mut scored: Vec<(i64, f64)> = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(256) {
            let map = score_many(chunk)?;
            for &id in chunk {
                if let Some(&s) = map.get(&id) {
                    scored.push((id, s));
                }
            }
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        scored.truncate(topn);
        return Ok(scored);
    }

    let mut top: Vec<(i64, f64)> = Vec::with_capacity(topn);
    let batch_size = topn.saturating_add(beta).clamp(16, 128);
    let mut stalls = 0usize;
    'outer: for batch in cands.chunks(batch_size) {
        let ids: Vec<i64> = batch.iter().map(|x| x.0).collect();
        let map = score_many(&ids)?;
        for &(id, _) in batch {
            let Some(&sc) = map.get(&id) else {
                continue;
            };
            if top.len() < topn {
                top.push((id, sc));
                top.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.0.cmp(&b.0))
                });
                continue;
            }
            let worst = top.last().map(|x| x.1).unwrap_or(f64::NEG_INFINITY);
            if sc > worst {
                top.push((id, sc));
                top.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.0.cmp(&b.0))
                });
                top.truncate(topn);
                stalls = 0;
            } else {
                stalls += 1;
                if stalls >= beta {
                    break 'outer;
                }
            }
        }
    }
    top.truncate(topn);
    Ok(top)
}

fn set_fusion_score(values: &mut [Value], columns: &[String], score: f64, sim: f64, dist: f64) {
    let table_count = columns
        .iter()
        .filter(|c| !crate::is_search_hidden(c))
        .count();
    for (hi, c) in columns
        .iter()
        .filter(|c| crate::is_search_hidden(c))
        .enumerate()
    {
        if table_count + hi >= values.len() {
            break;
        }
        values[table_count + hi] = match c.as_str() {
            "#_similarity" => Value::Float(sim),
            "#_distance" => Value::Float(dist),
            "#_score" => Value::Float(score),
            _ => values[table_count + hi].clone(),
        };
    }
}

fn fusion_param(params: &str, key: &str) -> Option<String> {
    params
        .split(';')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().to_string())
}
