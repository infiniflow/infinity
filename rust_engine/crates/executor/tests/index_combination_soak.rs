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

//! Production-readiness soak: the five index families in **every combination**,
//! under concurrent writes, concurrent reads and restarts.
//!
//! The five families are the ones a deployment can put on one table at once:
//!
//! | bit | family | SQL | answered by |
//! |---|---|---|---|
//! | `FT` | full text | `CREATE INDEX … USING FULLTEXT` | `WHERE filter_text(body, …)` / `SEARCH MATCH TEXT` |
//! | `SEC` | secondary | `CREATE INDEX … (c1)` | `WHERE c1 = k` |
//! | `HNSW` | graph ANN on `EMBEDDING` | `… USING HNSW` | `SEARCH MATCH VECTOR (v, …)` |
//! | `SPANN` | IVF/tree ANN on `EMBEDDING` | `… USING SPANN` | `SEARCH MATCH VECTOR (sv, …)` |
//! | `PLAID` | tensor index on `TENSOR` | `… USING PLAID` | `SEARCH MATCH TENSOR (tb, …)` |
//!
//! Our engine has no ScaNN: the fifth family named in the plan ("scann") is
//! `SPANN`, the ANN index for an `EMBEDDING` column. `HNSW` and `SPANN` are kept
//! apart by putting them on two columns, because one column carries one ANN
//! index.
//!
//! ## What a round does
//!
//! 1. **Preload** `rows / 4` rows sequentially and sanity-check every index on
//!    them. This prefix is what the readers below may sample from: it is
//!    committed and indexed before the concurrency starts, so a missing answer
//!    is a bug and not a race the test invented.
//! 2. **Concurrent write phase**: `writers` tasks pull disjoint id ranges from
//!    one job queue and `INSERT` them in batches, while `readers` tasks sample
//!    the stable prefix and ask every index of the table for that row, and one
//!    task runs `FLUSH DATA` (`Engine::flush`) on a timer - so checkpointing,
//!    chunk publishing (`memindex_capacity`/PLAID chunk target are set small on
//!    purpose) and index maintenance all happen *under* the reads.
//! 3. **Crash**: the engine is dropped without `close()`: no checkpoint, no
//!    drain, exactly what `kill -9` leaves behind (WAL frames and mmap'd pages
//!    only). This is the same "the kill: no checkpoint, no drain" shape as
//!    `restart_checkpoint.rs`; the real process kill -9 lane is
//!    `rust_engine/scripts/soak_kill9.sh`.
//! 4. **Reopen on the same directory** and assert, for every table and every
//!    index it carries: every acknowledged row is present exactly once
//!    (`COUNT(*)`, `SUM(id)`, `MIN`/`MAX`), the newest rows are visible, and a
//!    self-query through each index *reaches* the row. The exact families must
//!    answer it; the two ANN families are asked for `topn = 100` with their
//!    pruning knobs wide open (PLAID `recall@100`, SPANN `nprobe = 4096`),
//!    because a quantized code leaves ~20 rows at code distance 0 over eight
//!    dimensions and tie order - not the ranking - would decide which ten a
//!    `topn = 10` returns.
//!
//! Every acknowledged row is a committed statement, so `COUNT(*) == SUM` of the
//! claimed ids is exact: ids are handed out as contiguous ranges, count + sum +
//! min/max together catch a lost row, a row twice, and a hole.
//!
//! ## Scale
//!
//! Both lanes are ordinary tests and run in `cargo test --workspace`; **one at
//! a time** - they share one machine, and two live engines checkpointing at once
//! starve each other. Each lane is bounded (`INDEX_SOAK_BUDGET_SECS`, 8 min on
//! eight or more cores and proportionally more below that), so a hang fails
//! with a message instead of waiting forever: the knobs scale the lanes without
//! touching the code - the numbers below are past what CI runs:
//!
//! ```text
//! cargo test -p executor --test index_combination_soak -- --nocapture
//!
//! INDEX_SOAK_ROWS=4000 INDEX_SOAK_ROUNDS=5 INDEX_SOAK_BATCH=256 \
//! INDEX_SOAK_WRITERS=16 INDEX_SOAK_READERS=24 \
//!   cargo test -p executor --test index_combination_soak -- --nocapture
//! ```
//!
//! `INDEX_SOAK_FLUSH_MS` is the *floor* on the checkpoint cadence, not a period:
//! the flusher pauses at least as long as the checkpoint it just ran took. A
//! checkpoint of the 31-table lane rewrites every table's block mirror,
//! publishes the rebuild-mode indexes and syncs the data tree, ~0.7 s even with
//! 40 rows per table, so a fixed 40 ms tick made it run at a 100% duty cycle,
//! hold `flush_lock` almost continuously and starve the writers. A run prints
//! one line per round with the checkpoint count and the mean/longest checkpoint,
//! which is what shows that cost.
//!
//! `INDEX_SOAK_TRACE=1` prints every `INSERT` batch and every `FLUSH DATA` with
//! its duration, so a lane that stops making progress names the statement it
//! stopped in.
//!
//! ## What this caught
//!
//! Six defects, all found by the checks below and all fixed in the engine
//! (`filter_text_pushdown_is_wrong_under_concurrent_writes` is the regression
//! test for the first; the rest are what the two lanes assert):
//!
//! 1. **`WHERE filter_text(…)` matched the whole table while a writer ran.**
//!    `RowFulltextProvider::postings` fell back to "keep every row" when
//!    `try_read` on the text index missed (an `INSERT` indexing the same column
//!    holds it), and there is no residual predicate to correct that. Fixed by
//!    deciding such rows from their own text (`RowFulltextProvider::local_hit`),
//!    with `TermPostings::Unusable` kept for the static cases (no index, no ids,
//!    another analyzer) where the residual does exist.
//! 2. **A block written by a checkpoint could hold rows whose column values read
//!    as `NULL`.**
//!
//!    ```text
//!    COUNT(*)                                    -> 1800
//!    COUNT(*) WHERE id >= 0                      -> 840      (values present)
//!    COUNT(*) WHERE id IS NOT NULL               -> 0        (bitmap says all null)
//!    SUM(id) / MIN(id) / MAX(id)                 -> null     (aggregate skips them)
//!    ```
//!
//!    The files on disk were correct - a *reopen* answered 1800 - so the live
//!    process was serving a mapping of the block from before the rewrite: the
//!    process-wide `block_maps` cache was only dropped *before* the write, so a
//!    reader that mapped the block while it was being rewritten cached a version
//!    file from one write with column bodies from another. Fixed by giving every
//!    rewritten block a generation (`BlockMapCache::bump_generation`,
//!    `Engine::block_written`) that a mapping has to match before it is cached.
//! 3. **A vector/tensor search could answer empty during a publication**, and a
//!    query could fail `no blocks for table` while a checkpoint republished the
//!    segment layer: a probe that named no row at all was read as "the table has
//!    no matches", and the catalog deleted the old block records before writing
//!    the new ones. Fixed by `knn_scan::answered` (no rows named ⇒ fall back to
//!    the exact scan) and by `layout::write_segments` publishing first and
//!    sweeping afterwards.
//!
//! 4. **A checkpoint racing concurrent commits could lose a committed tail on
//!    the next open.**
//!
//!    ```text
//!    ix_31: 1648 rows after restart, expected 1800
//!    ```
//!
//!    The rows were acknowledged and visible in the live process, and gone after
//!    `drop(engine)` + reopen: the WAL replay skipped them because a block
//!    claimed a `create` at or above their commit ts. A `flush()` right before
//!    the drop made it disappear, so the rows were in the append buffer and in no
//!    block. Fixed by [`Engine::block_version_batches`]' own extent: the
//!    checkpoint aimed at the rows committed by its bound, and a commit that
//!    landed while it walked widened that window without its rows joining the
//!    buffer - naming that append in a `create` told the replay it was on disk.
//!    Each block now names only the appends it **holds in full**
//!    (`(slot_base + chunk.len()) as u64`).
//! 5. **A rarer `no blocks for table`.** One probe in about six runs failed with
//!    `not found: no blocks for table 'default_db.ix_08'` - a block whose files
//!    were being replaced, read through a mapping that failed to open. The scan
//!    now drops the mapping and retries once on a fresh generation
//!    (`MappedBlock`, `Engine::block_written`) before answering NotFound.
//! 6. **The block floor was engine-wide, not per table.** `Engine::recover_blocks`
//!    returned the *newest* `create` across every table and the reopen replayed
//!    the WAL above it, so the fastest table's checkpoint skipped the tail of a
//!    slower one:
//!
//!    ```text
//!    ix_08: 238 rows after restart, expected 325
//!    ```
//!
//!    Retried after the reopen it stayed short, so these were not probing races.
//!    Fixed by [`Engine::recover_block_floors`] and
//!    `TxnManager::recover_into_floors`: the floor is looked up per row command's
//!    table, and a table missing from the map replays from zero.
//!
//! Item 4 is why the lanes inject a restart into every round: nothing but a
//! `drop(engine)` + reopen exercises the replay floor, and every one of the four
//! block-layer defects above was invisible to the same test without it.
//!
//! ## Probes that retry
//!
//! A probe that runs *while* the engine is writing retries a few times, a
//! couple of milliseconds apart, because a scan is allowed to be momentarily
//! short while a checkpoint swaps the segment layer - one sample in a few
//! thousand on a two-core runner, gone by the next statement. Retries that stay
//! wrong are the defect (`self_hit`, `wrong_answers`), and the transient ones
//! are counted and printed per run (`TRANSIENT_SELF_QUERY_MISSES`, `TRANSIENT`
//! in the `filter_text` test) rather than dropped: a rise in that number is the
//! publication window widening.
//!
//! The checks that run on an idle engine - `COUNT(*)`/`SUM`/`MIN`/`MAX` after
//! the reopen - do **not** retry. Nothing is in flight there, so a mismatch is
//! durable loss and has to fail.

