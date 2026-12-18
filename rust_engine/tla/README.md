# TLA+ protocol models

Bounded TLA+ models for the concurrency and crash-consistency protocols in
`rust_engine/`. The plan is
[`../docs/TLA_PLUS_PLAN.md`](../docs/TLA_PLUS_PLAN.md).

The specs are written in pure TLA+ (no PlusCal embedded algorithm, so
`pcal.trans` is not invoked). They check safety invariants with TLC's complete
breadth-first state-graph enumeration; liveness/progress properties are not
configured in this set and, when added, must use a separate fair `.cfg` without
symmetry reduction (see the plan §3.1).

## Tooling

TLC is run directly from a system-installed jar; there is no repository
wrapper script.

| Item | Value |
|---|---|
| Jar | `/opt/tlaplus/tla2tools.jar` |
| Version | TLA+ tools `v1.8.0` (TLC reports `Version 2026.12.16.022133`) |
| SHA-256 | `b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7` |
| Java | OpenJDK 21 |

Install / verify on a machine:

```bash
mkdir -p .scratch/tla/tmp
curl -fsSL --retry 3 -o .scratch/tla/tmp/tla2tools.jar \
  https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar
echo "b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7  .scratch/tla/tmp/tla2tools.jar" | sha256sum -c -
sudo mkdir -p /opt/tlaplus
sudo mv .scratch/tla/tmp/tla2tools.jar /opt/tlaplus/tla2tools.jar
```

Run one model directly (outputs, Java temp extraction and traces stay under
`.scratch/tla/<Spec>/`):

```bash
mkdir -p .scratch/tla/tmp .scratch/tla/TxnCommit
java -Djava.io.tmpdir="$PWD/.scratch/tla/tmp" -XX:+UseParallelGC \
  -cp /opt/tlaplus/tla2tools.jar tlc2.TLC \
  -cleanup -teSpecOutDir .scratch/tla/TxnCommit \
  -config rust_engine/tla/TxnCommit/TxnCommit.cfg \
  -metadir .scratch/tla/TxnCommit/state -workers 4 \
  rust_engine/tla/TxnCommit/TxnCommit.tla
```

CI runs the same commands in the `tla` job of
`.github/workflows/rust_engine.yml`, with per-step timeouts and
`-Djava.io.tmpdir` pointed at `.scratch/tla/tmp`. The pinned jar is restored
from the GitHub Actions cache (keyed by its SHA-256) and downloaded only on a
cache miss. A run passes only when TLC reports `0 states left on queue`
(`complete state graph search`); a timeout or a truncated exploration is not a
pass.

## Models

| Spec | Plan item | Code anchors | Main config(s) |
|---|---|---|---|
| [`TxnCommit`](TxnCommit/README.md) | S1 | `txn/src/lib.rs` commit/turn/bottom/visibility | `TxnCommit.cfg` |
| [`CheckpointSchema`](CheckpointSchema/README.md) | S2 | `executor/src/engine/admin.rs`, `blocks/engine.rs`, `query.rs`, `statements.rs` | `CheckpointSchema.cfg` |
| [`WalRecovery`](WalRecovery/README.md) | S3 | `storage/src/wal/*`, `txn/src/lib.rs`, `executor/src/engine/statements.rs` | `WalRecovery.cfg`, `WalRecoveryNonPackable.cfg`, `WalRecoveryMode0.cfg`, `WalRecoveryMode2.cfg`, `WalRecoveryImport.cfg`, `WalRecoveryAfterReopen.cfg` |
| [`MvccConflict`](MvccConflict/README.md) | S4 | `txn/src/conflict.rs`, `txn/src/lib.rs`, `executor/src/engine/dml.rs` | `MvccConflict.cfg` |
| [`RowAllocator`](RowAllocator/README.md) | S5 | `executor/src/engine/state.rs`, `statements.rs`, `admin.rs` | `RowAllocator.cfg`, `RowAllocatorCompact.cfg` |
| [`ColumnPatch`](ColumnPatch/README.md) | S7 | `executor/src/blocks/patch.rs`, `blocks/engine.rs`, `engine/dml.rs`, `txn/src/lib.rs` | `ColumnPatch.cfg` |
| [`MemIndexLifecycle`](MemIndexLifecycle/README.md) | S6 | `executor/src/engine/index_build.rs`, `reclaim.rs`, `bg_task.rs`, `import.rs` | `MemIndexLifecycle.cfg` |

Latest local complete-enumeration results (all on TLC
`Version 2026.12.16.022133`):

| Spec / config | Distinct | Result |
|---|---:|---|
| `TxnCommit.cfg` | 13,057 | exit 0, complete |
| `CheckpointSchema.cfg` | 4,078 | exit 0, complete |
| `WalRecovery.cfg` | 962,169 | exit 0, complete |
| `WalRecoveryNonPackable.cfg` | 477,215 | exit 0, complete |
| `WalRecoveryMode0.cfg` | 608,967 | exit 0, complete |
| `WalRecoveryMode2.cfg` | 1,442,313 | exit 0, complete |
| `WalRecoveryImport.cfg` | 913,926 | exit 0, complete |
| `WalRecoveryAfterReopen.cfg` | 962,169 | exit 0, complete |
| `MvccConflict.cfg` | 478,501 | exit 0, complete |
| `RowAllocator.cfg` | 7,685 | exit 0, complete |
| `RowAllocatorCompact.cfg` | 940 | exit 0, complete |
| `MemIndexLifecycle.cfg` | 9,299,408 | exit 0, complete |

Every config finished with `0 states left on queue`.

`ColumnPatch.cfg` (S7) finished locally with `0 states left on queue`
(8818 distinct states, depth 19) and is also run by the CI `tla` job.

## Witness and regression configs

