# TLA+ Applicability Survey and Implementation Plan

> Goal: without changing the Rust/C++ stack, use TLA+ / PlusCal to bounded-model-check Infinity's **concurrency protocols and crash-consistency** designs, moving interleaving bugs that would otherwise surface only through tests and review forward into the design phase.
> Scope: protocol-level invariants only; this does not replace `cargo test`, loom, Miri/sanitizers, byte gates, or performance gates.

## 1. Current State and Assessment

The repository has landed the six TLA+ models S1–S6 and the CI `tla` job under `rust_engine/tla/` (see `rust_engine/tla/README.md` for mappings, configurations, mutations, and findings). Before this work, concurrency validation consisted mainly of:

| Method | Coverage | Limitation |
|---|---|---|
| `cargo test --workspace`, `.slt` | Functionality, recovery, restart, and some race regressions | Covers only enumerable schedule orders; high-value interleavings often require a specific timing window |
| loom (`commit_ts_allocation_is_unique_and_ordered` in `txn/src/lib.rs`) | Atomic reservation in `reserve_commit_ts` (ts, `turns`, and `Reserved` bottom in one critical section) and the ordered bottom queue | Covers only one local protocol; transactions, checkpointing, recovery, and background tasks are not modeled |
| `docs/INVARIANT_MATRIX.md` | Maps individual invariants to tests | Shows "there are tests"; does not prove invariants hold under arbitrary interleavings |
| Byte gates / cross-engine gates | On-disk format matches the reference | Do not validate control-flow liveness or crash windows |

The Rust engine for Infinity has already seen several classes of typical timing/protocol defects: checkpoint interleaving with DDL/append, tail cleanup racing with concurrent writes, row allocation across segments, index coverage accounting, lock ordering and blocking-pool starvation, and background dumps racing with drop/restart. Their common trait is that **the state machine has concurrent interleavings or crash windows, while unit tests can only sample**—exactly where TLA+ pays off most.

## 2. Candidate Scenarios and Priorities

### P0: Model First (Highest Value, Clear Boundaries)

#### S1. Transaction Commit and Visibility Protocol (`TxnCommit`)

Corresponding code: `rust_engine/crates/txn/src/lib.rs` (`reserve_commit_ts`, `turn_wait`, `commit_deferred_locked`, `commit_at_deferred_with`, `flush_after_commit`, `finish_bottom`, `wait_visible`, `last_appended`, `kv_clock`), and the migration constraints in `docs/THREADS_TO_TOKIO.md` mentioned in `notes`.

Modeling objects and actions (split according to real order; they must not be merged into one step):

