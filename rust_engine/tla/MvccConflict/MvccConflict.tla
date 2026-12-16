----------------------- MODULE MvccConflict -----------------------
(***************************************************************************)
(* Snapshot / conflict-matrix model.                                       *)
(* Mirrors txn/src/lib.rs (begin, begin_visible_snapshot, matrix_conflict,  *)
(* note_candidate, finish_candidate, note_kv_commit) and                   *)
(* txn/src/conflict.rs (directional conflict_between rules).                *)
(*                                                                         *)
(* Scope: two recurring writers on one table, abstract operations:          *)
(* Append/Delete/Update/Compact/AddColumn/DropColumn/CreateIndex/DropIndex/ *)
(* Snapshot/Cleanup. A writer may restart after finishing a transaction so  *)
(* a retrying statement can meet a fresh competing commit on each retry and *)
(* exhaust its bounded RetryLimit.                                          *)
(* Outcomes are the reference's independent snapshot results: no claim of   *)
(* serializability; RETRY is bounded by RetryLimit and may exhaust.          *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS
    Writers, RetryLimit, EnableStandalone

ASSUME Writers = {1, 2} /\ RetryLimit >= 1 /\ EnableStandalone \in BOOLEAN

Ops == {"Append", "Delete", "Update", "Compact", "AddColumn", "DropColumn",
        "CreateIndex", "DropIndex", "Snapshot", "Cleanup"}

MaxPrepare == 2 * (Cardinality(Writers) * RetryLimit + RetryLimit)

VARIABLES
    next_ts, current_ts, last_appended_seq, kv_clock_kv, kv_clock_commit,
    wstate, op, snap_mode, snap_begin, snap_last, snap_seq, snap_kv, snap_commit,
    commit_ts, attempts,
    cand_valid, cand_ts, cand_kv, cand_begin, cand_op, cand_seq,
    equality_witness, snapshot_conflict_seen,
    oracle_mismatch, planner_mismatch, edge_append_bad, edge_schema_bad,
    edge_snapshot_prev_bad, edge_snapshot_self_bad,
    edge_snapshot_cleanup_bad, ordinary_skip_bad

vars == <<next_ts, current_ts, last_appended_seq, kv_clock_kv, kv_clock_commit,
          wstate, op, snap_mode, snap_begin, snap_last, snap_seq, snap_kv, snap_commit,
          commit_ts, attempts,
          cand_valid, cand_ts, cand_kv, cand_begin, cand_op, cand_seq,
          equality_witness, snapshot_conflict_seen,
          oracle_mismatch, planner_mismatch, edge_append_bad, edge_schema_bad,
          edge_snapshot_prev_bad, edge_snapshot_self_bad,
          edge_snapshot_cleanup_bad, ordinary_skip_bad>>

Max(a, b) == IF a >= b THEN a ELSE b

\* ---- the conflict matrix used by the model ------------------------------
MatrixConflict(thisOp, prevOp) ==
    CASE thisOp = "Append" ->
           CASE prevOp \in {"AddColumn", "DropColumn"} -> "NoRetry"
             [] prevOp \in {"CreateIndex", "DropIndex", "Snapshot"} -> "Retry"
             [] OTHER -> "None"
      [] thisOp = "Delete" ->
           CASE prevOp \in {"Compact", "Delete", "Update", "Snapshot"} -> "Retry"
             [] OTHER -> "None"
      [] thisOp = "Update" ->
           CASE prevOp \in {"Compact", "CreateIndex", "DropIndex",
                            "AddColumn", "DropColumn", "Update", "Delete",
                            "Snapshot"} ->
                "Retry"
             [] OTHER -> "None"
      [] thisOp = "Compact" ->
           CASE prevOp = "Compact" -> "NoRetry"
             [] prevOp \in {"CreateIndex", "DropIndex", "AddColumn",
                            "DropColumn", "Delete", "Update", "Snapshot"} ->
                "Retry"
             [] OTHER -> "None"
      [] thisOp = "CreateIndex" ->
           CASE prevOp = "CreateIndex" -> "NoRetry"
             [] prevOp = "DropColumn" -> "NoRetry"
             [] prevOp \in {"Append", "Compact", "Update", "Snapshot"} -> "Retry"
             [] OTHER -> "None"
      [] thisOp = "DropIndex" ->
           CASE prevOp = "DropIndex" -> "NoRetry"
             [] prevOp = "Snapshot" -> "Retry"
             [] OTHER -> "None"
      [] thisOp \in {"AddColumn", "DropColumn"} ->
           CASE prevOp = "Append" -> "Retry"
             [] OTHER -> "None"
      [] thisOp = "Snapshot" ->
           CASE prevOp = "Snapshot" -> "NoRetry"
             [] prevOp = "Cleanup" -> "Retry"
             [] OTHER -> "None"
      [] thisOp = "Cleanup" -> "None"
      [] OTHER -> "None"

\* Planner filter from matrix_conflict:
\*   skip if candidate.ts <= last_appended_commit_ts
\*   skip if candidate.append_seq > 0 /\ candidate.append_seq <= begin_append_seq
\*   skip if candidate.kv_commit_ts < begin_ts
\*   equality uses the frozen (last_system_kv, last_system_commit) pair
\*   stop if candidate.begin_ts > commit_ts
Eligible(prevTs, prevKv, prevBegin, prevSeq,
         thisLastApp, thisBeginSeq, thisBegin, thisLastKv, thisLastCommit, thisTs) ==
    /\ ~(prevTs <= thisLastApp)
    /\ ~(prevSeq > 0 /\ prevSeq <= thisBeginSeq)
    /\ ~(prevKv < thisBegin)
    /\ ~(prevKv = thisBegin /\ prevKv < thisLastKv)
    /\ ~(prevKv = thisBegin /\ prevKv = thisLastKv /\
         prevTs <= thisLastCommit)
    /\ ~(prevBegin > thisTs)

EligibleRec(rec) ==
    Eligible(rec.prevTs, rec.prevKv, rec.prevBegin, rec.prevSeq,
             rec.thisLastApp, rec.thisBeginSeq, rec.thisBegin, rec.thisLastKv,
             rec.thisLastCommit, rec.thisTs)

PlannerDecisionRec(rec) ==
    IF rec.prevExists /\ EligibleRec(rec)
    THEN MatrixConflict(rec.thisOp, rec.prevOp)
    ELSE "None"

OracleMatrix(thisOp, prevOp) ==
    IF thisOp = "Append" THEN
        IF prevOp \in {"AddColumn", "DropColumn"} THEN "NoRetry"
        ELSE IF prevOp \in {"CreateIndex", "DropIndex", "Snapshot"} THEN "Retry"
        ELSE "None"
    ELSE IF thisOp = "Delete" THEN
        IF prevOp \in {"Compact", "Delete", "Update", "Snapshot"}
        THEN "Retry" ELSE "None"
    ELSE IF thisOp = "Update" THEN
        IF prevOp \in {"Compact", "CreateIndex", "DropIndex", "AddColumn",
                       "DropColumn", "Update", "Delete", "Snapshot"}
        THEN "Retry" ELSE "None"
    ELSE IF thisOp = "Compact" THEN
        IF prevOp = "Compact" THEN "NoRetry"
        ELSE IF prevOp \in {"CreateIndex", "DropIndex", "AddColumn",
                            "DropColumn", "Delete", "Update", "Snapshot"}
        THEN "Retry" ELSE "None"
    ELSE IF thisOp = "CreateIndex" THEN
        IF prevOp = "CreateIndex" \/ prevOp = "DropColumn" THEN "NoRetry"
        ELSE IF prevOp \in {"Append", "Compact", "Update", "Snapshot"}
        THEN "Retry" ELSE "None"
    ELSE IF thisOp = "DropIndex" THEN
        IF prevOp = "DropIndex" THEN "NoRetry"
        ELSE IF prevOp = "Snapshot" THEN "Retry"
        ELSE "None"
    ELSE IF thisOp = "AddColumn" \/ thisOp = "DropColumn" THEN
        IF prevOp = "Append" THEN "Retry" ELSE "None"
    ELSE IF thisOp = "Snapshot" THEN
        IF prevOp = "Snapshot" THEN "NoRetry"
        ELSE IF prevOp = "Cleanup" THEN "Retry"
        ELSE "None"
    ELSE IF thisOp = "Cleanup" THEN "None"
    ELSE "None"

\* Independent oracle written separately from MatrixConflict/PlannerDecisionRec.
OracleDecisionRec(rec) ==
    IF ~rec.prevExists THEN "None"
    ELSE IF rec.prevTs <= rec.thisLastApp THEN "None"
    ELSE IF rec.prevSeq > 0 /\ rec.prevSeq <= rec.thisBeginSeq THEN "None"
    ELSE IF rec.prevKv < rec.thisBegin THEN "None"
    ELSE IF rec.prevKv = rec.thisBegin THEN
             IF rec.prevKv < rec.thisLastKv THEN "None"
             ELSE IF rec.prevKv = rec.thisLastKv /\
                     rec.prevTs <= rec.thisLastCommit THEN "None"
             ELSE OracleMatrix(rec.thisOp, rec.prevOp)
    ELSE IF rec.prevBegin > rec.thisTs THEN "None"
    ELSE OracleMatrix(rec.thisOp, rec.prevOp)


Init ==
    /\ next_ts = 0
    /\ current_ts = 0
    /\ last_appended_seq = 0
    /\ kv_clock_kv = 0
    /\ kv_clock_commit = 0
    /\ wstate = [w \in Writers |-> "idle"]
    /\ op = [w \in Writers |-> "Append"]
    /\ snap_mode = [w \in Writers |-> "normal"]
    /\ snap_begin = [w \in Writers |-> 0]
    /\ snap_last = [w \in Writers |-> 0]
    /\ snap_seq = [w \in Writers |-> 0]
    /\ snap_kv = [w \in Writers |-> 0]
    /\ snap_commit = [w \in Writers |-> 0]
    /\ commit_ts = [w \in Writers |-> 0]
    /\ attempts = [w \in Writers |-> 0]
    /\ cand_valid = [w \in Writers |-> FALSE]
    /\ cand_ts = [w \in Writers |-> 0]
    /\ cand_kv = [w \in Writers |-> 0]
    /\ cand_begin = [w \in Writers |-> 0]
    /\ cand_op = [w \in Writers |-> "Append"]
    /\ cand_seq = [w \in Writers |-> 0]
    /\ equality_witness = FALSE
    /\ snapshot_conflict_seen = FALSE
    /\ oracle_mismatch = FALSE
    /\ planner_mismatch = FALSE
    /\ edge_append_bad = FALSE
    /\ edge_schema_bad = FALSE
    /\ edge_snapshot_prev_bad = FALSE
    /\ edge_snapshot_self_bad = FALSE
    /\ edge_snapshot_cleanup_bad = FALSE
    /\ ordinary_skip_bad = FALSE

\* Begin with an ordinary snapshot: Rust samples the physical WAL append
\* sequence (`begin_append_seq`); the timestamp limit is 0.
BeginNormal(w, o) ==
    /\ wstate[w] = "idle"
    /\ wstate' = [wstate EXCEPT ![w] = "begun"]
    /\ op' = [op EXCEPT ![w] = o]
    /\ snap_mode' = [snap_mode EXCEPT ![w] = "normal"]
    /\ snap_begin' = [snap_begin EXCEPT ![w] = current_ts + 1]
    /\ snap_last' = [snap_last EXCEPT ![w] = 0]
    /\ snap_seq' = [snap_seq EXCEPT ![w] = last_appended_seq]
    /\ snap_kv' = [snap_kv EXCEPT ![w] = kv_clock_kv]
    /\ snap_commit' = [snap_commit EXCEPT ![w] = kv_clock_commit]
    /\ attempts' = [attempts EXCEPT ![w] = 0]
    /\ UNCHANGED <<next_ts, current_ts, last_appended_seq, kv_clock_kv,
                   kv_clock_commit, commit_ts, cand_valid, cand_ts, cand_kv,
                   cand_begin, cand_op, cand_seq, equality_witness,
                   snapshot_conflict_seen, oracle_mismatch,
                   planner_mismatch, edge_append_bad, edge_schema_bad,
                   edge_snapshot_prev_bad, edge_snapshot_self_bad,
                   edge_snapshot_cleanup_bad, ordinary_skip_bad>>

\* begin_visible_snapshot: last_appended_commit_ts = published (begin_ts - 1),
\* begin_append_seq = 0, frozen kv/commit pair = (begin_ts, begin_ts - 1).
BeginVisible(w, o) ==
    /\ wstate[w] = "idle"
    /\ wstate' = [wstate EXCEPT ![w] = "begun"]
    /\ op' = [op EXCEPT ![w] = o]
    /\ snap_mode' = [snap_mode EXCEPT ![w] = "visible"]
    /\ snap_begin' = [snap_begin EXCEPT ![w] = current_ts + 1]
    /\ snap_last' = [snap_last EXCEPT ![w] = (current_ts + 1) - 1]
    /\ snap_seq' = [snap_seq EXCEPT ![w] = 0]
    /\ snap_kv' = [snap_kv EXCEPT ![w] = current_ts + 1]
    /\ snap_commit' = [snap_commit EXCEPT ![w] = (current_ts + 1) - 1]
    /\ attempts' = [attempts EXCEPT ![w] = 0]
    /\ UNCHANGED <<next_ts, current_ts, last_appended_seq, kv_clock_kv,
                   kv_clock_commit, commit_ts, cand_valid, cand_ts, cand_kv,
                   cand_begin, cand_op, cand_seq, equality_witness,
                   snapshot_conflict_seen, oracle_mismatch,
                   planner_mismatch, edge_append_bad, edge_schema_bad,
                   edge_snapshot_prev_bad, edge_snapshot_self_bad,
                   edge_snapshot_cleanup_bad, ordinary_skip_bad>>

PrevWriter(w) ==
    CHOOSE v \in (Writers \ {w}) \cup {0} :
        (v = 0 /\ \A u \in Writers \ {w} : ~cand_valid[u]) \/
        (v /= 0 /\ v \in Writers /\ cand_valid[v])

DecisionRecAt(w, ts) ==
    LET pv == PrevWriter(w)
        hasPrev == pv /= 0
        pOp == IF hasPrev THEN cand_op[pv] ELSE "None"
        pTs == IF hasPrev THEN cand_ts[pv] ELSE 0
        pBegin == IF hasPrev THEN cand_begin[pv] ELSE 0
        pKv == IF hasPrev THEN cand_kv[pv] ELSE 0
        pSeq == IF hasPrev THEN cand_seq[pv] ELSE 0
    IN [thisOp |-> op[w],
        thisMode |-> snap_mode[w],
        thisBegin |-> snap_begin[w],
        thisLastApp |-> snap_last[w],
        thisBeginSeq |-> snap_seq[w],
        thisLastKv |-> snap_kv[w],
        thisLastCommit |-> snap_commit[w],
        thisTs |-> ts,
        prevExists |-> hasPrev,
        prevOp |-> pOp,
        prevTs |-> pTs,
        prevBegin |-> pBegin,
        prevKv |-> pKv,
        prevSeq |-> pSeq,
        prevStandalone |-> (hasPrev /\ wstate[pv] = "standalone"),
        planned |-> IF hasPrev
                    THEN MatrixConflict(op[w], pOp)
                    ELSE "None"]

\* Snapshot reserves a commit timestamp before it reaches commit_lock; the
\* optimistic advance lets a standalone cleanup obtain a larger timestamp and
\* append/finish while the snapshot still holds its reservation.
ReserveSnapshot(w) ==
    /\ EnableStandalone
    /\ next_ts + 2 <= MaxPrepare
    /\ wstate[w] = "idle"
    /\ wstate' = [wstate EXCEPT ![w] = "reserved"]
    /\ op' = [op EXCEPT ![w] = "Snapshot"]
    /\ snap_mode' = [snap_mode EXCEPT ![w] = "normal"]
    /\ snap_begin' = [snap_begin EXCEPT ![w] = current_ts + 1]
    /\ snap_last' = [snap_last EXCEPT ![w] = 0]
    /\ snap_seq' = [snap_seq EXCEPT ![w] = last_appended_seq]
    /\ snap_kv' = [snap_kv EXCEPT ![w] = kv_clock_kv]
    /\ snap_commit' = [snap_commit EXCEPT ![w] = kv_clock_commit]
    /\ commit_ts' = [commit_ts EXCEPT ![w] = next_ts + 2]
    /\ next_ts' = next_ts + 2
    /\ attempts' = [attempts EXCEPT ![w] = 0]
    /\ UNCHANGED <<current_ts, last_appended_seq, kv_clock_kv, kv_clock_commit,
                   cand_valid, cand_ts, cand_kv, cand_begin, cand_op, cand_seq,
                   equality_witness, snapshot_conflict_seen, oracle_mismatch,
                   planner_mismatch, edge_append_bad, edge_schema_bad,
                   edge_snapshot_prev_bad, edge_snapshot_self_bad,
                   edge_snapshot_cleanup_bad, ordinary_skip_bad>>

\* A standalone cleanup reserves the next ts without waiting on turns; its
\* real begin_ts is current_ts + 1, not commit_ts - 1. Its WAL append also
\* takes the next physical append sequence.
StandaloneCleanup(v) ==
    /\ EnableStandalone
    /\ next_ts + 2 <= MaxPrepare
    /\ wstate[v] = "idle"
    /\ LET ts == next_ts + 2
           seq == last_appended_seq + 1
       IN /\ next_ts' = ts
          /\ last_appended_seq' = seq
          /\ wstate' = [wstate EXCEPT ![v] = "standalone"]
          /\ commit_ts' = [commit_ts EXCEPT ![v] = ts]
          /\ cand_valid' = [cand_valid EXCEPT ![v] = TRUE]
          /\ cand_ts' = [cand_ts EXCEPT ![v] = ts]
          /\ cand_kv' = [cand_kv EXCEPT ![v] = ts + 1]
          /\ cand_begin' = [cand_begin EXCEPT ![v] = current_ts + 1]
          /\ cand_op' = [cand_op EXCEPT ![v] = "Cleanup"]
          /\ cand_seq' = [cand_seq EXCEPT ![v] = seq]
          /\ kv_clock_kv' = ts + 1
          /\ kv_clock_commit' = ts
    /\ UNCHANGED <<current_ts, op, snap_mode, snap_begin, snap_last, snap_seq,
                   snap_kv, snap_commit, attempts, equality_witness,
                   snapshot_conflict_seen, oracle_mismatch, planner_mismatch,
                   edge_append_bad, edge_schema_bad, edge_snapshot_prev_bad,
                   edge_snapshot_self_bad, edge_snapshot_cleanup_bad,
                   ordinary_skip_bad>>

\* Commit attempt: reserve commit ts, register candidate, run filter + matrix.
\* Instead of keeping an unbounded decision log, every attempt folds its
\* oracle/planner comparison and named edge checks into violation flags.
CommitWithTs(w, ts, reserved) ==
    LET rec == DecisionRecAt(w, ts)
        thisAttempt == attempts[w] + 1
        eligible == rec.prevExists /\ EligibleRec(rec)
        decision ==
            IF eligible THEN MatrixConflict(rec.thisOp, rec.prevOp) ELSE "None"
        ok == decision = "None"
        take_retry == decision = "Retry" /\ thisAttempt < RetryLimit
        seq == last_appended_seq + 1
        edge_append ==
            rec.prevExists /\ EligibleRec(rec) /\
            rec.thisOp = "Append" /\
            rec.prevOp \in {"AddColumn", "DropColumn"}
        edge_schema ==
            rec.prevExists /\ EligibleRec(rec) /\
            rec.thisOp \in {"AddColumn", "DropColumn"} /\
            rec.prevOp = "Append"
        edge_snap_prev ==
            rec.prevExists /\ EligibleRec(rec) /\
            rec.prevOp = "Snapshot" /\
            rec.thisOp \in {"Append", "Delete", "Update", "Compact",
                             "CreateIndex", "DropIndex"}
        edge_snap_self ==
            rec.prevExists /\ EligibleRec(rec) /\
            rec.thisOp = "Snapshot" /\ rec.prevOp = "Snapshot"
        edge_snap_cleanup ==
            rec.prevExists /\ EligibleRec(rec) /\
            rec.thisOp = "Snapshot" /\ rec.prevOp = "Cleanup"
        ordinary_skip ==
            rec.prevExists /\ rec.prevSeq > 0 /\ rec.prevSeq <= rec.thisBeginSeq
    IN /\ (reserved => wstate[w] = "reserved") /\ (~reserved => wstate[w] = "begun")
       /\ ts <= MaxPrepare
       /\ oracle_mismatch' =
            (oracle_mismatch \/ decision /= OracleDecisionRec(rec))
       /\ planner_mismatch' =
            (planner_mismatch \/ decision /= PlannerDecisionRec(rec))
       /\ edge_append_bad' =
            (edge_append_bad \/ (edge_append /\ decision /= "NoRetry"))
       /\ edge_schema_bad' =
            (edge_schema_bad \/ (edge_schema /\ decision /= "Retry"))
       /\ edge_snapshot_prev_bad' =
            (edge_snapshot_prev_bad \/ (edge_snap_prev /\ decision /= "Retry"))
       /\ edge_snapshot_self_bad' =
            (edge_snapshot_self_bad \/ (edge_snap_self /\ decision /= "NoRetry"))
       /\ edge_snapshot_cleanup_bad' =
            (edge_snapshot_cleanup_bad \/ (edge_snap_cleanup /\ decision /= "Retry"))
       /\ ordinary_skip_bad' =
            (ordinary_skip_bad \/ (ordinary_skip /\ decision /= "None"))
       /\ equality_witness' =
            (equality_witness \/
             (rec.prevExists /\ rec.prevKv = rec.thisBegin /\
              rec.prevTs > rec.thisLastApp /\
              rec.prevSeq > rec.thisBeginSeq))
       /\ snapshot_conflict_seen' =
            (snapshot_conflict_seen \/
             (rec.prevExists /\
              (rec.prevOp = "Snapshot" \/ rec.thisOp = "Snapshot") /\
              decision /= "None"))
       /\ wstate' =
            [wstate EXCEPT ![w] =
                IF reserved /\ decision = "Retry" /\ rec.prevOp = "Cleanup" /\
                   rec.prevStandalone
                THEN "overtaken"
                ELSE IF ok THEN "applied"
                ELSE IF decision = "Retry" THEN
                    (IF take_retry THEN "begun" ELSE "exhausted")
                ELSE "noretry"]
       /\ commit_ts' = [commit_ts EXCEPT ![w] = IF ok THEN ts ELSE 0]
       /\ attempts' = [attempts EXCEPT ![w] = thisAttempt]
       /\ snap_mode' =
            IF take_retry THEN [snap_mode EXCEPT ![w] = "normal"] ELSE snap_mode
       /\ snap_begin' =
            IF take_retry THEN [snap_begin EXCEPT ![w] = current_ts + 1]
            ELSE snap_begin
       /\ snap_last' =
            IF take_retry THEN [snap_last EXCEPT ![w] = 0]
            ELSE snap_last
       /\ snap_seq' =
            IF take_retry THEN [snap_seq EXCEPT ![w] = last_appended_seq]
            ELSE snap_seq
       /\ snap_kv' =
            IF take_retry THEN [snap_kv EXCEPT ![w] = kv_clock_kv] ELSE snap_kv
       /\ snap_commit' =
            IF take_retry THEN [snap_commit EXCEPT ![w] = kv_clock_commit]
            ELSE snap_commit
       /\ IF ok THEN
            /\ cand_valid' = [cand_valid EXCEPT ![w] = TRUE]
            /\ cand_ts' = [cand_ts EXCEPT ![w] = ts]
            /\ cand_kv' = [cand_kv EXCEPT ![w] = ts + 1]
            /\ cand_begin' = [cand_begin EXCEPT ![w] = snap_begin[w]]
            /\ cand_op' = [cand_op EXCEPT ![w] = op[w]]
            /\ cand_seq' = [cand_seq EXCEPT ![w] = seq]
            /\ last_appended_seq' = seq
            /\ kv_clock_kv' = ts + 1
            /\ kv_clock_commit' = ts
          ELSE
            /\ UNCHANGED <<cand_valid, cand_ts, cand_kv, cand_begin, cand_op,
                           cand_seq, last_appended_seq, kv_clock_kv,
                           kv_clock_commit>>
       /\ UNCHANGED <<current_ts, op>>

CommitAttempt(w) ==
    LET ts == next_ts + 2
    IN /\ wstate[w] = "begun"
       /\ next_ts' = ts
       /\ CommitWithTs(w, ts, FALSE)

CommitReserved(w) ==
    /\ EnableStandalone
    /\ wstate[w] = "reserved"
    /\ next_ts' = next_ts
    /\ CommitWithTs(w, commit_ts[w], TRUE)

\* Bottom completion: advances current_ts in commit-ts order.
FinishBottom(w) ==
    /\ wstate[w] = "applied"
    /\ \A v \in Writers :
         (wstate[v] \in {"reserved", "applied"}) => commit_ts[v] >= commit_ts[w]
    /\ wstate' = [wstate EXCEPT ![w] = "committed"]
    /\ current_ts' = Max(current_ts, commit_ts[w])
    /\ UNCHANGED <<next_ts, last_appended_seq, kv_clock_kv, kv_clock_commit,
                   op, snap_mode, snap_begin, snap_last, snap_seq, snap_kv,
                   snap_commit, commit_ts, attempts, cand_valid, cand_ts,
                   cand_kv, cand_begin, cand_op, cand_seq, equality_witness,
                   snapshot_conflict_seen, oracle_mismatch, planner_mismatch,
                   edge_append_bad, edge_schema_bad, edge_snapshot_prev_bad,
                   edge_snapshot_self_bad, edge_snapshot_cleanup_bad,
                   ordinary_skip_bad>>

\* A finished writer starts a new transaction of the same operation kind
\* (the matrix is per operation kind, so one fixed op per writer still covers
\* every rule and keeps the model bounded). Its old candidate stays until
\* pruned or overwritten. Overwriting is allowed only once no `begun` snapshot
\* still needs the old candidate (neither its timestamp limit nor its append
\* sequence frontier skips the candidate).
Restart(w) ==
    /\ wstate[w] \in {"committed", "noretry", "exhausted", "overtaken"}
    /\ \A u \in Writers \ {w} :
         ~(wstate[u] \in {"begun", "reserved"} /\ cand_ts[w] > 0 /\
           snap_last[u] < cand_ts[w] /\
           ~(cand_seq[w] > 0 /\ cand_seq[w] <= snap_seq[u]))
    /\ wstate' = [wstate EXCEPT ![w] = "begun"]
    /\ commit_ts' = [commit_ts EXCEPT ![w] = 0]
    /\ attempts' = [attempts EXCEPT ![w] = 0]
    /\ snap_mode' = [snap_mode EXCEPT ![w] = "normal"]
    /\ snap_begin' = [snap_begin EXCEPT ![w] = current_ts + 1]
    /\ snap_last' = [snap_last EXCEPT ![w] = 0]
    /\ snap_seq' = [snap_seq EXCEPT ![w] = last_appended_seq]
    /\ snap_kv' = [snap_kv EXCEPT ![w] = kv_clock_kv]
    /\ snap_commit' = [snap_commit EXCEPT ![w] = kv_clock_commit]
    /\ UNCHANGED <<next_ts, current_ts, last_appended_seq, kv_clock_kv,
                   kv_clock_commit, op, cand_valid, cand_ts,
                   cand_kv, cand_begin, cand_op, cand_seq, equality_witness,
                   snapshot_conflict_seen, oracle_mismatch, planner_mismatch,
                   edge_append_bad, edge_schema_bad, edge_snapshot_prev_bad,
                   edge_snapshot_self_bad, edge_snapshot_cleanup_bad,
                   ordinary_skip_bad>>

\* Safe candidate pruning: only when its kv commit is strictly older than
\* every active transaction's begin_ts snapshot.
PruneCandidate(v) ==
    /\ cand_valid[v]
    /\ cand_ts[v] > 0
    /\ cand_kv[v] < current_ts + 1
    /\ \A u \in Writers :
         (wstate[u] \in {"begun", "reserved", "applied"} /\ u /= v) =>
         cand_kv[v] < snap_begin[u]
    /\ cand_valid' = [cand_valid EXCEPT ![v] = FALSE]
    /\ UNCHANGED <<next_ts, current_ts, last_appended_seq, kv_clock_kv,
                   kv_clock_commit, wstate, op, snap_mode, snap_begin,
                   snap_last, snap_seq, snap_kv, snap_commit, commit_ts, attempts,
                   cand_ts, cand_kv, cand_begin, cand_op, cand_seq,
                   equality_witness, snapshot_conflict_seen, oracle_mismatch,
                   planner_mismatch, edge_append_bad, edge_schema_bad,
                   edge_snapshot_prev_bad, edge_snapshot_self_bad,
                   edge_snapshot_cleanup_bad, ordinary_skip_bad>>

Next ==
    \/ \E w \in Writers : \E o \in Ops : BeginNormal(w, o)
    \/ \E w \in Writers : \E o \in Ops : BeginVisible(w, o)
    \/ \E w \in Writers : CommitAttempt(w)
    \/ \E w \in Writers : ReserveSnapshot(w)
    \/ \E w \in Writers : StandaloneCleanup(w)
    \/ \E w \in Writers : CommitReserved(w)
    \/ \E w \in Writers : FinishBottom(w)
    \/ \E w \in Writers : Restart(w)
    \/ \E v \in Writers : PruneCandidate(v)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ next_ts <= MaxPrepare
    /\ wstate \in [Writers -> {"idle", "begun", "reserved", "applied",
                               "committed", "noretry", "exhausted",
                               "standalone", "overtaken"}]
    /\ attempts \in [Writers -> (0..RetryLimit)]
    /\ cand_valid \in [Writers -> BOOLEAN]
    /\ equality_witness \in BOOLEAN
    /\ snapshot_conflict_seen \in BOOLEAN
    /\ oracle_mismatch \in BOOLEAN
    /\ planner_mismatch \in BOOLEAN
    /\ edge_append_bad \in BOOLEAN
    /\ edge_schema_bad \in BOOLEAN
    /\ edge_snapshot_prev_bad \in BOOLEAN
    /\ edge_snapshot_self_bad \in BOOLEAN
    /\ edge_snapshot_cleanup_bad \in BOOLEAN
    /\ ordinary_skip_bad \in BOOLEAN

DecisionOracleAgrees == ~oracle_mismatch

ObservedMatchesPlanner == ~planner_mismatch

\* Named directional edge cases from the reference matrix.
EdgeAppendAfterDropNoRetry == ~edge_append_bad

EdgeSchemaAfterInflightAppendRetry == ~edge_schema_bad

EdgeSnapshotAsPreviousRetry == ~edge_snapshot_prev_bad

EdgeSnapshotAfterSnapshotNoRetry == ~edge_snapshot_self_bad

EdgeSnapshotAfterCleanupRetry == ~edge_snapshot_cleanup_bad

\* Ordinary begin skips candidates appended before it (append_seq <=
\* begin_append_seq), even if their bottom half has not finished.
OrdinaryBeginSkipsAppended == ~ordinary_skip_bad

\* Frozen clocks of begin_visible_snapshot.
VisibleSnapshotFields ==
    \A w \in Writers :
        (wstate[w] /= "idle" /\ snap_mode[w] = "visible") =>
        (/\ snap_last[w] = snap_begin[w] - 1
         /\ snap_seq[w] = 0
         /\ snap_kv[w] = snap_begin[w]
         /\ snap_commit[w] = snap_begin[w] - 1)

\* A candidate still needed by an active snapshot must not have been pruned.
ReservedAboveClock ==
    \A w \in Writers : wstate[w] = "reserved" => commit_ts[w] > current_ts

NeededCandidatesPresent ==
    \A w \in Writers :
        wstate[w] \in {"begun", "reserved"} =>
        \A v \in Writers \ {w} :
            (cand_ts[v] > 0 /\ cand_kv[v] > 0 /\
             cand_ts[v] > snap_last[w] /\
             ~(cand_seq[v] > 0 /\ cand_seq[v] <= snap_seq[w]) /\
             cand_kv[v] >= snap_begin[w]) => cand_valid[v]

RetryBounded ==
    \A w \in Writers : attempts[w] <= RetryLimit

\* Reachability witnesses (checked in separate witness configs).
NotReachedEqualityWitness == ~equality_witness

NotReachedSnapshotConflict == ~snapshot_conflict_seen

ExhaustedReached == \E w \in Writers : wstate[w] = "exhausted"

NotReachedExhausted == ~ExhaustedReached

OvertakeSeen == EnableStandalone /\ \E w \in Writers : wstate[w] = "overtaken"

NotReachedOvertake == ~OvertakeSeen

=============================================================================
