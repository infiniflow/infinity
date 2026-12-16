---------------------- MODULE CheckpointSchema ----------------------
(***************************************************************************)
(* Protocol model of checkpoint vs concurrent append / DDL.                *)
(* Mirrors:                                                                 *)
(*   admin.rs: flush_storage samples bound_ts before per-table gates;       *)
(*   blocks/engine.rs: schema_at(bound), keep from encode_meta, sweep       *)
(*   before write, write files/version, publish catalog, retain_buffered    *)
(*   by exact written_ids, forget_retired_before(bound);                    *)
(*   query.rs/statements.rs: DDL catalog+buffer effects are staged and the  *)
(*   new schema becomes visible only after all effects (incl. gated ADD     *)
(*   files) finish before finish_bottom.                                    *)
(*                                                                         *)
(* Bounded to Cols = {1,2}, Rows = {1,2}, one checkpoint and one DDL add/drop.*)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Cols, Rows

ASSUME Cols = {1, 2} /\ Rows = {1, 2}

VARIABLES
    clock,            \* last committed/published append or DDL timestamp
    created,          \* columns whose DDL effects finished and published
    create_ts,        \* per-column create timestamp
    retired_at,       \* per-column retire timestamp (0 = not retired)
    patched_add,      \* created columns whose buffered rows got default cells
    patched_drop,     \* retired columns whose buffered DDL patch is applied
    files_added,      \* columns whose block files were created for old blocks
    disk_files,       \* column files currently in the (single) block directory
    version_cols,     \* columns recorded in the block version file
    catalog_cols,     \* columns published in catalog for this block
    encode_cols,      \* schema_at(bound) used by the active checkpoint
    row_ts,           \* committed row timestamp (0 = absent)
    pending,          \* rows currently in the append buffer
    pending_cells,    \* per-row buffered cells keyed by column id
    mirror_rows,      \* rows currently in the block mirror
    written_rows,     \* rows written by the active checkpoint
    written_cols,     \* columns written by the active checkpoint
    mirrored_floor,   \* last bound that advanced the mirrored floor
    packable,         \* whether this table has a block layout
    gate_owner,       \* "none" or "ckpt"
    ckpt_state,       \* checkpoint phase
    bound,            \* bound sampled by the active checkpoint
    ddl_op,           \* "none", "add", or "drop"
    ddl_col,          \* column id of the pending DDL (0 when none)
    ddl_ts,           \* commit ts reserved by the pending DDL
    ddl_patched,      \* buffer-side DDL effect finished
    ddl_files_done,   \* gated ADD-column file effect finished
    witness_bound_before_gate, \* latched: schema changed between sample and gate
    witness_ddl_during_gate \* latched: DDL split pending while checkpoint holds gate

vars == <<clock, created, create_ts, retired_at, patched_add, patched_drop,
          files_added, disk_files, version_cols, catalog_cols, encode_cols,
          row_ts, pending, pending_cells, mirror_rows, written_rows,
          written_cols, mirrored_floor, packable, gate_owner, ckpt_state,
          bound, ddl_op, ddl_col, ddl_ts, ddl_patched, ddl_files_done,
          witness_bound_before_gate, witness_ddl_during_gate>>

CkptStates == {"idle", "bound_sampled", "gate_held", "swept",
               "files_written", "catalog_published", "buffer_cleared", "done"}

SchemaAt(b) ==
    {c \in created : create_ts[c] <= b /\
       (retired_at[c] = 0 \/ retired_at[c] > b)}

LiveSchema ==
    {c \in created : retired_at[c] = 0}

DdlReady ==
    /\ ddl_op = "none"
    /\ patched_add = created
    /\ \A c \in Cols : retired_at[c] > 0 => c \in patched_drop

RowsAtBound(b) ==
    {r \in Rows : row_ts[r] > 0 /\ row_ts[r] <= b}

Init ==
    /\ clock = 0
    /\ created = {1}
    /\ create_ts = [c \in Cols |-> 0]
    /\ retired_at = [c \in Cols |-> 0]
    /\ patched_add = {1}
    /\ patched_drop = {}
    /\ files_added = {1}
    /\ disk_files = {1}
    /\ version_cols = {1}
    /\ catalog_cols = {1}
    /\ encode_cols = {}
    /\ row_ts = [r \in Rows |-> 0]
    /\ pending = {}
    /\ pending_cells = [r \in Rows |-> {}]
    /\ mirror_rows = {}
    /\ written_rows = {}
    /\ written_cols = {}
    /\ mirrored_floor = 0
    /\ packable = TRUE
    /\ gate_owner = "none"
    /\ ckpt_state = "idle"
    /\ bound = 0
    /\ ddl_op = "none"
    /\ ddl_col = 0
    /\ ddl_ts = 0
    /\ ddl_patched = FALSE
    /\ ddl_files_done = FALSE
    /\ witness_bound_before_gate = FALSE
    /\ witness_ddl_during_gate = FALSE

