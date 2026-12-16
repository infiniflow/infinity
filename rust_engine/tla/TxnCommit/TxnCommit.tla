--------------------------- MODULE TxnCommit ---------------------------
(***************************************************************************)
(* Protocol-level model of the transaction commit and visibility protocol.  *)
(*                                                                         *)
(* Mirrors rust_engine/crates/txn/src/lib.rs:                               *)
(*   reserve_commit_ts: one critical section takes the ts, joins turns and  *)
(*   reserves the bottom entry (GetWriteCommitTS)                           *)
(*   turn_wait / commit_lock / register_bottom / conflict / WAL append      *)
(*   apply_split + release turn, then sync + finish_bottom (possibly out of *)
(*   order across writers) / current_ts / begin_ts                          *)
(* and the standalone checkpoint/cleanup writes that take commit_lock and   *)
(* reserve through the same path but do not wait on `turns`.                *)
(*                                                                         *)
(* The model is bounded to Writers = {1, 2}, one standalone write and one   *)
(* reader snapshot. Table/row payloads are represented by commit timestamps. *)
(***************************************************************************)
EXTENDS Naturals, Integers, FiniteSets, Sequences, TLC

CONSTANTS
    Writers

ASSUME Writers /= {}

VARIABLES
    host,             \* "open", "draining", "maintenance"
    closed_to,        \* writers that had no admission guard at shutdown
    prepare,          \* last even ts handed out (prepare_commit_ts)
    spent,            \* every ts ever handed out
    turns,            \* ts currently registered in turns (WriteTurn)
    bottom_reserved,  \* reserved bottom entries (not yet reached commit)
    bottom_pending,   \* registered bottom entries waiting for finish_bottom
    bottom_done,      \* ts marked Done (historical; includes advanced ones)
    removed,          \* Done ts removed from the front by AdvanceClock
    current_ts,       \* committed-visible clock (NewTxnManager::current_ts_)
    last_appended,    \* highest WAL-appended commit ts
    committed,        \* successfully applied transaction timestamps
    wal,              \* sequence of WAL-appended commit timestamps
    wstate,           \* per-writer state
    wts,              \* per-writer reserved commit ts (0 when idle)
    lock_owner,       \* 0 = none, w \in Writers, -1 = standalone
    standalone_state, \* "idle", "admitted", "reserved", "appended", "done"
    standalone_ts,    \* ts reserved by the standalone checkpoint/cleanup
    reader_state,     \* "idle" or "begun"
    snap_begin,       \* begin_ts captured by the reader
    snap_initial,     \* visible set captured at snapshot begin
    turn_violations,  \* monitor: normal appends that bypassed turn_wait
    sync_failed       \* applied ts whose post-append fsync failed

protocol == <<prepare, spent, turns, bottom_reserved, bottom_pending, bottom_done,
          removed, current_ts, last_appended, committed, wal, wstate, wts,
          lock_owner, standalone_state, standalone_ts, reader_state,
          snap_begin, snap_initial, turn_violations, sync_failed>>

vars == <<host, closed_to, protocol>>

Min(S) == CHOOSE x \in S : \A y \in S : x <= y
Max(a, b) == IF a >= b THEN a ELSE b

WriterStates == {"idle", "admitted", "waiting", "in_commit", "appended", "applied",
                 "finished"}

VisibleSet(b) == {ts \in committed : ts < b}

\* All bottom entries still in the queue (reserved, pending or done-unremoved).
ActiveBottom ==
    bottom_reserved \cup bottom_pending \cup (bottom_done \ removed)

Init ==
    /\ host = "open"
    /\ closed_to = {}
    /\ prepare = 0
    /\ spent = {}
    /\ turns = {}
    /\ bottom_reserved = {}
    /\ bottom_pending = {}
    /\ bottom_done = {}
    /\ removed = {}
    /\ current_ts = 0
    /\ last_appended = 0
    /\ committed = {}
    /\ wal = <<>>
    /\ wstate = [w \in Writers |-> "idle"]
    /\ wts = [w \in Writers |-> 0]
    /\ lock_owner = 0
    /\ standalone_state = "idle"
    /\ standalone_ts = 0
    /\ reader_state = "idle"
    /\ snap_begin = 0
    /\ snap_initial = {}
    /\ turn_violations = {}
    /\ sync_failed = {}

\* run_admitted takes a shared permit before spawning work. Dropping the
\* receiver does not change the worker's state or release the permit.
Admit(w) ==
    /\ host = "open"
    /\ wstate[w] = "idle"
    /\ wstate' = [wstate EXCEPT ![w] = "admitted"]
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, last_appended, committed,
                   wal, wts, lock_owner, standalone_state, standalone_ts,
                   reader_state, snap_begin, snap_initial, turn_violations, sync_failed>>

