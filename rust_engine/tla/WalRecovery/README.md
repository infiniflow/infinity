# WalRecovery

Crash-consistency model for WAL, checkpoint frames, dual recovery floors,
split rows/catalog batches, corruption handling, cleanup pruning and the
`crash -> reopen -> cleanup -> crash` sequence.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `Commit`, `ApplyRows`, `ApplyCatalog`, `Ack` | `txn/src/lib.rs` commit pipeline, `apply_split`, `flush_after_commit` |
| `Fsync` (Mode 1), `TimerFsync` (Mode 2), `FlushStore`, `synced` | `sync_wal_to_seq`/timer, `flush`, `wal_flush` modes |
| `WriteCheckpointFrame`, `WalCheckpoint`, `frame` (odd payload) | `append_checkpoint_flushed`, `write_checkpoint_owned` |
| `PrepareImport` publishes a segment independently of the mirror | `commit_import_chunk_owned` and `publish_import_blocks` before the WAL append |
| `MirrorAll`, per-table `block_floor` derived from `NewEvents(t)` (append create + delete stamp), `mirrored_ts` | `flush_blocks`, block version `create_ts`/`deleted` stamps, `admin.rs` |
| `RecoveredRowsRule(t)` from per-table floor and `RecoveredCatalogRule` from frame | `recover_into_floors`, startup replay in `statements.rs` |
| `Cleanup` pruning at `min(frame, mirrored_ts, synced)`, `protected_records` = the frame record (id 0) plus newer records in its segment (reset when a new frame starts a fresh protected set) | `cleanup`, `drop_sealed_wal_up_to`, `checkpoint_frame_segments` |
| `ValidLen`/`CrashMidCorrupt` vs `CrashTornTail` | `decode_entries`, `truncate_torn_tail` |
| `CrashProcess`, `CrashPowerLoss`, `acked_at_fault`, `fault_survivors` | kernel writes surviving process crash vs fsynced prefix on power loss; per-fault history |
| `Reopen`, `ReopenResetsMirrored`, `expected_rows`/`expected_catalog` | reopen resets `mirrored_ts`; two-crash no-data-loss check |

## Invariants

`TypeOK`, `RecoveredCatalogExact`, `RecoveredRowsExact`,
`ReopenResetsMirrored`, `FrameFromSynced`, `SyncedDataFlushed`,
`BlockFloorCoversEvents`, `ReplayFloorIsPrefix` and `ImportHasCommitEvidence` (import configuration), `FrameDoesNotSkipRows`, `AckedSurvivesProcess`,
`FaultHistoryRecovered`, `ProtectedRecordsKept`, `FrameRecordKept`,
`RecoveredDoesNotLoseData`, `MidCorruptStops`.

## Assumptions and omissions

- Catalog cleanup in `engine/cleanup.rs` keeps one reclamation horizon while
  paging through metadata. The WAL model covers segment pruning. The Rust
  test `cleanup_resumes_after_a_deleted_page_without_skipping_keys` checks
  cursor advancement and retry across catalog pages.
- The frame samples the synced floor under the commit lock. Rust tests cover
  size rotation on reopen, failure to reopen or sync a rotated WAL, and the
  physical append sequence. The model abstracts these file operations.
- `WalRecoveryImport.cfg` uses tx2 for COPY on table 1. A version file may
  survive a crash before the WAL append. Its timestamp covers that segment
  alone. The replay floor covers a contiguous prefix of row changes. Rust
  checks the retained WAL for ordinary append and compaction stamps in
  `replay_block_floors`. The model abstracts individual files and staging
  directories. The Rust test `replay_insert_before_a_later_copy_survives_two_reopens`
  checks inserts, deletes and creation timestamps across startup checkpoints
  and a full flush. `ImportHasCommitEvidence` checks recovered COPY visibility
  independently against the persisted catalog and valid WAL prefix.
  `recover_import_staging` rolls back adopted segments left by interrupted COPY.
  `a_prepared_import_needs_a_wal_record_to_become_visible` exercises
  a missing WAL frame, interrupted rollback after removing the first block,
  and a surviving frame with residual staging directories. The model treats
  rollback as one step. Rust persists the rollback marker before deleting any
  blocks. Both data and index deletion retries sync the existing parent before
  the marker is cleared. If the version is unreadable or cleanup fails, the
  engine keeps the segment out of reads and allocation and retries on reopen.
  The Rust regression `interrupted_copy_isolated_when_its_version_or_cleanup_fails`
  covers these filesystem faults outside the model's readable-block assumption.