\* ---- application / DDL actions ------------------------------------------
Append(row) ==
    /\ row_ts[row] = 0
    /\ DdlReady
    /\ clock' = clock + 1
    /\ row_ts' = [row_ts EXCEPT ![row] = clock + 1]
    /\ pending' = pending \cup {row}
    /\ pending_cells' =
        [pending_cells EXCEPT ![row] = SchemaAt(clock + 1)]
    /\ UNCHANGED <<created, create_ts, retired_at, patched_add, patched_drop,
                   files_added, disk_files, version_cols, catalog_cols,
                   encode_cols, mirror_rows, written_rows, written_cols,
                   mirrored_floor, packable, gate_owner, ckpt_state, bound,
                   ddl_op, ddl_col, ddl_ts, ddl_patched, ddl_files_done,
                   witness_bound_before_gate, witness_ddl_during_gate>>

\* DDL reservation/catalog side: reserve ts, hide the new schema until the
\* buffer and gated file effects finish (statements.rs:3258).
BeginAdd(c) ==
    /\ DdlReady
    /\ c \in Cols
    /\ c \notin created
    /\ ddl_op' = "add"
    /\ ddl_col' = c
    /\ ddl_ts' = clock + 1
    /\ ddl_patched' = FALSE
    /\ ddl_files_done' = FALSE
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   packable, gate_owner, ckpt_state, bound,
                   witness_bound_before_gate, witness_ddl_during_gate>>

\* Buffer-side DDL effect: buffered rows get the default cell for the pending
\* column id before the DDL is published.
PatchBufferAdd ==
    /\ ddl_op = "add"
    /\ ~ddl_patched
    /\ ddl_patched' = TRUE
    /\ pending_cells' =
        [r \in Rows |->
            pending_cells[r] \cup (IF r \in pending THEN {ddl_col} ELSE {})]
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, mirror_rows,
                   written_rows, written_cols, mirrored_floor, packable,
                   gate_owner, ckpt_state, bound, ddl_op, ddl_col, ddl_ts,
                   ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

\* Gated block-file side of ADD COLUMN: patch must have run first and the
\* table bottom gate is free.
AddColumnFiles ==
    /\ ddl_op = "add"
    /\ ddl_patched
    /\ ~ddl_files_done
    /\ gate_owner = "none"
    /\ ddl_files_done' = TRUE
    /\ files_added' = files_added \cup {ddl_col}
    /\ disk_files' = disk_files \cup {ddl_col}
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, version_cols, catalog_cols, encode_cols,
                   row_ts, pending, pending_cells, mirror_rows, written_rows,
                   written_cols, mirrored_floor, packable, gate_owner,
                   ckpt_state, bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   witness_bound_before_gate, witness_ddl_during_gate>>

\* Publish the pending ADD after every effect: only now does it spend its ts
\* and enter the live schema / schema_at timeline.
PublishAdd ==
    /\ ddl_op = "add"
    /\ ddl_patched
    /\ ddl_files_done
    /\ clock' = ddl_ts
    /\ created' = created \cup {ddl_col}
    /\ create_ts' = [create_ts EXCEPT ![ddl_col] = ddl_ts]
    /\ patched_add' = patched_add \cup {ddl_col}
    /\ ddl_op' = "none"
    /\ ddl_col' = 0
    /\ ddl_ts' = 0
    /\ ddl_patched' = FALSE
    /\ ddl_files_done' = FALSE
    /\ UNCHANGED <<retired_at, patched_drop, files_added, disk_files,
                   version_cols, catalog_cols, encode_cols, row_ts, pending,
                   pending_cells, mirror_rows, written_rows, written_cols,
                   mirrored_floor, packable, gate_owner, ckpt_state, bound,
                   witness_bound_before_gate, witness_ddl_during_gate>>

