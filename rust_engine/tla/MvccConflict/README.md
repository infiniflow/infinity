# MvccConflict

Snapshot and conflict-matrix model for two concurrent recurring writers on one
table.

The model does **not** claim sequential consistency or retry success. It checks
the reference's independent snapshot outcomes: candidate filtering, the
directional conflict matrix (including `Snapshot` and `Cleanup`), frozen
watermarks, candidate recording/pruning, bounded retry and reachable
exhaustion, with an independent oracle for every attempt.

## Code mapping

| Model concept / action | Rust code |
|---|---|
| `BeginNormal` / `BeginVisible` snapshot clocks | `txn/src/lib.rs` `begin`, `begin_visible_snapshot`, `begin_append_seq`, `last_appended_commit_ts`, `kv_clock` |
| `CommitAttempt` candidate filter + decision + candidate record | `matrix_conflict`, `conflict_between`, `note_candidate`, `finish_candidate`, `note_kv_commit` |
| `Eligible`, `PlannerDecisionRec` vs `OracleDecisionRec` | filter order and direction in `matrix_conflict` / `conflict.rs` |
| `FinishBottom`, `PruneCandidate` | bottom completion and candidate cleanup (`cleanup_nolock`) |
| `Restart` | a new transaction from the same writer, so a retrying statement can meet a fresh competing commit |
| `ReserveSnapshot` / `StandaloneCleanup` / `CommitReserved` | a snapshot reserves a commit ts before commit_lock, a standalone cleanup reserves a larger ts without waiting on turns using its real `current_ts + 1` begin and is tagged `standalone` so an ordinary cleanup cannot satisfy the overtake witness |
| bounded retry / `exhausted` | `insert_literals_retrying`, `RETRY_LIMIT` |

The model folds every attempt's oracle/planner comparison and named edge checks
into violation flags rather than keeping an unbounded decision log.

## Invariants

`TypeOK`, `DecisionOracleAgrees` (planner vs independently written oracle),
`ObservedMatchesPlanner`, `EdgeAppendAfterDropNoRetry`,
`EdgeSchemaAfterInflightAppendRetry`, `EdgeSnapshotAsPreviousRetry`,
`EdgeSnapshotAfterSnapshotNoRetry`, `EdgeSnapshotAfterCleanupRetry`,
`OrdinaryBeginSkipsAppended`, `VisibleSnapshotFields`,
`NeededCandidatesPresent`, `RetryBounded`, `ReservedAboveClock`.

## Assumptions and omissions

- Two recurring writers, same table, abstract operations `Append`, `Delete`,
  `Update`, `Compact`, `AddColumn`, `DropColumn`, `CreateIndex`, `DropIndex`,
  `Snapshot`, `Cleanup`; row sets all intersect, all operations name the same
  table/index/object. Each writer keeps one operation kind across restarts.
- The base configuration and `MvccConflictOvertakeWitness.cfg` enable the
  standalone cleanup actor and reserved snapshots. Other witnesses disable them to
  isolate the ordinary conflict paths. The overtaken
  state requires `prevStandalone` (a genuine `StandaloneCleanup` candidate, not
  an ordinary `BeginNormal(Cleanup)` writer), `decision = "Retry"`, and
  `prevOp = "Cleanup"`, and the candidate carries its real begin timestamp
  (`current_ts + 1`, not `commit_ts - 1`).
- `Import`, `DumpMemIndex`, `OptimizeIndex`, table/database DDL and `Other`
  fallback key conflict are omitted from this bounded subset.
- Commit attempts are serialized as atomic steps; each writer has at most one
  current candidate, and an older candidate is overwritten only when no
  `begun` or `reserved` snapshot still needs it. Row payloads and actual data conflicts are
  abstracted to the matrix result.
- `RetryLimit = 2` counts total attempts including the initial attempt (the
  model's `attempts` stores the current attempt number, so exhaustion happens
  after two attempts); retries refresh a normal snapshot and exhaustion is a
  valid terminal result (reachable witness below).
- The equality boundary witness (`candidate.kv_commit_ts == begin_ts` with
  `candidate.ts > last_appended_commit_ts` and
  `candidate.append_seq > begin_append_seq`) is unreachable under this bounded
  config: `MvccConflictEqualityWitness.cfg` passes with
  `NotReachedEqualityWitness`. The `<` -> `<=` equality mutant is therefore
  not retained; reachable mutants below are used instead.

## Configurations and results

| Config | Purpose | Result |
|---|---|---|
| `MvccConflict.cfg` | base invariants, Writers `{1,2}`, RetryLimit 2 | exit 0, 478,501 distinct states, complete |
| `MvccConflictEqualityWitness.cfg` | reachability of the equality boundary | exit 0 (`NotReachedEqualityWitness` holds; proves unreachable under this config) |
| `MvccConflictSnapshotWitness.cfg` | reachability of a Snapshot conflict decision | expected exit 12, `NotReachedSnapshotConflict` violated |
| `MvccConflictExhaustWitness.cfg` | recurring competitor makes bounded retry exhaustion reachable | expected exit 12, `NotReachedExhausted` violated |
| `MvccConflictOvertakeWitness.cfg` | snapshot reserved at model ts 2 vs standalone cleanup at model ts 4 with real begin 1 (Rust's startup reservation shifts the same pair to 4 and 6; requires `EnableStandalone = TRUE`); the witness requires the candidate to be standalone-origin and the decision `Retry` | expected exit 12, `NotReachedOvertake` violated |

## Mutation record

| Mutant | Injected change | Violated invariant |
|---|---|---|
| `ignore_append_seq` | `Eligible` drops `~(prevSeq > 0 /\ prevSeq <= thisBeginSeq)` | `DecisionOracleAgrees` |
| `append_after_drop_rule_missing` | `MatrixConflict` removes Append-vs-DropColumn `NoRetry` | `DecisionOracleAgrees` |
| `wrong_direction` | commit decision calls `MatrixConflict(prevOp, thisOp)` | `ObservedMatchesPlanner` |
| `skip_reservation` | `FinishBottom` orders only `applied` writers, ignoring `reserved` snapshots | `ReservedAboveClock` |
| `unsafe_prune` | `PruneCandidate` drops the age/active-snapshot guards | `NeededCandidatesPresent` |
| `snapshot_rule_missing` | `MatrixConflict` removes Snapshot-vs-Cleanup `Retry` | `DecisionOracleAgrees` |

All six mutants exited 12 with the named invariant violated in local TLC runs.