- The model identifies an import by transaction. Rust matches a segment creation
  by database, table, segment and timestamp. Before the startup checkpoint,
  `wal/copy-recovery` records the first checkpoint and matching WAL creation
  stamp for each deferred segment. The file uses an atomic replacement and a
  checksum. Each retry uses that original evidence, so an unrelated checkpoint
  cannot make an unlogged import visible. Recovery retires staging directories
  before releasing the segment ID. `deferred_copy_keeps_its_original_commit_evidence`
  tests a logged COPY and an unlogged COPY across damaged versions, a checkpoint,
  cleanup, a failed staging scan and another reopen. TLC abstracts filesystem
  retries into the visibility decision in `ImportHasCommitEvidence`.
- The other configurations use three fixed transactions. Tx1 appends table 1, tx2 appends table 2, tx3
  deletes in table 1 (so delete stamps can exceed an append-only floor).
- Two tables; at most two crash/reopen cycles; `Mode` is 0=`OnlyWrite`,
  1=`FlushAtOnce`, 2=`FlushPerSecond`.
- Process crash preserves kernel-written (not necessarily fsynced) records;
  power loss preserves at least the fsynced prefix and nondeterministically a
  later prefix. Torn tail drops only a non-acked trailing record; mid-log
  corruption stops replay before the bad record with an error.
- WAL segments are collapsed to a record sequence; the newest checkpoint frame
  itself is represented as record id 0 in that sequence, with timestamp equal
  to `frame`. `protected_records` models the segment holding the latest frame,
  so cleanup never removes the frame (or the records sharing its segment).
  Writing a new frame resets the protected set to `{0}`, so older frames do not
  keep every later record immortal. Sealed-segment file names and the
  frame-segment scan itself are not modeled further; crashes preserve frame
  records in the abstraction (as the frame is a durable recovery floor).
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
| `WalRecovery.cfg` | all packable (`Unpackable={}`), Mode 1 (`FlushAtOnce`) | exit 0, 962,169 distinct states, complete |
| `WalRecoveryNonPackable.cfg` | table 2 unpackable, Mode 1 | exit 0, 477,215 distinct states, complete |
| `WalRecoveryMode0.cfg` | all packable, Mode 0 (`OnlyWrite`, no background fsync) | exit 0, 608,967 distinct states, complete |
| `WalRecoveryMode2.cfg` | all packable, Mode 2 (`FlushPerSecond`, `TimerFsync`) | exit 0, 1,442,313 distinct states, complete |
| `WalRecoveryImport.cfg` | COPY on table 1, Mode 1 | exit 0, 913,926 distinct states, complete |
| `WalRecoveryAfterReopen.cfg` | focused post-reopen cleanup/crash regression | exit 0, 962,169 distinct states, complete |

The all-packable config reaches a nonzero `mirrored_ts` before reopening (the
`no_mirror_reset` mutant proves that path is reachable).

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `frame_only_cleanup` | `Cleanup` prunes by `min(frame, synced)`, ignoring `mirrored_ts` | `RecoveredRowsExact` |
| `frame_only_cleanup_after_reopen` | same cleanup mutation run with `WalRecoveryAfterReopen.cfg` (two-crash history) | `RecoveredDoesNotLoseData` |
| `unlogged_import_visible` | include all of `block_events[t]` unconditionally in `RecoveredRowsRule` and run `WalRecoveryImport.cfg` | `ImportHasCommitEvidence` |
| `import_advances_floor` | in `PrepareImport` replace the unchanged floor with `block_floor' = [block_floor EXCEPT ![TxTable(tx)] = next_ts + 2]` and run `WalRecoveryImport.cfg` | `ReplayFloorIsPrefix` |
| `global_floor` | `RecoveredRowsRule` uses max of both table floors (run with `WalRecoveryNonPackable.cfg`) | `FaultHistoryRecovered` |
| `skip_bad_record` | `ValidLen = Len(wal)` (reads past mid-log corruption) | `MidCorruptStops` |
| `no_mirror_reset` | `Reopen` leaves old `mirrored_ts` instead of resetting to 0 | `ReopenResetsMirrored` |
| `walonly_advances_frame` | `WalCheckpoint` derives the frame from `current_ts` instead of `synced` | `FrameFromSynced` |
| `floor_ignores_delete` | table 1 `block_floor` ignores tx3's delete stamp | `BlockFloorCoversEvents` |
| `drop_frame_protection` | `Cleanup` drops the `protected_records` clause from the WAL filter | `FrameRecordKept` |

All eight mutants exited 12 with the named invariant violated in local TLC runs.
