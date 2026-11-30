"""Result types and thread helpers that the cluster/parallel tests rely on.

These need no server: they pin the comparison and error-propagation behaviour
that the integration suites assume.
"""

import importlib.util
import os
import sys

import pytest
from infinity.infinity_http import database_result


def test_database_result_compares_its_fields():
    leader = database_result(node_name="node1", node_role="leader", node_status="alive")
    follower = database_result(
        node_name="node2", node_role="follower", node_status="alive"
    )

    assert leader == database_result(
        node_name="node1", node_role="leader", node_status="alive"
    )
    assert leader != follower
    assert leader != leader.__class__(node_name="node1", node_role="leader")
    # two plain successes are still equal
    assert database_result() == database_result()


def test_database_result_rejects_foreign_operand():
    assert (database_result() == object()) is False
    assert (database_result() != object()) is True


def _load_parallel_util():
    path = os.path.join(
        os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
        "parallel_test",
        "util.py",
    )
    spec = importlib.util.spec_from_file_location("_parallel_test_util", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def test_worker_exception_surfaces_on_join():
    util = _load_parallel_util()

    def fail():
        raise RuntimeError("worker blew up")

    thread = util.RtnThread(target=fail)
    thread.start()
    with pytest.raises(RuntimeError, match="worker blew up"):
        thread.join()


def test_worker_result_is_returned_on_join():
    util = _load_parallel_util()
    thread = util.RtnThread(target=lambda x: x * 2, args=[21])
    thread.start()
    assert thread.join() == 42