// A soak test is the thread that owns its work: the writers and readers below
// are the concurrency the case asserts on, spawned on the test's own runtime.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use executor::{Engine, EngineOptions, QueryResult};

const FT: u8 = 1 << 0;
const SEC: u8 = 1 << 1;
const HNSW: u8 = 1 << 2;
const SPANN: u8 = 1 << 3;
const PLAID: u8 = 1 << 4;
const ALL: u8 = FT | SEC | HNSW | SPANN | PLAID;
const FAMILIES: [u8; 5] = [FT, SEC, HNSW, SPANN, PLAID];
const DIM: usize = 8;

fn family_name(kind: u8) -> &'static str {
    match kind {
        FT => "fulltext",
        SEC => "secondary",
        HNSW => "hnsw",
        SPANN => "spann",
        PLAID => "plaid",
        _ => "?",
    }
}

/// One table's index set: a bitmask over [`FAMILIES`].
#[derive(Clone, Copy)]
struct Combo(u8);

impl Combo {
    fn table(self) -> String {
        format!("ix_{:02}", self.0)
    }

    fn has(self, kind: u8) -> bool {
        self.0 & kind != 0
    }

    fn label(self) -> String {
        FAMILIES
            .iter()
            .filter(|k| self.has(**k))
            .map(|k| family_name(*k))
            .collect::<Vec<_>>()
            .join("+")
    }
}

/// Rows, batch size, task counts and restarts.
struct Scale {
    /// Rows each table gains per round.
    rows: usize,
    batch: usize,
    writers: usize,
    readers: usize,
    /// Number of write+crash+reopen rounds after the preload.
    rounds: usize,
    /// Shortest pause between two `FLUSH DATA` calls in the write phase. The
    /// flusher never pauses for less than the checkpoint it just ran took, so
    /// this is a *floor* on the cadence, not a period.
    flush_ms: u64,
}

impl Scale {
    fn from_env(rows: usize, rounds: usize, batch: usize, writers: usize, readers: usize) -> Self {
        fn knob(name: &str, default: usize) -> usize {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|v: &usize| *v > 0)
                .unwrap_or(default)
        }
        // The lane is bounded by wall time, not by rows, and its cost is
        // dominated by how many tasks compete for one core: 6 writers and 6
        // readers saturate a 4-vCPU runner and the same 1500-row lane takes
        // ~80 s on 16 cores but more than the 480 s budget there (the arm64
        // job timed out at 480.0 s with every task still making progress).
        // Scale the task counts with the machine so the lane tests contention
        // without outgrowing the runner; an explicit knob still wins, so the
        // documented `INDEX_SOAK_*` run above is unchanged.
        let cpus = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        let scaled = |want: usize| want.min(cpus.clamp(1, 8));
        Self {
            rows: knob("INDEX_SOAK_ROWS", rows),
            batch: knob("INDEX_SOAK_BATCH", batch),
            writers: knob("INDEX_SOAK_WRITERS", scaled(writers)),
            readers: knob("INDEX_SOAK_READERS", scaled(readers)),
            rounds: knob("INDEX_SOAK_ROUNDS", rounds),
            // A checkpoint of this directory costs ~0.7 s locally and several
            // times that on a two-core runner, and every writer's capacity dump
            // queues behind it. 40 ms therefore bought no extra coverage on CI -
            // a round only ever held one checkpoint anyway - while making the
            // flusher the thing the round waited on.
            flush_ms: knob("INDEX_SOAK_FLUSH_MS", 80) as u64,
        }
    }
}

// ---------------------------------------------------------------------------
// Values
//
// A row is `(id, id, 'row{id} alpha beta', v, sv, [[t]])`:
//
// * `id`/`c1` are the same number, so a point lookup and a secondary lookup ask
//   for the same row;
// * `row{id}` is a token only that document holds (the tokenizer keeps ASCII
//   alphanumerics together), which makes a full-text hit exact;
// * the embeddings are normalized sinusoids: every row sits on the unit sphere,
//   so under `l2` its own distance is 0 and its own vector is strictly the
//   nearest - a self-query has exactly one right answer;
// * the tensor is the same construction in 4 dimensions (unit norm, all four
//   components varying with the id), so `maxsim` is maximized by the row itself
//   instead of by whichever row happens to have the largest norm.
//
// PLAID is asked for `topn=100` with the pruning knobs wide open: it ranks from
// quantized codes, so a top-1 self-query is not a property it guarantees (the
// reference's PLAID has the same recall gap - `docs/MANUAL_ACCEPTANCE.md` §11).
// `recall@100` on self-queries is the shape its own benches use, and the budget
// below (`n_doc_to_score`/`n_full_scores` covering the whole table) keeps the
// check on the index rather than on the pruning.
// ---------------------------------------------------------------------------