1. `reserve` is a critical section: take an even `ts` (`prepare_commit_ts += 2`), add it to `turns`, and insert that ts into `bottom_txns` in the `Reserved` state (matching `GetWriteCommitTS`'s atomic registration). `WriteTurn` drop first cancels a bottom entry still in `Reserved` after releasing the turn; entries that have entered commit keep `Pending`/`Done`.
2. Enter the commit order: `turn_wait(ts)` waits for all turns with smaller ts to release; only then take `commit_lock`, call `register_bottom` (`Reserved → Pending`), and append to the WAL.
3. Before conflict checking and WAL: `register_bottom(ts)`, `note_candidate`, conflict check (`Retry` / `NoRetry`), optional abort.
4. After conflict check passes: the `before_wal` callback may allocate the row-number range for append; construct and serially append the WAL frame, update `last_appended`; apply the KV/catalog batch writes.
5. fsync after turn release (`flush_after_commit`): on failure the caller receives an error, but `finish_bottom(ts)` still advances the queue (the entry may already be in the WAL/on disk).
6. A transaction holding `WriteTurn` is aborted/panics and dropped: `turn_done` releases the turn; a conflict failure also calls `finish_bottom` (the ts has been consumed, leaving a gap; the clock does not roll back).
7. **Standalone system write transactions**: `write_checkpoint`/`append_cleanup` for checkpoint/`cleanup` **take `commit_lock` first**, then call `reserve_commit_ts` (inside the critical section, acquire `turns` → `bottom_txns` in that lock order, take ts, add to `turns`, and register `Reserved` bottom), then write the WAL/frame, call `note_standalone`, `register_bottom` + `finish_bottom`, and **do not call `turn_wait`**. They may still overtake a smaller reservation in WAL order, but the bottom reservation guarantees that `current_ts` does not advance past that smaller ts.
8. Concurrent actions: checkpoint (read `current_ts`, `last_appended`), cleanup (read applied/mirrored, see S3), readers take `begin_ts = current_ts + 1`.

Core invariants:

1. `commit_ts` is unique, strictly increasing, and even; no successful or failed `reserve` reuses a ts; aborted/dropped reservations only leave gaps in the successfully committed set, but never roll the clock back or advance it ahead of unfinished entries.
2. `current_ts` advances only over the **contiguous completed** prefix of `bottom_txns`; an out-of-order completed bottom cannot become visible first; later commits must neither get stuck nor overtake the head while the head is unreleased. Conflict failures, sync failures, and dropped turns must all eventually be removed from the head so they never permanently block smaller or larger waiters.
3. The set visible to a reader at `begin_ts` equals the full effect of all committed transactions with `commit_ts < begin_ts` whose bottom has completed; no transaction's partial writes are visible, and the set does not drift under the same `begin_ts`.
4. The WAL append order of ordinary commits strictly follows the `turn_wait`/commit-ts turn order (and must not bypass `turn_wait`); `last_appended` is monotonic and advances only after a real append. Standalone system write transactions are not constrained by turns and may still hold `commit_lock`, obtain a larger ts, and overtake a smaller reservation (for example, a smaller reservation still in `turn_wait` or waiting for `commit_lock`); the model must explicitly allow this order and use `TxnCommitWitness.cfg` to prove it reachable, while checking that subsequent ordinary commits, bottom publication, and checkpoint/cleanup observations remain consistent. Do not claim all WAL frames are ordered by commit ts. Physical WAL append/sync generations are covered by Rust-side `append_seq` and regression tests.
5. If `fsync` returns an error: the caller sees the error and the clock still advances (avoiding a stuck queue), but the frame may exist on disk; this uncertainty is closed by S3's recovery semantics.
6. Reservation atomicity: `reserve` takes ts, adds to `turns`, and registers the bottom in one critical section; ordinary writers can write the WAL only after `turn_wait`; although standalone checkpoint/cleanup do not wait on turns, their bottom reservation participates together with all smaller reservations in the contiguous-prefix advancement of `current_ts`. `SnapshotStable` checks that the visible set of a reader with a fixed `begin_ts` does not change with subsequent commits.

Acceptance: TLC exhaustively enumerates a small configuration (2 write transactions, 1 standalone write, 1 reader, bounded steps); the base configuration includes `SnapshotStable`, `TxnCommitSnapshot.cfg` is a dedicated regression, and `TxnCommitWitness.cfg` proves the window where a standalone write overtakes a smaller reservation is reachable. Mutation testing must show that the following injections trigger a named-invariant counterexample: advance `current_ts` out of order, skip an unfinished bottom, omit `finish_bottom` after a sync failure, drop `WriteTurn` without releasing the turn, bypass `turn_wait` and append to the WAL directly, and remove the bottom registration during reservation (`no_bottom_reservation` triggers `OrderedDonePrefix`).

#### S2. Checkpoint vs. Concurrent Append / DDL / Compaction (`CheckpointSchema`)

Corresponding code and docs: `executor/src/engine/admin.rs` (`flush_storage`, `flush_table`), `executor/src/blocks/engine.rs` (`write_blocks_mode`, `write_blocks_bounded_async`, `write_blocks_flat`, `flush_blocks`), `executor/src/engine/statements.rs` (`run_commit_bottom`), `executor/src/engine/dml.rs` (append/update/delete), `docs/ALTER_CHECKPOINT_RACE.md`.

Modeling objects:

- A table's column schema timeline: column ids are monotonic and never reused; each column has `create_ts` and `retired_at`; `schema_at(T)` selects only columns with `create_ts <= T` and (no `retired_at` or `retired_at > T`).
- Per-table state: `pending_rows` is keyed by column id (including the retired-column `retired` set and explicit `row_ids`); `block_rows`/`mirror_rows` are the on-disk row sets; `mirrored_floor` is the bound successfully mirrored for that table.
- The table-level `bottom_gate` serializes block writes/tail cleanup/compaction on the same table; different tables may run in parallel. DDL is not a single action: **catalog/buffer-side** DDL (catalog updates, `patch_buffered_add_columns`/`patch_buffered_drop_column`, etc.) and **block-file-side** DDL that requires the gate (`add_column_files_async` waiting for the bottom gate) are modeled separately; do not assume the whole ALTER completes inside the gate.
- Action sequence:
  1. Checkpoint samples the global `bound_ts` **before** entering any table gate (reusing that value while iterating tables); only afterwards does it acquire each table's gate. Therefore, by the time a table acquires its gate, other tables/other commits may have happened, `bound_ts` may predate gate acquisition, and new rows committed in between remain in the buffer.
  2. Derive `encode_meta` from `schema_at(bound_ts)` and use **it** (not the live `meta`) to construct column files and the `keep` set (`version` + each column file + outline).
  3. First sweep extra files from the block directory according to `keep` (sweep before write); then write column/outline files and `version`; then publish `catalog|seg|...`/`catalog|blk|...`; then update in-memory `block_index`, `block_rows`, `mirror_rows`.
  4. Clear the buffer: keep only rows whose `row_ids` are not in this run's actually written set `written_ids` (must not use the input set, must not use the bound, must not clear the whole buffer); discard retired-column cells with `retired_at <= bound_ts`.
  5. **Model actual code behavior and completeness separately**: `flush_table` returns `packable`; `flush_storage`'s `mirrored_ts.store(bound_ts)` is driven by `flush_blocks`'s result that "all tables returned packable" (`admin.rs:1468`), and does not directly check whether the uncleared buffer is empty. The model advances `mirrored_ts` **according to the actual code** when "all tables packable return true", while independently maintaining `all_written`/mirror completeness (whether all rows that should be written are in the block, whether unmirrored buffered rows with `<= bound` remain/concurrent commits) as independent state and asserting it separately; any inconsistency (packable returns true but completeness does not hold) must be reported as a model finding, rather than preemptively strengthening the `mirrored_ts` advancement condition to "completeness holds" to hide it. Visible queries on non-packable tables merge the in-memory buffer (`query.rs` snapshot path); check their snapshot correctness over the merged-buffer result, and do not apply a "mirror is everything" invariant to tables without a mirror.
  6. Concurrent append/DDL/compaction: block-file work queues on the gate, while catalog/buffer-side DDL can interleave with the gate; a commit that completes outside the gate leaves its rows in `pending_rows` for the next bound.
- Crash actions and reopen (sharing the storage model interface with S3).

Core invariants:

1. The block mirror of any successfully completed checkpoint at `bound_ts` contains exactly the committed rows of that table with `commit_ts <= bound_ts`; non-packable tables do not advance `mirrored_floor`, and unwritten rows stay buffered. An independent completeness assertion checks whether every packable table's rows at the bound are all mirrored, and must not treat `flush_table`'s returned `packable` as a completeness conclusion. If the actual code advances `mirrored_ts` via the all-packable return while completeness does not hold, the model must expose that discrepancy. Visible snapshots of non-packable tables or tables with buffered rows are correct through buffer merging.
2. Each cell is written to disk under the column id it had when the row was recorded; `encode_meta`'s column set, `keep`, the files written this run, and the published `version`/catalog contents are consistent. If `DROP COLUMN` occurs after the bound, the old column file still needed by the bound is retained; columns retired before the bound must not be written. The block directory **may retain** retired/old files no longer needed by the live schema (waiting for cleanup/delete markers) and is not required to delete them immediately; it is only forbidden to read retained old files as current columns or let the catalog reference missing files.
3. Sweeping happens before writing, and `keep` does not mistakenly delete files to be written this run; there must be no observable state where "a file is deleted/unwritten but the catalog has been published" or "the catalog points to a missing file". Retained retired files must not be exposed by the live schema.
4. Buffer clearing deletes exactly this run's `written_ids`; concurrent appends interleaving outside/inside the gate neither lose nor duplicate rows, and `pending_bytes` matches the buffer; retired-column cells are discarded only when `retired_at <= bound`; newly committed rows sampled after `bound_ts` but before gate acquisition are not deleted by this buffer clear.
5. After a crash at any step of sweep/file write/catalog write/in-memory update/buffer clear, reopen either returns to the previous complete checkpoint or retains the committed prefix; no half-written block is readable, columns are not misaligned, and committed rows do not disappear.

Acceptance: The model must be able to express a counterexample of the `ALTER_CHECKPOINT_RACE.md` class ("three reads across a DDL / column-width mismatch"). It must include a **positive reachability witness**: an execution where `bound_ts` is sampled before the table gate and catalog/buffer-side DDL occurs before the gated ADD file (this interleaving is a schedule that should be covered and cannot be tested by merging the two steps into one atomic action; merging only removes schedules and usually does not violate safety invariants). Mutation testing must cover: buffer clearing using clear-all/input-set/`id <= bound` instead of `written_ids`, `keep` using the live schema, sweeping placed after writing, sweeping missing retired columns needed by the bound, using the `packable` return value instead of independent completeness, advancing `mirrored_floor` for non-packable tables, encoding old-bound rows with the live schema, and delaying `bound_ts` sampling until after table gate acquisition (keep as a safety mutation only if a reachable counterexample exists). **Releasing the gate without clearing the wrong buffer is not sufficient as a mutation**; the model must check the semantics of buffer clearing and file sweeping.

#### S3. Crash Consistency of WAL, Checkpoint, and Recovery (`WalRecovery`)

Corresponding code: `storage/src/wal/wal_manager.rs` (`decode_entries`, `replay_since`, `truncate_torn_tail`, `cleanup`), `storage/src/wal/wal_entry.rs`, `storage/src/catalog/metastore*` (`atomic_write`), `txn/src/lib.rs` (`applied_ts`, `append_checkpoint_flushed`, `write_checkpoint`, `recover_into_floors`, `apply_split`), `executor/src/engine/statements.rs` (startup replay and `cleanup`), `executor/tests/restart_checkpoint.rs` (`a_checkpoint_after_a_replay_mirrors_the_replayed_rows`, `a_crash_after_a_racing_checkpoint_keeps_every_committed_row`).

The modeling objects must distinguish **two different watermarks** and must not conflate them:

- `checkpoint_frame`: the `Checkpoint { max_commit_ts }` frame in the WAL, whose payload is **odd** and comes from `synced_ts` (the coverage of the KV/catalog store flush); `applied_ts` reads it and it is only the **replay lower bound for KV/catalog batch writes**, not the block watermark of each table.
- `block_floor[table]`: the time covered by each table's block file, taken as the **maximum of the append `create_ts` in the block file's `version` and the delete timestamp (delete stamp in `version.deleted`)**—it cannot look only at the append ts; a table with a missing entry replays from 0. `mirrored_ts` (engine-level) is reset to 0 on reopen; **according to the actual code**, in the next `flush_storage`, `flush_blocks` sets it to that checkpoint's bound when "all tables' `flush_table` return packable" is true (`admin.rs:1468`, `blocks/engine.rs:2276`). The model advances it accordingly while independently asserting "all rows at that bound in all tables are indeed mirrored"; if some tables return packable=false it does not advance, and any discrepancy where completeness does not hold yet it advances must be surfaced as a finding.
- `synced`: the commit watermark covered by the KV/catalog store flush (`TxnManager::flush` reads `current_ts` before flushing and calls `synced.fetch_max(covered)` after success); the odd payload of `checkpoint_frame` is obtained from `synced_ts | 1`. `cleanup` truncation is also bounded by `synced` (`min(applied, synced)` inside `drop_sealed_wal_up_to`).
- Recovery decides each record against two paths separately: catalog/KV replay checks `ts > applied_ts`; row/block replay checks `ts > block_floor[table]` (covering both append and delete stamps). Taking the global maximum of all tables' floors is forbidden, and treating the frame watermark as a block watermark is forbidden.
- When `cleanup` truncates sealed WAL segments, the upper bound is `min(applied_ts, mirrored_ts, synced)`; **the segment holding the newest checkpoint frame is never deleted** (`checkpoint_frame_segments` protection). A WAL-only checkpoint / WAL rotation may produce a new frame or sealed segment, but does not automatically raise the range of mirrored data. Calling cleanup after recovery replay and before the next mirror is a legal and dangerous window.
- The three `wal_flush` modes (`OnlyWrite` / `FlushAtOnce` / `FlushPerSecond`) define what "client-confirmed durable" means; an error returned after `fsync` belongs to unconfirmed-but-possibly-durable frames.
- Fault types must be defined separately and not merged into one `crash`:
  - **Process crash**: the page cache remains; every completed `write` system call (WAL records handed to the kernel, whether or not fsynced) survives, and an in-progress write may tear the tail; `OnlyWrite` commits do not lose data under this fault;
  - **Power loss**: at least the successfully fsynced prefix and synced files survive, while other un-fsynced writes may survive as an **optional** prefix (nondeterministic), so under `OnlyWrite`/`FlushPerSecond` an un-fsynced tail may be lost or partially survive;
  - **Unconfirmed but durable**: fsync succeeds but the client gets an error/timeout;
  - **Torn tail**: an incomplete frame at the end of the file; replay stops at the valid prefix and tolerates dropping the tail;
  - **Mid-log corruption**: bytes remain after a bad frame; `decode_entries` must error and stop and cannot skip the bad frame to read later ones.
- A commit's KV/catalog application is split into two atomic batches in `apply_split`: the rows batch first, then the catalog batch, and neither is flushed; a crash may land between them, and recovery idempotently catches up by replaying catalog frames. Rows and catalog must be modeled separately and must not be treated as one atomic batch.
- Actions: write WAL frames (in commit order), fsync, `write` handed to the kernel, checkpoint data/flush/write frame/rotate, `cleanup` truncation (constrained by `min(applied, mirrored, synced)` and frame protection), crash/restart (`mirrored_ts` reset to 0 on reopen, per-table floor recovered from block files including delete stamps), `recover_into_floors`, repeated open and another crash.

Core invariants:

1. Verify separately according to the chosen `wal_flush` mode and fault type: a process crash preserves every `write` handed to the kernel (including un-fsynced writes); power loss guarantees only the fsynced prefix, with the un-fsynced tail optionally surviving nondeterministically; a confirmed-durable commit remains visible after recovery from the corresponding fault; an uncommitted transaction produces no visible row/catalog entry; an unconfirmed-but-durable transaction must be explicitly allowed to recover under the rules, with no half-record possible.
2. A torn tail truncates only the tail and keeps the prior valid prefix; mid-log corruption must error and stop, never skipping a bad frame to read later valid frames.
3. Recovery replay is idempotent: replaying the same prefix repeatedly does not change state or append/publish twice; replay after a crash between the rows batch and category batch yields a consistent state.
4. The two watermarks are each correct: KV replay catches up above `applied_ts`, and row/delete replay catches up above each table's `block_floor` (the floor is the max of append `create_ts` and delete stamp); with both fast and slow tables, replay does not skip the slow table's tail by taking a global maximum; a missing table floor replays from 0.
5. Under any interleaving, `cleanup` deletes only sealed segments covered by `min(applied_ts, mirrored_ts, synced)` and **not containing the newest checkpoint frame segment**; `mirrored_ts` is 0 on reopen and, according to the actual code, advances when all tables return packable from `flush_table` (completeness is asserted separately); there must be no path where "a checkpoint frame covers a commit but the commit is only in the WAL, and a subsequent restart + cleanup + crash loses rows". Cover the entire `crash → reopen → cleanup → crash` sequence, not just a single reopen.
6. A checkpoint frame declares only KV/catalog data that has been persisted (its payload comes from `synced`); WAL-only checkpoints, rotation, and skipping duplicate frames (the no-op when `last + 2 >= begin_ts`) do not pretend unflushed data or mirror ranges are covered; after reopen, `mirrored_ts` must not carry over the old process's value.

Acceptance (current implementation boundary): `WalRecovery` uses 2 tables (including a non-packable table with `Unpackable={2}` and tx3 whose delete stamp exceeds the append floor), 3 commits, and at most 2 crashes/reopens; `WalRecovery.cfg`/`NonPackable.cfg`/`Mode0.cfg`/`Mode2.cfg`/`AfterReopen.cfg` cover `FlushAtOnce`/`OnlyWrite`/`FlushPerSecond`, packability differences, and `crash → reopen → cleanup → crash`, respectively; the `no_mirror_reset` mutation proves that a non-zero `mirrored_ts` path before restart is reachable. The 7 registered reproducible mutations are: `frame_only_cleanup` (`RecoveredRowsExact`), `frame_only_cleanup_after_reopen` (`RecoveredRowsDoesNotLoseData`, two-crash history), `global_floor` (`FaultHistoryRecovered`, NonPackable configuration), `skip_bad_record` (`MidCorruptStops`), `no_mirror_reset` (`ReopenResetsMirrored`), `walonly_advances_frame` (`FrameFromSynced`), and `floor_ignores_delete` (`BlockFloorCoversEvents`). Coverage boundaries not separately mutated: torn tails are witnessed by `CrashTornTail` and `FaultHistoryRecovered` (no independent torn-tail mutation); rows/catalog batching and idempotent replay are covered by `ApplyRows`/`ApplyCatalog`/two-reopen state checks (no independent mutation returning to an intermediate state); newest-frame-segment protection is covered by `ProtectedRecordsKept` and new-frame rotation clearing protection (no independent mutation deleting a frame segment); process crash and power loss are separate actions and fault histories, but there is no mutation merging them into an intentionally wrong model. Every mutation must show a TLC counterexample trace and be reproducible locally/in CI according to its record.

### P1: Second Phase (Secondary Value, State Space Must Be Controlled)

#### S4. MVCC Conflict Matrix and Snapshot Results (`MvccConflict`)

Corresponding code: `rust_engine/crates/txn/src/conflict.rs` (`TxnOp`, `conflict_between`, `Conflict::{Retry,NoRetry}`), `txn/src/lib.rs` (`begin`, `begin_visible_snapshot`, `matrix_conflict`, `note_candidate`, `finish_candidate`, `note_kv_commit`, `conflict`, `last_appended`, `kv_clock`), `executor/src/engine/dml.rs` (`insert_literals` retry loop and `RETRY_LIMIT`).

Modeling objects: data-independent abstract table/row/index objects; a finite subset of transaction types `Append/Import/Delete/Update/Compact/DumpMemIndex/CreateIndex/DropIndex/AddColumn/DropColumn/CreateTable/DropTable/RenameTable/CreateDatabase/DropDatabase/Snapshot/Cleanup/Checkpoint`; two independent timelines: `last_appended_commit_ts` (ordinary `begin` takes the WAL appended watermark; a candidate with `candidate.ts <= last_appended` is skipped as already-written history even if its bottom has not completed, and is not treated as a concurrent writer) and the frozen `last_system_kv_commit_ts`/`last_system_commit_ts` at `begin` (from `kv_clock`, lagging behind committed transactions whose bottom has not completed). `begin_visible_snapshot` is modeled separately: it sets `last_appended_commit_ts` to `begin_ts - 1` (only published snapshots count), and the frozen clock is adjusted correspondingly, so it conflicts with appended transactions whose bottom is not yet complete. The candidate filter order is fixed: first skip candidates with `ts <= last_appended_commit_ts`, then skip `kv_commit_ts < begin_ts`, then handle the `== begin_ts` frozen-clock comparison, and finally stop at `candidate.begin_ts > commit_ts`; **only candidate attempts that pass the filter enter the `conflict_between(this, previous)` rules**.

Core invariants (do not assume "serializable" or "retry always succeeds"; the goal is to characterize exactly the result defined by the reference implementation):

1. **Results match matrix direction**: for each rule of `conflict_between(this, previous)`, the later-committing party `this` succeeds only when it passes the candidate filter and the matrix returns `None`; directionality follows the actual rules: an `Append` committing after a concurrent `AddColumn/DropColumn/DropTable/RenameTable/DropDatabase` gets `NoRetry`; an `AddColumn/DropColumn` committing after and racing with an in-flight `Append/Import` gets `Retry`; the rules for `Append` against `CreateIndex/DropIndex/Snapshot` are distinguished separately.
2. **Two frozen watermarks and filter order determine whether a candidate enters the matrix**: strictly follow the order in `matrix_conflict`: skip `ts <= txn.last_appended_commit_ts` (under ordinary `begin`, skip even if that candidate's bottom has not completed, because it has already appended to the WAL and belongs to historical order); skip `candidate.kv_commit_ts < txn.begin_ts`; when `== begin_ts`, compare using the frozen `last_system_*` against commit ts; stop at `candidate.begin_ts > commit_ts`. Model `begin_visible_snapshot` and ordinary `begin` separately (the former uses the published watermark and sees conflicts with in-flight appended transactions). The filtering phase itself does not apply `conflict_between` rules.
3. `Retry` retries are bounded by `RETRY_LIMIT`: termination with a `TxnConflict` error after a finite number of retries is allowed; infinite fairness does not require eventual success, and `NoRetry` is not claimed to retry. The error type of `Retry` vs. `NoRetry` and whether a new transaction id is consumed are observable and distinguishable.
4. Candidate table cleanup deletes only entries that can no longer conflict before the oldest active `begin_ts` (keep `kv_commit_ts >= oldest`), and does not delete candidates still depended on by an active snapshot; `finish_candidate` removes the candidate on rollback and records the kv commit ts on commit.
5. Two committed write transactions that the matrix judges conflicting cannot both succeed (except combinations where the matrix returns `None`—such allowed results are recorded honestly as reference semantics and not additionally forbidden by the model).
6. **Independent oracle validation**: use an independent oracle that does not depend on the TLA+ model control flow (a pure function or independent TLA+ spec written from `conflict.rs`'s matrix truth table/reference decisions) to compute the expected result for each attempt, then compare it item-by-item with the model's observable result, avoiding the model and rules being wrong together.

Acceptance: cross-check the model with the existing table-driven unit tests in `conflict.rs`; a small configuration covers combinations of `Append/Delete/Update/AddColumn/DropColumn/CreateIndex/DropIndex/Compact/Snapshot` with 2–3 concurrent transactions. Mutations: delete a matrix rule, reverse `(this, previous)` direction, make ordinary `begin` misjudge an already-appended candidate with an unfinished bottom as a conflict, apply the matrix to all candidates before filtering, ignore `last_appended_commit_ts` (causing serial clients to be wrongly rejected), and prune an active candidate by `commit_ts` instead of `kv_commit_ts`. For the frozen-clock boundary `kv_commit_ts == begin_ts`, first provide a **reachable equality witness** (for example via `begin_visible_snapshot` or a pending-bottom state such that candidate `candidate.ts > last_appended_commit_ts` and `kv_commit_ts == begin_ts`; under ordinary `begin`, `candidate.ts == begin_ts - 1` is filtered out by `last_appended` first, so reachability cannot be assumed): keep the `<`→`<=` mutation only if a reachable witness exists; otherwise do not use that equivalent/unreachable mutation, and instead use a frozen-clock tie-break mutation with a reachable counterexample or drop the item.

#### S5. Row ID Allocation, Segment Boundaries, and Block Windows (`RowAllocator`)

Corresponding code: `executor/src/engine/state.rs` (`RowRange`, `Allocator`, `ImportCursor`, `MAX_APPEND_ROWS`, `SEGMENT_ROW_CAPACITY`), `executor/src/engine/statements.rs` (`reserve_rows_at`, `reserve_rows_from`, `reserve_rows_inline`), `executor/src/blocks/engine.rs` (block slots and mirror), `executor/src/engine/admin.rs` (`compact_table`, `compact_segments`), and related notes in `docs/MULTI_SEGMENT`.

Modeling objects: allocation state isolated by **table incarnation** (drop followed by recreate is a new incarnation); model the two allocation paths separately—`INSERT` uses `reserve_rows_at`/inline in `before_wal` inside the commit turn, while `COPY`/`IMPORT` go through the queue with `reserve_rows_from` and reserve whole segments in advance via `ImportCursor`; segment capacity, maximum rows per append, and splitting across segments into at most 2 ranges. **Do not arithmetically materialize the 32-bit segment shift in TLA+**: standard TLC integer arithmetic has range limits, so the model uses a `(segment, offset)` tuple or small-step encoding (for example segment capacity 3, stride 8) to represent row ids and verify cross-segment/sequence mapping logic; the real `segment << 32 | offset` pack/unpack is verified separately by a Rust unit test. The configuration constrains rows per append to `<= segment capacity` (for example segment capacity 3, append 3 rows) and uses a **partially filled current segment** to make one append cross two segments; the segment-number stride (8 in the model) is larger than capacity, so segment bases must not be treated as a contiguous `base + k`. Concurrent commits are ordered by commit ts; checkpoint takes only the committed prefix; `compact_segments` **renumbers live rows in merged segments into a new segment** (new segment number = current max segment number + 1, with old segments becoming reclaimable garbage), rather than merely deleting a subset. Numeric ids may be reused across different table incarnations (for example a new table starts at segment 0) and are isolated by the incarnation boundary; global non-reuse is not required.

Core invariants:

1. On the same table incarnation, row id triples `(segment, offset)` and `segment << 32 | offset` are unique and never reused; offsets stay in bounds; new segment numbers increase monotonically. After drop/recreate, a new incarnation and an old incarnation may have overlapping numeric ids, but the incarnation boundary must isolate them: the old incarnation's rows/chunks/indexes are no longer queried or referenced by the new incarnation, and the new incarnation must not continue allocating from the old incarnation's state.
2. Under the constraint `append_rows <= segment_capacity`, any append has at most 2 ranges, each valid, and the kth row obtained via `RowRange::seq_at` jumps to the correct segment base when crossing a segment; the model verifies the jump logic using tuples/stride 8, while real high-32-bit `segment << 32 | offset` packing is covered by a Rust unit test. If that constraint is relaxed in the future and a third segment may be touched, the contract must first be discovered and fixed in the model.
3. Within the same block window, the dense-slot assertion `seq == first_id + slot` holds under concurrent append/COPY/compaction/checkpoint interleavings; block encoding uses exactly the actual row count and order in that window.
4. The committed append set seen by checkpoint is a dense prefix in commit order (according to each transaction's entry point); uncommitted inline/queued allocations do not enter the mirror; bottom completion order does not change row-number ownership.
5. After compaction: merged live rows are allocated contiguously in a new segment, old segments and tombstone/index references are invalidated per the cleanup protocol, and there is no reuse of old ids, index still pointing at a reclaimed segment, or overlapping ranges between new and old segments.

Acceptance: TLC configuration limits 1–2 table incarnations, segment capacity {2,3}, rows per append `<= segment capacity`, constructs a two-segment-crossing append from a partially filled segment, uses segment stride 8 (larger than capacity to avoid TLC integer overflow), and 2–3 committers, including both inline and queued paths; meanwhile add a Rust unit test verifying that real `(segment << 32) | offset` pack/unpack matches the cross-segment jump. Mutations: `seq_at` uses `base + k` across segments, treats segment-number stride as capacity stride, treats compaction as deleting a subset from the original segment, does not isolate incarnations on drop/recreate (a new table reads the old table's chunk / continues the old segment number), lets checkpoint see uncommitted allocations, or lets COPY's segment reservation overlap inline allocation.

#### S6. In-Memory Index Quota and Background Dump Lifecycle (`MemIndexLifecycle`)

Corresponding code: `executor/src/engine/index_build.rs` (`memindex_bytes_probe`, `refresh_memindex_charge`, `recompute_memindex_total`, `claim_dump_slot`, `dump_index_transaction`, `dump_in_parallel`), `executor/src/bg_task.rs`, `executor/src/engine/reclaim.rs`, `docs/PARALLEL_ASYNC.md` §4.2/§5.1/§5.2/§6.13, `docs/RECLAIM_MARK_AND_DROP_TABLE_PLAN.md`.

Modeling objects:

- Independent per-index state; the counted objects match the families `memindex_bytes_probe` actually covers: text, sparse, multi-vector, HNSW (`max(per-insert charge, graph.mem_usage())`, not their sum), SPANN (unpublished tail `spann_mem.mem_usage()` and published handle `spann.mem_usage()`), IVF rows, secondary `approx_bytes()`, plus probe's `charged`/pending items; PLAID/SMVE/EMVB tails are not counted in the quota. **Secondary's `sealing` frozen tail** (retained on seal failure, readable pending retry) and probe's measured charge are modeled separately: whether the frozen tail is uncounted/counted must be stated explicitly according to probe's actual convention; do not use the probe equation to infer that the frozen tail has been released or charged. Index state machine: empty/has tail/dumping (exclusively claimed by `claim_dump_slot` on `(qualified_table, index)`)/sealed/published/dropped; the read lock of `flush_lock` allows different indexes to dump in parallel and is mutually exclusive with checkpoint's publish write lock; only one dump claim exists per index at a time, and another round can start only after the guard is released.
- **Model the three counting states separately, not as one variable**: ① per-table cached charge (`entry.memindex_bytes`, historical value from probe); ② global delta accumulation (`memindex_total` updated by `refresh_memindex_charge` via `fetch_add/fetch_sub` of the new/cached difference); ③ full sweep (`recompute_memindex_total` re-probes each table at checkpoint and rewrites total). When `probe` fails (`try_read` fails and returns `None`), keep the old cached value, do not treat it as 0, and do not subtract from total; only when probe succeeds may delta/sweep update that table. The staged import marker before dump is re-confirmed under `flush_lock`.
- Seal failure path: when writing the segment/chunk fails during seal, the frozen tail must be **retained** (not removed from `sealing` when `all_written` is false) for retry next round; the claim is released but occupancy/rows are not lost, and no partial chunk is published.
- Parallel reclaim `dump_in_parallel`: parallel dumps bounded by `2 * workers`, per-index claims, cross-table concurrency; drop table/index racing with queued/running dumps; append racing with seal; chunk coverage determined by the `covered` set/per-item offsets (may contain holes, not approximated by a contiguous interval).

Core invariants:

1. **Counting is conservative and silently converges**: at a quiescent point when every table's probe succeeds, after `recompute_memindex_total` runs over probe-defined counted objects, total equals the sum of actual per-index memory (by the probe estimate convention for the families above) and `memindex_total == Σ per-table charge`; when a probe fails (index lock busy), **retain that table's old cached value and continue accumulating the other successful tables** (do not count the failed table as 0, do not subtract, and do not abort the whole sweep), converging on the next successful probe. With incremental updates alone, it must also converge after the next successful full sweep. Brief deviations are allowed during concurrency, but actual occupancy must not be systematically undercounted to the point of unbounded growth.
2. The sealed row set of each dump is exactly the allocated rows in the index tail corresponding to its claim; rows appended concurrently during the dump either enter this chunk or remain charged, with no duplication or loss; the chunk's coverage record includes the real convention for empty segments/offset sets; on seal failure the frozen tail is retained for retry, losing no rows and not releasing occupancy early.
3. The same index never has two concurrent dumps; different indexes may run in parallel (bounded by the worker limit); after dropping a table/index, queued or late dumps no longer publish chunks or revive the index, and their occupancy returns to zero at a quiescent point; when a staged import exists, dump does not seal a partial segment.
4. The background single-consumer queue's outstanding count returns to 0 on normal/failure/panic paths (`drain` can finish); `dump_in_parallel` does not exceed the quota/worker limit; drop racing with dump leaves no orphan chunks or double counting; after a failed seal's guard is released, the index can be claimed again for retry.

Acceptance: limit 2 tables × 2 indexes, a few rows per tail, explicit dump/drop/seal-failure and retry actions, bounded parallelism; include one uncounted-family index to verify it does not enter the quota equation, and include HNSW's `max` estimate and secondary's frozen-tail (`sealing`) scenarios. Mutations: probe failure returns 0 and subtracts the whole table charge, **probe failure aborts the whole sweep/abandons updating other tables** (correct behavior is to retain the failed table's old value and continue the others), two concurrent dumps on the same index, clear the whole table charge before dump, only do incremental updates and never a full sweep (does not converge at a quiescent point), use cache/delta instead of sweep for the quiescent equation, add HNSW's two estimates instead of taking `max`, omit SPANN memory, conflate secondary's frozen tail with measured charge, discard the frozen tail or release charge early on seal failure, publish a chunk from a late dump after drop, or approximate chunk coverage with a contiguous interval (missing/overcounting holes).

### P2: As Needed

| Scenario | Notes |
|---|---|
| Catalog DDL and cache epoch (`table_cache`/`index_cache`, `ddl_epoch`, `capture` bypass) | Can be modeled together with S2; low priority on its own. Start a spec if DDL cache races appear again |
| Index file family publish/merge/cleanup | State is mostly directory sets and reference counts, suited to small invariant tests first; use TLA+ if multi-writer interleavings appear |
| Lock ordering / blocking-pool starvation / async scheduling | Prefer existing clippy rules, loom, and dedicated deadlock tests; TLA+ can make a small model of lock acquisition order (`tables → mirror`, `commit → flush_lock`, etc.), but the payoff is lower than the first six items and it diverges more easily from real scheduling |
| Query planning / execution pipeline | Semantic correctness uses SQL logic tests and differential gates; not suited to TLA+ |

### Explicitly Out of Scope

- SQL parsing/expression semantics, type system, index algorithm accuracy (HNSW/full-text scoring).
- Rust memory model, data races, `unsafe`, and MMAP lifetime: continue to be covered by loom/Miri/sanitizers and code review.
- Performance, throughput, and allocator behavior: covered by benchmarks, profiles, and gates.
- Properties the reference implementation does not promise either (for example cross-table checkpoint atomicity or cross-table transaction atomicity) are recorded only as explicit assumptions/contract boundaries, not written as invariants that must hold; the "single-table/per-table" abstraction of the models in S2/S3 must also be stated explicitly.

## 3. Layout, Tooling, and Conventions

### 3.1 Directory Layout

```
rust_engine/tla/
  README.md                 # How to run, modeling conventions, current results and findings
  TxnCommit/
    TxnCommit.tla           # Pure TLA+ model and invariants
    TxnCommit.cfg           # Main configuration (CI)
    TxnCommitSnapshot.cfg   # Snapshot-stability dedicated regression (should pass)
    TxnCommitWitness.cfg    # Reachability witness for standalone write overtaking a reservation (expected exit 12)
    README.md               # Variables/actions → Rust code mapping, assumptions, mutation records
  CheckpointSchema/
    CheckpointSchema.tla / .cfg / Witness.cfg / DdlWitness.cfg /
    GateDdlWitness.cfg / README.md
  WalRecovery/
    WalRecovery.tla / .cfg / NonPackable.cfg / Mode0.cfg / Mode2.cfg /
    AfterReopen.cfg / README.md
  MvccConflict/
    MvccConflict.tla / .cfg / EqualityWitness.cfg /
    SnapshotWitness.cfg / ExhaustWitness.cfg / OvertakeWitness.cfg / README.md
  RowAllocator/
    RowAllocator.tla / .cfg / Compact.cfg / README.md
  MemIndexLifecycle/
    MemIndexLifecycle.tla / .cfg / README.md
```

Conventions:

- Every spec must have a `.tla` + `.cfg`; configurations contain only small constants, preferring explicit finite sets (such as `Rows = {1, 2}`) to large ranges; loops, retries, crashes, and clock steps that need exhaustive enumeration all have explicit bounds (such as `MaxRetries = 2`, `MaxCrashes = 2`, finite model-value clocks).
- Each spec's `README.md` always contains: modeling objects, action-to-code-location mapping, invariant list, assumptions and uncovered items, TLC configuration boundaries, whether the enumerated state graph is complete, and mutation-test records (injected mutation, corresponding counterexample trace/reproducible command).
- When using PlusCal, embed the algorithm directly in `.tla` (standard `--algorithm` comment block) rather than maintaining a separate `.pcal`; CI copies `.tla` to `.scratch/tla/<spec>/`, runs `pcal.trans -nocfg` to retranslate that copy, and diffs the retranslated output against the repository `.tla` to ensure the generated TLA+ stays in sync with the embedded algorithm (rejecting stale artifacts).
- Liveness/progress properties must state their fairness assumption (which action/process has weak or strong fairness); liveness runs use a separate `.cfg` and **do not enable symmetry reduction** (symmetry reduction combined with fairness/liveness is unreliable); safety configurations are responsible for state exhaustion.
- Mutation-test records must name the **specific invariant/property violated** and the TLC counterexample trace; recording only "TLC failed" is not enough. **Do not treat "merge two interleavable steps into one atomic step" as a safety mutation**: it only removes schedules and usually still satisfies safety invariants; for such interleavings (e.g., standalone write overtaking a smaller reservation, catalog DDL vs. gated ADD file) use a positive reachability witness/coverage assertion to show the model reaches that window, and choose a safety mutation that genuinely breaks a named invariant. Models stay in sync with implementation: when a protocol changes (timestamp rules, conflict matrix, checkpoint bounds, WAL recovery lower bounds, row-number rules), update the corresponding spec and mapping table in the same commit; specs are not one-off documents.

### 3.2 Tool Installation

Follow the local preference: install general tools in system directories and do not wrap them in repository scripts.

- Install `tla2tools.jar` to `/opt/tlaplus/`: currently pinned to `v1.8.0`, SHA-256 `b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7`; run TLC directly with `java -cp /opt/tlaplus/tla2tools.jar tlc2.TLC -config ...`; use the same version's `pcal.trans` for PlusCal (the current six models are pure TLA+ and do not use PlusCal).
- Optional: Apalache for symbolic checking of larger state spaces; do not make it a required dependency initially, and introduce it only when TLC times out and the model is genuinely worth deeper checking.
- **Output directory**: TLC's `states/`, logs, counterexample traces, etc. all go under the repository's `.scratch/tla/<spec>/` (or use TLC's `-metadir` pointing there), never the repository root or `/tmp`; `.gitignore` excludes any generated artifacts outside `.scratch/`, and the repository commits only `.tla`/`.cfg`/README and intentionally saved minimal counterexample records.

### 3.3 CI Integration

- A separate CI job (such as `tla_models`) runs each spec directly with TLC (no repository wrapper), bounding per-spec time and state count; any invariant failure fails the job.
- Passing requires **TLC to completely enumerate the state space** (outputting complete state statistics, not a "no error" after a timeout/truncation); a timeout counts as failure, requiring a smaller configuration or splitting the model.
- If PlusCal is used: CI copies `.tla` to `.scratch/tla/<spec>/`, runs `pcal.trans -nocfg` on it, and compares the retranslated result with the repository `.tla` (without modifying repository files).
- Mutation testing does not depend on whether a real bug is found later: each spec registers at least one reproducible mutation recorded in its README; CI may (or during phase acceptance manually) run the fixed mutations and confirm TLC produces a counterexample **that explicitly points to the expected named invariant/property**; on failure save the counterexample trace to `.scratch/tla/`.
- Initially run manually with PRs, then make it a required check once stable.

## 4. Implementation Phases and Deliverables

### Phase 0: Infrastructure and Prototype

Deliverables:

1. `rust_engine/tla/` directory, tool installation instructions, README template, and the convention that TLC output goes to `.scratch/tla/`.
2. Pick S1 as a minimal runnable prototype (2 write transactions, 1 reader, covering reserve/turn/register_bottom/conflict/WAL/visibility), and get TLC and the CI job running.
3. Establish the mutation-testing method: inject at least 1 known error into the prototype, confirm TLC gives a counterexample and record the reproducible command and the named property violated, then revert; also confirm CI checks enumeration completeness and PlusCal embedded-algorithm freshness (`.scratch` copy retranslation diff).

Acceptance: CI can run the prototype, complete enumeration passes, mutation counterexamples and the named properties they violate are recorded; docs explain how to reproduce locally and view counterexamples.

### Phase 1: Core Protocols (S1 + S2)

Deliverables:

1. Full `TxnCommit` model: atomic reservation (ts, `turns`, `Reserved` bottom in one critical section), staged turn/bottom registration/conflict/WAL/apply/fsync failure paths, standalone checkpoint/cleanup write transactions taking `commit_lock` first then reserving and overtaking smaller reservations in WAL order, checkpoint/cleanup observed watermarks, dropped turns and abort paths.
2. Full `CheckpointSchema` model: schema timeline, column id ownership, exact buffer clearing of `pending_rows`, `encode_meta`/`keep`/sweep order, catalog/version publication, bound sampled before table gate, separation of catalog/buffer DDL from gated ADD files, `flush_table` return value independent of mirror completeness, bottom gate, non-packable tables and concurrent DDL/append/compaction.
3. Rust mapping table, assumptions list, and mutation records for each item; walk existing code and record model-vs-implementation differences (real defects / abstraction differences / contract boundaries).

Acceptance:

- TLC complete enumeration passes for both spec configurations (no timeout/truncation).
- Every specified mutation (see S1/S2 acceptance lists) reliably triggers a counterexample of the **expected named invariant/property** and is reproducible;
- Existing related tests (`txn`, `executor` checkpoint/alter/allocator cases) still all pass.

### Phase 2: Recovery and Data Layout (S3 + S5)

Deliverables:

1. `WalRecovery`: two watermarks (odd checkpoint frame/applied and per-table block floor, with floor taking the max of append `create_ts` and delete stamp), `synced` truncation upper bound, reopen resetting `mirrored_ts`, advancing `mirrored_ts` according to actual all-packable return with independent completeness assertion (including all-packable runs with non-zero `mirrored_ts` before restart), WAL-only checkpoint and rotation, three `wal_flush` modes, process crash/power loss (kernel writes vs. optional un-fsynced survival)/unconfirmed durable/torn tail/mid-log corruption, `apply_split`'s rows/catalog split, `cleanup = min(applied, mirrored, synced)` and frame-segment protection, `crash → reopen → cleanup → crash`.
2. `RowAllocator`: table incarnation isolation (allowing numeric reuse across incarnations), inline INSERT and queued COPY/IMPORT (`ImportCursor` whole-segment reservation), append rows `<= segment capacity` crossing two segments from a partially filled segment, model using tuples/stride 8 (not 2^32) to verify jumps plus a new Rust pack unit test for real `segment << 32 | offset`, `RowRange` sequence mapping, compaction renumbering into a new segment, concurrent checkpoint prefix and dense block window.
3. Turn model invariants into executable assertions or targeted unit tests where directly testable (for example `RowRange::seq_at`, real bit packing, segment switching, replay idempotency, two-watermark recovery).

Acceptance: small configurations complete enumeration; S1/S2 positive reachability witnesses and all specified S3/S5 mutations (including the frame-watermark mutation across `crash → reopen → cleanup → crash`, the global-max floor mutation, and the reachable equality witness requirement) are effective; recovery and allocation unit tests cover the boundaries revealed by the models.

### Phase 3: Conflicts and In-Memory Index Lifecycle (S4 + S6)

Deliverables:

1. `MvccConflict`: reference matrix directionality, ordinary `begin` skipping appended candidates with unfinished bottoms, `begin_visible_snapshot` difference, frozen WAL/KV watermarks, candidate filter order and boundaries, bidirectional `Append`/schema-change results, `Retry`/`NoRetry` and `RETRY_LIMIT` exhaustion, validated with an independent oracle; do not claim isolation stronger than the reference.
2. `MemIndexLifecycle`: per-index dump claim, parallel reclaim limit, `flush_lock` read/write separation, probe failure retaining old charge and continuing other tables, separation of cache/delta/sweep states, probe-defined counted objects (including SPANN, HNSW `max` estimate, and separation of secondary frozen tail) with the quiescent equation when all probes succeed, failed seal retaining the frozen tail for retry, drop racing with late dump, chunk coverage set convention.
3. Form a review checklist for "write/update the TLA+ model first when adding a concurrency protocol" and integrate it into the design-doc process.

Acceptance: complete enumeration passes for both models; S4/S6 mutation tests all hit the expected named properties; at least one existing/future design change completes a dry run of "update and validate the model first, then change the code".

## 5. Closing the Loop and Preventing Drift

- **Counterexample handling**: real defect → fix code + add deterministic regression test; model mismatch → fix spec and record in README's "assumptions and differences"; beyond contract → explicitly write into invariant boundaries, never silently ignore.
- **Bidirectional mapping**: each TLA+ invariant maps to a unit-test name or code-comment anchor where possible; each key protocol branch (timestamps, turn/bottom, gate, cleanup, two recovery watermarks, row numbers, dump claim) has a corresponding action mapping in the README.
- **Review triggers**: when changing `txn` commit/visibility, conflict matrix, checkpoint/compaction, WAL/recovery/cleanup, row allocator, or in-memory index lifecycle, check and update the corresponding spec.
- **Success criteria** (not dependent on "some future run happens to find a real bug"):
  1. At least 3 P0/P1 specs run routinely in CI, **complete enumeration passes**, and each has a proven reproducible mutation-detection record (each mutation records the expected-failure named property);
  2. Each spec's assumptions, boundaries, invariants, and code mapping are complete, and PlusCal embedded algorithms (if used) are freshness-checked in CI by retranslation of a `.scratch` copy;
  3. A new team member can run a spec locally and understand it from the README without extra verbal context; related design changes complete at least one dry run of model validation before code changes.

## 6. Risks and Constraints

| Risk | Mitigation |
|---|---|
| Model–implementation drift | Fixed mapping table per spec; update in the same commit as protocol changes; CI runs specs and PlusCal freshness checks |
| State-space explosion | Small constants, explicit finite sets, symmetry sets (safety configs only), data-independent abstraction; split specs when necessary; on TLC complete-enumeration timeout, shrink the configuration first, then consider Apalache |
| Over-abstraction missing real branches | Extract actions and assumptions from real code paths; reverse-validate with known defects and fixed mutations; record assumptions and uncovered items in each README |
| Misuse of liveness properties | Separate liveness configuration, symmetry reduction disabled; write liveness properties only for protocols that truly need fairness |
| Team learning cost | Start with two small specs, a PlusCal template + walkthrough examples; do not require covering the whole system at once |
| Treating TLA+ as a code-correctness proof | State boundaries explicitly: only protocol-level invariants; code-level races still rely on loom/Miri/sanitizers/tests |

## 7. Current Implementation Status

| Plan Item | Status | Artifacts |
|---|---|---|
| Phase 0: directory, tooling, CI, mutation method | Completed | `rust_engine/tla/README.md`; `tla2tools.jar` v1.8.0 installed in `/opt/tlaplus`; `rust_engine.yml` `tla` job; mutations reproduced on `.scratch` copies |
| S1 `TxnCommit` | Completed | Main configuration complete enumeration: 4,611 distinct states; `SnapshotStable` holds in the base configuration, `TxnCommitSnapshot.cfg` is a dedicated regression, `TxnCommitWitness.cfg` proves a standalone write can overtake a reservation; 5 mutations hit named invariants |
| S2 `CheckpointSchema` | Completed | 3,893 distinct states; positive reachability witnesses for bound-before-gate, DDL split, and split inside the gate; staged DDL (interleavable with checkpoint), writes derived from buffered inputs, independent invariant for written inputs/crash files; 5 mutations |
| S3 `WalRecovery` | Completed | Main configuration 387,153 / non-packable 206,033 / Mode0 325,983 / Mode2 587,661 / AfterReopen 387,153 distinct states; Mode0 without background fsync, Mode2 with TimerFsync, two watermarks, delete stamp, synced, frame-segment protection (new-frame rotation clears protection), per-fault-history modeling, reopen reset and two-crash reduction; the 7 actually registered mutations and boundaries without separate mutations are in the S3 acceptance section (`frame_only_cleanup`/`frame_only_cleanup_after_reopen`/`global_floor`/`skip_bad_record`/`no_mirror_reset`/`walonly_advances_frame`/`floor_ignores_delete`) |
| S4 `MvccConflict` | Completed | 392,265 distinct states; independent oracle; Snapshot/Cleanup rules, recurring writers and RetryLimit exhaustion, reachable witness for the real-begin interleaving where a snapshot reservation from standalone origin with decision=Retry is overtaken by cleanup; equality witness not observed, `<→<=` mutation dropped; 5 reachable mutations |
| S5 `RowAllocator` | Completed | Main configuration 7,685 / Compact 940 distinct states; checkpoint can run concurrently with in-flight allocations and mirrors only rows before the published clock, Compact requires the published clock, incarnation-reset invariant, real 32-bit packing Rust unit test in `state.rs` passes; 5 mutations |
| S6 `MemIndexLifecycle` | Completed | 1,731,672 distinct states (~15s); probe/SPANN/HNSW max, cache/delta/sweep, claim/batch slots, `flush_lock` write-side staging (shared-read race mutation), decisive staging check, chunk coverage with holes, real late publish after drop and seal retry coverage; 16 mutations |

Implementation conventions:

- All six models are pure TLA+ (no embedded PlusCal algorithm), so `pcal.trans` retranslation is not done currently; the rule "when adding PlusCal, embed it in `.tla` and diff retranslation on a `.scratch` copy" remains in §3.1.
- Models check safety invariants only; there are currently no liveness property configurations. When liveness is added later, use a separate fairness `.cfg` per §3.1 without symmetry reduction.
- `TxnCommit`'s reservation/bottom protocol is now aligned with `SnapshotStable`: `reserve_commit_ts` completes taking ts, adding to `turns`, and registering `Reserved` bottom in one critical section, and standalone checkpoint/cleanup go through the same reservation path; the Rust regression test is `a_standalone_checkpoint_cannot_publish_past_a_reserved_turn` in `txn/src/tests.rs`.
- `TxnCommit`'s Rust regression tests (`txn/src/tests.rs`) cover: a standalone checkpoint cannot overtake a reserved turn; a smaller reservation appended after a standalone write sync still requires fsync; cleanup append does not hide a smaller concurrent candidate; WAL I/O runs as an owned serial operation without releasing the writer; cancelling a non-deferred commit finishes the bottom; cancelling a deferred commit does not publish early; dropping a reserved turn drains a done standalone bottom; and the real-begin conflict when a snapshot reservation is overtaken by cleanup; `loom` takes `fetch_add` inside the lock and asserts `ts > clock`, mirroring the same atomic reservation and ordered bottom queue.
- Executor admitted work (insert/update/delete/import/compact/ADD-DROP COLUMN commit+effects, UPDATE index, DROP COLUMN cleanup) is owned as a runtime task by `run_admitted`; `Engine` now exposes an `Arc<EngineInner>` handle for owned tasks with no fallback, carrying session/read_ts/`OBSERVED_WAL_PROGRESS` (shared progress and cancellation state)/pending txn id (taken from the caller exactly once); if the caller's future is cancelled, only the result channel is dropped, while row/index/DDL file effects and `BottomGuard` still run to bottom completion, and `Engine::close` waits for all admitted tasks to finish; tests cover inserted rows and restart, ADD COLUMN files and restart, and close draining.
- `note_standalone` records the real `begin_ts` (`current_ts+1` for checkpoint/cleanup) into conflict candidates, and the candidate pruning watermark is `min(oldest active begin_ts, current_ts+1)` to retain unpublished candidates; the `append_seq_by_ts` map has been removed, commits carry the physical sequence returned by append directly for sync, and OnlyWrite no longer accumulates an unbounded map; `stage_import` takes the `flush_lock` write lock.
- Physical WAL durability frontier: `WalManager::appended_seq` / `TxnManager::wal_synced_seq` / `Candidate.append_seq` correspond to two regressions in `txn/src/tests.rs`; WAL append/rotation runs as an owned serial task via `WalLog::run_owned`, neither blocking runtime workers nor releasing the writer on caller cancellation; not part of S1's visibility model.
- The CI `tla` job sets `timeout-minutes` per step, uses `-Djava.io.tmpdir="$PWD/.scratch/tla/tmp"`, and covers WalRecovery's Mode0/Mode2/AfterReopen configurations; neither tools nor outputs are committed.
- Counterexample/witness reproduction: rerun a witness configuration directly to generate `.scratch/tla/<Spec>/*-TTrace-*.tla`; for mutations, edit a copy under `.scratch/tla/mutants/<Spec>/<mutant>/` following each spec README and run TLC directly, expecting exit 12 and the named invariant.
- Explicitly uncovered: liveness/fairness (only bounded safety invariants); S1 payload/conflict matrix and WAL file layout; S4 `Import`/`DumpMemIndex`/`OptimizeIndex`/table-database DDL and the `Other` fallback; S6 background single-consumer queue drain liveness (only batch limit and queue state modeled) and real byte counts; S3 sealed-segment filenames and frame-segment scanning implementation.
- `MvccConflict`'s equality-branch unreachable conclusion is the conclusion of the current bounded model; recheck if the state space/configuration changes.