BeginDrop(c) ==
    /\ DdlReady
    /\ c \in created
    /\ c /= 1
    /\ retired_at[c] = 0
    /\ ddl_op' = "drop"
    /\ ddl_col' = c
    /\ ddl_ts' = clock + 1
    /\ ddl_patched' = FALSE
    /\ ddl_files_done' = TRUE
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   packable, gate_owner, ckpt_state, bound,
                   witness_bound_before_gate, witness_ddl_during_gate>>

PatchBufferDrop ==
    /\ ddl_op = "drop"
    /\ ~ddl_patched
    /\ ddl_patched' = TRUE
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   packable, gate_owner, ckpt_state, bound, ddl_op, ddl_col,
                   ddl_ts, ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

PublishDrop ==
    /\ ddl_op = "drop"
    /\ ddl_patched
    /\ clock' = ddl_ts
    /\ retired_at' = [retired_at EXCEPT ![ddl_col] = ddl_ts]
    /\ patched_drop' = patched_drop \cup {ddl_col}
    /\ ddl_op' = "none"
    /\ ddl_col' = 0
    /\ ddl_ts' = 0
    /\ ddl_patched' = FALSE
    /\ ddl_files_done' = FALSE
    /\ UNCHANGED <<created, create_ts, patched_add, files_added, disk_files,
                   version_cols, catalog_cols, encode_cols, row_ts, pending,
                   pending_cells, mirror_rows, written_rows, written_cols,
                   mirrored_floor, packable, gate_owner, ckpt_state, bound,
                   witness_bound_before_gate, witness_ddl_during_gate>>

MarkUnpackable ==
    /\ packable
    /\ ckpt_state \in {"idle", "bound_sampled"}
    /\ packable' = FALSE
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   gate_owner, ckpt_state, bound, ddl_op, ddl_col, ddl_ts,
                   ddl_patched, ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

\* ---- checkpoint actions -------------------------------------------------
\* Bound is sampled before the per-table gate is acquired.
SampleBound ==
    /\ ckpt_state = "idle"
    /\ bound' = clock
    /\ ckpt_state' = "bound_sampled"
    /\ witness_bound_before_gate' = FALSE
    /\ witness_ddl_during_gate' = FALSE
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   packable, gate_owner, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done>>

AcquireGate ==
    /\ ckpt_state = "bound_sampled"
    /\ gate_owner = "none"
    /\ gate_owner' = "ckpt"
    /\ ckpt_state' = "gate_held"
    /\ encode_cols' = SchemaAt(bound)
    /\ witness_bound_before_gate' = (SchemaAt(bound) /= LiveSchema)
    /\ witness_ddl_during_gate' =
         (witness_ddl_during_gate \/ (ddl_op = "add" /\ ddl_patched /\ ~ddl_files_done))
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, row_ts, pending, pending_cells, mirror_rows,
                   written_rows, written_cols, mirrored_floor, packable,
                   bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done>>

\* Rewritten blocks sweep before writing. The mirror can also contain
\* untouched blocks whose retired column files remain until Cleanup.
Sweep ==
    /\ ckpt_state = "gate_held"
    /\ packable
    /\ LET retired == {c \in disk_files : retired_at[c] > 0 /\ retired_at[c] <= bound}
       IN disk_files' \in {disk_files \cap encode_cols,
                            (disk_files \cap encode_cols) \cup retired}
    /\ ckpt_state' = "swept"
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, version_cols, catalog_cols,
                   encode_cols, row_ts, pending, pending_cells, mirror_rows,
                   written_rows, written_cols, mirrored_floor, packable,
                   gate_owner, bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

\* WriteBlock derives the rows and columns from the checkpoint inputs: only
\* buffered rows at/below the bound that actually hold a cell for every
\* encoded column can be written. Completeness is checked independently by
\* WrittenRowsFromInputs / MirrorComplete, not forced by writing the oracle.
WriteBlock ==
    /\ ckpt_state = "swept"
    /\ LET written ==
           {r \in Rows :
                r \in pending /\ row_ts[r] > 0 /\ row_ts[r] <= bound /\
                encode_cols \subseteq pending_cells[r]}
       IN /\ written_rows' = written
          /\ written_cols' = encode_cols
          /\ mirror_rows' = written
          \* After writing a nonempty version, fill_missing_columns restores
          \* default files for completed ADDs missing from the bound schema.
          \* ADDs still waiting for the gate create their own files later.
          /\ disk_files' = disk_files \cup encode_cols \cup
               (IF written /= {} THEN {c \in files_added : retired_at[c] = 0} ELSE {})
    /\ version_cols' = encode_cols
    /\ files_added' = files_added \cup encode_cols
    /\ ckpt_state' = "files_written"
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, catalog_cols, encode_cols, row_ts, pending,
                   pending_cells, mirrored_floor, packable, gate_owner, bound,
                   ddl_op, ddl_col, ddl_ts, ddl_patched, ddl_files_done,
                   witness_bound_before_gate, witness_ddl_during_gate>>

