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

import logging
from threading import Lock

import infinity
from infinity.common import NetworkAddress


class ConnectionPool:
    def __init__(
        self,
        uri=NetworkAddress("127.0.0.1", 23817),
        max_size=16,
        timeout: float | None = None,
    ):
        self.uri_ = uri
        self.max_size_ = max_size
        # Forwarded to every connection this pool creates, including the ones
        # made lazily by get_conn. `None` keeps the historical wait-forever.
        self.timeout_ = timeout
        self.free_pool_ = []
        self.lock_ = Lock()
        # Pre-create the idle connections. A failing connect here propagates
        # (the pool is unusable); whatever was opened so far is not leaked
        # because there is no reference to it yet.
        for i in range(max_size):
            self.free_pool_.append(self._create_conn())

    def __del__(self):
        try:
            self.destroy()
        except Exception:
            pass  # Ignore errors in destructor

    def _create_conn(self):
        """Open a connection and return it; does not touch `free_pool_`.

        Deliberately holds no lock: `get_conn` calls this on the slow path so a
        hung handshake cannot block `release_conn`. `__init__` collects the
        results into `free_pool_` itself.
        """
        return infinity.connect(self.uri_, timeout=self.timeout_)

    def get_conn(self):
        with self.lock_:
            conn = self.free_pool_.pop() if self.free_pool_ else None
        if conn is None:
            # Create the connection outside the lock: a slow or hung handshake
            # must not block release_conn() from returning healthy idle
            # connections, which would stall every other borrower as well.
            # The new connection goes straight to this caller: appending it and
            # popping again would let another borrower take it first (and then
            # this pop would raise IndexError), and `destroy()` could empty the
            # list in between.
            conn = self._create_conn()
        logging.debug("get_conn")
        return conn

    def release_conn(self, conn):
        """
        Note: User is allowed to release a connection not created by ConnectionPool, or not releasing(due to exception or some other reasons) a connection created by ConnectionPool.
        """
        with self.lock_:
            if self.free_pool_.count(conn):
                raise Exception("the connection has been released")
            if len(self.free_pool_) < self.max_size_:
                self.free_pool_.append(conn)
            logging.debug("release_conn")

    def destroy(self):
        # Take the lock so a concurrent get_conn/release_conn cannot append to
        # or pop from the list while it is being cleared. `lock_` may be absent
        # when __init__ failed before creating it (__del__ still runs).
        if not hasattr(self, "free_pool_"):
            return
        if hasattr(self, "lock_"):
            with self.lock_:
                pool = self.free_pool_
                self.free_pool_ = []
        else:
            pool = self.free_pool_
            self.free_pool_ = []
        for conn in pool:
            try:
                conn.disconnect()
            except Exception:
                pass  # Ignore errors when disconnecting
