# WalRecovery

Crash-consistency model for WAL, checkpoint frames, dual recovery floors,
split rows/catalog batches, corruption handling, cleanup pruning and the
`crash -> reopen -> cleanup -> crash` sequence.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `Commit`, `ApplyRows`, `ApplyCatalog`, `Ack` | `txn/src/lib.rs` commit pipeline, `apply_split`, `flush_after_commit` |
| `Fsync` (Mode 1), `TimerFsync` (Mode 2), `FlushStore`, `synced` | `sync_wal_grouped`/timer, `flush`, `wal_flush` modes |
| `WriteCheckpointFrame`, `WalCheckpoint`, `frame` (odd payload) | `append_checkpoint_flushed`, `write_checkpoint` |
| `MirrorAll`, per-table `block_floor` derived from `NewEvents(t)` (append create + delete stamp), `mirrored_ts` | `flush_blocks`, block version `create_ts`/`deleted` stamps, `admin.rs` |
| `RecoveredRowsRule(t)` from per-table floor; `RecoveredCatalogRule` from frame | `recover_into_floors`, startup replay in `statements.rs` |
| `Cleanup` pruning at `min(frame, mirrored_ts, synced)`, `protected_records` = records in the current frame segment (reset when a new frame rotates) | `cleanup`, `drop_sealed_wal_up_to`, `checkpoint_frame_segments` |
| `ValidLen`/`CrashMidCorrupt` vs `CrashTornTail` | `decode_entries`, `truncate_torn_tail` |
| `CrashProcess`, `CrashPowerLoss`, `acked_at_fault`, `fault_survivors` | kernel writes surviving process crash vs fsynced prefix on power loss; per-fault history |
| `Reopen`, `ReopenResetsMirrored`, `expected_rows`/`expected_catalog` | reopen resets `mirrored_ts`; two-crash no-data-loss check |

## Invariants

`TypeOK`, `RecoveredCatalogExact`, `RecoveredRowsExact`,
`ReopenResetsMirrored`, `FrameFromSynced`, `SyncedDataFlushed`,
`BlockFloorCoversEvents`, `FrameDoesNotSkipRows`, `AckedSurvivesProcess`,
`FaultHistoryRecovered`, `ProtectedRecordsKept`, `RecoveredDoesNotLoseData`,
`MidCorruptStops`.

## Assumptions and omissions

- Three fixed transactions: tx1 appends table 1, tx2 appends table 2, tx3
  deletes in table 1 (so delete stamps can exceed an append-only floor).
- Two tables; at most two crash/reopen cycles; `Mode` is 0=`OnlyWrite`,
  1=`FlushAtOnce`, 2=`FlushPerSecond`.
- Process crash preserves kernel-written (not necessarily fsynced) records;
  power loss preserves at least the fsynced prefix and nondeterministically a
  later prefix. Torn tail drops only a non-acked trailing record; mid-log
  corruption stops replay before the bad record with an error.
- WAL segments are collapsed to a record sequence; `protected_records` models
  the segment holding the latest checkpoint frame so cleanup never removes it.
  Writing a new frame rotates to its own segment and resets the protected set,
  so older frames do not keep every later record immortal. Sealed-segment file
  names and frame-segment scans themselves are not modeled.
- Mode 0 (`OnlyWrite`) never performs a background fsync; Mode 1 commits ack
  only a record in the fsynced prefix; Mode 2 acks on append while `TimerFsync`
  advances the durable prefix independently.
- Rows/catalog batches are separate atomic steps; recovery is a pure function of
  durable state and truncates no active WAL except through `Cleanup`.
- Recovery with mid-log corruption is terminal (no further crash/reopen) in the
  model, matching a failed open.

## Configurations and results

| Config | Purpose | Result |
|---|---|---|
| `WalRecovery.cfg` | all packable (`Unpackable={}`), Mode 1 (`FlushAtOnce`) | exit 0, 387,153 distinct states, complete |
| `WalRecoveryNonPackable.cfg` | table 2 unpackable, Mode 1 | exit 0, 206,033 distinct states, complete |
| `WalRecoveryMode0.cfg` | all packable, Mode 0 (`OnlyWrite`, no background fsync) | exit 0, 325,983 distinct states, complete |
| `WalRecoveryMode2.cfg` | all packable, Mode 2 (`FlushPerSecond`, `TimerFsync`) | exit 0, 587,661 distinct states, complete |
| `WalRecoveryAfterReopen.cfg` | focused post-reopen cleanup/crash regression | exit 0, 387,153 distinct states, complete |

The all-packable config reaches a nonzero `mirrored_ts` before reopening (the
`no_mirror_reset` mutant proves that path is reachable).

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `frame_only_cleanup` | `Cleanup` prunes by `min(frame, synced)`, ignoring `mirrored_ts` | `RecoveredRowsExact` |
| `frame_only_cleanup_after_reopen` | same cleanup mutation run with `WalRecoveryAfterReopen.cfg` (two-crash history) | `RecoveredDoesNotLoseData` |
| `global_floor` | `RecoveredRowsRule` uses max of both table floors (run with `WalRecoveryNonPackable.cfg`) | `FaultHistoryRecovered` |
| `skip_bad_record` | `ValidLen = Len(wal)` (reads past mid-log corruption) | `MidCorruptStops` |
| `no_mirror_reset` | `Reopen` leaves old `mirrored_ts` instead of resetting to 0 | `ReopenResetsMirrored` |
| `walonly_advances_frame` | `WalCheckpoint` derives the frame from `current_ts` instead of `synced` | `FrameFromSynced` |
| `floor_ignores_delete` | table 1 `block_floor` ignores tx3's delete stamp | `BlockFloorCoversEvents` |

All seven mutants exited 12 with the named invariant violated in local TLC runs.