PublishCatalog ==
    /\ ckpt_state = "files_written"
    /\ catalog_cols' = encode_cols
    /\ ckpt_state' = "catalog_published"
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   encode_cols, row_ts, pending, pending_cells, mirror_rows,
                   written_rows, written_cols, mirrored_floor, packable,
                   gate_owner, bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

\* Retain exactly the rows not in written_ids; forget cells of columns
\* retired at/before bound in rows that remain buffered.
ClearBuffer ==
    /\ ckpt_state = "catalog_published"
    /\ LET keep_rows == pending \ written_rows
           IN /\ pending' = keep_rows
              /\ pending_cells' =
                   [r \in Rows |->
                      IF r \in keep_rows
                      THEN pending_cells[r] \
                             {c \in Cols : retired_at[c] > 0 /\
                                           retired_at[c] <= bound}
                      ELSE {}]
    /\ ckpt_state' = "buffer_cleared"
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, mirror_rows,
                   written_rows, written_cols, mirrored_floor, packable,
                   gate_owner, bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

ReleaseGate ==
    /\ ckpt_state = "buffer_cleared"
    /\ gate_owner' = "none"
    /\ ckpt_state' = "done"
    /\ mirrored_floor' = IF packable THEN bound ELSE mirrored_floor
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, packable, bound,
                   ddl_op, ddl_col, ddl_ts, ddl_patched, ddl_files_done,
                   witness_bound_before_gate, witness_ddl_during_gate>>

\* A non-packable table skips the mirror and keeps its buffer/floor.
SkipUnpackable ==
    /\ ckpt_state = "gate_held"
    /\ ~packable
    /\ gate_owner' = "none"
    /\ ckpt_state' = "done"
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add,
                   patched_drop, files_added, disk_files, version_cols,
                   catalog_cols, encode_cols, row_ts, pending, pending_cells,
                   mirror_rows, written_rows, written_cols, mirrored_floor,
                   packable, bound, ddl_op, ddl_col, ddl_ts, ddl_patched,
                   ddl_files_done, witness_bound_before_gate, witness_ddl_during_gate>>

\* A cleanup page may see a DROP committed after its frozen checkpoint.
\* The modeled frame covers the mirror bound. A live reader may further
\* delay reclamation, represented by leaving the file in place.
CleanupColumn(c) ==
    /\ ckpt_state = "done"
    /\ packable
    /\ c \in disk_files
    /\ retired_at[c] > 0
    /\ retired_at[c] <= bound
    /\ disk_files' = disk_files \ {c}
    /\ UNCHANGED <<clock, created, create_ts, retired_at, patched_add, patched_drop,
                   files_added, version_cols, catalog_cols, encode_cols, row_ts,
                   pending, pending_cells, mirror_rows, written_rows, written_cols,
                   mirrored_floor, packable, gate_owner, ckpt_state, bound,
                   ddl_op, ddl_col, ddl_ts, ddl_patched, ddl_files_done,
                   witness_bound_before_gate, witness_ddl_during_gate>>

Next ==
    \/ \E c \in Cols : CleanupColumn(c)
    \/ \E r \in Rows : Append(r)
    \/ \E c \in Cols : BeginAdd(c)
    \/ PatchBufferAdd
    \/ AddColumnFiles
    \/ PublishAdd
    \/ \E c \in Cols : BeginDrop(c)
    \/ PatchBufferDrop
    \/ PublishDrop
    \/ MarkUnpackable
    \/ SampleBound
    \/ AcquireGate
    \/ Sweep
    \/ WriteBlock
    \/ PublishCatalog
    \/ ClearBuffer
    \/ ReleaseGate
    \/ SkipUnpackable

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Invariants (each intermediate state is also a possible crash point)
-----------------------------------------------------------------------------
TypeOK ==
    /\ clock <= 6
    /\ gate_owner \in {"none", "ckpt"}
    /\ ckpt_state \in CkptStates
    /\ created \subseteq Cols
    /\ patched_add \subseteq created
    /\ encode_cols \subseteq Cols
    /\ written_rows \subseteq Rows
    /\ mirror_rows \subseteq Rows
    /\ pending \subseteq Rows
    /\ written_cols \subseteq Cols
    /\ ddl_op \in {"none", "add", "drop"}
    /\ ddl_col \in Cols \cup {0}
    /\ ddl_patched \in BOOLEAN
    /\ ddl_files_done \in BOOLEAN
    /\ witness_bound_before_gate \in BOOLEAN
    /\ witness_ddl_during_gate \in BOOLEAN

