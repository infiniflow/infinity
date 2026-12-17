# RowAllocator

Row-id allocation, segment boundary splitting, inline INSERT vs queued
COPY/IMPORT, block windows, compaction rekeying and table-incarnation reset.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `RowRange` ranges, `SeqAt`, `RangeIds` | `executor/src/engine/state.rs` `RowRange::seq_at`; Rust test `tla_row_range_tests` in `state.rs` |
| `InlineAlloc` (`reserve_rows_at` inside commit turn) | `statements.rs` `reserve_rows_at` / `reserve_rows_inline` |
| `CopyAlloc` (queued `reserve_rows_from`, `ImportCursor` whole segment) | `statements.rs` `reserve_rows_from` and `ImportCursor` |
| `AdvanceClock`, `Checkpoint`, `RowsAtBound` | commit-order dense prefix and block mirror `first_id + slot`; checkpoint can run with in-flight allocations and mirrors only committed rows at the bound (`wts <= current_ts`) |
| `Compact` rekeying into fresh segment + retired ids, only after all committed writers published (`wts <= current_ts`) | `compact_segments_owned` in `admin.rs` holds the exclusive `import_gate` through segment allocation and publication. INSERT and UPDATE take the shared guard before reservation. |
| `DropRecreate` incarnation reset and `FreshIncarnationClean` | table drop/recreate segment/allocator reset |

## Invariants

`TypeOK`, `RangeInvariant`, `DenseIdsWithinCapacity`, `AllocatedIdsDisjoint`,
`CommittedUniqueAndRetired`, `MirroredAtBound`, `MirroredDensePerSegment`,
`MirroredIsCommitted`, `FreshIncarnationClean`, `CompactedContiguous`,
`UncommittedNotMirrored`.

## Assumptions and omissions

- Parquet row groups are input boundaries. `copy_from_parquet` carries a short
  batch into the next group and calls `stage_import_batch` under one transaction.
  The model represents the resulting COPY allocation. The Rust regression
  `parquet_row_groups_share_one_partial_storage_block` exercises reblocking.
- TLC arithmetic uses small ids `seg * Stride + offset` with `Stride = 8`,
  `SegCap = 2` (base) or `SegCap = 3` (compact config). The real
  `segment << 32 | offset` packing is verified by the Rust unit test
  `tla_row_range_tests::seq_at_uses_high_32_bit_segment_stride`.
- Append size is constrained to `<= SegCap`, so one append can cross at most two
  segments. Crossing is reachable in the base config via two inline writers
  (`n=1` then `n=2` with capacity 2).
- Base config has three writers `{1,2,3}` with `CopyWriters={3}`; the
  compaction path is tested separately in `RowAllocatorCompact.cfg` (two
  writers `{1,2}`, `CopyWriters={2}`, capacity 3) so that all committed rows fit
  a single rekeyed segment and the complete state graph stays small.
- Compaction is bounded to all writers committed, rows `<= SegCap`, once per
  incarnation; a real larger compaction/free-segment choice is abstracted.
- One active table incarnation at a time: `DropRecreate` clears active rows and
  resets numeric allocation, allowing numeric id reuse across incarnations
  (old incarnation data is not reachable in this model).
- Block windows are approximated by per-segment dense offsets; block size
  smaller than segment capacity, `MAX_APPEND_ROWS` production constant, queue
  depth and cancel/error paths are omitted.

## Configurations and results

| Config | Purpose | Result |
|---|---|---|
| `RowAllocator.cfg` | 3 writers (inline 1,2 + copy 3), SegCap 2, Stride 8 | exit 0, 7,685 distinct states, complete |
| `RowAllocatorCompact.cfg` | 2 writers (inline 1 + copy 2), SegCap 3, compaction reachable | exit 0, 940 distinct states, complete |

## Rust packing test

`rust_engine/crates/executor/src/engine/state.rs`:
`tla_row_range_tests::seq_at_uses_high_32_bit_segment_stride` checks the seam
between two ranges at `segment << 32 | offset`, the high-32-bit decode and the
gap `(1 << 32) - 3` for the modeled crossing configuration. It passes under
the pinned `nightly-2026-12-01` toolchain.

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `seq_at_base_plus_k` | `SeqAt` second range uses `seg*Stride + start + k` instead of the second range base | `RangeInvariant` |
| `copy_overlaps_inline` | `CopyAlloc` uses `cur_seg` instead of `next_seg` | `AllocatedIdsDisjoint` |
| `checkpoint_includes_uncommitted` | `Checkpoint` mirrors every writer's rows instead of only committed rows at the bound | `MirroredAtBound` |
| `recreate_keeps_allocator` | `DropRecreate` keeps the previous incarnation's `cur_seg` | `FreshIncarnationClean` |
| `compaction_reuses_segment` | `Compact` sets `new_seg = 0` (run with `RowAllocatorCompact.cfg`) | `CommittedUniqueAndRetired` |

All five mutants exited 12 with the named invariant violated in local TLC runs.
