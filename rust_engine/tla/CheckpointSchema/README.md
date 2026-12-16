# CheckpointSchema

Protocol model of checkpoint against concurrent append, ADD/DROP COLUMN and
buffer clearing, including the schema-at-bound rule and file/catalog
publication order.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `SampleBound` (global `bound_ts` before per-table gate) then `AcquireGate` (no `DdlReady` gate, so a staged DDL can overlap the gate) | `admin.rs` `flush_storage`, `flush_table` |
| `SchemaAt(bound)` stored as `encode_cols` | `blocks/engine.rs` `write_blocks_mode` (`schema_at(bound)`) |
| `BeginAdd` / `PatchBufferAdd` / `AddColumnFiles` / `PublishAdd` | `query.rs` and `statements.rs` staged DDL: catalog/buffer patch, gated ADD-column files, publish before `finish_bottom` |
| `BeginDrop` / `PatchBufferDrop` / `PublishDrop` | `drop_column` catalog/retire and `patch_buffered_drop_column` |
| `Sweep` before `WriteBlock` (rows derived from buffered inputs at bound that hold all encoded cells; completeness checked independently), version/catalog publish | `blocks/engine.rs` block-dir sweep, `write_block_synced`, `fill_missing_columns` for live ADD defaults on nonempty blocks, `publish_segments` |
| `CleanupColumn` | `engine/cleanup.rs` checks each block-column marker value against the frozen checkpoint and oldest reader before deletion. |
| `ClearBuffer` retains non-`written_ids` rows, forgets retired cells at/below bound | `blocks/engine.rs` `retain_buffered`, `forget_retired_before` |
| `MirrorComplete`/completeness checks, `SkipUnpackable` | `flush_table` packable flag, `query.rs` snapshots merging buffered rows |

## Invariants

`TypeOK`, `MirrorComplete`, `EncodeMatchesBoundSchema`, `WrittenColsUseEncode`,
`WrittenRowsFromInputs`, `WrittenCellsAvailable`,
`CatalogReferencesWrittenFiles`, `CrashSafeCatalogFiles`, `LiveRowsReadable`,
`SweepBeforeRewrite`, `NoBufferCellForAbsentRow`, `BufferExactAfterDone`,
`UnpackableKeepsBufferAndFloor`, `MirroredFloorOnlyAfterCheckpoint`,
`RetiredCellsKept`, `DdlEffectsBeforePublish`.

## Assumptions and omissions

- One table, two rows, two columns, one checkpoint, one ADD and one DROP
  interaction. A column ID in `disk_files` represents its complete file set,
  including the required outline even when a variable-width value fits inline.
  The Rust test `a_bounded_rewrite_keeps_the_live_add_column_default` checks
  the integer default and empty VARCHAR outline on disk before the first query.
- `bound_ts` is sampled before the table gate; catalog/buffer-side DDL and the
  gated ADD-column file step are separate actions, and a checkpoint can sample
  or acquire the gate while a staged DDL is between its buffer patch and gated
  files. `DdlReady` only serializes append/DDL with the staged DDL actions
  (conflict matrix is S4). `witness_bound_before_gate` latches whether
  `schema_at(bound)` differed from the live schema at gate acquisition;
  `witness_ddl_during_gate` latches the overlapping staged-DDL window.
- `mirrored_floor` advances per the actual `flush_table` packable return; a
  separate `MirrorComplete` assertion checks completeness independently.
- A rewritten block sweeps obsolete files. An untouched block can retain a
  retired file until cleanup. The model uses the checkpoint bound as the
  durable floor. Rust samples the WAL frame once and also respects the oldest
  reader. It skips column cleanup on a missing or unreadable frame. The invariant
  only forbids catalog references to missing files or exposing a dead file as
  live.
- `ALTER_CHECKPOINT_RACE.md`'s three-read column misread is represented by the
  schema-at-bound + encode/keep consistency; actual commit replay/block write
  helpers are abstracted. Compaction and indexes belong to other specs.

## Configurations and witness results

| Config | Purpose | Result |
|---|---|---|
| `CheckpointSchema.cfg` | base invariants | exit 0, 4,078 distinct states, complete |
| `CheckpointSchemaWitness.cfg` | bound sampled before the table gate while the live schema changes | expected exit 12, `NotReachedBoundBeforeGate` violated |
| `CheckpointSchemaDdlWitness.cfg` | catalog/buffer DDL done while gated ADD-column files are still pending | expected exit 12, `NotReachedDdlSplitPending` violated |
| `CheckpointSchemaGateDdlWitness.cfg` | checkpoint gate held while staged DDL is patched but its gated files are pending | expected exit 12, `NotReachedDdlSplitDuringGate` violated |

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `early_column_cleanup` | omit `retired_at[c] <= bound` from `CleanupColumn` | `CatalogReferencesWrittenFiles` |
| `skip_live_repair` | replace the default-file union in `WriteBlock` with `{}` | `LiveRowsReadable` |
| `clear_all` | `CleanupColumn` | `engine/cleanup.rs` checks each block-column marker value against the frozen checkpoint and oldest reader before deletion. |
| `ClearBuffer` sets `keep_rows = {}` (drops concurrent/unwritten rows) | `LiveRowsReadable`, also `BufferExactAfterDone` when checked separately |
| `encode_live` | `AcquireGate` uses `LiveSchema` instead of `SchemaAt(bound)` | `EncodeMatchesBoundSchema` |
| `write_live_schema` | `WriteBlock` records `version_cols = LiveSchema` instead of `encode_cols` | `CatalogReferencesWrittenFiles` |
| `unpackable_floor` | `SkipUnpackable` advances `mirrored_floor` | `UnpackableKeepsBufferAndFloor` |
| `retired_cells_clear` | `CleanupColumn` | `engine/cleanup.rs` checks each block-column marker value against the frozen checkpoint and oldest reader before deletion. |
| `ClearBuffer` forgets all retired cells, ignoring `retired_at <= bound` | `RetiredCellsKept` |

All seven mutants exited 12 with the named invariant violated in local TLC runs.
For `clear_all`, TLC reports `LiveRowsReadable` first. Removing that invariant
from a scratch copy of the configuration exposes `BufferExactAfterDone` on
the same mutant.
