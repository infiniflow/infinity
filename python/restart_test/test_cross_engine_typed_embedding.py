"""Typed Float32 embeddings: WAL replay -> Rust checkpoint -> C++ read.

The crash test next door only counts rows. This one writes known Float32
vectors, keeps them in the WAL (the phase never calls `flush_data`), kills the
Rust process, lets the Rust binary replay the WAL into its typed buffer and
checkpoint, then opens the same directory with the C++ reference and compares
every element. That is the path a typed WAL frame takes when it is later
written to a block: replay -> typed buffer -> checkpoint -> block file.
"""

import os
import shutil
import time

import pytest
from bytes_common import (
    CPP_BIN,
    ROOT,
    RUST_BIN,
    _spawn_and_run,
    _wait_port_free,
    _write_config,
)
from infinity.common import ConflictType

TABLE = "typed_embedding_crash"
DIM = 4
ROWS = 8


def _vectors():
    # Exactly representable in float32, so a correct round trip is exact.
    return [[float(i), i + 0.25, -float(i), 1.5] for i in range(ROWS)]


def _write_only_wal(conn):
    db = conn.get_database("default_db")
    db.drop_table(TABLE, ConflictType.Ignore)
    t = db.create_table(
        TABLE,
        {"id": {"type": "int"}, "vec": {"type": f"vector,{DIM},float"}},
        ConflictType.Error,
    )
    t.insert([{"id": i, "vec": v} for i, v in enumerate(_vectors())])
    # No `flush_data`: the rows and the table record stay in the WAL, and the
    # generated config disables the checkpoint timer.
    time.sleep(1)


def _recover_and_checkpoint(conn):
    # Opening the directory replays the WAL; this checkpoint writes the blocks.
    conn.flush_data()
    time.sleep(1)


def _read_and_compare(conn):
    t = conn.get_database("default_db").get_table(TABLE)
    data, _, _ = t.output(["id", "vec"]).to_result()
    got = sorted(zip(data["id"], data["vec"]), key=lambda pair: pair[0])
    assert len(got) == ROWS, f"the reference read {len(got)} of {ROWS} rows"
    for row, (seq, vector) in enumerate(got):
        assert int(seq) == row, f"row {row} has id {seq}"
        assert [float(x) for x in vector] == pytest.approx(_vectors()[row], abs=1e-6), (
            f"row {row}: {vector} != {_vectors()[row]}"
        )


@pytest.mark.skipif(
    not os.access(CPP_BIN, os.X_OK), reason=f"{CPP_BIN} is not executable"
)
@pytest.mark.skipif(
    not os.access(RUST_BIN, os.X_OK), reason=f"{RUST_BIN} is not executable"
)
def test_typed_embeddings_survive_a_wal_replay_and_a_checkpoint():
    root = os.path.join(ROOT, "typed_embedding_crash")
    _wait_port_free()
    shutil.rmtree(root, ignore_errors=True)
    _write_config("rust", root, 5433)
    # Phase 1: rows only in the WAL, then SIGKILL.
    _spawn_and_run("rust", root, _write_only_wal)
    # Phase 2: the same Rust binary replays the WAL and checkpoints.
    _spawn_and_run("rust", root, _recover_and_checkpoint, graceful=True)
    # Phase 3: the reference reads the checkpointed blocks.
    _write_config("cpp", root, 5432)
    _spawn_and_run("cpp", root, _read_and_compare, graceful=True)