\* A pre-commit COPY waiting for input can roll back staging on shutdown.
\* A writer that has already entered commit must finish its normal protocol.
CancelStaging(w) ==
    /\ host = "draining"
    /\ wstate[w] = "admitted"
    /\ wstate' = [wstate EXCEPT ![w] = "finished"]
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, last_appended, committed,
                   wal, wts, lock_owner, standalone_state, standalone_ts,
                   reader_state, snap_begin, snap_initial, turn_violations, sync_failed>>

\* The shutdown signal stops new admissions. Already admitted tasks can
\* still reserve, apply and publish before the host acquires that guard.
StopAdmission ==
    /\ host = "open"
    /\ host' = "draining"
    /\ closed_to' = {w \in Writers : wstate[w] = "idle"}
    /\ UNCHANGED protocol

BeginMaintenance ==
    /\ host = "draining"
    /\ \A w \in Writers : wstate[w] \in {"idle", "finished"}
    /\ standalone_state \in {"idle", "done"}
    /\ ActiveBottom = {}
    /\ host' = "maintenance"
    /\ UNCHANGED <<closed_to, protocol>>

\* GetWriteCommitTS: take the ts, join turns and reserve bottom in ONE step.
Reserve(w) ==
    /\ wstate[w] = "admitted"
    /\ wstate' = [wstate EXCEPT ![w] = "waiting"]
    /\ wts' = [wts EXCEPT ![w] = prepare + 2]
    /\ prepare' = prepare + 2
    /\ spent' = spent \cup {prepare + 2}
    /\ turns' = turns \cup {prepare + 2}
    /\ bottom_reserved' = bottom_reserved \cup {prepare + 2}
    /\ UNCHANGED <<bottom_pending, bottom_done, removed, current_ts,
                   last_appended, committed, wal, lock_owner,
                   standalone_state, standalone_ts, reader_state, snap_begin,
                   snap_initial, turn_violations, sync_failed>>

\* turn_wait, then commit_lock, then register_bottom (Reserved -> Pending).
StartCommit(w) ==
    /\ wstate[w] = "waiting"
    /\ wts[w] = Min(turns)
    /\ lock_owner = 0
    /\ wstate' = [wstate EXCEPT ![w] = "in_commit"]
    /\ lock_owner' = w
    /\ bottom_reserved' = bottom_reserved \ {wts[w]}
    /\ bottom_pending' = bottom_pending \cup {wts[w]}
    /\ UNCHANGED <<prepare, spent, turns, bottom_done, removed, current_ts,
                   last_appended, committed, wal, wts, standalone_state,
                   standalone_ts, reader_state, snap_begin, snap_initial,
                   turn_violations, sync_failed>>

\* Append the WAL entry under commit_lock in commit-ts order. A normal append
\* must still be the smallest turn; turn_violations records a bypass (mutant).
AppendWal(w) ==
    /\ wstate[w] = "in_commit"
    /\ lock_owner = w
    /\ wts[w] = Min(turns)
    /\ wstate' = [wstate EXCEPT ![w] = "appended"]
    /\ wal' = Append(wal, wts[w])
    /\ last_appended' = Max(last_appended, wts[w])
    /\ turn_violations' = turn_violations \cup
         (IF wts[w] = Min(turns) THEN {} ELSE {wts[w]})
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, committed, wts,
                   lock_owner, standalone_state, standalone_ts, reader_state,
                   snap_begin, snap_initial, sync_failed>>

\* apply_split completes; CommitRelease drops at the end of the inner commit,
\* releasing the turn and commit_lock while the bottom stays Pending.
ApplyCommit(w) ==
    /\ wstate[w] = "appended"
    /\ lock_owner = w
    /\ wstate' = [wstate EXCEPT ![w] = "applied"]
    /\ lock_owner' = 0
    /\ turns' = turns \ {wts[w]}
    /\ committed' = committed \cup {wts[w]}
    /\ UNCHANGED <<prepare, spent, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, last_appended, wal, wts,
                   standalone_state, standalone_ts, reader_state, snap_begin,
                   snap_initial, turn_violations, sync_failed>>

\* Post-append sync succeeded; the caller's finish_bottom marks the entry Done.
\* Two applied writers can finish in either order.
SyncFinish(w) ==
    /\ wstate[w] = "applied"
    /\ wstate' = [wstate EXCEPT ![w] = "finished"]
    /\ bottom_pending' = bottom_pending \ {wts[w]}
    /\ bottom_done' = bottom_done \cup {wts[w]}
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, removed,
                   current_ts, last_appended, committed, wal, wts,
                   lock_owner, standalone_state, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