MirrorComplete ==
    (ckpt_state \in {"files_written", "catalog_published", "buffer_cleared",
                     "done"} /\ packable) =>
    mirror_rows = RowsAtBound(bound)

EncodeMatchesBoundSchema ==
    ckpt_state \in {"gate_held", "swept", "files_written",
                    "catalog_published", "buffer_cleared", "done"} =>
    encode_cols = SchemaAt(bound)

WrittenColsUseEncode ==
    (ckpt_state \in {"files_written", "catalog_published", "buffer_cleared",
                     "done"} /\ packable) =>
    written_cols = encode_cols

WrittenRowsFromInputs ==
    (ckpt_state \in {"files_written", "catalog_published", "buffer_cleared",
                     "done"} /\ packable) =>
    written_rows = RowsAtBound(bound)

WrittenCellsAvailable ==
    (ckpt_state \in {"files_written", "catalog_published"} /\ packable) =>
    \A r \in written_rows : encode_cols \subseteq pending_cells[r]

CatalogReferencesWrittenFiles ==
    (ckpt_state \in {"catalog_published", "buffer_cleared", "done"} /\
     packable) =>
    (/\ catalog_cols \subseteq disk_files
     /\ version_cols = catalog_cols)

\* Every intermediate state is a crash point: catalog must never point at a
\* file the sweep/write removed.
CrashSafeCatalogFiles ==
    catalog_cols \subseteq disk_files

\* A post-bound ADD must have an actual column file for the mirrored rows.
LiveRowsReadable ==
    (ckpt_state = "done" /\ packable) =>
    \A r \in Rows : row_ts[r] > 0 =>
      \A c \in LiveSchema :
        \/ (r \in mirror_rows /\ c \in disk_files)
        \/ (r \in pending /\ c \in pending_cells[r])

SweepBeforeRewrite ==
    (ckpt_state = "gate_held" => encode_cols \subseteq disk_files)
    /\ (ckpt_state = "swept" => encode_cols \subseteq disk_files)

NoBufferCellForAbsentRow ==
    \A r \in Rows : r \notin pending => pending_cells[r] = {}

BufferExactAfterDone ==
    (ckpt_state = "done" /\ packable) =>
    pending = {r \in Rows : row_ts[r] > 0} \ mirror_rows

UnpackableKeepsBufferAndFloor ==
    (ckpt_state = "done" /\ ~packable) =>
    (/\ mirror_rows = {}
     /\ mirrored_floor = 0
     /\ pending = {r \in Rows : row_ts[r] > 0})

MirroredFloorOnlyAfterCheckpoint ==
    packable => mirrored_floor <= clock /\ (mirrored_floor > 0 => ckpt_state = "done")

RetiredCellsKept ==
    (ckpt_state = "done" /\ packable) =>
    \A r \in pending : \A c \in Cols :
       (retired_at[c] > bound /\ row_ts[r] > 0 /\
        row_ts[r] < retired_at[c]) =>
       c \in pending_cells[r]

\* Pending DDL visibility: the new column/schema is not live until publish.
PendingAddNotLive ==
    ddl_op /= "add" \/ ddl_col \notin created

PendingDropNotRetired ==
    ddl_op /= "drop" \/
    (ddl_col \in Cols /\ (IF ddl_col = 0 THEN 0 ELSE retired_at[ddl_col]) = 0)

DdlEffectsBeforePublish ==
    PendingAddNotLive /\ PendingDropNotRetired

\* Positive reachability witnesses (checked in separate witness configs with
\* an expected violation of their negation).
WitnessBoundBeforeGate == witness_bound_before_gate
WitnessDdlSplitPending ==
    ddl_op = "add" /\ ddl_patched /\ ~ddl_files_done
WitnessDdlSplitDuringGate == witness_ddl_during_gate

NotReachedBoundBeforeGate == ~WitnessBoundBeforeGate
NotReachedDdlSplitPending == ~WitnessDdlSplitPending
NotReachedDdlSplitDuringGate == ~WitnessDdlSplitDuringGate

=============================================================================
