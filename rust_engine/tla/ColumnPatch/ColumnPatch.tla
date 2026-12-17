------------------------- MODULE ColumnPatch -------------------------
(***************************************************************************)
(* In-place UPDATE (column patch): journal visibility, checkpoint fold     *)
(* watermark against active readers, WAL replay and crash windows.         *)
(*                                                                         *)
(* Mirrors blocks/patch.rs (PatchJournal, PatchRead, patch_fold_ts),       *)
(* dml.rs commit_patched_rows / note_patched_cells, blocks/engine.rs       *)
(* write_blocks_mode (mirror_block_rows overlay + fold after the write)    *)
(* and apply_replayed_rows (WalCmd::Patch replay).                         *)
(*                                                                         *)
(* One row, one patched column. Commits are serialised (TxnOp::Update      *)
(* conflicts at the table/row level), so at most one write is in flight.   *)
(* A version's value is a function of its commit ts (`Val(t) = t \div 2`), *)
(* so a model value names the version a reader must see; 0 is the base     *)
(* block value written before any patch.                                   *)
(*                                                                         *)
(* Visibility (same rule as the block `version` file): a version committed *)
(* at `t` is visible at `read_ts` when `t <= read_ts`.                     *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxTs

ASSUME MaxTs >= 4 /\ MaxTs % 2 = 0

Val(t) == IF t = 0 THEN 0 ELSE t \div 2

MaxSet(S) == IF S = {} THEN 0 ELSE CHOOSE x \in S : \A y \in S : x >= y

Min2(a, b) == IF a <= b THEN a ELSE b

MinReader(readers) == CHOOSE r \in readers : \A x \in readers : r <= x

VARIABLES
    wal_ts,      \* commit ts whose WalCmd::Patch frame is durable
    done,        \* ts whose bottom half applied the cell (journal or folded)
    journal,     \* patch versions currently in the journal
    current_ts,  \* newest contiguous completed commit ts
    inflight,    \* ts appended to the WAL whose bottom is not done (0 = none)
    readers,     \* read_ts of every active statement
    disk_ts,     \* newest patch version materialised in the block file
    disk_val,    \* its value (Val(disk_ts); 0 = base)
    stale,       \* low-card secondary index is marked stale in memory
    marker,      \* durable stale marker file (`idx_{id}/stale_postings`)
    index_ts     \* newest committed version the index postings reflect

vars == <<wal_ts, done, journal, current_ts, inflight, readers,
          disk_ts, disk_val, stale, marker, index_ts>>

\* The value a reader at `r` observes: the newest journal version at or below
\* `r`, or the folded block version when it is newer.
ReadValue(r) ==
    LET S == {t \in journal : t <= r} \cup
             (IF disk_ts > 0 /\ disk_ts <= r THEN {disk_ts} ELSE {})
    IN Val(MaxSet(S))

\* The value the committed history says a reader at `r` must see.
Oracle(r) == Val(MaxSet({t \in done : t <= r}))

Init ==
    /\ wal_ts = {}
    /\ done = {}
    /\ journal = {}
    /\ current_ts = 0
    /\ inflight = 0
    /\ readers = {}
    /\ disk_ts = 0
    /\ disk_val = 0
    /\ stale = FALSE
    /\ marker = FALSE
    /\ index_ts = 0

\* Commit, WAL phase: `mark_secondary_indexes_stale_for_columns` durably
\* writes the marker before the commit, then `WalCmd::Patch` becomes durable at
\* current_ts+2. The index may no longer be exact at that commit's value.
WalAppend ==
    /\ inflight = 0
    /\ current_ts + 2 <= MaxTs
    /\ wal_ts' = wal_ts \cup {current_ts + 2}
    /\ inflight' = current_ts + 2
    /\ stale' = TRUE
    /\ marker' = TRUE
    /\ UNCHANGED <<done, journal, current_ts, readers, disk_ts, disk_val,
                   index_ts>>

\* Commit, bottom half: the cell joins the journal at its commit ts and the
\* clock advances, so a reader starting later reads at a ts that sees it.
Bottom ==
    /\ inflight /= 0
    /\ done' = done \cup {inflight}
    /\ journal' = journal \cup {inflight}
    /\ current_ts' = inflight
    /\ inflight' = 0
    /\ UNCHANGED <<wal_ts, readers, disk_ts, disk_val, stale, marker, index_ts>>

\* A statement starts and pins its read_ts = current_ts + 1.
StartRead ==
    /\ current_ts + 1 \notin readers
    /\ readers' = readers \cup {current_ts + 1}
    /\ UNCHANGED <<wal_ts, done, journal, current_ts, inflight,
                   disk_ts, disk_val, stale, marker, index_ts>>

EndRead(r) ==
    /\ r \in readers
    /\ readers' = readers \ {r}
    /\ UNCHANGED <<wal_ts, done, journal, current_ts, inflight,
                   disk_ts, disk_val, stale, marker, index_ts>>

\* Checkpoint fold (write_blocks_mode / mirror_block_rows): a block rewrite
\* materialises only the versions at or below the oldest read_ts any live
\* statement holds (and at most current_ts). Versions newer than that stay in
\* the journal and are still overlaid by readers.
Fold ==
    LET active == IF readers = {} THEN current_ts ELSE MinReader(readers)
        fold_ts == Min2(current_ts, active)
        foldable == {t \in journal : t <= fold_ts}
        newest == MaxSet(foldable)
    IN /\ foldable /= {}
       /\ journal' = {t \in journal : t > fold_ts}
       /\ disk_ts' = MaxSet({disk_ts, newest})
       /\ disk_val' = IF newest > disk_ts THEN Val(newest) ELSE disk_val
       /\ UNCHANGED <<wal_ts, done, current_ts, inflight, readers,
                      stale, marker, index_ts>>

\* Full rebuild (compaction / CREATE INDEX): reads the merged rows through the
\* patch overlay, writes exact postings at the newest committed value, then
\* clears the marker and the in-memory stale flag. Modelled at a quiescent
\* point (`inflight = 0`, no readers) so the rebuilt index is exact for every
\* reader that follows; a fresh patch marks it stale again before its WAL
\* frame becomes durable.
Rebuild ==
    /\ inflight = 0
    /\ readers = {}
    /\ (stale \/ marker \/ index_ts /= current_ts)
    /\ stale' = FALSE
    /\ marker' = FALSE
    /\ index_ts' = current_ts
    /\ UNCHANGED <<wal_ts, done, journal, current_ts, inflight, readers,
                   disk_ts, disk_val>>

\* kill -9: the volatile journal, an in-flight commit and every reader are
\* lost. Durable WAL frames are replayed into the journal (a version already
\* folded into the block file may be re-added with the same value), the
\* clock resumes above them and the block file keeps what it materialised.
\* The in-memory stale flag is restored from the durable marker file, and
\* replaying a Patch frame marks the index stale again.
Crash ==
    /\ readers /= {} \/ inflight /= 0 \/ journal /= wal_ts
    /\ wal_ts' = wal_ts
    /\ done' = wal_ts
    /\ journal' = wal_ts
    /\ current_ts' = MaxSet(wal_ts)
    /\ inflight' = 0
    /\ readers' = {}
    /\ disk_ts' = disk_ts
    /\ disk_val' = disk_val
    /\ stale' = marker
    /\ marker' = marker
    /\ index_ts' = index_ts

Next ==
    \/ WalAppend
    \/ Bottom
    \/ StartRead
    \/ \E r \in readers : EndRead(r)
    \/ Fold
    \/ Rebuild
    \/ Crash

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ wal_ts \subseteq 1..MaxTs
    /\ done \subseteq wal_ts
    /\ journal \subseteq done
    /\ current_ts \in 0..MaxTs
    /\ inflight \in 0..MaxTs
    /\ readers \subseteq 1..(MaxTs + 1)
    /\ disk_ts \in 0..MaxTs
    /\ disk_val \in 0..(MaxTs \div 2)
    /\ stale \in BOOLEAN
    /\ marker \in BOOLEAN
    /\ index_ts \in 0..MaxTs

InflightIsNext ==
    inflight = 0 \/ (inflight \in wal_ts /\ inflight = current_ts + 2)

ReadersPinnedAtStart ==
    \A r \in readers : r <= current_ts + 1

\* The block file holds a committed version (or the base value): a fold can
\* only materialise versions the journal had applied.
DiskIsAppliedVersion ==
    (/\ disk_ts = 0 /\ disk_val = 0)
    \/ (/\ disk_ts \in done /\ disk_val = Val(disk_ts))

\* A fold never puts a version into the file that an active reader (whose
\* read_ts is below it) must not see.
DiskVisibleToReaders ==
    \A r \in readers : disk_ts <= r

\* The core property: every reader sees the committed history up to its
\* read_ts, whether the version is still in the journal or folded into the
\* block file, before and after crashes.
ReadsMatchCommitted ==
    \A r \in readers : ReadValue(r) = Oracle(r)

\* The in-memory stale flag is never false while the durable marker exists
\* (every commit marks before its WAL frame, and a crash reloads from it).
StaleMarkerInSync ==
    stale = marker

\* A live low-card index is either marked stale (every lookup skips it and
\* decodes rows through the patch overlay) or its postings are exact at the
\* newest committed version (nothing changed since the last rebuild).
IndexExactOrSkipped ==
    stale \/ index_ts = MaxSet(done)

=============================================================================