\* Post-append fsync failure: caller sees an error, but the bottom advances.
SyncFail(w) ==
    /\ wstate[w] = "applied"
    /\ wstate' = [wstate EXCEPT ![w] = "finished"]
    /\ bottom_pending' = bottom_pending \ {wts[w]}
    /\ bottom_done' = bottom_done \cup {wts[w]}
    /\ sync_failed' = sync_failed \cup {wts[w]}
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, removed,
                   current_ts, last_appended, committed, wal, wts,
                   lock_owner, standalone_state, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations>>

\* Conflict rejection (Retry/NoRetry): spent ts is not committed, but release
\* the turn/lock and finish the bottom entry.
ConflictAbort(w) ==
    /\ wstate[w] = "in_commit"
    /\ lock_owner = w
    /\ wstate' = [wstate EXCEPT ![w] = "finished"]
    /\ lock_owner' = 0
    /\ turns' = turns \ {wts[w]}
    /\ bottom_pending' = bottom_pending \ {wts[w]}
    /\ bottom_done' = bottom_done \cup {wts[w]}
    /\ UNCHANGED <<prepare, spent, bottom_reserved, removed, current_ts,
                   last_appended, committed, wal, wts, standalone_state,
                   standalone_ts, reader_state, snap_begin, snap_initial,
                   turn_violations, sync_failed>>

\* WriteTurn dropped before StartCommit: release the turn and cancel the
\* reserved bottom entry (it never commits).
DropTurn(w) ==
    /\ wstate[w] = "waiting"
    /\ wstate' = [wstate EXCEPT ![w] = "finished"]
    /\ turns' = turns \ {wts[w]}
    /\ bottom_reserved' = bottom_reserved \ {wts[w]}
    /\ UNCHANGED <<prepare, spent, bottom_pending, bottom_done, removed,
                   current_ts, last_appended, committed, wal, wts,
                   lock_owner, standalone_state, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

\* A background checkpoint can already hold admission while waiting for
\* commit_lock. Final maintenance enters directly on the shutdown task.
AdmitStandalone ==
    /\ host = "open"
    /\ standalone_state = "idle"
    /\ standalone_state' = "admitted"
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, last_appended, committed,
                   wal, wstate, wts, lock_owner, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

\* Standalone checkpoint/cleanup takes commit_lock, reserves through the same
\* path (turn + Reserved bottom) but does NOT wait on turns, then appends its
\* frame (which also advances last_appended, the cleanup behavior) and finishes.
ReserveStandalone ==
    /\ \/ standalone_state = "admitted"
       \/ host = "maintenance" /\ standalone_state = "idle"
    /\ lock_owner = 0
    /\ standalone_state' = "reserved"
    /\ lock_owner' = -1
    /\ standalone_ts' = prepare + 2
    /\ prepare' = prepare + 2
    /\ spent' = spent \cup {prepare + 2}
    /\ turns' = turns \cup {prepare + 2}
    /\ bottom_reserved' = bottom_reserved \cup {prepare + 2}
    /\ UNCHANGED <<bottom_pending, bottom_done, removed, current_ts,
                   last_appended, committed, wal, wstate, wts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

AppendStandalone ==
    /\ standalone_state = "reserved"
    /\ lock_owner = -1
    /\ standalone_state' = "appended"
    /\ wal' = Append(wal, standalone_ts)
    /\ last_appended' = Max(last_appended, standalone_ts)
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, committed, wstate, wts,
                   lock_owner, standalone_ts, reader_state, snap_begin,
                   snap_initial, turn_violations, sync_failed>>

FinishStandalone ==
    /\ standalone_state = "appended"
    /\ lock_owner = -1
    /\ standalone_state' = "done"
    /\ lock_owner' = 0
    /\ turns' = turns \ {standalone_ts}
    /\ bottom_reserved' = bottom_reserved \ {standalone_ts}
    /\ bottom_pending' = bottom_pending \ {standalone_ts}
    /\ bottom_done' = bottom_done \cup {standalone_ts}
    /\ UNCHANGED <<prepare, spent, removed, current_ts, last_appended,
                   committed, wal, wstate, wts, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

\* Advance current_ts only when the smallest active bottom entry is Done.
AdvanceClock ==
    /\ \E ts \in (bottom_done \ removed) :
        /\ \A x \in ActiveBottom : ts <= x
        /\ removed' = removed \cup {ts}
        /\ current_ts' = Max(current_ts, ts)
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, last_appended, committed, wal, wstate, wts,
                   lock_owner, standalone_state, standalone_ts, reader_state,
                   snap_begin, snap_initial, turn_violations, sync_failed>>

\* Reader starts with begin_ts = current_ts + 1 and freezes its visible set.
ReaderBegin ==
    /\ reader_state = "idle"
    /\ reader_state' = "begun"
    /\ snap_begin' = current_ts + 1
    /\ snap_initial' = VisibleSet(current_ts + 1)
    /\ UNCHANGED <<prepare, spent, turns, bottom_reserved, bottom_pending,
                   bottom_done, removed, current_ts, last_appended, committed,
                   wal, wstate, wts, lock_owner, standalone_state,
                   standalone_ts, turn_violations, sync_failed>>

