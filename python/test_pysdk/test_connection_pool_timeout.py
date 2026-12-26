# Copyright(C) 2024 InfiniFlow, Inc. All rights reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""`ConnectionPool` must not serialise a slow connect behind its own lock.

These cases run without a server: `infinity.connect` is replaced with a stub
whose latency is under the test's control, which is the only way to observe
the lock ordering that issue #3614 describes.
"""

import threading
import time

import pytest
from infinity.common import NetworkAddress

from python.parallel_test import connection_pool as connection_pool_module
from python.parallel_test.connection_pool import ConnectionPool

_ADDR = NetworkAddress("127.0.0.1", 23817)


class _StubConn:
    def __init__(self, ident):
        self.ident = ident
        self.disconnected = False

    def disconnect(self):
        self.disconnected = True


@pytest.fixture
def stub_connect(monkeypatch):
    """An `infinity.connect` whose latency is set per test."""
    state = {"calls": 0, "gate": None, "delay": 0.0}

    def fake_connect(uri, logger=None, timeout=None):
        state["calls"] += 1
        if state["gate"] is not None:
            state["gate"].wait()
        if state["delay"]:
            time.sleep(state["delay"])
        return _StubConn(state["calls"])

    monkeypatch.setattr(connection_pool_module.infinity, "connect", fake_connect)
    return state


def test_release_is_not_blocked_by_an_in_flight_connect(stub_connect):
    """The case from #3614: a blocked connect must not stall release_conn.

    With max_size=1 the pool starts empty, so `get_conn` has to create. While
    that connect is parked, a previously borrowed connection is returned on
    another thread; if the create ran under the pool lock, the release would
    wait for the connect to finish.
    """
    pool = ConnectionPool(uri=NetworkAddress("127.0.0.1", 1), max_size=1)
    borrowed = pool.get_conn()  # drains the single slot

    # Park every subsequent connect.
    stub_connect["gate"] = threading.Event()

    created = {}

    def borrower():
        created["conn"] = pool.get_conn()

    thread = threading.Thread(target=borrower, daemon=True)
    thread.start()

    # Wait until the creating thread is inside connect.
    deadline = time.time() + 5
    while stub_connect["calls"] < 2 and time.time() < deadline:
        time.sleep(0.01)

    # The release must return while the other thread is still parked.
    began = time.time()
    pool.release_conn(borrowed)
    elapsed = time.time() - began
    assert elapsed < 1.0, (
        f"release_conn waited {elapsed:.2f}s behind an in-flight connect"
    )

    stub_connect["gate"].set()
    thread.join(timeout=5)
    assert not thread.is_alive(), "the borrowing thread never finished"
    assert created["conn"] is not None

    pool.destroy()


def test_get_conn_creates_outside_the_lock(stub_connect):
    """A parked create must leave the lock free for other borrowers."""
    # max_size=1 so the pool starts with a single connection; drain it, then
    # every later get_conn has to create inside the (unlocked) slow path.
    pool = ConnectionPool(uri=NetworkAddress("127.0.0.1", 1), max_size=1)
    pool.get_conn()
    stub_connect["gate"] = threading.Event()

    finished = []

    def borrower():
        pool.get_conn()
        finished.append(True)

    first = threading.Thread(target=borrower, daemon=True)
    first.start()

    deadline = time.time() + 5
    while stub_connect["calls"] < 2 and time.time() < deadline:
        time.sleep(0.01)
    assert stub_connect["calls"] >= 2, "the first borrower never reached connect"

    # A second borrower must also reach connect: if the pool lock were held
    # across the first one's create, this thread would block before calling it.
    second = threading.Thread(target=borrower, daemon=True)
    second.start()
    deadline = time.time() + 5
    while stub_connect["calls"] < 3 and time.time() < deadline:
        time.sleep(0.01)
    assert stub_connect["calls"] >= 3, (
        "a second borrower did not reach connect: the pool lock is held across it"
    )

    stub_connect["gate"].set()
    first.join(timeout=5)
    second.join(timeout=5)
    assert len(finished) == 2
    pool.destroy()


def test_get_conn_returns_the_new_connection_to_its_creator(stub_connect):
    """A connection created on the slow path goes straight to that borrower.

    Appending it to `free_pool_` and popping again lets another borrower take
    it in between (and then this pop raises IndexError), or `destroy()` clear
    the list first.
    """
    pool = ConnectionPool(uri=NetworkAddress("127.0.0.1", 1), max_size=1)
    pool.get_conn()  # drain the pre-created connection

    got = []

    def create_and_grab():
        got.append(pool.get_conn())

    thread = threading.Thread(target=create_and_grab, daemon=True)
    thread.start()
    thread.join(timeout=5)
    assert not thread.is_alive()

    # Exactly one connection exists, and it belongs to the borrower: the pool
    # did not keep a copy that another caller could hand out.
    assert len(got) == 1 and got[0] is not None
    assert pool.free_pool_ == []
    pool.destroy()


def test_destroy_during_a_slow_create_does_not_break_the_borrower(stub_connect):
    """`destroy()` emptying the pool while a create is in flight must not
    make the borrower fail: it gets the connection it created."""
    pool = ConnectionPool(uri=NetworkAddress("127.0.0.1", 1), max_size=1)
    pool.get_conn()
    stub_connect["gate"] = threading.Event()

    result = {}

    def borrower():
        result["conn"] = pool.get_conn()

    thread = threading.Thread(target=borrower, daemon=True)
    thread.start()
    deadline = time.time() + 5
    while stub_connect["calls"] < 2 and time.time() < deadline:
        time.sleep(0.01)

    pool.destroy()  # empties free_pool_ while the create is parked
    stub_connect["gate"].set()
    thread.join(timeout=5)
    assert not thread.is_alive()
    assert result["conn"] is not None, "the borrower lost the connection it created"


def test_destroy_disconnects_every_idle_connection(stub_connect):
    pool = ConnectionPool(uri=NetworkAddress("127.0.0.1", 1), max_size=3)
    conns = list(pool.free_pool_)
    assert len(conns) == 3
    pool.destroy()
    assert pool.free_pool_ == []
    assert all(c.disconnected for c in conns)


class TestTimeoutValidation:
    """`ThriftInfinityClient` rejects a timeout that would defeat itself."""

    def test_none_means_wait_forever(self):
        from infinity.remote_thrift.client import _validate_timeout

        assert _validate_timeout(None) is None

    def test_positive_seconds_are_accepted(self):
        from infinity.remote_thrift.client import _validate_timeout

        assert _validate_timeout(0.5) == 0.5
        assert _validate_timeout(30) == 30.0

    @pytest.mark.parametrize("bad", [0, -1, -0.5, float("nan"), float("inf")])
    def test_nonpositive_or_nonfinite_is_rejected(self, bad):
        from infinity.remote_thrift.client import _validate_timeout

        with pytest.raises(ValueError):
            _validate_timeout(bad)

    def test_bool_is_rejected(self):
        from infinity.remote_thrift.client import _validate_timeout

        with pytest.raises(TypeError):
            _validate_timeout(True)


def test_socket_timeout_reaches_the_tsocket(monkeypatch):
    """`timeout` must become `TSocket.setTimeout(timeout * 1000)`.

    A server that accepts TCP but never answers `Connect` is what #3614
    reports as a hang; the millisecond conversion is thrift's contract.
    """
    from infinity.remote_thrift import client as client_module

    recorded = {}

    class FakeSocket:
        def __init__(self, host, port):
            recorded["host"] = host
            recorded["port"] = port

        def setTimeout(self, ms):
            recorded["timeout_ms"] = ms

    monkeypatch.setattr(client_module.TSocket, "TSocket", FakeSocket)

    class FakeTransport:
        def __init__(self, sock):
            self.sock = sock

        def open(self):
            recorded["opened"] = True

        def close(self):
            recorded["closed"] = True

    monkeypatch.setattr(client_module.TTransport, "TBufferedTransport", FakeTransport)
    monkeypatch.setattr(
        client_module.TBinaryProtocol, "TBinaryProtocol", lambda transport: object()
    )
    monkeypatch.setattr(
        client_module.InfinityService, "Client", lambda protocol: _FakeServiceClient()
    )

    client_module.ThriftInfinityClient(_ADDR, timeout=1.5)
    assert recorded["timeout_ms"] == pytest.approx(1500.0)
    assert recorded["opened"] is True


def test_default_client_sets_no_timeout(monkeypatch):
    """Omitting `timeout` keeps the historical behaviour."""
    from infinity.remote_thrift import client as client_module

    recorded = {}

    class FakeSocket:
        def __init__(self, host, port):
            recorded["socket_created"] = True

        def setTimeout(self, ms):
            recorded["timeout_ms"] = ms

    monkeypatch.setattr(client_module.TSocket, "TSocket", FakeSocket)

    class FakeTransport:
        def __init__(self, sock):
            pass

        def open(self):
            pass

        def close(self):
            pass

    monkeypatch.setattr(client_module.TTransport, "TBufferedTransport", FakeTransport)
    monkeypatch.setattr(
        client_module.TBinaryProtocol, "TBinaryProtocol", lambda transport: object()
    )
    monkeypatch.setattr(
        client_module.InfinityService, "Client", lambda protocol: _FakeServiceClient()
    )

    client_module.ThriftInfinityClient(_ADDR)
    assert "timeout_ms" not in recorded


def test_failed_connect_closes_the_transport(monkeypatch):
    """A failing `Connect` must not leak the socket it already opened."""
    from infinity.remote_thrift import client as client_module

    recorded = {}

    class FakeSocket:
        def __init__(self, host, port):
            pass

        def setTimeout(self, ms):
            recorded["timeout_ms"] = ms

    monkeypatch.setattr(client_module.TSocket, "TSocket", FakeSocket)

    class FakeTransport:
        def __init__(self, sock):
            self.closed = False

        def open(self):
            recorded["opened"] = True

        def close(self):
            self.closed = True
            recorded["closed"] = True

    monkeypatch.setattr(client_module.TTransport, "TBufferedTransport", FakeTransport)
    monkeypatch.setattr(
        client_module.TBinaryProtocol, "TBinaryProtocol", lambda transport: object()
    )

    class FailingClient:
        def Connect(self, request):
            raise RuntimeError("handshake timed out")

    monkeypatch.setattr(
        client_module.InfinityService, "Client", lambda protocol: FailingClient()
    )

    with pytest.raises(RuntimeError, match="handshake timed out"):
        client_module.ThriftInfinityClient(_ADDR, timeout=0.1)
    assert recorded.get("opened") is True
    assert recorded.get("closed") is True, "a failed Connect leaked the socket"


class _FakeServiceClient:
    """Minimal stand-in for `InfinityService.Client`."""

    def Connect(self, request):
        class Result:
            error_code = 0
            error_msg = ""
            session_id = 1

        return Result()


def test_a_failed_reconnect_leaves_the_client_usable(monkeypatch):
    """A reconnect that keeps failing must not strand `client` as `None`.

    `_close_transport_after_failure` nulls `client`, and the retry loop keeps
    going on a reconnect failure. Once the server is back, the next RPC must
    rebuild the client instead of calling a method on `None`.
    """
    from infinity import remote_thrift

    client_module = remote_thrift.client
    state = {"down": False}

    class FlakyService:
        def Connect(self, request):
            class Result:
                error_code = 0
                error_msg = ""
                session_id = 1

            return Result()

        def ListDatabase(self, request):
            if state["down"]:
                raise client_module.TTransportException("server down")
            return "ok"

    service = FlakyService()

    class FakeSocket:
        def __init__(self, host, port):
            pass

        def setTimeout(self, ms):
            pass

    class FakeTransport:
        def __init__(self, sock):
            pass

        def open(self):
            if state["down"]:
                raise client_module.TTransportException("cannot connect")

        def close(self):
            pass

    monkeypatch.setattr(client_module.TSocket, "TSocket", FakeSocket)
    monkeypatch.setattr(client_module.TTransport, "TBufferedTransport", FakeTransport)
    monkeypatch.setattr(
        client_module.TBinaryProtocol, "TBinaryProtocol", lambda transport: object()
    )
    monkeypatch.setattr(
        client_module.InfinityService, "Client", lambda protocol: service
    )

    client = client_module.ThriftInfinityClient(_ADDR, timeout=0.1)
    state["down"] = True
    res = client.list_databases()
    assert res.error_code == client_module.ErrorCode.TOO_MANY_CONNECTIONS
    assert client.client is None, "the failed reconnect must have nulled the client"

    state["down"] = False
    assert client.list_databases() == "ok"
    assert client.client is not None


def test_flush_reports_exhausted_retries(monkeypatch):
    """`flush_data`/`flush_catalog` must not report success for a failed flush.

    `flush` returns `CommonResponse(TOO_MANY_CONNECTIONS)` when its retries run
    out; discarding that made the failure look like a successful flush.
    """
    from infinity import remote_thrift
    from infinity.common import InfinityException

    client_module = remote_thrift.client
    infinity_module = remote_thrift.infinity

    response_cls = client_module.CommonResponse

    class FakeClient:
        def flush(self, request):
            return response_cls(client_module.ErrorCode.TOO_MANY_CONNECTIONS, "down")

    conn = object.__new__(infinity_module.RemoteThriftInfinityConnection)
    conn._client = FakeClient()

    for method in (conn.flush_data, conn.flush_catalog):
        with pytest.raises(InfinityException) as caught:
            method()
        assert caught.value.error_code == client_module.ErrorCode.TOO_MANY_CONNECTIONS

    class OkClient:
        def flush(self, request):
            return response_cls(client_module.ErrorCode.OK, "")

    conn._client = OkClient()
    assert conn.flush_data().error_code == client_module.ErrorCode.OK
    assert conn.flush_catalog().error_code == client_module.ErrorCode.OK
