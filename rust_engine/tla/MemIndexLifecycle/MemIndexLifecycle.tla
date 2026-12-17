---------------------- MODULE MemIndexLifecycle ----------------------
(***************************************************************************)
(* In-memory index quota, dump claims, flush_lock/staging, seal failure,   *)
(* chunk coverage, drop race and dump-batch queue accounting.              *)
(*                                                                         *)
(* Mirrors executor/src/engine/index_build.rs:                             *)
(*   memindex_bytes_probe (HNSW max estimate, SPANN tail+published, text,  *)
(*   PLAID/SMVE not counted, secondary frozen sealing tail tracked         *)
(*   separately), refresh_memindex_charge (delta cache),                   *)
(*   recompute_memindex_total (full sweep), claim_dump_slot,               *)
(*   dump_in_parallel (MaxDumpBatches = 2 * workers per invocation,          *)
(*   reclaim.rs:354; direct DumpIndex claims bypass batch slots),          *)
(*   dump_index_transaction (flush_lock try_read, staging import decisive  *)
(*   check, seal, publish, late drop), failed seal retains frozen rows for *)
(*   retry; chunk coverage is a row set with holes, not an interval.       *)
(*                                                                         *)
(* Components are 0/1 presence bits plus small row sets (RowIds = {1,2})   *)
(* for the secondary tail's coverage and in-flight frozen rows.            *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Keys, Tables, MaxParallel, Workers, MaxDumpBatches

ASSUME Keys = {1, 2, 3, 4} /\ Tables = {1, 2} /\ MaxParallel = 2 /\
       Workers = 1 /\ MaxDumpBatches = 2 * Workers

RowIds == {1, 2}

\* key 1 = HNSW (two estimates hnsw_c / hnsw_s; probe takes max)
\* key 2 = SPANN (tail + published)
\* key 3 = PLAID (not counted; present from the start)
\* key 4 = text/secondary (text counted; frozen retained sealing tail is
\*         separate and not included in probe bytes; chunk coverage is a set
\*         of rows with holes)
TableOf(k) == IF k <= 2 THEN 1 ELSE 2
KeysOf(t) == {k \in Keys : TableOf(k) = t}
ClaimKeys == {1, 2, 4}
DropKeys == {1, 4}

VARIABLES
    hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
    frozen_rows, covered4,
    claim, direct, locked, dropped, published4,
    cache, total, last_op, probe_fail_total,
    seal_failed, staged_publish,
    flush_writer, staging, batches, checked4, seal_ok4

vars == <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
          frozen_rows, covered4,
          claim, direct, locked, dropped, published4, cache, total, last_op,
          probe_fail_total, seal_failed, staged_publish,
          flush_writer, staging, batches, checked4, seal_ok4>>

KeyProbe(k) ==
    CASE k = 1 -> IF hnsw_c >= hnsw_s THEN hnsw_c ELSE hnsw_s
      [] k = 2 -> spann_t + spann_p
      [] k = 4 -> text_t
      [] OTHER -> 0

TableProbeBytes(t) ==
    IF t = 1 THEN KeyProbe(1) + KeyProbe(2) ELSE KeyProbe(4)

\* Independent oracle for probe-defined charges.
OracleProbe(t) ==
    IF t = 1
    THEN (IF hnsw_c >= hnsw_s THEN hnsw_c ELSE hnsw_s) + spann_t + spann_p
    ELSE text_t

TableLocked(t) ==
    IF t = 1 THEN locked[1] ELSE locked[4]

ClaimedKeys == {k \in ClaimKeys : claim[k] > 0}
BatchClaimedKeys == {k \in ClaimKeys : claim[k] > 0 /\ ~direct[k]}
\* One dump_table job per table. The third job represents a table with no
\* modeled indexes and keeps the fan-out limit observable with two slots.
BatchTables == Tables \cup {3}
BatchIdle(t) == (KeysOf(t) \cap BatchClaimedKeys) = {}

Init ==
    /\ hnsw_c = 0
    /\ hnsw_s = 0
    /\ spann_t = 0
    /\ spann_p = 0
    /\ plaid_t = 1
    /\ text_t = 0
    /\ frozen_rows = {}
    /\ covered4 = {}
    /\ claim = [k \in Keys |-> 0]
    /\ direct = [k \in Keys |-> FALSE]
    /\ locked = [k \in Keys |-> FALSE]
    /\ dropped = [k \in Keys |-> FALSE]
    /\ published4 = 0
    /\ cache = [t \in Tables |-> 0]
    /\ total = 0
    /\ last_op = "other"
    /\ probe_fail_total = 0
    /\ seal_failed = FALSE
    /\ staged_publish = FALSE
    /\ flush_writer = FALSE
    /\ staging = FALSE
    /\ batches = {}
    /\ checked4 = FALSE
    /\ seal_ok4 = FALSE

\* ---- data growth --------------------------------------------------------
GrowHnswC ==
    /\ ~dropped[1]
    /\ hnsw_c = 0
    /\ hnsw_c' = 1
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

GrowHnswS ==
    /\ ~dropped[1]
    /\ hnsw_s = 0
    /\ hnsw_s' = 1
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

GrowSpannT ==
    /\ ~dropped[2]
    /\ spann_t = 0
    /\ spann_t' = 1
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

GrowSpannP ==
    /\ ~dropped[2]
    /\ spann_p = 0
    /\ spann_p' = 1
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

GrowText ==
    /\ ~dropped[4]
    /\ text_t = 0
    /\ covered4 /= RowIds
    /\ text_t' = 1
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

\* ---- probe contention / flush_lock --------------------------------------
Lock(k) ==
    /\ k \in {1, 4}
    /\ ~locked[k]
    /\ locked' = [locked EXCEPT ![k] = TRUE]
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, dropped, published4, cache,
                   total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

Unlock(k) ==
    /\ k \in {1, 4}
    /\ locked[k]
    /\ locked' = [locked EXCEPT ![k] = FALSE]
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, dropped, published4, cache,
                   total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

\* A checkpoint/merge takes flush_lock exclusively; no dump claim (read guard)
\* may be outstanding, and a staging import's write acquisition waits.
CheckpointWriteLock ==
    /\ ~flush_writer
    /\ Cardinality(ClaimedKeys) = 0
    /\ flush_writer' = TRUE
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   staging, batches, checked4, seal_ok4, direct>>

CheckpointWriteUnlock ==
    /\ flush_writer
    /\ flush_writer' = FALSE
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   staging, batches, checked4, seal_ok4, direct>>

\* stage_import raises the table's staging marker under the write side of
\* flush_lock. A dump checks it under the read side before sealing.
StageImport ==
    /\ ~flush_writer
    /\ Cardinality(ClaimedKeys) = 0
    /\ ~staging
    /\ staging' = TRUE
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, batches, checked4, seal_ok4, direct>>

FinishImport ==
    /\ staging
    /\ staging' = FALSE
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, batches, checked4, seal_ok4, direct>>

\* ---- probes, delta cache and full sweep ---------------------------------
\* Delta update (refresh_memindex_charge): success replaces this table's
\* cached charge and moves the global total by the difference; a failed probe
\* returns early, keeping the cached charge and total unchanged.
ProbeTable(t) ==
    /\ t \in Tables
    /\ IF TableLocked(t)
       THEN /\ last_op' = "probe_fail"
            /\ probe_fail_total' = total
            /\ UNCHANGED <<cache, total>>
       ELSE /\ last_op' = "probe_ok"
            /\ cache' = [cache EXCEPT ![t] = TableProbeBytes(t)]
            /\ total' = total - cache[t] + TableProbeBytes(t)
            /\ probe_fail_total' = 0
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   seal_failed, staged_publish, flush_writer, staging,
                   batches, checked4, seal_ok4, direct>>

\* Full sweep (recompute_memindex_total): every unlocked table is re-probed
\* and rewritten even if another table's probe fails; the locked table keeps
\* its cached charge and the sweep still updates the others.
SweepAll ==
    /\ last_op' = "sweep"
    /\ probe_fail_total' = 0
    /\ cache' =
        [t \in Tables |->
            IF TableLocked(t) THEN cache[t] ELSE TableProbeBytes(t)]
    /\ total' =
        (IF TableLocked(1) THEN cache[1] ELSE TableProbeBytes(1)) +
        (IF TableLocked(2) THEN cache[2] ELSE TableProbeBytes(2))
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   seal_failed, staged_publish, flush_writer, staging,
                   batches, checked4, seal_ok4, direct>>

\* ---- dump batches queue / claims ----------------------------------------
\* One invocation of dump_in_parallel caps its concurrent dump batches at
\* 2 * workers (reclaim.rs:354). Direct DumpIndex requests do not enter
\* dump_in_parallel and take no batch slot.
QueueBatch(t) ==
    /\ Cardinality(batches) < MaxDumpBatches
    /\ batches' = batches \cup {t}
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, checked4, seal_ok4, direct>>

FinishBatch(t) ==
    /\ BatchIdle(t)
    /\ batches' = batches \ {t}
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, checked4, seal_ok4, direct>>

\* A dump early try_read fails (skips) while a checkpoint writer holds
\* flush_lock; otherwise it takes a shared read guard (represented by claim).
\* Batch-owned claims require an active dump batch; direct DumpIndex claims
\* do not.
BeginClaim(k) ==
    /\ k \in ClaimKeys
    /\ claim[k] = 0
    /\ ~dropped[k]
    /\ ~flush_writer
    /\ TableOf(k) \in batches
    /\ BatchIdle(TableOf(k))
    /\ Cardinality(ClaimedKeys) < MaxParallel
    /\ claim' = [claim EXCEPT ![k] = claim[k] + 1]
    /\ direct' = [direct EXCEPT ![k] = FALSE]
    /\ checked4' = (IF k = 4 THEN FALSE ELSE checked4)
    /\ seal_ok4' = (IF k = 4 THEN FALSE ELSE seal_ok4)
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, locked, dropped, published4, cache,
                   total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches>>

BeginDirectClaim(k) ==
    /\ k \in ClaimKeys
    /\ claim[k] = 0
    /\ ~dropped[k]
    /\ ~flush_writer
    /\ Cardinality(ClaimedKeys) < MaxParallel
    /\ claim' = [claim EXCEPT ![k] = claim[k] + 1]
    /\ direct' = [direct EXCEPT ![k] = TRUE]
    /\ checked4' = (IF k = 4 THEN FALSE ELSE checked4)
    /\ seal_ok4' = (IF k = 4 THEN FALSE ELSE seal_ok4)
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, locked, dropped, published4, cache,
                   total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches>>

EndClaim(k) ==
    /\ k \in ClaimKeys
    /\ claim[k] = 1
    /\ claim' = [claim EXCEPT ![k] = claim[k] - 1]
    /\ direct' = [direct EXCEPT ![k] = FALSE]
    /\ checked4' = (IF k = 4 THEN FALSE ELSE checked4)
    /\ seal_ok4' = (IF k = 4 THEN FALSE ELSE seal_ok4)
    /\ last_op' = "other"
    /\ IF k = 4 /\ dropped[4]
       THEN frozen_rows' = {}
       ELSE UNCHANGED <<frozen_rows>>
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   covered4, locked, dropped, published4, cache, total,
                   probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches>>

\* The dump's decisive staging check, made under the shared read guard after
\* the claim is taken. A marker present at this point skips the seal; a marker
\* raised afterwards can only happen if the writer side of flush_lock is not
\* exclusive, which the shared-read mutant exposes.
CheckStaging4 ==
    /\ claim[4] = 1
    /\ ~checked4
    /\ checked4' = TRUE
    /\ seal_ok4' = ~staging
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, claim, locked, dropped, published4,
                   cache, total, probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, direct>>

\* Seal moves the live text tail into the retained frozen row set; probe no
\* longer counts it. Only rows not already covered enter the frozen set.
FreezeTail4 ==
    /\ claim[4] = 1
    /\ checked4
    /\ seal_ok4
    /\ ~dropped[4]
    /\ text_t = 1
    /\ frozen_rows = {}
    /\ published4 < 2
    /\ covered4 /= RowIds
    /\ text_t' = 0
    /\ frozen_rows' = RowIds \ covered4
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, covered4,
                   claim, locked, dropped, published4, cache, total,
                   probe_fail_total, seal_failed, staged_publish,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

\* Failed seal releases the claim and retains the frozen rows for retry.
FailSeal4 ==
    /\ claim[4] = 1
    /\ ~dropped[4]
    /\ frozen_rows /= {}
    /\ claim' = [claim EXCEPT ![4] = claim[4] - 1]
    /\ direct' = [direct EXCEPT ![4] = FALSE]
    /\ checked4' = FALSE
    /\ seal_ok4' = FALSE
    /\ seal_failed' = TRUE
    /\ last_op' = "other"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   frozen_rows, covered4, locked, dropped, published4, cache,
                   total, probe_fail_total, staged_publish, flush_writer,
                   staging, batches>>

\* Publish a successfully written subset of the frozen tail into the chunk
\* coverage set; remaining rows stay frozen for a retry. `rows` may be a
\* proper subset, so coverage may contain a hole. A staging import or a drop
\* blocks the publish.
PublishChunk(rows) ==
    /\ claim[4] = 1
    /\ checked4
    /\ seal_ok4
    /\ ~dropped[4]
    /\ frozen_rows /= {}
    /\ rows \in SUBSET frozen_rows
    /\ rows /= {}
    /\ published4 < 2
    /\ covered4' = covered4 \cup rows
    /\ frozen_rows' = frozen_rows \ rows
    /\ published4' = published4 + 1
    /\ seal_failed' = FALSE
    /\ staged_publish' = (staged_publish \/ staging)
    /\ last_op' = "publish"
    /\ UNCHANGED <<hnsw_c, hnsw_s, spann_t, spann_p, plaid_t, text_t,
                   claim, locked, dropped, cache, total, probe_fail_total,
                   flush_writer, staging, batches, checked4, seal_ok4, direct>>

DropIndex(k) ==
    /\ k \in DropKeys
    /\ ~dropped[k]
    /\ dropped' = [dropped EXCEPT ![k] = TRUE]
    /\ IF k = 1
       THEN /\ hnsw_c' = 0
            /\ hnsw_s' = 0
            /\ UNCHANGED <<text_t, frozen_rows, covered4, published4, seal_failed>>
       ELSE /\ text_t' = 0
            /\ covered4' = {}
            /\ published4' = 0
            /\ IF claim[4] = 1
               THEN UNCHANGED <<frozen_rows>>
               ELSE frozen_rows' = {}
            /\ seal_failed' = FALSE
            /\ UNCHANGED <<hnsw_c, hnsw_s>>
    /\ last_op' = "other"
    /\ UNCHANGED <<spann_t, spann_p, plaid_t, claim, locked, cache, total,
                   probe_fail_total, staged_publish, flush_writer, staging,
                   batches, checked4, seal_ok4, direct>>

Next ==
    \/ GrowHnswC
    \/ GrowHnswS
    \/ GrowSpannT
    \/ GrowSpannP
    \/ GrowText
    \/ \E k \in {1, 4} : Lock(k)
    \/ \E k \in {1, 4} : Unlock(k)
    \/ CheckpointWriteLock
    \/ CheckpointWriteUnlock
    \/ StageImport
    \/ FinishImport
    \/ \E t \in Tables : ProbeTable(t)
    \/ SweepAll
    \/ \E t \in BatchTables \ batches : QueueBatch(t)
    \/ \E t \in batches : FinishBatch(t)
    \/ \E k \in ClaimKeys : BeginClaim(k)
    \/ \E k \in ClaimKeys : BeginDirectClaim(k)
    \/ \E k \in ClaimKeys : EndClaim(k)
    \/ CheckStaging4
    \/ FreezeTail4
    \/ FailSeal4
    \/ \E rows \in SUBSET RowIds : PublishChunk(rows)
    \/ \E k \in DropKeys : DropIndex(k)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants
-----------------------------------------------------------------------------
TypeOK ==
    /\ hnsw_c \in 0..1
    /\ hnsw_s \in 0..1
    /\ spann_t \in 0..1
    /\ spann_p \in 0..1
    /\ plaid_t \in 0..1
    /\ text_t \in 0..1
    /\ frozen_rows \subseteq RowIds
    /\ covered4 \subseteq RowIds
    /\ published4 \in 0..2
    /\ claim \in [Keys -> 0..2]
    /\ direct \in [Keys -> BOOLEAN]
    /\ \A k \in Keys : direct[k] => claim[k] = 1
    /\ cache \in [Tables -> 0..4]
    /\ total \in 0..5
    /\ staged_publish \in BOOLEAN
    /\ checked4 \in BOOLEAN
    /\ seal_ok4 \in BOOLEAN

ProbeOracleMatches ==
    \A t \in Tables : TableProbeBytes(t) = OracleProbe(t)

TotalEqualsCacheSum ==
    total = cache[1] + cache[2]

SweepUpdatesUnlocked ==
    last_op = "sweep" =>
    (/\ \A t \in Tables :
         ~TableLocked(t) => cache[t] = TableProbeBytes(t)
     /\ total = cache[1] + cache[2])

ProbeFailureRetains ==
    last_op = "probe_fail" => total = probe_fail_total

ClaimSinglePerIndex ==
    \A k \in Keys : claim[k] <= 1

ClaimParallelLimit ==
    Cardinality(ClaimedKeys) <= MaxParallel

FlushLockMutualExclusion ==
    ~(flush_writer /\ Cardinality(ClaimedKeys) > 0)

DumpBatchesCapped ==
    Cardinality(batches) <= MaxDumpBatches

LiveClaimsHaveBatch ==
    \A k \in BatchClaimedKeys : TableOf(k) \in batches

\* The secondary index coverage set and the in-flight frozen set are disjoint:
\* a chunk only covers rows it actually wrote, never a row still frozen.
CoverageDisjoint ==
    frozen_rows \cap covered4 = {}

DroppedNoCharge ==
    \A k \in Keys :
        dropped[k] => (KeyProbe(k) = 0)

\* Drop wins over a late dump: the dropped index holds no published chunk and
\* its published counter stays cleared.
NoLatePublish ==
    dropped[4] => (/\ covered4 = {}
                    /\ published4 = 0)

NoPublishWhileStaging ==
    ~staged_publish

SealFailureRetainsFrozen ==
    seal_failed => frozen_rows /= {}

=============================================================================
