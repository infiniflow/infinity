# MemIndexLifecycle

Quota accounting, dump claims, `flush_lock`/staging, chunk coverage, seal
failure/retry, drop race and dump-batch queue accounting for in-memory indexes.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `KeyProbe` / `TableProbeBytes` vs `OracleProbe`: HNSW max, SPANN tail+published, PLAID excluded, text counted, frozen rows separate | `index_build.rs` `memindex_bytes_probe` / `memindex_bytes_inner` |
| `ProbeTable` delta update, `SweepAll` full refresh; failed probe retains cached charge/total | `refresh_memindex_charge`, `recompute_memindex_total` |
| `QueueBatch`/`FinishBatch`, `MaxDumpBatches = 2 * workers` | `reclaim.rs:354` `dump_in_parallel` (`2 * scheduler().workers()`, per invocation; direct `DumpIndex` requests bypass batches) |
| `CheckpointWriteLock`/`Unlock`, `StageImport`/`FinishImport` (write-side marker, requires no claims), `BeginClaim`/`BeginDirectClaim` try_read, `CheckStaging4` decisive check | `flush_lock` write/read split, `stage_import` (write lock), `dump_index_transaction` |
| `BeginClaim`/`EndClaim`, `BeginDirectClaim`, `BatchIdle(t)`, `LiveClaimsHaveBatch` | `claim_dump_slot` and `dump_table`. Each table job awaits its own indexes sequentially in `dump_every_table_index`. |
| `FreezeTail4`, `FailSeal4`, `PublishChunk(rows)`, `frozen_rows`, `covered4`, `seal_failed` | secondary seal / `write_frozen_secondary_tail`, failed-segment retention, chunk coverage as a row set with holes |
| `DropIndex`, `NoLatePublish`, `NoPublishWhileStaging` | drop table/index vs queued/executing dump; no publish after drop or while staging |

## Invariants

`TypeOK`, `ProbeOracleMatches`, `TotalEqualsCacheSum`,
`SweepUpdatesUnlocked`, `ProbeFailureRetains`, `ClaimSinglePerIndex`,
`ClaimParallelLimit`, `FlushLockMutualExclusion`, `DumpBatchesCapped`,
`LiveClaimsHaveBatch`, `CoverageDisjoint`, `DroppedNoCharge`,
`NoLatePublish`, `NoPublishWhileStaging`, `SealFailureRetainsFrozen`.

## Assumptions and omissions

- `build_secondary_index` registers a single tail for a DDL build, writes one
  segment per job and installs the collected readers together. The model
  abstracts the scan and encoding inside each segment. An incomplete build
  disables indexed lookup until all readers are installed. Rust exercises
  scan fallback in `a_failed_rebuild_disables_incomplete_secondary_lookups`.
- Four keys: HNSW (two estimates, max), SPANN (tail + published), PLAID (not
  counted), text/secondary (text counted, retained frozen sealing rows separate
  in `frozen_rows`). Tables: table1 has HNSW+SPANN, table2 has PLAID+text.
- Components are 0/1 presence bits; sufficient to distinguish max vs sum,
  SPANN inclusion, probe/sweep accounting and claim concurrency. Row coverage
  and frozen rows use small sets over `RowIds = {1,2}`; actual byte sizes and
  quota watermark thresholds are abstracted.
- Probe misses are modeled by per-index `locked` flags on keys 1 and 4; a
  failed probe keeps cached charge and leaves other tables free to refresh. A
  full sweep re-probes every unlocked table even when another table fails.
- Rust enforces one claim per index. TLC bounds concurrent claimed keys
  at `MaxParallel = 2` to limit the search. The active set `batches` contains
  table IDs. Each batch owns only claims whose `TableOf(k)` matches it. A
  batch can finish while another table holds a claim. A third job with no
  modeled indexes can take the released slot. Direct `DumpIndex`
  claims (`BeginDirectClaim`, `direct[k] = TRUE`) take no batch slot and do not
  block `FinishBatch`. `batches` is capped at `MaxDumpBatches = 2 * Workers` for
  one `dump_in_parallel` invocation (`reclaim.rs` fan-out limit); the model
  represents one invocation at a time and does not assert a global cap across
  overlapping invocations. Dump file contents and per-segment chunk offsets
  beyond the row-coverage abstraction are not modeled.