These configs are not part of the green CI list; they document reachability,
regression checks, or unreachable branches. Witness configs use a negated
reachability predicate and are expected to exit 12; TLC writes the trace to
`.scratch/tla/<Spec>/<Config>*-TTrace-*.tla`, and re-running the same config
reproduces it. Mutation traces are reproduced by the textual change recorded
in each spec README (copy the `.tla` to `.scratch/tla/mutants/<Spec>/<mutant>/`,
apply the change, run the named `.cfg`).

| Config | Expected TLC result | Meaning |
|---|---|---|
| `TxnCommit/TxnCommitSnapshot.cfg` | exit 0 (`SnapshotStable` holds) | focused regression for the fixed reservation/bottom protocol |
| `TxnCommit/TxnCommitShutdownWitness.cfg` | exit 12, `NotReachedShutdownDuringSync` violated | shutdown waits for an applied write that has yet to finish sync and publication |
| `TxnCommit/TxnCommitWitness.cfg` | exit 12, `NotReachedStandaloneOvertake` violated | standalone checkpoint/cleanup can append a larger ts while a smaller turn is still reserved |
| `CheckpointSchema/CheckpointSchemaWitness.cfg` | exit 12, `NotReachedBoundBeforeGate` violated | `bound_ts` sampled before the table gate with a DDL in between |
| `CheckpointSchema/CheckpointSchemaDdlWitness.cfg` | exit 12, `NotReachedDdlSplitPending` violated | catalog/buffer DDL completed while gated ADD-column files were still pending |
| `CheckpointSchema/CheckpointSchemaGateDdlWitness.cfg` | exit 12, `NotReachedDdlSplitDuringGate` violated | checkpoint acquired the table gate while a staged DDL was between its buffer patch and gated files |
| `MvccConflict/MvccConflictEqualityWitness.cfg` | exit 0 (invariant holds) | under this bounded model the `candidate.kv_commit_ts == begin_ts` equality branch is unreachable, so the `<`->`<=` mutant is not retained |
| `MvccConflict/MvccConflictSnapshotWitness.cfg` | exit 12, `NotReachedSnapshotConflict` violated | a Snapshot candidate reaches an eligible conflict decision |
| `MvccConflict/MvccConflictExhaustWitness.cfg` | exit 12, `NotReachedExhausted` violated | a recurring competitor produces retry exhaustion under `RetryLimit = 2` |
| `MvccConflict/MvccConflictOvertakeWitness.cfg` | exit 12, `NotReachedOvertake` violated | a snapshot reserved at model ts 2 is overtaken by cleanup at model ts 4 with real begin 1 (Rust's startup reservation shifts the pair to 4/6) and Snapshot-vs-Cleanup returns Retry |

`TxnCommit.cfg` includes `SnapshotStable` as a base invariant: `reserve_commit_ts`
takes the ts, joins `turns` and reserves the bottom entry in one critical
section, and standalone checkpoint/cleanup writes reserve through the same
path (after taking `commit_lock`). A standalone write may overtake a smaller
turn in WAL order, but its bottom finish cannot advance `current_ts` past the
smaller reserved ts. The Rust `loom` model in `txn/src/lib.rs` mirrors the same
atomic reservation and ordered bottom queue.

## Checklist for a new or changed concurrency protocol

1. Identify the protocol boundary and list the state variables, actions and
   crash/shutdown windows; state what the model deliberately omits.
2. Map every action/variable to a Rust file and function in the spec README.
3. Write safety invariants first (one named invariant per property); add a
   positive reachability witness config for every race window that must remain
   reachable.
4. Add or update at least one reachable mutant per changed invariant; confirm
   TLC returns exit 12 with the expected named invariant, then record the
   textual change in the spec README.
5. Run TLC directly with the config from this README and require
   `0 states left on queue`; keep all outputs under `.scratch/tla/<Spec>/`.
6. If the protocol gains a progress property, add a separate fairness `.cfg`
   without symmetry reduction and state the fairness assumption explicitly.

## Mutation verification

Each spec README records the injected mutations, the expected violated
invariant and the result. All 50 retained mutants were run against the specs by
mutating a copy under `.scratch/tla/mutants/<Spec>/<mutant>/` and invoking TLC
directly; every mutant exited 12 with the named invariant violated. The
harness is not committed (`.scratch/` only).

Rules for future mutants:

- A mutant must be a reachable safety violation of a named invariant; merely
  merging two actions into an atomic step only removes schedules and is not a
  safety mutant. Use the witness configs above for those windows.
- Record the exact textual change and the violated invariant in the spec
  README.
- If a proposed mutant has no reachable trigger (e.g. the `kv_commit_ts ==
  begin_ts` boundary), either add a reachable witness or replace/remove the
  mutant; do not claim it as a safety test.

## Non-goals and remaining scope

- No liveness/fairness properties or PlusCal freshness checks are configured;
  all specs check bounded safety invariants only.
- `TxnCommit` abstracts payloads and the conflict matrix; the physical WAL
  append/sync sequence frontier (`append_seq`) is verified by Rust tests.
- `MvccConflict` uses two recurring writers with one operation kind each and
  omits `Import`, `DumpMemIndex`, `OptimizeIndex`, table/database DDL and the
  `Other` fallback; the `kv_commit_ts == begin_ts` equality boundary is
  unreachable in this bounded config.
- `MemIndexLifecycle` abstracts byte sizes to presence bits/row sets and does
  not model the background single-consumer queue's drain liveness; `flush_lock`
  is modeled by a writer bit plus shared claims, a write-acquired staging
  marker and an explicit decisive staging check before seal/publish.
- `WalRecovery` collapses WAL segments to a record sequence with
  `protected_records` for the frame segment; filesystem layout and frame-segment
  scanning itself are not modeled.
