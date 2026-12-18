# ColumnPatch

In-place `UPDATE` of a column no index reads: journal visibility by commit ts,
the checkpoint fold watermark against active readers, WAL replay and crash
windows.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `journal`, `ReadValue` | `executor/src/blocks/patch.rs` `PatchJournal` / `PatchRead::get`; overlaid in `decode_rows_of_values` and `decode_block_column_limited` |
| `Bottom` (cell joins the journal at the commit ts) | `dml.rs` `commit_patched_rows_owned` -> `run_commit_bottom` -> `note_patched_cells` |
| `ReadValue` / `Oracle` (`t <= read_ts`) | `blocks/engine.rs` `decode_*` (patch overlay before `keep`), matching `created_at` / `slot_visible` |
| `StartRead` (`read_ts = current_ts + 1`) | `query.rs` `execute_stmt` / `select_columns_with_limit` -> `Engine::begin_read_snapshot` (samples + registers under the fold-cutoff lock) |
| `Fold` (`fold_ts = min(current_ts, oldest reader)`, also capped by `oldest_alive_ts`) | `blocks/engine.rs` `write_blocks_mode` (`patch_fold_ts`, `fold_candidates`, `mirror_block_rows` overlay, journal `fold_rows` under the patch write lock) |
| `AdvanceMirrored` / `Seal` / `Cleanup` (sealed WAL retention) | `admin.rs` checkpoint `mirrored_ts` cap; `statements.rs` `cleanup` prune bound; `blocks/patch.rs` persisted `patch_floor` marker + `replay_block_floors` cap |
| `WalAppend` / `Crash` replay | `storage/src/wal/wal_entry.rs` `WalCmd::Patch`; `txn/src/lib.rs` `recover_into_floors` (`ReplayedPatch`); `blocks/engine.rs` `apply_replayed_rows` |
| `stale` / `marker` (`WalAppend` marks before frame; `Crash` reloads from marker) | `executor/src/engine/index_build.rs` `mark_secondary_indexes_stale_for_columns` / `secondary_column_stale` / `clear_secondary_index_stale_if_epoch`; `blocks/engine.rs` replay marks too |
| `Rebuild` (`index_ts = current_ts`, clears stale/marker) | `index_build.rs` `populate_secondary_indexes` / `build_secondary_index` clear the stale mark only at the captured stale/patch epoch; compaction reads rows through the patch overlay |

## Invariants

`TypeOK`, `InflightIsNext`, `ReadersPinnedAtStart`, `DiskIsAppliedVersion`,
`DiskVisibleToReaders`, `ReadsMatchCommitted`, `StaleMarkerInSync`,
`IndexExactOrSkipped`, `ReclaimedFramesAreFolded`.

`ReadsMatchCommitted` is the property the feature must keep: a reader at any
live `read_ts` sees the committed value at or below it, whether the version is
still overlaid from the journal or has been folded into the block file, and
across a crash + WAL replay. `Fold` deliberately folds only up to the oldest
live reader; removing that cap makes a reader with an older `read_ts` observe a
later version (`DiskVisibleToReaders` and `ReadsMatchCommitted` fail).

## Configurations and results

| Config | Purpose | Result |
|---|---|---|
| `ColumnPatch.cfg` | `MaxTs = 6`: three serialised commits (ts 2, 4, 6), readers pinning ts 1/3/5/7, fold, mirrored advance, WAL seal/cleanup, index rebuild and crash | exit 0, 58872 states generated, 8818 distinct states, depth 19, complete (`0 states left on queue`); run locally with Java 11 + tla2tools 1.8.0 and re-run by the workflow `tla` job |

## Assumptions and omissions

- One row and one patched column: `TxnOp::Update` serialises overlapping
  updates (table/row conflict), so the model has a single writer; the conflict
  matrix itself is covered by `MvccConflict`.
- `Val(t) = t \div 2` makes a version's value a function of its ts, so equality
  of values is equality of the version a reader must see. Real values (all
  types, NULL round trips) are covered by `engine::patch_ut`.
- The block `version` file's floor does not include a folded patch's ts (the
  fold only rewrites files), so replay re-applies a durable `Patch` frame even
  after a fold; the model replays every durable frame and checks the duplicate
  is harmless (same ts, same value).
- Crash here is the power-loss/process-kill at WAL granularity after
  `flush_after_commit` (a durable frame survives); torn tails and KV batch
  splits are `WalRecovery`'s scope.
- Low-cardinality secondary index protocol is modelled at the stale-bit level:
  a patch marks the index stale before its WAL frame, `Crash` reloads the
  durable marker into the in-memory stale flag, and only a full rebuild (at a
  quiescent point: `inflight = 0`, no readers) clears it and sets `index_ts` to
  the newest committed version. Predicate lookup contents are abstracted to
  "skip index (scan rows with overlay) or exact at `index_ts`"; concrete
  posting/chunk filtering is covered by `engine::patch_ut` and the large-scale
  tests.
- Fold is not required to fire: a checkpoint may run with no foldable version
  (`foldable = {}`) and leave the journal for the next one.
- WAL segments are modelled one durable Patch frame per segment (`Seal(t)`);
  `Cleanup` removes a sealed segment only when both `mirrored_ts` and the
  folded block (`disk_ts`) cover the frame. The production implementation keeps
  the same protection by persisting a per-table patch replay floor and capping
  both `mirrored_ts` and `drop_sealed_wal_up_to` at it.
- `Crash` replays `wal_live` (frames still present after cleanup) while `done`
  retains commits already represented by the folded block; replay of a folded
  frame is idempotent.

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `fold_ignores_readers` | `Fold` uses `active = current_ts`, ignoring `readers` | `DiskVisibleToReaders` (TLC exit 12) |
| `crash_drops_journal` | `Crash` sets `journal' = {}` instead of replaying `wal_live` | `ReadsMatchCommitted` (TLC exit 12) |
| `crash_clears_stale` | `Crash` sets `stale' = FALSE` instead of reloading `marker` | `StaleMarkerInSync` (TLC exit 12) |
| `rebuild_keeps_old_index` | `Rebuild` keeps `index_ts` unchanged | `IndexExactOrSkipped` (TLC exit 12) |
| `cleanup_ignores_fold` | `Cleanup` drops `t <= disk_ts`, deleting a frame only `mirrored_ts` covers | `ReclaimedFramesAreFolded` (TLC exit 12) |

All five mutants exited 12 with the named invariant violated in local TLC runs
(Java 11 + tla2tools 1.8.0).
