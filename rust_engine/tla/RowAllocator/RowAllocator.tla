------------------------- MODULE RowAllocator -------------------------
(***************************************************************************)
(* Row-id allocation, segment boundaries, inline INSERT vs queued COPY/    *)
(* IMPORT, block windows and compaction rekeying.                          *)
(*                                                                         *)
(* Mirrors executor/src/engine/state.rs (RowRange, Allocator, ImportCursor)*)
(* and statements.rs reserve_rows_at / reserve_rows_from / compact_segments.*)
(*                                                                         *)
(* TLC integers stay small: row ids are `seg * Stride + offset` with       *)
(* Stride = 8 > SegCap (real `segment << 32 | offset` packing is covered   *)
(* by a Rust unit test).  Table incarnation resets numeric ids; reuse      *)
(* across incarnations is allowed and isolated by the active state.        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS
    Writers, CopyWriters, SegCap, Stride

ASSUME Writers /= {} /\ CopyWriters \subseteq Writers /\
       SegCap >= 2 /\ Stride > SegCap

Max(a, b) == IF a >= b THEN a ELSE b
Min(a, b) == IF a <= b THEN a ELSE b

Path(w) == IF w \in CopyWriters THEN "copy" ELSE "inline"

VARIABLES
    incarnation, next_ts, current_ts,
    next_seg, cur_seg, cur_off,
    wstate, wts, w_ranges, w_n, w_rows,
    committed_rows, mirrored_rows, mirror_bound,
    used_ids, retired_ids, compacted, recreated

vars == <<incarnation, next_ts, current_ts, next_seg, cur_seg, cur_off,
          wstate, wts, w_ranges, w_n, w_rows, committed_rows, mirrored_rows,
          mirror_bound, used_ids, retired_ids, compacted, recreated>>

\* ---- range construction -------------------------------------------------
NormLoc(seg, off) == IF off = SegCap THEN <<seg + 1, 0>> ELSE <<seg, off>>

RangesFor(seg, off, n) ==
    LET loc == NormLoc(seg, off)
        s == loc[1]
        o == loc[2]
    IN IF o + n <= SegCap
       THEN <<[seg |-> s, start |-> o, count |-> n]>>
       ELSE <<[seg |-> s, start |-> o, count |-> SegCap - o],
              [seg |-> s + 1, start |-> 0, count |-> n - (SegCap - o)]>>

NewLoc(seg, off, n) ==
    LET loc == NormLoc(seg, off)
        s == loc[1]
        o == loc[2]
    IN IF o + n <= SegCap
       THEN [seg |-> s, off |-> o + n]
       ELSE [seg |-> s + 1, off |-> n - (SegCap - o)]

RangeIds(r) ==
    {r.seg * Stride + off : off \in r.start..(r.start + r.count - 1)}

IdsOf(ranges) ==
    UNION {RangeIds(ranges[i]) : i \in 1..Len(ranges)}

SeqAt(ranges, k) ==
    LET r1 == ranges[1]
    IN IF k < r1.count
       THEN r1.seg * Stride + r1.start + k
       ELSE ranges[2].seg * Stride + ranges[2].start + (k - r1.count)

IdsBySeqAt(ranges, n) ==
    {SeqAt(ranges, k) : k \in 0..(n - 1)}

SegmentsOf(rows) == {id \div Stride : id \in rows}

IsDenseSegment(rows, seg) ==
    LET offs == {id - seg * Stride : id \in {r \in rows : r \div Stride = seg}}
    IN offs = {} \/ offs = 0..(Cardinality(offs) - 1)

RowsAtBound(b) ==
    IF b = 0 THEN {}
    ELSE IF compacted THEN committed_rows
    ELSE {id \in committed_rows :
            \E w \in Writers :
                wstate[w] = "committed" /\ wts[w] <= b /\
                id \in w_rows[w]}

Init ==
    /\ incarnation = 1
    /\ next_ts = 0
    /\ current_ts = 0
    /\ next_seg = 0
    /\ cur_seg = 0
    /\ cur_off = 0
    /\ wstate = [w \in Writers |-> "idle"]
    /\ wts = [w \in Writers |-> 0]
    /\ w_ranges = [w \in Writers |-> <<>>]
    /\ w_n = [w \in Writers |-> 0]
    /\ w_rows = [w \in Writers |-> {}]
    /\ committed_rows = {}
    /\ mirrored_rows = {}
    /\ mirror_bound = 0
    /\ used_ids = {}
    /\ retired_ids = {}
    /\ compacted = FALSE
    /\ recreated = FALSE

\* Inline INSERT: reserve_rows_at inside the commit turn.
InlineAlloc(w, n) ==
    /\ Path(w) = "inline"
    /\ wstate[w] = "idle"
    /\ n \in 1..SegCap
    /\ LET ranges == RangesFor(cur_seg, cur_off, n)
           new_loc == NewLoc(cur_seg, cur_off, n)
           ts == next_ts + 1
           ids == IdsOf(ranges)
       IN /\ next_ts' = ts
          /\ wstate' = [wstate EXCEPT ![w] = "allocated"]
          /\ wts' = [wts EXCEPT ![w] = ts]
          /\ w_ranges' = [w_ranges EXCEPT ![w] = ranges]
          /\ w_n' = [w_n EXCEPT ![w] = n]
          /\ w_rows' = [w_rows EXCEPT ![w] = ids]
          /\ cur_seg' = new_loc.seg
          /\ cur_off' = new_loc.off
          /\ next_seg' = Max(next_seg, new_loc.seg + 1)
          /\ used_ids' = used_ids \cup ids
    /\ recreated' = FALSE
    /\ UNCHANGED <<incarnation, current_ts, committed_rows, mirrored_rows, mirror_bound, retired_ids, compacted>>

\* Queued COPY/IMPORT: ImportCursor claims a whole fresh segment.
CopyAlloc(w, n) ==
    /\ Path(w) = "copy"
    /\ wstate[w] = "idle"
    /\ n \in 1..SegCap
    /\ LET fresh == next_seg
           ranges == <<[seg |-> fresh, start |-> 0, count |-> n]>>
           ts == next_ts + 1
           ids == IdsOf(ranges)
       IN /\ next_ts' = ts
          /\ wstate' = [wstate EXCEPT ![w] = "allocated"]
          /\ wts' = [wts EXCEPT ![w] = ts]
          /\ w_ranges' = [w_ranges EXCEPT ![w] = ranges]
          /\ w_n' = [w_n EXCEPT ![w] = n]
          /\ w_rows' = [w_rows EXCEPT ![w] = ids]
          /\ cur_seg' = fresh + 1
          /\ cur_off' = 0
          /\ next_seg' = fresh + 1
          /\ used_ids' = used_ids \cup ids
    /\ recreated' = FALSE
    /\ UNCHANGED <<incarnation, current_ts, committed_rows, mirrored_rows, mirror_bound, retired_ids, compacted>>

Commit(w) ==
    /\ wstate[w] = "allocated"
    /\ wstate' = [wstate EXCEPT ![w] = "committed"]
    /\ committed_rows' = committed_rows \cup w_rows[w]
    /\ UNCHANGED <<incarnation, next_ts, current_ts, next_seg, cur_seg,
                   cur_off, wts, w_ranges, w_n, w_rows, mirrored_rows,
                   mirror_bound, used_ids, retired_ids, compacted, recreated>>

\* current_ts advances only over the smallest unadvanced allocation ts,
\* and only after that transaction committed (bottom order).
AdvanceClock ==
    /\ \E w \in Writers :
        /\ wstate[w] = "committed"
        /\ wts[w] > current_ts
        /\ \A u \in Writers :
             wts[u] > current_ts => wts[w] <= wts[u]
        /\ current_ts' = wts[w]
    /\ UNCHANGED <<incarnation, next_ts, next_seg, cur_seg, cur_off, wstate,
                   wts, w_ranges, w_n, w_rows, committed_rows,
                   mirrored_rows, mirror_bound, used_ids, retired_ids,
                   compacted, recreated>>

Checkpoint ==
    /\ mirror_bound' = current_ts
    /\ mirrored_rows' =
         IF current_ts = 0 THEN {}
         ELSE IF compacted THEN committed_rows
         ELSE {id \in committed_rows :
                  \E w \in Writers :
                      wstate[w] = "committed" /\ wts[w] <= current_ts /\
                      id \in w_rows[w]}
    /\ UNCHANGED <<incarnation, next_ts, current_ts, next_seg, cur_seg,
                   cur_off, wstate, wts, w_ranges, w_n, w_rows,
                   committed_rows, used_ids, retired_ids, compacted, recreated>>

\* Compaction rekeys live rows contiguously into a fresh segment.
Compact ==
    /\ ~compacted
    /\ committed_rows /= {}
    /\ \A w \in Writers : wstate[w] = "committed" /\ wts[w] <= current_ts
    /\ Cardinality(committed_rows) <= SegCap
    /\ LET new_seg == next_seg
           n == Cardinality(committed_rows)
           new_ids == {new_seg * Stride + k : k \in 0..(n - 1)}
       IN /\ committed_rows' = new_ids
          /\ retired_ids' = retired_ids \cup committed_rows
          /\ used_ids' = used_ids \cup new_ids
          /\ next_seg' = new_seg + 1
          /\ cur_seg' = new_seg
          /\ cur_off' = n
          /\ compacted' = TRUE
          /\ mirrored_rows' = {}
          /\ mirror_bound' = 0
    /\ UNCHANGED <<incarnation, next_ts, current_ts, wstate, wts, w_ranges,
                   w_n, w_rows, recreated>>

\* Drop + recreate: a new incarnation resets numeric allocation state.
DropRecreate ==
    /\ incarnation < 2
    /\ incarnation' = incarnation + 1
    /\ current_ts' = 0
    /\ next_seg' = 0
    /\ cur_seg' = 0
    /\ cur_off' = 0
    /\ wstate' = [w \in Writers |-> "idle"]
    /\ wts' = [w \in Writers |-> 0]
    /\ w_ranges' = [w \in Writers |-> <<>>]
    /\ w_n' = [w \in Writers |-> 0]
    /\ w_rows' = [w \in Writers |-> {}]
    /\ committed_rows' = {}
    /\ mirrored_rows' = {}
    /\ mirror_bound' = 0
    /\ used_ids' = {}
    /\ retired_ids' = {}
    /\ compacted' = FALSE
    /\ recreated' = TRUE
    /\ UNCHANGED <<next_ts>>

Next ==
    \/ \E w \in Writers : \E n \in 1..SegCap : InlineAlloc(w, n)
    \/ \E w \in Writers : \E n \in 1..SegCap : CopyAlloc(w, n)
    \/ \E w \in Writers : Commit(w)
    \/ AdvanceClock
    \/ Checkpoint
    \/ Compact
    \/ DropRecreate

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ incarnation >= 1
    /\ next_ts <= 6
    /\ current_ts <= next_ts
    /\ wstate \in [Writers -> {"idle", "allocated", "committed"}]
    /\ compacted \in BOOLEAN
    /\ committed_rows \subseteq used_ids
    /\ retired_ids \subseteq used_ids

RangeInvariant ==
    \A w \in Writers :
        (wstate[w] \in {"allocated", "committed"}) =>
        (/\ Len(w_ranges[w]) \in 1..2
         /\ w_n[w] \in 1..SegCap
         /\ \A i \in 1..Len(w_ranges[w]) :
              /\ w_ranges[w][i].count > 0
              /\ w_ranges[w][i].start >= 0
              /\ w_ranges[w][i].start + w_ranges[w][i].count <= SegCap
         /\ IdsOf(w_ranges[w]) = IdsBySeqAt(w_ranges[w], w_n[w]))

DenseIdsWithinCapacity ==
    \A w \in Writers :
        (wstate[w] \in {"allocated", "committed"}) =>
        \A id \in w_rows[w] : id \div Stride \in 0..next_seg

AllocatedIdsDisjoint ==
    \A w \in Writers : \A u \in Writers :
        (w /= u /\ wts[w] > 0 /\ wts[u] > 0) =>
        w_rows[w] \cap w_rows[u] = {}

CommittedUniqueAndRetired ==
    committed_rows \cap retired_ids = {}

MirroredAtBound ==
    mirrored_rows = RowsAtBound(mirror_bound)

MirroredDensePerSegment ==
    \A seg \in SegmentsOf(mirrored_rows) :
        IsDenseSegment(mirrored_rows, seg)

MirroredIsCommitted ==
    mirrored_rows \subseteq committed_rows

\* Compaction puts live rows contiguously in one fresh segment.
FreshIncarnationClean ==
    recreated =>
    (incarnation > 1 /\ current_ts = 0 /\ next_seg = 0 /\ cur_seg = 0 /\
     cur_off = 0 /\ committed_rows = {} /\ mirrored_rows = {} /\
     mirror_bound = 0 /\ used_ids = {} /\ retired_ids = {} /\ ~compacted /\
     \A w \in Writers : wstate[w] = "idle" /\ wts[w] = 0)

CompactedContiguous ==
    compacted =>
    (committed_rows /= {} /\
     \E seg \in 0..next_seg :
         committed_rows =
             {seg * Stride + k : k \in 0..(Cardinality(committed_rows) - 1)})

\* A checkpoint never mirrors an allocation that is not committed.
UncommittedNotMirrored ==
    \A w \in Writers :
        wstate[w] = "allocated" => w_rows[w] \cap mirrored_rows = {}

=============================================================================