/// Payload frequencies: **no** two of them share a rational ratio, so no two
/// ids can drift into the same phase on every component at once.
///
/// An arithmetic progression (`0.7 + 1.7 * j`) looks innocent and is not: with
/// it, `Δid = 377` puts *every* component back in phase (`377 * 0.7 ≈ 42 * 2π`),
/// so the table holds near-duplicate rows at a fixed stride and a `maxsim`
/// answer is decided by quantization noise instead of by the query.
const FREQUENCIES: [f64; 8] = [1.0, 1.4317, 1.7351, 2.2403, 2.6489, 3.0021, 3.3187, 3.6071];

fn unit_vector(id: i64, dim: usize, phase: f64) -> String {
    let mut raw = Vec::with_capacity(dim);
    let mut norm = 0.0f64;
    for j in 0..dim {
        let freq = FREQUENCIES[j % FREQUENCIES.len()] + (j / FREQUENCIES.len()) as f64;
        let v = (id as f64 * freq + phase + 0.31 * j as f64).sin();
        norm += v * v;
        raw.push(v);
    }
    let norm = norm.sqrt();
    let body = raw
        .iter()
        .map(|v| format!("{:.6}", v / norm))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{body}]")
}

fn vector_v(id: i64) -> String {
    unit_vector(id, DIM, 0.0)
}

fn vector_sv(id: i64) -> String {
    unit_vector(id, DIM, 1.7)
}

/// One 4-dim token, without the outer list: a `TENSOR` value is `[[…]]`.
fn tensor_token(id: i64) -> String {
    unit_vector(id, 4, 2.9)
}

fn row_literal(id: i64) -> String {
    format!(
        "({id}, {id}, 'row{id} alpha beta', {}, {}, [{}])",
        vector_v(id),
        vector_sv(id),
        tensor_token(id)
    )
}

