# TxnCommit

Protocol-level model of the commit timestamp, turn, WAL, bottom-half and
visibility protocol.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `Admit(w)`, `StopAdmission`, `BeginMaintenance` | `executor/src/engine/statements.rs` `run_admitted` takes a shared guard, `shutdown` signals cancellation and drains permits before final maintenance |
| `CancelStaging(w)` | `import.rs` interrupts pre-commit source reads and returns through `finish_copy_staging` for rollback |
| `Reserve(w)`: one critical section takes the ts, inserts `turns` and reserves the bottom entry | `txn/src/lib.rs` `reserve_commit_ts` (`BottomState::Reserved`) |
| `StartCommit(w)`: `turn_wait` then `commit_lock`, `register_bottom` (`Reserved` -> `Pending`) | `commit_deferred_locked`, `turn_wait`, `register_bottom` |
| `AppendWal(w)`: serial WAL append and `last_appended` | `submit_commit`, `commit_deferred_locked`, `WalManager::append` |
| `ApplyCommit(w)`: `apply_split`, release of `commit_lock` and the turn while the bottom stays `Pending` | `commit_deferred_locked`, `CommitRelease` |
| `SyncFinish(w)` / `SyncFail(w)`: post-append sync succeeded / failed; both finish the bottom entry | `commit_at_deferred_with`, `flush_after_commit`, `BottomFinishOnDrop` |
| `ConflictAbort(w)`: conflict failure consumes ts and finishes the bottom entry | `commit_deferred_locked` conflict branch |
| `DropTurn(w)`: `WriteTurn` drop releases `turns` and cancels a `Reserved` bottom entry | `WriteTurn::drop`, `turn_done`, `cancel_reserved_bottom` |
| `AdmitStandalone` / `ReserveStandalone` / `AppendStandalone` / `FinishStandalone`: checkpoint/cleanup take `commit_lock`, then reserve through the same path (turn + `Reserved` bottom), append, and finish without waiting on `turns` | `write_checkpoint_owned`, `append_cleanup` |
| `AdvanceClock`: `current_ts` advances over the contiguous `Done` prefix of all bottom entries (`Reserved`, `Pending`, `Done`) | `finish_bottom` / `advance_bottom_locked` |
| `ReaderBegin`, `VisibleSet`: fixed `begin_ts = current_ts + 1` snapshot | `begin` / `wait_visible` and MVCC visibility |

## Invariants

Base config (`TxnCommit.cfg`): `TypeOK`, `NoLateAdmission`, `MaintenanceAfterDrain`,
`ReservedTsContiguous`,
`TurnsAreReserved`, `FinishedHoldsNoTurn`, `FinishedRegisteredDone`,
`ClockOnlyAdvancesOnDone`, `CommittedMustBeRegistered`, `SnapshotStable`,
`OrderedDonePrefix`, `NoPartialWriteBeforeAppend`.

`Reserve` is one step (no `fetch_add` / `turns.insert` / bottom-reservation
gap), and every reservation - including the standalone checkpoint/cleanup
reservation - holds a bottom entry before it can finish. A standalone write may
overtake a smaller reserved turn in WAL order, but the bottom advance cannot
move `current_ts` past the reserved ts, so `SnapshotStable` holds.

## Assumptions and omissions

- Writers are `{1, 2}`; one standalone checkpoint/cleanup write and one reader
  snapshot. Each writer performs one statement.
- Admission precedes reservation. Dropping the receiver is a stuttering step
  because the worker keeps its guard through sync and bottom publication.
  The shutdown signal excludes new requests. The single standalone write
  can represent either admitted background work or final maintenance under
  the host task. The model checks ordering and abstracts scheduler progress.
- Table/row payloads are abstracted to commit timestamps; the conflict matrix
  is `MvccConflict` (S4), and crash/recovery is `WalRecovery` (S3).
- The model allows a standalone frame to append before a smaller reserved
  turn; the physical append/sync frontier (`append_seq`,
  `sync_wal_to_seq`, `Candidate.append_seq`) is exercised by Rust tests in
  `txn/src/tests.rs` rather than represented in this visibility model.
- `SyncFail` keeps the entry possibly durable and still advances the bottom
  queue, matching `flush_after_commit`'s error path.
- DROP TABLE evicts the table after catalog apply. A restore pins the snapshot
  name under the resolved root before scheduling its worker. Table snapshot
  creation selects the source under the table DDL lock before admission and
  moves that guard into the worker. The model abstracts these locks and file
  contents. The Rust snapshot tests exercise aliasing and cancellation.
- Statement task-locals, WAL file layout and fsync batching details are omitted.
- Rust releases the owned manager before reporting a commit, checkpoint or
  cleanup result. This orders RocksDB handle release before a caller reopens
  the directory. It leaves the modeled publication order intact. The executor
  test `a_persisted_hnsw_index_answers_vector_search` reopens immediately.

## Configurations and results

| Config | Purpose | Result |
|---|---|---|
| `TxnCommit.cfg` | base safety invariants incl. `SnapshotStable`, Writers `{1,2}` | exit 0, 13,057 distinct states, complete |
| `TxnCommitSnapshot.cfg` | focused `SnapshotStable` regression | exit 0, complete |
| `TxnCommitShutdownWitness.cfg` | shutdown queues while a worker still owes sync and publication | expected exit 12, `NotReachedShutdownDuringSync` violated |
| `TxnCommitWitness.cfg` | reachability of standalone overtaking a smaller reserved turn | expected exit 12, `NotReachedStandaloneOvertake` violated |

## Mutation record

Run a mutant by copying `TxnCommit.tla` to a scratch directory, applying the
change below, then running TLC with `TxnCommit.cfg` (exit 12 expected).

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `late_admit` | remove the `host = "open"` guard from `Admit` | `NoLateAdmission` |
| `early_shutdown` | remove the writer-state guard from `BeginMaintenance` | `MaintenanceAfterDrain` |
| `bad_clock` | `AdvanceClock` allows a non-`Done` active bottom entry | `ClockOnlyAdvancesOnDone` |
| `sync_fail_no_bottom` | `SyncFail` leaves the ts in `bottom_pending` and out of `bottom_done` | `FinishedRegisteredDone` |
| `bypass_turn_wait` | `StartCommit`/`AppendWal` drop the `wts[w] = Min(turns)` turn-wait checks | `TypeOK` (`turn_violations = {}`) |
| `drop_leak` | `DropTurn` does not remove the ts from `turns` | `FinishedHoldsNoTurn` |
| `no_bottom_reservation` | `Reserve` does not add the ts to `bottom_reserved` | `OrderedDonePrefix` |

All seven mutants exited 12 with the named invariant violated in local TLC runs.