ProtocolStep ==
    \/ \E w \in Writers : Admit(w)
    \/ \E w \in Writers : CancelStaging(w)
    \/ \E w \in Writers : Reserve(w)
    \/ \E w \in Writers : StartCommit(w)
    \/ \E w \in Writers : AppendWal(w)
    \/ \E w \in Writers : ApplyCommit(w)
    \/ \E w \in Writers : SyncFinish(w)
    \/ \E w \in Writers : SyncFail(w)
    \/ \E w \in Writers : ConflictAbort(w)
    \/ \E w \in Writers : DropTurn(w)
    \/ AdmitStandalone
    \/ ReserveStandalone
    \/ AppendStandalone
    \/ FinishStandalone
    \/ AdvanceClock
    \/ ReaderBegin

Next ==
    \/ StopAdmission
    \/ BeginMaintenance
    \/ ProtocolStep /\ UNCHANGED <<host, closed_to>>

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Safety invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ host \in {"open", "draining", "maintenance"}
    /\ closed_to \subseteq Writers
    /\ prepare >= 0
    /\ prepare <= 2 * (Cardinality(Writers) + 2)
    /\ current_ts <= prepare
    /\ last_appended <= prepare
    /\ \E k \in 0..(Cardinality(Writers) + 2) : prepare = 2 * k
    /\ wstate \in [Writers -> WriterStates]
    /\ wts \in [Writers -> (0..prepare)]
    /\ lock_owner \in (Writers \cup {0, -1})
    /\ standalone_state \in {"idle", "admitted", "reserved", "appended", "done"}
    /\ turns \subseteq spent
    /\ bottom_reserved \subseteq spent
    /\ bottom_pending \subseteq spent
    /\ bottom_done \subseteq spent
    /\ (bottom_reserved \cap bottom_pending) = {}
    /\ (bottom_reserved \cap bottom_done) = {}
    /\ (bottom_pending \cap bottom_done) = {}
    /\ turn_violations = {}

NoLateAdmission ==
    \A w \in closed_to : wstate[w] = "idle"

MaintenanceAfterDrain ==
    host = "maintenance" =>
        /\ standalone_state /= "admitted"
        /\ \A w \in Writers : wstate[w] = "finished" \/ w \in closed_to

ReservedTsContiguous ==
    spent = {2 * n : n \in 1..(prepare \div 2)}

TurnsAreReserved ==
    /\ \A w \in Writers :
         wstate[w] \in {"waiting", "in_commit", "appended"} =>
         wts[w] \in turns
    /\ (standalone_state \in {"reserved", "appended"} => standalone_ts \in turns)

FinishedHoldsNoTurn ==
    /\ \A w \in Writers : wstate[w] = "finished" => wts[w] \notin turns
    /\ ((standalone_state = "done") => standalone_ts \notin turns)

FinishedRegisteredDone ==
    /\ \A w \in Writers :
         wstate[w] = "finished" =>
         (wts[w] \notin bottom_reserved /\ wts[w] \notin bottom_pending)
    /\ (standalone_state = "done" =>
        (standalone_ts \notin bottom_reserved /\
         standalone_ts \notin bottom_pending))

ClockOnlyAdvancesOnDone ==
    removed \subseteq bottom_done

CommittedMustBeRegistered ==
    committed \subseteq (bottom_pending \cup bottom_done)

OrderedDonePrefix ==
    removed = {ts \in bottom_done : ts <= current_ts}

ActiveBottomAboveCurrent ==
    \A ts \in ActiveBottom : ts > current_ts

\* The fixed begin_ts snapshot must not change as late smaller commits finish.
SnapshotStable ==
    reader_state = "begun" => VisibleSet(snap_begin) = snap_initial

InWal(ts) ==
    \E i \in 1..Len(wal) : wal[i] = ts

NoPartialWriteBeforeAppend ==
    \A w \in Writers : wstate[w] = "finished" /\ wts[w] \in committed =>
        InWal(wts[w])

\* Reachability witness: standalone commit can append with a larger ts while a
\* smaller reservation is still waiting on its turn. Checked in
\* TxnCommitWitness.cfg with the negation expected to be violated.
StandaloneOvertook ==
    standalone_state = "done" /\
    (\E w \in Writers : wstate[w] = "waiting" /\ wts[w] < standalone_ts)

NotReachedStandaloneOvertake == ~StandaloneOvertook

\* Shutdown can queue after apply while an owned worker still owes its sync
\* and publication. A dropped receiver leaves exactly this state reachable.
NotReachedShutdownDuringSync ==
    ~(host = "draining" /\ (\E w \in Writers : wstate[w] = "applied"))

=============================================================================