- `PublishChunk` publishes any nonempty subset of `frozen_rows` into
  `covered4`, so a hole is representable; remaining rows stay frozen for retry.
  `stage_import` takes the write side of `flush_lock` (mutually exclusive with
  a dump's read claim), and `CheckStaging4` latches the decisive result before
  seal/publish. `staged_publish` is a violation monitor (false in the base
  model): the shared-read mutant can raise `staging` after the check while the
  dump holds its read claim, then a real publish sets `staged_publish` and
  increments `published4`/`covered4`.
- `late_publish` is not an invariant flag: `DropIndex(4)` clears `published4`
  and `covered4`, and `NoLatePublish` asserts both stay cleared while
  `dropped[4]` holds. A dump still holding its claim keeps `frozen_rows` until
  `EndClaim`; a mutant that publishes after drop changes `published4`/
  `covered4` and violates `NoLatePublish` in the trace.
- No liveness/fairness properties here; safety only.

## Configuration and result

| Config | Purpose | Result |
|---|---|---|
| `MemIndexLifecycle.cfg` | base invariants, Keys `{1,2,3,4}`, Tables `{1,2}`, MaxParallel 2, Workers 1, MaxDumpBatches 2 | exit 0, 9,299,408 distinct states, complete |

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `probe_fail_zero` | failed probe sets cache[t]=0 and subtracts it from total | `ProbeFailureRetains` |
| `sweep_aborts` | `SweepAll` leaves all caches/total unchanged | `SweepUpdatesUnlocked` |
| `sweep_aborts_on_failure` | `SweepAll` aborts (leaves all caches/total unchanged) when any table is locked | `SweepUpdatesUnlocked` |
| `hnsw_sum` | HNSW probe uses `hnsw_c + hnsw_s` instead of max | `ProbeOracleMatches` |
| `omit_spann` | `TableProbeBytes(1)` omits SPANN | `ProbeOracleMatches` |
| `frozen_in_probe` | table 2 probe adds frozen rows to text | `ProbeOracleMatches` |
| `double_claim` | `BeginClaim` removes the `claim[k]=0` guard | `ClaimSinglePerIndex` |
| `parallel_over` | `BeginClaim` removes the `Cardinality < MaxParallel` guard | `ClaimParallelLimit` |
| `claim_ignores_flush_lock` | `BeginClaim` ignores `flush_writer` | `FlushLockMutualExclusion` |
| `uncapped_batches` | `QueueBatch` removes the `Cardinality(batches) < MaxDumpBatches` guard | `DumpBatchesCapped` |
| `finish_while_claimed` | remove the `BatchIdle(t)` guard from `FinishBatch(t)` | `LiveClaimsHaveBatch` |
| `seal_discards_frozen` | `FailSeal4` clears `frozen_rows` while marking failure | `SealFailureRetainsFrozen` |
| `drop_keeps_charge` | `DropIndex(1)` leaves HNSW charge non-zero | `DroppedNoCharge` |
| `late_publish` | `PublishChunk` ignores `dropped[4]` and really publishes after drop | `NoLatePublish` |
| `stage_import_shared_read` | `StageImport` drops the exclusive writer acquisition (`Cardinality(ClaimedKeys)=0`) and raises the marker under the shared read side after the dump's check | `NoPublishWhileStaging` |
| `coverage_fills_hole` | `PublishChunk` fills all `RowIds` into `covered4` instead of only written rows | `CoverageDisjoint` |
| `delta_double_add` | successful probe adds new bytes without subtracting old cache | `TotalEqualsCacheSum` |

All seventeen mutants exited 12 with the named invariant violated in local TLC
runs.
