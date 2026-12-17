-------------------------- MODULE WalRecovery --------------------------
(***************************************************************************)
(* Crash consistency model for WAL, checkpoint frames, dual recovery floors,*)
(* split rows/catalog batches and cleanup pruning.                         *)
(*                                                                         *)
(* Mirrors:                                                                 *)
(*   txn/src/lib.rs: applied_ts, append_checkpoint_flushed, write_checkpoint_owned, *)
(*   recover_into_floors, apply_split, flush/synced;                        *)
(*   storage/src/wal/*: torn tail vs mid-log corruption;                    *)
(*   executor/src/engine/statements.rs cleanup: min(applied, mirrored, synced)*)
(*   and the reopen -> cleanup -> reopen sequence.                          *)
(*                                                                         *)
(* Mode: 0 = OnlyWrite, 1 = FlushAtOnce, 2 = FlushPerSecond.               *)
(* Txs:  tx 1 = append table 1, tx 2 = append table 2, tx 3 = delete table 1*)
(* (a delete stamp must be included in table 1's block floor).             *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS
    Txs, Tables, Mode, Unpackable, ImportTx

ASSUME Txs = {1, 2, 3} /\ Tables = {1, 2} /\ Mode \in {0, 1, 2} /\ Unpackable \subseteq Tables

\* The import configuration replaces tx 2 with a COPY into table 1.
ASSUME ImportTx \in {0, 2}
TxTable(tx) == IF tx = 2 /\ tx /= ImportTx THEN 2 ELSE 1
TxIsDelete(tx) == tx = 3

VARIABLES
    next_ts,          \* last reserved even commit timestamp
    tx_ts,            \* per-transaction commit timestamp (0 = not reserved)
    tx_state,         \* "idle", "prepared" (COPY), "wal", "rows", "applied"
    wal,              \* WAL file: sequence of transaction ids (one record each)
    fsync_len,        \* prefix of wal already fsynced
    catalog_persisted,\* tx whose catalog batch is in the flushed store
    synced,           \* KV/catalog store flush floor (even commit ts)
    frame,            \* latest checkpoint frame payload (odd; 0 = none)
    block_events,     \* per-table events written into block files
    block_floor,      \* per-table block floor (append create + delete stamps)
    rows_batch,       \* tx whose row atomic batch was applied
    catalog_batch,    \* tx whose catalog atomic batch was applied
    committed,        \* tx whose bottom half is complete
    current_ts,       \* completed-commit clock
    tx_acked,         \* tx acknowledged to the client
    mirrored_ts,      \* engine mirrored floor (volatile; reset on reopen)
    phase,            \* "running" or "crashed"
    last_fault,       \* "none", "process", "power", "torn", "mid"
    corrupt_pos,      \* position of mid-log corruption (0 = none)
    crash_count,      \* bounded crash/reopen cycles (<= 2)
    has_reopened,     \* whether a Reopen happened
    recovered_rows,   \* per-table events after the latest reopen
    recovered_catalog,\* catalog events after the latest reopen
    recovery_error,   \* mid-log corruption caused recovery to stop with error
    wal_checkpoint_done, \* a WAL-only checkpoint/rotation ran
    fault_survivors,  \* tx records retained by the latest fault's WAL prefix
    protected_records,\* tx/frame records in the segment holding the latest frame
    cleanup_dropped,  \* records removed by Cleanup (for protection assertion)
    acked_at_fault,   \* acked set captured at the latest crash (per-fault history)
    expected_rows,    \* recovered rows visible before the latest crash
    expected_catalog  \* recovered catalog visible before the latest crash

vars == <<next_ts, tx_ts, tx_state, wal, fsync_len, catalog_persisted,
          synced, frame, block_events, block_floor, rows_batch,
          catalog_batch, committed, current_ts, tx_acked, mirrored_ts,
          phase, last_fault, corrupt_pos, crash_count, has_reopened,
          recovered_rows, recovered_catalog, recovery_error,
          wal_checkpoint_done, fault_survivors, protected_records,
          cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

Max(a, b) == IF a >= b THEN a ELSE b
Min3(a, b, c) ==
    IF a <= b /\ a <= c THEN a ELSE IF b <= c THEN b ELSE c

MaxTs(S) == IF S = {} THEN 0 ELSE CHOOSE x \in S : \A y \in S : x >= y

NewEvents(t) ==
    {tx \in Txs : tx \in committed /\ TxTable(tx) = t /\ tx_ts[tx] <= current_ts}

Prefix(s, k) == IF k = 0 THEN <<>> ELSE SubSeq(s, 1, k)
TxsIn(s, k) == {s[i] : i \in {j \in 1..k : s[j] \in Txs}}
\* The checkpoint frame is represented as record id 0 in the WAL; its
\* timestamp is the current frame payload.
RecordTs(x) == IF x = 0 THEN frame ELSE tx_ts[x]
HasFrame == \E i \in 1..Len(wal) : wal[i] = 0

CorruptionPresent == corrupt_pos > 0 /\ corrupt_pos <= Len(wal)

ValidLen ==
    IF CorruptionPresent THEN corrupt_pos - 1 ELSE Len(wal)

RecoveredCatalogRule ==
    catalog_persisted \cup
    {tx \in Txs :
        (\E i \in 1..ValidLen : wal[i] = tx) /\ tx_ts[tx] > frame}

RecoveredRowsRule(t) ==
    \* An adopted COPY block needs a surviving catalog entry or WAL frame.
    (block_events[t] \ ( {ImportTx} \ RecoveredCatalogRule )) \cup
    {tx \in Txs :
        TxTable(tx) = t /\
        (\E i \in 1..ValidLen : wal[i] = tx) /\
        tx_ts[tx] > block_floor[t]}

Init ==
    /\ next_ts = 0
    /\ tx_ts = [tx \in Txs |-> 0]
    /\ tx_state = [tx \in Txs |-> "idle"]
    /\ wal = <<>>
    /\ fsync_len = 0
    /\ catalog_persisted = {}
    /\ synced = 0
    /\ frame = 0
    /\ block_events = [t \in Tables |-> {}]
    /\ block_floor = [t \in Tables |-> 0]
    /\ rows_batch = {}
    /\ catalog_batch = {}
    /\ committed = {}
    /\ current_ts = 0
    /\ tx_acked = {}
    /\ mirrored_ts = 0
    /\ phase = "running"
    /\ last_fault = "none"
    /\ corrupt_pos = 0
    /\ crash_count = 0
    /\ has_reopened = FALSE
    /\ recovered_rows = [t \in Tables |-> {}]
    /\ recovered_catalog = {}
    /\ recovery_error = FALSE
    /\ wal_checkpoint_done = FALSE
    /\ fault_survivors = {}
    /\ protected_records = {}
    /\ cleanup_dropped = {}
    /\ acked_at_fault = {}
    /\ expected_rows = [t \in Tables |-> {}]
    /\ expected_catalog = {}

\* ---- commit pipeline ----------------------------------------------------
\* COPY writes the version file before its WAL frame. A crash can leave
\* this stamp on disk even when the retained log has no matching Import.
PrepareImport(tx) ==
    /\ tx = ImportTx
    /\ phase = "running" /\ ~has_reopened
    /\ tx_state[tx] = "idle"
    /\ next_ts' = next_ts + 2
    /\ tx_ts' = [tx_ts EXCEPT ![tx] = next_ts + 2]
    /\ tx_state' = [tx_state EXCEPT ![tx] = "prepared"]
    /\ block_events' = [block_events EXCEPT ![TxTable(tx)] = @ \cup {tx}]
    /\ UNCHANGED <<wal, fsync_len, catalog_persisted, synced, frame, block_floor,
                   rows_batch, catalog_batch, committed, current_ts, tx_acked,
                   mirrored_ts, phase, last_fault, corrupt_pos, crash_count,
                   has_reopened, recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records,
                   cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

Commit(tx) ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ IF tx = ImportTx
       THEN /\ tx_state[tx] = "prepared"
            /\ UNCHANGED <<next_ts, tx_ts>>
       ELSE /\ tx_state[tx] = "idle"
            /\ \A other \in Txs : tx_state[other] /= "prepared"
            /\ next_ts' = next_ts + 2
            /\ tx_ts' = [tx_ts EXCEPT ![tx] = next_ts + 2]
    /\ wal' = Append(wal, tx)
    /\ tx_state' = [tx_state EXCEPT ![tx] = "wal"]
    /\ protected_records' = IF frame > 0 THEN protected_records \cup {tx} ELSE protected_records
    /\ UNCHANGED <<fsync_len, catalog_persisted, synced, frame, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, phase, last_fault, corrupt_pos, crash_count, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, fault_survivors, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

\* apply_split: rows batch is atomic, then catalog batch is atomic.
ApplyRows(tx) ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ tx_state[tx] = "wal"
    /\ rows_batch' = rows_batch \cup {tx}
    /\ tx_state' = [tx_state EXCEPT ![tx] = "rows"]
    /\ UNCHANGED <<next_ts, tx_ts, wal, fsync_len, catalog_persisted, synced,
                   frame, block_events, block_floor, catalog_batch, committed,
                   current_ts, tx_acked, mirrored_ts, phase, last_fault,
                   corrupt_pos, crash_count, has_reopened, recovered_rows,
                   recovered_catalog, recovery_error, wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

EarlierApplied(tx) ==
    \A other \in Txs :
        (tx_ts[other] > 0 /\ tx_ts[other] < tx_ts[tx]) =>
        other \in catalog_batch

ApplyCatalog(tx) ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ tx_state[tx] = "rows"
    /\ EarlierApplied(tx)
    /\ catalog_batch' = catalog_batch \cup {tx}
    /\ committed' = committed \cup {tx}
    /\ current_ts' = Max(current_ts, tx_ts[tx])
    /\ tx_state' = [tx_state EXCEPT ![tx] = "applied"]
    /\ UNCHANGED <<next_ts, tx_ts, wal, fsync_len, catalog_persisted, synced,
                   frame, block_events, block_floor, rows_batch, tx_acked,
                   mirrored_ts, phase, last_fault, corrupt_pos, crash_count,
                   has_reopened, recovered_rows, recovered_catalog,
                   recovery_error, wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

Ack(tx) ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ tx_state[tx] = "applied"
    /\ (Mode /= 1 \/
        (\E i \in 1..fsync_len : wal[i] = tx))
    /\ tx_acked' = tx_acked \cup {tx}
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, fsync_len,
                   catalog_persisted, synced, frame, block_events,
                   block_floor, rows_batch, catalog_batch, committed,
                   current_ts, mirrored_ts, phase, last_fault, corrupt_pos,
                   crash_count, has_reopened, recovered_rows,
                   recovered_catalog, recovery_error, wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

Fsync ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ Mode = 1
    /\ fsync_len < Len(wal)
    /\ fsync_len' = Len(wal)
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, catalog_persisted, synced,
                   frame, block_events, block_floor, rows_batch,
                   catalog_batch, committed, current_ts, tx_acked, mirrored_ts,
                   phase, last_fault, corrupt_pos, crash_count, has_reopened,
                   recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

\* FlushPerSecond's timer fsync: a background sync advances the durable
\* prefix independently of the commit that appended the record.
TimerFsync ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ Mode = 2
    /\ fsync_len < Len(wal)
    /\ fsync_len' = Len(wal)
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, catalog_persisted, synced,
                   frame, block_events, block_floor, rows_batch,
                   catalog_batch, committed, current_ts, tx_acked, mirrored_ts,
                   phase, last_fault, corrupt_pos, crash_count, has_reopened,
                   recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records,
                   cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

FlushStore ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ current_ts >= synced
    /\ catalog_persisted' = catalog_persisted \cup catalog_batch
    /\ synced' = current_ts
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, fsync_len, frame,
                   block_events, block_floor, rows_batch, catalog_batch,
                   committed, current_ts, tx_acked, mirrored_ts, phase,
                   last_fault, corrupt_pos, crash_count, has_reopened,
                   recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

WriteCheckpointFrame ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ synced > 0
    /\ frame' = synced + 1
    /\ wal' = IF HasFrame THEN wal ELSE Append(wal, 0)
    /\ protected_records' = {0}
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, fsync_len, catalog_persisted, synced, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, phase, last_fault, corrupt_pos, crash_count, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, fault_survivors, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

\* WAL-only checkpoint/rotation: writes the frame derived from `synced`,
\* rotates WAL, but does not data-flush or advance the data floors.
WalCheckpoint ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ synced > 0
    /\ frame' = synced + 1
    /\ wal' = IF HasFrame THEN wal ELSE Append(wal, 0)
    /\ wal_checkpoint_done' = TRUE
    /\ protected_records' = {0}
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, fsync_len, catalog_persisted, synced, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, phase, last_fault, corrupt_pos, crash_count, has_reopened, recovered_rows, recovered_catalog, recovery_error, fault_survivors, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

MirrorAll ==
    /\ phase = "running"
    /\ ~has_reopened
    /\ current_ts > 0
    /\ \/ (Unpackable = {} /\ mirrored_ts < current_ts)
       \/ (\E t \in Tables :
              t \notin Unpackable /\
              \E tx \in NewEvents(t) \ {ImportTx} : tx_ts[tx] > block_floor[t])
    /\ block_events' =
        [t \in Tables |->
            IF t \notin Unpackable
            THEN block_events[t] \cup NewEvents(t)
            ELSE block_events[t]]
    /\ block_floor' =
        [t \in Tables |->
            IF t \notin Unpackable
            THEN Max(block_floor[t], MaxTs({tx_ts[tx] : tx \in NewEvents(t) \ {ImportTx}}))
            ELSE block_floor[t]]
    /\ mirrored_ts' = IF Unpackable = {} THEN Max(mirrored_ts, current_ts)
                      ELSE mirrored_ts
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, fsync_len,
                   catalog_persisted, synced, frame, rows_batch,
                   catalog_batch, committed, current_ts, tx_acked, phase,
                   last_fault, corrupt_pos, crash_count, has_reopened,
                   recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records,
                   cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

\* Cleanup prunes sealed WAL records covered by
\* min(applied_frame, mirrored_ts, synced), preserving the frame and the
\* records in its segment.
Cleanup ==
    /\ phase = "running"
    /\ LET prune ==
          IF frame = 0 \/ mirrored_ts = 0 \/ synced = 0
          THEN 0
          ELSE Min3(frame, mirrored_ts, synced)
           removed ==
          {tx \in Txs :
              (\E i \in 1..Len(wal) : wal[i] = tx) /\
              tx_ts[tx] <= prune /\ tx \notin protected_records}
       IN /\ wal' = SelectSeq(wal, LAMBDA x : RecordTs(x) > prune \/ x \in protected_records)
          /\ fsync_len' =
               Cardinality({i \in 1..fsync_len :
                   RecordTs(wal[i]) > prune \/ wal[i] \in protected_records})
          /\ cleanup_dropped' = cleanup_dropped \cup removed
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, catalog_persisted, synced,
                   frame, block_events, block_floor, rows_batch,
                   catalog_batch, committed, current_ts, tx_acked, mirrored_ts,
                   phase, last_fault, corrupt_pos, crash_count, has_reopened,
                   recovered_rows, recovered_catalog, recovery_error,
                   wal_checkpoint_done, fault_survivors, protected_records, acked_at_fault, expected_rows, expected_catalog>>

\* ---- faults and recovery ------------------------------------------------
CrashProcess ==
    /\ phase = "running"
    /\ ~recovery_error
    /\ crash_count < 2
    /\ phase' = "crashed"
    /\ last_fault' = "process"
    /\ crash_count' = crash_count + 1
    /\ acked_at_fault' = tx_acked
    /\ fault_survivors' = TxsIn(wal, Len(wal))
    /\ expected_rows' = recovered_rows
    /\ expected_catalog' = recovered_catalog
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, fsync_len, catalog_persisted, synced, frame, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, corrupt_pos, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, protected_records, cleanup_dropped>>

\* Process crash with an incomplete trailing write (never an acked commit).
CrashTornTail ==
    /\ phase = "running"
    /\ ~recovery_error
    /\ crash_count < 2
    /\ Len(wal) > fsync_len
    /\ Len(wal) > 0
    /\ wal[Len(wal)] \notin tx_acked
    /\ wal[Len(wal)] /= 0
    /\ phase' = "crashed"
    /\ last_fault' = "torn"
    /\ crash_count' = crash_count + 1
    /\ wal' = Prefix(wal, Len(wal) - 1)
    /\ fault_survivors' = TxsIn(wal, Len(wal) - 1)
    /\ acked_at_fault' = tx_acked
    /\ expected_rows' = recovered_rows
    /\ expected_catalog' = recovered_catalog
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, fsync_len, catalog_persisted, synced, frame, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, corrupt_pos, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, protected_records, cleanup_dropped>>

\* Power loss: fsynced prefix survives; unsynced tail may partially survive.
CrashPowerLoss ==
    /\ phase = "running"
    /\ ~recovery_error
    /\ crash_count < 2
    /\ \E k \in fsync_len..Len(wal) :
        /\ \A i \in (k + 1)..Len(wal) : wal[i] /= 0
        /\ phase' = "crashed"
        /\ last_fault' = "power"
        /\ crash_count' = crash_count + 1
        /\ wal' = Prefix(wal, k)
        /\ fault_survivors' = TxsIn(wal, k)
    /\ acked_at_fault' = tx_acked
    /\ expected_rows' = recovered_rows
    /\ expected_catalog' = recovered_catalog
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, fsync_len, catalog_persisted, synced, frame, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, corrupt_pos, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, protected_records, cleanup_dropped>>

\* Mid-log corruption: a bad record with bytes still following it.
CrashMidCorrupt ==
    /\ phase = "running"
    /\ ~recovery_error
    /\ crash_count < 2
    /\ Len(wal) >= 2
    /\ \E pos \in 1..(Len(wal) - 1) :
        /\ phase' = "crashed"
        /\ last_fault' = "mid"
        /\ crash_count' = crash_count + 1
        /\ corrupt_pos' = pos
        /\ fault_survivors' = TxsIn(wal, pos - 1)
    /\ acked_at_fault' = tx_acked
    /\ expected_rows' = recovered_rows
    /\ expected_catalog' = recovered_catalog
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, fsync_len, catalog_persisted, synced, frame, block_events, block_floor, rows_batch, catalog_batch, committed, current_ts, tx_acked, mirrored_ts, has_reopened, recovered_rows, recovered_catalog, recovery_error, wal_checkpoint_done, protected_records, cleanup_dropped>>

Reopen ==
    /\ phase = "crashed"
    /\ phase' = "running"
    /\ has_reopened' = TRUE
    /\ mirrored_ts' = 0
    /\ recovery_error' = CorruptionPresent
    /\ recovered_catalog' = RecoveredCatalogRule
    /\ recovered_rows' =
        [t \in Tables |-> RecoveredRowsRule(t)]
    /\ rows_batch' = {}
    /\ tx_acked' = {}
    /\ fsync_len' = Len(wal)
    /\ UNCHANGED <<next_ts, tx_ts, tx_state, wal, catalog_persisted, synced, frame, block_events, block_floor, catalog_batch, committed, current_ts, last_fault, corrupt_pos, crash_count, wal_checkpoint_done, fault_survivors, protected_records, cleanup_dropped, acked_at_fault, expected_rows, expected_catalog>>

Next ==
    \/ \E tx \in Txs : PrepareImport(tx)
    \/ \E tx \in Txs : Commit(tx)
    \/ \E tx \in Txs : ApplyRows(tx)
    \/ \E tx \in Txs : ApplyCatalog(tx)
    \/ \E tx \in Txs : Ack(tx)
    \/ Fsync
    \/ TimerFsync
    \/ FlushStore
    \/ WriteCheckpointFrame
    \/ WalCheckpoint
    \/ MirrorAll
    \/ Cleanup
    \/ CrashProcess
    \/ CrashTornTail
    \/ CrashPowerLoss
    \/ CrashMidCorrupt
    \/ Reopen

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ next_ts <= 6
    /\ tx_ts \in [Txs -> (0..6)]
    /\ tx_state \in [Txs -> {"idle", "prepared", "wal", "rows", "applied"}]
    /\ fsync_len <= Len(wal)
    /\ frame = 0 \/ (\E k \in 0..4 : frame = 2 * k + 1)
    /\ phase \in {"running", "crashed"}
    /\ last_fault \in {"none", "process", "power", "torn", "mid"}
    /\ mirrored_ts <= current_ts
    /\ crash_count <= 2
    /\ fault_survivors \subseteq Txs
    /\ protected_records \subseteq Txs \cup {0}
    /\ \A i \in 1..Len(wal) : wal[i] \in Txs \cup {0}
    /\ cleanup_dropped \subseteq Txs
    /\ acked_at_fault \subseteq Txs
    /\ expected_catalog \subseteq Txs

RecoveredCatalogExact ==
    (phase = "running" /\ has_reopened) =>
    recovered_catalog = RecoveredCatalogRule

RecoveredRowsExact ==
    (phase = "running" /\ has_reopened) =>
    \A t \in Tables : recovered_rows[t] = RecoveredRowsRule(t)

\* A reopen must not carry a previous process's mirrored floor.
ReopenResetsMirrored ==
    (phase = "running" /\ has_reopened) => mirrored_ts = 0

\* Every frame payload comes from a synced floor (may lag current synced).
FrameFromSynced ==
    frame = 0 \/ frame - 1 <= synced

\* A store flush floor must really be in the flushed catalog store.
SyncedDataFlushed ==
    \A tx \in Txs :
        (tx_ts[tx] > 0 /\ tx_ts[tx] <= synced) => tx \in catalog_persisted

\* Block floors cover both append creates and delete stamps.
BlockFloorCoversEvents ==
    \A t \in Tables : \A tx \in block_events[t] \ {ImportTx} : tx_ts[tx] <= block_floor[t]

\* The table may skip WAL records only up to a fully durable prefix.
ReplayFloorIsPrefix ==
    \A t \in Tables : \A tx \in committed :
        (TxTable(tx) = t /\ tx_ts[tx] <= block_floor[t]) => tx \in block_events[t]

ImportHasCommitEvidence ==
    (phase = "running" /\ has_reopened /\ ImportTx \in recovered_rows[1]) =>
        (ImportTx \in catalog_persisted \/ ImportTx \in TxsIn(wal, ValidLen))

\* A frame covering a row must not let row replay skip it when the table's
\* block floor is still behind.
FrameDoesNotSkipRows ==
    \A t \in Tables : \A tx \in Txs :
        (tx_ts[tx] > block_floor[t] /\ tx_ts[tx] <= frame /\
         (\E i \in 1..ValidLen : wal[i] = tx) /\ TxTable(tx) = t) =>
        (phase /= "running" \/ ~has_reopened \/ tx \in recovered_rows[t])

\* Durability: acked commits survive process/torn crashes in every mode,
\* and survive power loss in FlushAtOnce mode.
AckedSurvivesProcess ==
    (phase = "running" /\ has_reopened /\
     (last_fault = "process" \/ last_fault = "torn" \/
      (last_fault = "power" /\ Mode = 1))) =>
    (\A tx \in acked_at_fault :
        (tx \in recovered_catalog /\ tx \in recovered_rows[TxTable(tx)]))

\* Mid-log damage stops recovery with an error and never reads past it.
FaultHistoryRecovered ==
    (phase = "running" /\ has_reopened) =>
    (\A tx \in fault_survivors :
        (tx \in recovered_catalog /\ tx \in recovered_rows[TxTable(tx)]))

ProtectedRecordsKept ==
    cleanup_dropped \cap protected_records = {}

\* The newest checkpoint frame itself must survive cleanup: a sealed segment
\* holding it is never dropped even when its records are below the prune floor.
FrameRecordKept ==
    frame = 0 \/ HasFrame

RecoveredDoesNotLoseData ==
    (phase = "running" /\ has_reopened /\ crash_count >= 2 /\
     last_fault /= "mid") =>
    (expected_catalog \subseteq recovered_catalog /\
     \A t \in Tables : expected_rows[t] \subseteq recovered_rows[t])

MidCorruptStops ==
    (phase = "running" /\ has_reopened /\ last_fault = "mid" /\
     CorruptionPresent) =>
    (/\ recovery_error
     /\ \A t \in Tables : \A tx \in recovered_rows[t] :
          (\E i \in corrupt_pos..Len(wal) : wal[i] = tx) =>
          tx_ts[tx] <= block_floor[t] \/ tx \in block_events[t]
     /\ \A tx \in recovered_catalog :
          (\E i \in corrupt_pos..Len(wal) : wal[i] = tx) =>
          tx \in catalog_persisted)

=============================================================================