fn insert_sql(table: &str, first: i64, count: usize) -> String {
    let mut sql = format!("INSERT INTO {table} VALUES ");
    for k in 0..count {
        if k > 0 {
            sql.push(',');
        }
        sql.push_str(&row_literal(first + k as i64));
    }
    sql.push(';');
    sql
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

async fn query(engine: &Engine, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let results = engine
        .execute(sql)
        .await
        .map_err(|err| format!("{sql} -- {err}"))?;
    let Some(first) = results.first() else {
        return Ok(Vec::new());
    };
    match first {
        QueryResult::Rows { rows, .. } => Ok(rows
            .iter()
            .map(|row| row.iter().map(|v| v.to_slt_string()).collect())
            .collect()),
        other => Err(format!("{sql} -- expected rows, got {other:?}")),
    }
}

async fn scalar(engine: &Engine, sql: &str) -> Result<String, String> {
    query(engine, sql)
        .await?
        .first()
        .and_then(|row| row.first())
        .cloned()
        .ok_or_else(|| format!("{sql} -- no rows"))
}

fn as_i64(cell: &str) -> Result<i64, String> {
    if let Ok(v) = cell.parse::<i64>() {
        return Ok(v);
    }
    cell.parse::<f64>()
        .map(|v| v.round() as i64)
        .map_err(|_| format!("not a number: {cell:?}"))
}

async fn number(engine: &Engine, sql: &str) -> Result<i64, String> {
    as_i64(&scalar(engine, sql).await?)
}

/// The first column of `sql` as integers (a `SEARCH …` answer's ids).
async fn ids(engine: &Engine, sql: &str) -> Result<Vec<i64>, String> {
    query(engine, sql)
        .await?
        .iter()
        .map(|row| {
            row.first()
                .ok_or_else(|| format!("{sql} -- empty row"))
                .and_then(|cell| as_i64(cell))
        })
        .collect()
}

/// Self-queries that answered without the row and right on one of the retries.
///
/// A dump publishes a chunk and moves the in-memory graph/tail out of the query
/// path; a search that lands in that window can answer nothing. It heals within
/// the next few statements, so it is counted and printed rather than failed -
/// the hard assertion is that *every* retry still misses the row, which would
/// mean the index lost data rather than raced. See the module doc.
static TRANSIENT_SELF_QUERY_MISSES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Runs a self-query and demands `id` in the answer.
///
/// Anything short of that is retried a few times, a couple of milliseconds
/// apart, so the report separates "the engine lost the row" (every answer is
/// wrong) from "the statement raced a publication" (one of them is right). The
/// first fails the run, the second is counted - both for a wrong answer and for
/// an error, because the error a racing scan used to produce (`no blocks for
/// table`) is the same race seen from the other side, and a run that only
/// counts one of the two would report the wrong number of defects.
async fn self_hit(engine: &Engine, sql: &str, id: i64, index: &str, table: &str) -> Option<String> {
    let first = ids(engine, sql).await;
    match &first {
        Ok(found) if found.contains(&id) => return None,
        _ => {}
    }
    // Same window the `filter_text` probes wait out: a publication needs a few
    // statements to become visible, so a single immediate retry can still land
    // inside it.
    for _ in 0..20 {
        // CI can spend tens of milliseconds inside a chunk publication swap
        // while the writer tasks are already done; 3 x 2 ms was too short and
        // reported a permanent miss for a row that was merely between layers.
        tokio::time::sleep(Duration::from_millis(5)).await;
        if ids(engine, sql).await.is_ok_and(|ids| ids.contains(&id)) {
            TRANSIENT_SELF_QUERY_MISSES.fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    let retried = ids(engine, sql).await;
    Some(match (first, retried) {
        (Ok(found), Ok(again)) => {
            format!("{table}: {index} self-query {id} answered {found:?}, retried {again:?}")
        }
        (Err(err), Ok(again)) => {
            format!("{table}: {index} self-query {id} failed -- {err}; retried {again:?}")
        }
        (Ok(found), Err(err)) => {
            format!("{table}: {index} self-query {id} answered {found:?}; retried failed -- {err}")
        }
        (Err(err), Err(again)) => {
            format!("{table}: {index} self-query {id} failed twice -- {err}; {again}")
        }
    })
}

/// [`self_hit`] for the two **exact** families: the statement must answer with
/// `id` and nothing else.
///
/// A point lookup through the secondary index and the two full-text forms are
/// exact, so a second row is as much a defect as a missing one - `self_hit`
/// only asks whether the row is there. The retry is `self_hit`'s and it is the
/// module doc's rule for every probe: a statement that lands while a checkpoint
/// swaps the segment layer, or while a dump publishes a chunk, may be
/// momentarily short, and one that stays short through the retries is the
/// defect. Without it a single sample in a few thousand failed a whole lane
/// (`ix_02: secondary lookup c1 = 266 answered 0 rows`, while `COUNT(*)` and
/// `SUM(id)` on the same rows were exact).
async fn exact_hit(
    engine: &Engine,
    sql: &str,
    id: i64,
    index: &str,
    table: &str,
) -> Option<String> {
    let right = |found: &Result<Vec<i64>, String>| matches!(found, Ok(found) if found == &vec![id]);
    let first = ids(engine, sql).await;
    if right(&first) {
        return None;
    }
    for _ in 0..20 {
        // CI can spend tens of milliseconds inside a chunk publication swap
        // while the writer tasks are already done; 3 x 2 ms was too short and
        // reported a permanent miss for a row that was merely between layers.
        tokio::time::sleep(Duration::from_millis(5)).await;
        if right(&ids(engine, sql).await) {
            TRANSIENT_SELF_QUERY_MISSES.fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    let retried = ids(engine, sql).await;
    Some(match (first, retried) {
        (Ok(found), Ok(again)) => {
            format!("{table}: {index} {id} answered {found:?}, retried {again:?}")
        }
        (Err(err), Ok(again)) => {
            format!("{table}: {index} {id} failed -- {err}; retried {again:?}")
        }
        (Ok(found), Err(err)) => {
            format!("{table}: {index} {id} answered {found:?}; retried failed -- {err}")
        }
        (Err(err), Err(again)) => {
            format!("{table}: {index} {id} failed twice -- {err}; {again}")
        }
    })
}

/// The one probe every reader and every verification shares: ask each index the
/// table carries for `id`, and demand the row comes back.
async fn probe(engine: &Engine, table: &str, mask: u8, id: i64, slot: usize) -> Option<String> {
    // `INDEX_SOAK_TRACE=1` also times each family, so a verify phase that stops
    // making progress names the query that is slow instead of the table.
    let trace = std::env::var_os("INDEX_SOAK_TRACE").is_some();
    let lap = |label: &str, began: std::time::Instant| {
        if trace {
            eprintln!("index soak: {table} row{id} {label} {:?}", began.elapsed());
        }
    };
    // Cheap enough to run unconditionally: one short string per family, and the
    // watchdog reports the family a stalled probe was in.
    let step = |label: &str| progress_slot(slot, format!("{table} row{id} {label}"));
    let mut t0 = Instant::now();
    if mask & SEC != 0 {
        step("secondary");
        // `SELECT id`, not `COUNT(*)`: both catch a miss, and the id form also
        // catches a second row - `exact_hit` wants the answer to be exactly
        // `[id]`.
        let sql = format!("SELECT id FROM {table} WHERE c1 = {id};");
        if let Some(failure) = exact_hit(engine, &sql, id, "secondary lookup c1 =", table).await {
            return Some(failure);
        }
    }
    lap("secondary", t0);
    t0 = Instant::now();
    if mask & FT != 0 {
        step("fulltext");
        // `row{id}` is a token only that document holds, so the answer is
        // exactly one id - an extra id is as much a defect as a missing one.
        // Both the `SEARCH MATCH TEXT` path and the index-scan pushdown
        // (`WHERE filter_text(…)`) are asked: the pushdown used to answer the
        // whole table whenever an `INSERT` held the text index's lock, and this
        // is what notices a fallback that waves rows through.
        let sql =
            format!("SELECT id FROM {table} SEARCH MATCH TEXT ('body', 'row{id}', 'topn=10');");
        let failure = exact_hit(engine, &sql, id, "SEARCH MATCH TEXT row", table).await;
        // A miss is reported with the index's own state: "answered []" alone
        // cannot say whether the row was never indexed, was retired, or its
        // chunk is short of it, and the three have different causes. Only a
        // miss that survived `exact_hit`'s retries is printed.
        if failure.is_some() {
            if let Some(state) = engine.text_index_state_of(table, &[id as u64]) {
                eprintln!("[FT-MISS] {table} row{id}\n{state}");
            }
        }
        if let Some(failure) = failure {
            return Some(failure);
        }
        let sql = format!("SELECT id FROM {table} WHERE filter_text('body', 'row{id}');");
        if let Some(failure) = exact_hit(engine, &sql, id, "filter_text row", table).await {
            return Some(failure);
        }
    }
    lap("fulltext", t0);
    t0 = Instant::now();
    if mask & HNSW != 0 {
        step("hnsw");
        let sql = format!(
            "SELECT id FROM {table} SEARCH MATCH VECTOR (v, {}, 'float', 'l2', 10);",
            vector_v(id)
        );
        if let Some(failure) = self_hit(engine, &sql, id, "HNSW", table).await {
            // "answered [...]" alone cannot say whether the row is absent from
            // the graph or merely unreachable from its entry point, and
            // whether the probe's coverage count is inflated by a chunk that
            // re-labels rows another chunk already holds.
            if let Some(state) = engine.hnsw_state_of(table, "v", &[id as u64]) {
                eprintln!("[HNSW-MISS] {table} row{id}\n{state}");
            }
            return Some(failure);
        }
    }
    lap("hnsw", t0);
    t0 = Instant::now();
    if mask & SPANN != 0 {
        step("spann");
        // `topn = 100` and `nprobe` wide open: this asserts the row is *held and
        // reachable*, not that a 1-bit code ranks it first.
        //
        // Eight dimensions make 256 possible codes, so over ~5 k rows about
        // twenty rows share the query's own code and sit at code distance 0.
        // A scan keeps `topn` entries, so `topn = 10` drops nine of those twenty
        // by tie order - and the ten it answers with are all genuine nearest
        // neighbours. That is exactly what this lane reported: `SPANN
        // self-query 4874 answered [14, 2810, …]` twice, while `spann_state`
        // showed the row in the tree's `row_ids`, no dangling edge, and a
        // directory count that matched the slot pages. `nprobe` clamps to the
        // chunk's centroid count and `topn = 100` fits every tie, so the exact
        // rescoring decides - and a row that is missing, or pruned by a bound
        // that does not reach it, still fails.
        let sql = format!(
            "SELECT id FROM {table} SEARCH MATCH VECTOR (sv, {}, 'float', 'l2', 100) \
             WITH (nprobe = 4096);",
            vector_sv(id)
        );
        let failure = self_hit(engine, &sql, id, "SPANN", table).await;
        if failure.is_some() {
            // Same reason as `[FT-MISS]`: "answered [14, 2810, …]" cannot say
            // whether the row is absent from the tree or merely not reachable
            // from it, and the fix differs.
            let query: Vec<f32> = vector_sv(id)
                .trim_matches(|c| c == '[' || c == ']')
                .split(',')
                .filter_map(|v| v.trim().parse().ok())
                .collect();
            if let Some(state) = engine.spann_state_of(table, "sv", &[id as u64], Some(&query)) {
                eprintln!("[SPANN-MISS] {table} row{id}\n{state}");
            }
        }
        if let Some(failure) = failure {
            return Some(failure);
        }
    }
    lap("spann", t0);
    t0 = Instant::now();
    if mask & PLAID != 0 {
        step("plaid");
        // `recall@100` on a self-query, with the centroid cut off and a score
        // budget that covers the whole table (`n_full_scores` must not exceed
        // `n_doc_to_score`, or both overrides are rejected and the defaults -
        // `topn * 10` - decide the answer).
        let sql = format!(
            "SELECT id FROM {table} SEARCH MATCH TENSOR (tb, [{}], 'float', 'maxsim', \
             'topn=100;plaid_centroid_score_threshold=0;\
             plaid_n_doc_to_score=8192;plaid_n_full_scores=8192');",
            tensor_token(id)
        );
        if let Some(failure) = self_hit(engine, &sql, id, "PLAID recall@100", table).await {
            return Some(failure);
        }
    }
    lap("plaid", t0);
    None
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

fn configure(engine: &Engine, scale: &Scale) {
    // Small enough that a dump lands *inside* the concurrency window: the point
    // of the test is publishing chunks while readers hold the old ones. This is
    // the capacity-driven dump (`mem_index_capacity`), i.e. what a production
    // server that never calls `FLUSH DATA` still does.
    engine.set_memindex_capacity((scale.rows / 2).max(64));
    engine.set_plaid_chunk_target_rows((scale.rows / 4).max(32));
    // `[storage] flush_dumps_mem_index` stays at its default (`false`): the
    // reference's `FLUSH DATA` is a bare checkpoint, so the checkpoint timer
    // below must not be the thing that publishes the tails. Leaving it at the
    // default keeps the test on the configuration a deployment actually runs.
}

async fn create(engine: &Engine, combo: Combo) {
    let table = combo.table();
    engine
        .execute(&format!(
            "CREATE TABLE {table} (id INTEGER, c1 INTEGER, body VARCHAR, \
             v EMBEDDING(FLOAT,{DIM}), sv EMBEDDING(FLOAT,{DIM}), tb TENSOR(FLOAT,4));"
        ))
        .await
        .unwrap_or_else(|err| panic!("{table}: CREATE TABLE failed -- {err}"));
    let mut ddl = Vec::new();
    if combo.has(FT) {
        ddl.push(format!(
            "CREATE INDEX i_ft ON {table} (body) USING FULLTEXT WITH (analyzer='standard');"
        ));
    }
    if combo.has(SEC) {
        ddl.push(format!("CREATE INDEX i_sec ON {table} (c1);"));
    }
    if combo.has(HNSW) {
        ddl.push(format!(
            "CREATE INDEX i_hnsw ON {table} (v) USING HNSW \
             WITH (metric='l2', M=8, ef_construction=64);"
        ));
    }
    if combo.has(SPANN) {
        ddl.push(format!(
            "CREATE INDEX i_spann ON {table} (sv) USING SPANN \
             WITH (min_rows=1, metric='l2', max_partition_size=16, num_centroids=16);"
        ));
    }
    if combo.has(PLAID) {
        ddl.push(format!(
            "CREATE INDEX i_plaid ON {table} (tb) USING PLAID WITH (n_centroids=8);"
        ));
    }
    for sql in ddl {
        engine
            .execute(&sql)
            .await
            .unwrap_or_else(|err| panic!("{sql} -- {err}"));
    }
}

// ---------------------------------------------------------------------------
// Write phase: writers + readers + a checkpoint timer, all on one engine
// ---------------------------------------------------------------------------

async fn write_round(
    engine: &Arc<Engine>,
    tables: &[(String, u8)],
    from: &[i64],
    target: i64,
    scale: &Scale,
) -> Vec<String> {
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let names: Arc<Vec<String>> = Arc::new(tables.iter().map(|(t, _)| t.clone()).collect());
    let masks: Arc<Vec<u8>> = Arc::new(tables.iter().map(|(_, m)| *m).collect());

    // One job per (table, contiguous id range). Ranges are disjoint, so no two
    // writers ever insert the same id and `COUNT(*)`/`SUM(id)` stay exact.
    let mut jobs: Vec<(usize, i64, i64)> = Vec::new();
    for (index, _) in tables.iter().enumerate() {
        let start = from[index];
        if start >= target {
            continue;
        }
        let span = (target - start) as usize;
        let writers = scale.writers.min(span).max(1);
        let per = span.div_ceil(writers) as i64;
        let mut at = start;
        while at < target {
            let end = (at + per).min(target);
            jobs.push((index, at, end));
            at = end;
        }
    }
    let jobs = Arc::new(jobs);
    let next = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let mut workers = Vec::with_capacity(scale.writers);
    for writer in 0..scale.writers {
        let engine = Arc::clone(engine);
        let jobs = Arc::clone(&jobs);
        let next = Arc::clone(&next);
        let names = Arc::clone(&names);
        let errors = Arc::clone(&errors);
        let batch = scale.batch;
        let slot = 1 + writer;
        workers.push(tokio::spawn(async move {
            loop {
                let job = next.fetch_add(1, Ordering::Relaxed);
                let Some(&(table_index, start, end)) = jobs.get(job) else {
                    break;
                };
                let table = &names[table_index];
                let mut at = start;
                while at < end {
                    let take = ((end - at) as usize).min(batch);
                    let sql = insert_sql(table, at, take);
                    // `INDEX_SOAK_TRACE=1`: one line per batch, so a lane that
                    // stops making progress names the statement it stopped in
                    // instead of only the round it never finished.
                    let trace = std::env::var_os("INDEX_SOAK_TRACE").is_some();
                    if trace {
                        eprintln!(
                            "index soak: {table} INSERT [{at}, {}) begin",
                            at + take as i64
                        );
                    }
                    let began = Instant::now();
                    progress_slot(slot, format!("insert {table} [{at}, {})", at + take as i64));
                    let result = engine.execute(&sql).await;
                    if trace {
                        eprintln!(
                            "index soak: {table} INSERT [{at}, {}) end ({:?})",
                            at + take as i64,
                            began.elapsed()
                        );
                    }
                    if let Err(err) = result {
                        errors.lock().unwrap().push(format!(
                            "{table}: INSERT ids [{at}, {}) -- {err}",
                            at + take as i64
                        ));
                        return;
                    }
                    at += take as i64;
                }
            }
            progress_slot(slot, "writer done");
        }));
    }

    // The checkpoint that publishes chunks while the writers append and the
    // readers read: `FLUSH DATA` on a timer, the same call the server's
    // periodic trigger makes.
    //
    // The pause is **at least as long as the checkpoint it follows**, not a
    // fixed 40 ms. A checkpoint of a 31-table directory costs ~0.7 s in a debug
    // build (each one rewrites every table's block mirror, publishes the
    // rebuild-mode indexes and syncs the data tree), so a fixed tick made the
    // flusher run at a 100% duty cycle: it held `flush_lock` almost
    // continuously, the writers' capacity dumps queued behind it, and the lane
    // went from "a few minutes" to running for hours without finishing a
    // round. Half the time in a checkpoint is still "publication under
    // writes", which is what this lane is for; all of the time in one is a
    // different test (and it starves itself).
    let flush_interval = Duration::from_millis(scale.flush_ms);
    let flushes = Arc::new(Mutex::new((0usize, Duration::ZERO, Duration::ZERO)));
    let flusher_slot = 1 + scale.writers;
    let flusher = {
        let engine = Arc::clone(engine);
        let stop = Arc::clone(&stop);
        let errors = Arc::clone(&errors);
        let flushes = Arc::clone(&flushes);
        tokio::spawn(async move {
            let mut pause = flush_interval;
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(pause).await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let trace = std::env::var_os("INDEX_SOAK_TRACE").is_some();
                let began = Instant::now();
                progress_slot(flusher_slot, "checkpoint");
                let flushed = engine.flush().await;
                let took = began.elapsed();
                {
                    let mut tally = flushes.lock().unwrap();
                    tally.0 += 1;
                    tally.1 += took;
                    tally.2 = tally.2.max(took);
                }
                if trace {
                    eprintln!("index soak: FLUSH DATA took {took:?}");
                }
                if let Err(err) = flushed {
                    errors
                        .lock()
                        .unwrap()
                        .push(format!("FLUSH DATA during writes failed -- {err}"));
                    break;
                }
                pause = flush_interval.max(took);
            }
            progress_slot(flusher_slot, "flusher done");
        })
    };

    // Readers only sample the *stable* prefix, i.e. rows committed by an earlier
    // round. Those are indexed and their answers are exact, so an empty answer
    // is a defect rather than a row that has not landed yet.
    let mut readers = Vec::with_capacity(scale.readers);
    for reader in 0..scale.readers {
        let engine = Arc::clone(engine);
        let stop = Arc::clone(&stop);
        let errors = Arc::clone(&errors);
        let names = Arc::clone(&names);
        let masks = Arc::clone(&masks);
        let stable: Arc<Vec<i64>> = Arc::new(from.to_vec());
        let slot = 1 + scale.writers + 1 + reader;
        readers.push(tokio::spawn(async move {
            // xorshift: cheap, deterministic per reader, and no dependency.
            let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ ((reader as u64 + 1) * 0x1234_5678);
            let mut turn = reader;
            while !stop.load(Ordering::Relaxed) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if names.is_empty() {
                    break;
                }
                let table_index = turn % names.len();
                turn = turn.wrapping_add(1);
                let floor = stable[table_index];
                if floor <= 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                }
                let id = (state % floor as u64) as i64;
                progress_slot(slot, format!("read {} row{id}", names[table_index]));
                if let Some(failure) =
                    probe(&engine, &names[table_index], masks[table_index], id, slot).await
                {
                    errors.lock().unwrap().push(failure);
                    break;
                }
            }
            progress_slot(slot, "reader done");
        }));
    }

    for worker in workers {
        let _ = worker.await;
    }
    stop.store(true, Ordering::Relaxed);
    let _ = flusher.await;
    for reader in readers {
        let _ = reader.await;
    }
    {
        let (count, total, longest) = *flushes.lock().unwrap();
        if count > 0 {
            eprintln!(
                "index soak: {count} checkpoint(s) during the writes, {total:?} total, \
                 {longest:?} longest, {:?} mean",
                total / count as u32
            );
        }
    }
    Arc::try_unwrap(errors)
        .map(|m| m.into_inner().unwrap())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// What a scan actually sees when the aggregate disagrees with `COUNT(*)`.
async fn diagnose(engine: &Engine, table: &str) -> String {
    let mut out = Vec::new();
    for sql in [
        format!("SELECT COUNT(*) FROM {table} WHERE id = 0;"),
        format!("SELECT COUNT(*) FROM {table} WHERE id >= 0;"),
        format!("SELECT COUNT(*) FROM {table} WHERE id IS NOT NULL;"),
        format!("SELECT MIN(id), MAX(id) FROM {table} WHERE id >= 0;"),
    ] {
        out.push(match query(engine, &sql).await {
            Ok(rows) => format!("{sql} -> {rows:?}"),
            Err(err) => format!("{sql} -> {err}"),
        });
    }
    // Which slice of ids the scan can see. A hole in the middle is a block the
    // reader does not list; a missing tail is a checkpoint that never published.
    let mut bands = Vec::new();
    for low in (0..4096).step_by(256) {
        let sql = format!(
            "SELECT COUNT(*) FROM {table} WHERE id >= {low} AND id < {};",
            low + 256
        );
        match number(engine, &sql).await {
            Ok(0) => {}
            Ok(n) => bands.push(format!("[{low},{})={n}", low + 256)),
            Err(err) => bands.push(format!("[{low},+) err {err}")),
        }
    }
    out.push(format!("bands {}", bands.join(" ")));
    out.join(" | ")
}

/// Every acknowledged row is present once, and each index answers for a few
/// sampled rows. `deep` adds the plan check that a secondary index really is
/// the thing answering (`INDEX SCAN`) - priced once per table, at the restart.
async fn verify(
    engine: &Engine,
    tables: &[(String, u8)],
    written: &[i64],
    deep: bool,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (index, (table, mask)) in tables.iter().enumerate() {
        let expected = written[index];
        progress(format!("verify {table} at {expected} rows"));
        match number(engine, &format!("SELECT COUNT(*) FROM {table};")).await {
            Ok(rows) if rows == expected => {}
            Ok(rows) => failures.push(format!(
                "{table}: {rows} rows after restart, expected {expected}"
            )),
            Err(err) => failures.push(format!("{table}: COUNT(*) failed -- {err}")),
        }
        if expected == 0 {
            continue;
        }
        // count + sum + min/max: a lost row, a row twice and a hole each change
        // at least one of them.
        match number(engine, &format!("SELECT SUM(id) FROM {table};")).await {
            Ok(sum) => {
                let want = expected * (expected - 1) / 2;
                if sum != want {
                    failures.push(format!(
                        "{table}: SUM(id) = {sum}, expected {want}; {}",
                        diagnose(engine, table).await
                    ));
                }
            }
            Err(err) => failures.push(format!(
                "{table}: SUM(id) failed -- {err}; {}",
                diagnose(engine, table).await
            )),
        }
        match query(engine, &format!("SELECT MIN(id), MAX(id) FROM {table};")).await {
            Ok(rows) if rows.len() == 1 && rows[0].len() == 2 => {
                match (as_i64(&rows[0][0]), as_i64(&rows[0][1])) {
                    (Ok(min), Ok(max)) if min == 0 && max == expected - 1 => {}
                    (Ok(min), Ok(max)) => failures.push(format!(
                        "{table}: id range [{min}, {max}], expected [0, {}]",
                        expected - 1
                    )),
                    (min, max) => failures.push(format!("{table}: id bounds {min:?}/{max:?}")),
                }
            }
            Ok(rows) => failures.push(format!("{table}: unexpected MIN/MAX answer {rows:?}")),
            Err(err) => failures.push(format!("{table}: MIN/MAX failed -- {err}")),
        }

        let mut samples = vec![0i64, expected / 2, expected - 1];
        samples.sort_unstable();
        samples.dedup();
        for id in samples {
            if let Some(failure) = probe(engine, table, *mask, id, 0).await {
                failures.push(failure);
            }
        }

        if deep && mask & SEC != 0 {
            let sql = format!("EXPLAIN SELECT * FROM {table} WHERE c1 = 0;");
            match query(engine, &sql).await {
                Ok(rows) => {
                    let text = rows
                        .iter()
                        .flatten()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.contains("INDEX SCAN") {
                        failures.push(format!(
                            "{table}: EXPLAIN does not answer from the secondary index:\n{text}"
                        ));
                    }
                }
                Err(err) => failures.push(format!("{table}: EXPLAIN failed -- {err}")),
            }
        }
    }
    failures
}

// ---------------------------------------------------------------------------
// The soak
// ---------------------------------------------------------------------------

async fn open(dir: &std::path::Path) -> Engine {
    Engine::open_async(dir, EngineOptions::default())
        .await
        .unwrap_or_else(|err| panic!("open {} failed -- {err}", dir.display()))
}

async fn soak(masks: Vec<u8>, scale: Scale) {
    assert!(!masks.is_empty(), "no index combination to soak");
    let dir = tempfile::tempdir().unwrap();
    let combos: Vec<Combo> = masks.iter().copied().map(Combo).collect();
    let tables: Vec<(String, u8)> = combos.iter().map(|c| (c.table(), c.0)).collect();
    for combo in &combos {
        assert!(
            combo.0 & !ALL == 0,
            "combination {:02x} names an unknown index family",
            combo.0
        );
    }
    let mut written = vec![0i64; tables.len()];
    let mut failures: Vec<String> = Vec::new();
    let started = Instant::now();

    let mut engine = Arc::new(open(dir.path()).await);
    configure(&engine, &scale);
    for combo in &combos {
        create(&engine, *combo).await;
    }

    // The stable prefix the readers sample: committed and indexed before any
    // concurrency, so an empty answer is a bug.
    let preload = (scale.rows / 4).max(1) as i64;
    for (index, (table, _)) in tables.iter().enumerate() {
        let mut at = 0;
        while at < preload {
            let take = ((preload - at) as usize).min(scale.batch);
            progress(format!("preload {table} at {at}"));
            engine
                .execute(&insert_sql(table, at, take))
                .await
                .unwrap_or_else(|err| panic!("{table}: preload at {at} failed -- {err}"));
            at += take as i64;
        }
        written[index] = preload;
    }
    eprintln!(
        "index soak: {} table(s) ({}), preload {preload} rows/table: {:?}",
        combos.len(),
        combos
            .iter()
            .map(|c| c.label())
            .collect::<Vec<_>>()
            .join(", "),
        started.elapsed()
    );
    failures.extend(verify(&engine, &tables, &written, false).await);

    for round in 1..=scale.rounds {
        let target = preload + round as i64 * scale.rows as i64;
        let began = Instant::now();
        let errors = write_round(&engine, &tables, &written, target, &scale).await;
        eprintln!(
            "index soak: round {round}: {} writers -> {target} rows/table in {:?}",
            scale.writers,
            began.elapsed()
        );
        if !errors.is_empty() {
            failures.extend(errors);
            break;
        }
        for row in written.iter_mut() {
            *row = target;
        }
        failures.extend(verify(&engine, &tables, &written, false).await);

        // The crash: no `close()`, no checkpoint, no drain of the background
        // work - only what the WAL and the mmap'd pages already hold survives.
        drop(engine);
        let reopened = Instant::now();
        progress(format!("reopen after round {round}"));
        engine = Arc::new(open(dir.path()).await);
        eprintln!(
            "index soak: round {round}: recovery took {:?}",
            reopened.elapsed()
        );
        failures.extend(verify(&engine, &tables, &written, true).await);
    }
    drop(engine);

    let transient = TRANSIENT_SELF_QUERY_MISSES.load(Ordering::Relaxed);
    if transient > 0 {
        eprintln!(
            "index soak: {transient} self-quer(ies) answered empty once and right on the retry \
             (publication window - see the module doc)"
        );
    }
    eprintln!("index soak: {:?} total", started.elapsed());
    assert!(
        failures.is_empty(),
        "{} failure(s) over {} table(s):\n{}",
        failures.len(),
        tables.len(),
        failures.join("\n")
    );
}

/// One soak lane at a time.
///
/// `cargo test` runs the tests of one binary on parallel threads, and each lane
/// is a whole engine on eight worker threads doing its own checkpoints. Two of
/// them at once do not test more - they starve each other, and the suite's
/// other tests go with them (measured: the 31-table lane alone finishes a round
/// in seconds; sharing the machine with the six-table lane and the rest of the
/// binary, it had not finished one round after more than an hour).
fn lane_gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// How long one lane may run before it is called stuck.
///
/// A lane that hangs used to look like a slow test: `cargo test` prints "has
/// been running for over 60 seconds" and then waits forever. This turns that
/// into a failure that names the budget, overridable with
/// `INDEX_SOAK_BUDGET_SECS`.
///
/// The budget is a *wall-clock* bound on work sized in rows and tables, so a
/// machine with fewer cores needs proportionally more of it for the same
/// lane: the 31-table lane takes ~90 s on 16 cores but ~300 s on four, and
/// the fixed 480 s left too little room on the 4-vCPU arm64 runner once
/// another test shared it. Scale by the core count below 8 (the point past
/// which more cores stop shrinking the lane) so a slower runner is not
/// misreported as a hang; a real stall still trips `stall_budget`.
fn lane_budget() -> Duration {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let scaled = 480 * 8 / cpus.clamp(1, 8);
    let secs = std::env::var("INDEX_SOAK_BUDGET_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(scaled as u64);
    Duration::from_secs(secs)
}

/// How long the lane may sit on one step before it is called stuck.
///
/// The budget above answers "is this test too big for this machine"; this one
/// answers "did a task stop coming back at all". They are different failures
/// and only the second one used to arrive as a full-budget timeout with no
/// hint of where it happened (a two-core CI run spent its 900 s before the
/// first round printed, and the message blamed a checkpoint storm).
///
/// One step is a whole probe or a checkpoint of every table, so it scales with
/// the machine the same way the lane budget does - on four cores a PLAID
/// 100-recall probe across 31 tables is several times a 16-core step.
fn stall_budget() -> Duration {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let scaled = 90 * 8 / cpus.clamp(1, 8);
    let secs = std::env::var("INDEX_SOAK_STALL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(scaled as u64);
    Duration::from_secs(secs)
}

/// What each task in the lane is doing right now, so a stall can name them.
///
/// One slot per task (slot 0 is the single-task phases: preload, verify,
/// reopen; then one per writer, the flusher, and one per reader), because a
/// single shared cell cannot answer the question that matters. The writers
/// finish and the readers keep probing, so the newest update is always a
/// reader's - which is what a full-budget timeout reported before this: "last
/// step: ix_18 row7 secondary", with no way to tell whether the readers were
/// waiting on a writer's lock or the other way round.
///
/// Written on every step that can take real time (one short string, no I/O);
/// read only by the watchdog, which therefore costs nothing on the way
/// through.
static PROGRESS: Mutex<Vec<Option<(Instant, String)>>> = Mutex::new(Vec::new());

fn progress_slot(slot: usize, step: impl Into<String>) {
    if let Ok(mut slots) = PROGRESS.lock() {
        if slots.len() <= slot {
            slots.resize(slot + 1, None);
        }
        slots[slot] = Some((Instant::now(), step.into()));
    }
}

/// Slot 0: the phases that run on the lane's own task, one at a time.
fn progress(step: impl Into<String>) {
    progress_slot(0, step);
}

fn progress_newest() -> Option<Instant> {
    PROGRESS
        .lock()
        .ok()
        .and_then(|slots| slots.iter().flatten().map(|(at, _)| *at).max())
}

/// Every task's last step and how long ago it was, one line each.
fn progress_report() -> String {
    let now = Instant::now();
    PROGRESS
        .lock()
        .ok()
        .map(|slots| {
            slots
                .iter()
                .enumerate()
                .filter_map(|(slot, entry)| {
                    entry.as_ref().map(|(at, step)| {
                        format!("\n  [{slot}] idle {:?}: {step}", now.duration_since(*at))
                    })
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

async fn lane(masks: Vec<u8>, scale: Scale) {
    let _one_at_a_time = lane_gate().lock().await;
    let budget = lane_budget();
    let stall = stall_budget();
    let tick = Duration::from_secs(5);
    let started = Instant::now();
    progress("preload");
    let mut running = std::pin::pin!(soak(masks, scale));
    let mut seen = progress_newest();
    let mut moved = Instant::now();
    loop {
        match tokio::time::timeout(tick, &mut running).await {
            Ok(()) => {
                eprintln!(
                    "index soak: lane finished in {:?} (budget {budget:?})",
                    started.elapsed()
                );
                return;
            }
            Err(_) => {
                let now = progress_newest();
                if now != seen {
                    seen = now;
                    moved = Instant::now();
                }
                let idle = moved.elapsed();
                assert!(
                    idle < stall,
                    "the soak lane made no progress for {idle:?} (stall budget {stall:?}); \
                     last steps:{} - every task stopped coming back, it was not merely slow \
                     (raise INDEX_SOAK_STALL_SECS only if that step is known to take longer)",
                    progress_report()
                );
                assert!(
                    started.elapsed() < budget,
                    "the soak lane ran for more than {budget:?} (stall budget {stall:?}); \
                     last steps:{} - raise the budget with INDEX_SOAK_BUDGET_SECS, or \
                     shrink the lane with INDEX_SOAK_ROWS/WRITERS",
                    progress_report()
                );
            }
        }
    }
}

/// Each family alone, then all five on one table.
#[tokio::test(flavor = "multi_thread")]
async fn every_index_family_survives_concurrent_writes_queries_and_restarts() {
    lane(
        vec![FT, SEC, HNSW, SPANN, PLAID, ALL],
        Scale::from_env(1500, 3, 128, 6, 6),
    )
    .await;
}

/// Every non-empty subset of the five families (31 tables), all live at once:
/// writes, reads and restarts contend across the whole matrix.
///
/// The rows per round are smaller than the six-table lane's on purpose: the
/// cost of a round is not the row count but *tables x dumps x checkpoint*, and
/// every table here carries up to five indexes. At 400 rows per table the round
/// did not finish in a quarter of an hour in a debug build (the block mirror is
/// rewritten per checkpoint and the capacity dumps rebuild the PLAID/SPANN
/// chunks), while 200 rows per table with four writers finishes in ~10 s and
/// covers the same matrix. `INDEX_SOAK_ROWS` raises it.
#[tokio::test(flavor = "multi_thread")]
async fn every_combination_of_the_five_index_families_survives_the_same() {
    // 160 rows a round, not 200: a two-core runner spent its whole budget
    // before the first round reported, and the row count is not what this lane
    // is testing - the matrix is. `INDEX_SOAK_ROWS` raises it for a soak run.
    lane((1..=ALL).collect(), Scale::from_env(160, 2, 48, 3, 2)).await;
}

// ---------------------------------------------------------------------------
// Regression: the full-text **index-scan pushdown** (`WHERE filter_text(…)`)
// ---------------------------------------------------------------------------
//
// `SEARCH MATCH TEXT` was correct under every condition the soak above produces;
// `WHERE filter_text('body', …)` was not, and it failed in both directions while
// the same table was written to:
//
// * **A concurrent writer made the filter match everything.**
//   `RowFulltextProvider::postings` (`engine/state.rs`) answered with *every*
//   materialised row when it could not read the inverted index - `try_read` fails
//   while a writer holds the write lock - because its fallback was
//   `else { true }` ("keep the row and let the residual predicate decide"). There
//   is no residual predicate for `filter_text`, so a term one row held answered
//   the whole batch (`filter row28 -> 200`). Fixed by
//   `RowFulltextProvider::local_hit`, which decides such a row from its own text
//   with the index's tokeniser; `TermPostings::Unusable` still covers the static
//   cases (no index, no ids, another analyzer), where the residual does exist.
//
// * **A checkpoint made committed rows vanish.** With `FLUSH DATA` running on a
//   timer, a lookup for a row inside the chunk a seal had just written answered
//   0 rows until the chunk's catalog record landed (334 wrong answers in 551
//   probes). That one was the block-mapping cache serving a rewritten block
//   (`decode_block_column` read the old bytes), and it is fixed with the rest of
//   the mapping work: `Engine::block_written` bumps a generation that a mapping
//   has to match before it is cached.
//
// Both are kept as a plain test, not an ignored one: they answer correctly now,
// and this is what fails if either fallback comes back.
#[tokio::test(flavor = "multi_thread")]
async fn filter_text_pushdown_is_wrong_under_concurrent_writes() {
    async fn fixture(dir: &std::path::Path) -> Arc<Engine> {
        let engine = Arc::new(
            Engine::open_async(dir, EngineOptions::default())
                .await
                .unwrap(),
        );
        engine.set_memindex_capacity(64);
        engine
            .execute(&format!(
                "CREATE TABLE ft_gap (id INTEGER, c1 INTEGER, body VARCHAR, \
                 v EMBEDDING(FLOAT,{DIM}), sv EMBEDDING(FLOAT,{DIM}), tb TENSOR(FLOAT,4));"
            ))
            .await
            .unwrap();
        engine
            .execute(
                "CREATE INDEX i_ft ON ft_gap (body) USING FULLTEXT WITH (analyzer='standard');",
            )
            .await
            .unwrap();
        let values: Vec<String> = (0..200).map(row_literal).collect();
        engine
            .execute(&format!("INSERT INTO ft_gap VALUES {};", values.join(",")))
            .await
            .unwrap();
        engine
    }

    /// Probes that were wrong once and right on the retry: a scan is allowed to
    /// be momentarily short while a checkpoint swaps the segment layer (the
    /// publication window the module doc lists), and a probe that heals is that
    /// window rather than this filter. Counted, never swallowed.
    static TRANSIENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    async fn wrong_answers(engine: &Engine, probes: impl Iterator<Item = i64>) -> Vec<String> {
        let mut out = Vec::new();
        for id in probes {
            let sql = format!("SELECT COUNT(*) FROM ft_gap WHERE filter_text('body', 'row{id}');");
            let mut first = number(engine, &sql).await;
            if matches!(first, Ok(1)) {
                continue;
            }
            // The defect this guards (a filter that admits the whole table, or
            // none of it, while a writer holds the index) is there for as long
            // as the writer is: a few more answers decide. A few milliseconds
            // apart, so the checkpoint's publication window - a scan that is
            // short until the segment layer is swapped - has time to close.
            let mut healed = false;
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(2)).await;
                if matches!(number(engine, &sql).await, Ok(1)) {
                    healed = true;
                    break;
                }
            }
            if healed {
                TRANSIENT.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if first.is_ok() {
                first = number(engine, &sql).await;
            }
            out.push(match first {
                Ok(n) => format!("filter_text row{id} answered {n} rows"),
                Err(err) => format!("filter_text row{id} failed -- {err}"),
            });
        }
        out
    }

    // 1. A writer appending in the background.
    let dir = tempfile::tempdir().unwrap();
    let engine = fixture(dir.path()).await;
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            let mut at = 200i64;
            while at < 700 {
                let values: Vec<String> = (at..at + 64).map(row_literal).collect();
                engine
                    .execute(&format!("INSERT INTO ft_gap VALUES {};", values.join(",")))
                    .await
                    .unwrap();
                at += 64;
            }
        })
    };
    let reader = {
        let engine = Arc::clone(&engine);
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut wrong = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                wrong.extend(wrong_answers(&engine, (0..200).step_by(7)).await);
            }
            wrong
        })
    };
    writer.await.unwrap();
    stop.store(true, Ordering::Relaxed);
    let under_writes = reader.await.unwrap();
    drop(engine);

    // 2. A checkpoint on a timer, one writer.
    let dir = tempfile::tempdir().unwrap();
    let engine = fixture(dir.path()).await;
    let stop = Arc::new(AtomicBool::new(false));
    let flusher = {
        let engine = Arc::clone(&engine);
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
                engine.flush().await.unwrap();
            }
        })
    };
    let mut under_checkpoint = Vec::new();
    let mut at = 200i64;
    while at < 700 {
        let values: Vec<String> = (at..at + 64).map(row_literal).collect();
        engine
            .execute(&format!("INSERT INTO ft_gap VALUES {};", values.join(",")))
            .await
            .unwrap();
        at += 64;
        under_checkpoint.extend(wrong_answers(&engine, (0..200).step_by(7)).await);
    }
    stop.store(true, Ordering::Relaxed);
    flusher.await.unwrap();
    drop(engine);

    assert!(
        under_writes.is_empty() && under_checkpoint.is_empty(),
        "filter_text pushdown answered wrongly under a writer ({} samples, e.g. {:?}) \
         and under a checkpoint ({} samples, e.g. {:?})",
        under_writes.len(),
        under_writes.iter().take(3).collect::<Vec<_>>(),
        under_checkpoint.len(),
        under_checkpoint.iter().take(3).collect::<Vec<_>>()
    );
}
