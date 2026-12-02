import logging
import random
import time
from threading import Lock, Thread

from infinity import index
from infinity.common import ConflictType, InfinityException
from infinity.connection_pool import ConnectionPool
from infinity.errors import ErrorCode
from infinity.remote_thrift.infinity import RemoteThriftInfinityConnection

kRunningTime = 30
kNumThread = 8

db_names = [
    "dll_parallel_a",
    "dll_parallel_b",
    "dll_parallel_c",
    "dll_parallel_d",
    "dll_parallel_e",
]
table_names = ["vec1", "vec2", "vec3", "fulltext1", "fulltext2", "fulltext3"]
vec_columns = [
    {
        "c1": {"type": "vector,1024,float"},
        "c2": {"type": "vector,512,int"},
        "c3": {"type": "int"},
    },
    {
        "c1": {"type": "vector,512,float"},
        "c2": {"type": "vector,1024,int"},
        "c3": {"type": "float"},
    },
]
fulltext_columns = [
    {
        "doctitle": {"type": "varchar"},
        "docdate": {"type": "varchar"},
        "body": {"type": "varchar"},
    },
    {
        "doctitle": {"type": "varchar"},
        "docdate": {"type": "varchar"},
        "body": {"type": "int"},
    },
]
vec_indexes_on = ["c1", "c2"]
fulltext_indexes_on = ["doctitle", "docdate"]
vector_index_type = [index.IndexType.IVF, index.IndexType.Hnsw]
# `IndexInfo` only accepts a dict of parameters; a list of `InitParameter`
# objects raises INVALID_INDEX_PARAM (3061) at construction time.
# `centroids_count` is not an IVF option the engine accepts (it parses
# `centroids_num_ratio`, `min/max_points_per_centroid` and the storage options),
# so that parameter was rejected with 3014 and swallowed by the old
# `except Exception: pass`.
vector_index_option = [
    {"metric": "l2"},
    {"M": "16", "ef_construction": "50", "metric": "l2"},
]


# Every thread races the others, so "the database I just looked up is gone" and
# "the table I just looked up is gone" are legitimate outcomes. Anything else is
# a defect the chaos test used to swallow.
#
# The two conflict classes are the engine's answer to a lost race, not a bug:
# 4003/4004/4005 come from two threads committing against the same catalog
# entry (this run hits them on `drop_index` contending with itself), and 3033
# is "you dropped the database while I was using it". 9003 is a RocksDB
# `Resource busy` from the catalog's write path under the same contention.
_LEGAL_RACE_CODES = {4003, 4004, 4005, 3033, 9003}
ALLOWED_RACE_CODES = {
    ErrorCode.OK,
    ErrorCode.DB_NOT_EXIST,
    ErrorCode.TABLE_NOT_EXIST,
    ErrorCode.INDEX_NOT_EXIST,
    ErrorCode.DUPLICATE_DATABASE_NAME,
    ErrorCode.DUPLICATE_TABLE_NAME,
    ErrorCode.DUPLICATE_INDEX_NAME,
    *_LEGAL_RACE_CODES,
}


class TestDDLParallel:
    def test_dll_parallel(self, get_infinity_connection_pool):
        self.logger = logging.getLogger("run_parallel_test")

        connection_pool = get_infinity_connection_pool
        self.failures = []
        self.failures_lock = Lock()
        self.ops = {
            "create_db": 0,
            "drop_db": 0,
            "create_table": 0,
            "drop_table": 0,
            "create_index": 0,
            "drop_index": 0,
        }

        threads = []
        end_time = time.time() + kRunningTime
        for i in range(kNumThread):
            threads.append(
                Thread(target=self.random_exec, args=[connection_pool, end_time, i])
            )

        self.logger.info("test_ddl_parallel start")
        for i in range(len(threads)):
            threads[i].start()
        for i in range(len(threads)):
            threads[i].join()
        self.logger.info("test_ddl_parallel end")

        # A worker that raised used to end silently: `Thread.join` does not
        # propagate, and the surrounding try/except only covered `start`.
        assert not self.failures, (
            f"{len(self.failures)} unexpected failure(s), first few: "
            f"{self.failures[:5]}"
        )
        empty = [name for name, n in self.ops.items() if n == 0]
        assert not empty, f"no worker ever ran {empty}"

        infinity_obj = connection_pool.get_conn()
        infinity_obj.get_database("default_db")
        databases = infinity_obj.list_databases().db_names
        for db_name in databases:
            if db_name != "default_db" and db_name.startswith("dll_parallel"):
                infinity_obj.drop_database(db_name, conflict_type=ConflictType.Ignore)
        # Cleanup must actually clean up, or the next run in the same process
        # starts from a different schema.
        leftovers = [
            name
            for name in infinity_obj.list_databases().db_names
            if name.startswith("dll_parallel")
        ]
        assert not leftovers, f"databases left behind: {leftovers}"

    def record(self, kind, func):
        """Run one DDL call and keep anything that is not an expected race."""
        try:
            code = func()
        except InfinityException as e:
            if e.error_code not in ALLOWED_RACE_CODES:
                with self.failures_lock:
                    self.failures.append(f"{kind}: {e.error_code} {e}")
            return
        except Exception as e:
            with self.failures_lock:
                self.failures.append(f"{kind}: {e!r}")
            return
        if code is not None and code not in ALLOWED_RACE_CODES:
            with self.failures_lock:
                self.failures.append(f"{kind}: unexpected error_code {code}")
            return
        with self.failures_lock:
            self.ops[kind] += 1

    def random_exec(self, connection_pool: ConnectionPool, end_time, thread_id):
        infinity_obj = connection_pool.get_conn()
        while time.time() < end_time:
            rand_v = random.randint(0, 99)
            if rand_v < 1:
                self.record("create_db", lambda: self.create_database(infinity_obj))
            elif rand_v < 2:
                self.record("drop_db", lambda: self.drop_database(infinity_obj))
            elif rand_v < 6:
                self.record("create_table", lambda: self.create_table(infinity_obj))
            elif rand_v < 10:
                self.record("drop_table", lambda: self.drop_table(infinity_obj))
            elif rand_v < 55:
                self.record("create_index", lambda: self.create_index(infinity_obj))
            else:
                self.record("drop_index", lambda: self.drop_index(infinity_obj))
            time.sleep(0.2)
        connection_pool.release_conn(infinity_obj)

    def create_database(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        # `create_database` returns the new `RemoteDatabase` (or raises), not a
        # response, so the `.error_code` of a successful call does not exist.
        infinity_obj.create_database(db_name, conflict_type=ConflictType.Ignore)
        return ErrorCode.OK

    def drop_database(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        res = infinity_obj.drop_database(db_name, conflict_type=ConflictType.Ignore)
        return res.error_code

    def create_table(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        table_name = table_names[random.randint(0, len(table_names) - 1)]
        db_obj = infinity_obj.get_database(db_name)
        if table_name[0:3] == "vec":
            column = vec_columns[random.randint(0, len(vec_columns) - 1)]
        else:
            column = fulltext_columns[random.randint(0, len(fulltext_columns) - 1)]
        # Returns the `RemoteTable` (or raises), like `create_database`.
        db_obj.create_table(table_name, column, conflict_type=ConflictType.Ignore)
        return ErrorCode.OK

    def drop_table(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        db_obj = infinity_obj.get_database(db_name)
        exist_tables = db_obj.list_tables().table_names
        if not exist_tables:
            return ErrorCode.OK
        table_name = exist_tables[random.randint(0, len(exist_tables) - 1)]
        return db_obj.drop_table(table_name, ConflictType.Ignore).error_code

    def create_index(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        db_obj = infinity_obj.get_database(db_name)
        exist_tables = db_obj.list_tables().table_names
        if not exist_tables:
            return ErrorCode.OK
        table_name = exist_tables[random.randint(0, len(exist_tables) - 1)]
        table_obj = db_obj.get_table(table_name)
        if table_name[0:3] == "vec":
            # IVF and HNSW accept a float embedding only (the engine rejects
            # int8/uint8 only via the plain-storage check and refuses int
            # outright with 3009), and `vec_columns` declares c2 as
            # `vector,…,int`. Index the columns the table actually allows
            # instead of failing the run on a type the schema never permitted.
            indexable = self._indexable_vector_columns(table_obj)
            if not indexable:
                return ErrorCode.OK
            index_on = indexable[random.randint(0, len(indexable) - 1)]
            choice = random.randint(0, len(vector_index_type) - 1)
            index_type = vector_index_type[choice]
            index_option = vector_index_option[choice]
        else:
            index_on = fulltext_indexes_on[
                random.randint(0, len(fulltext_indexes_on) - 1)
            ]
            index_type = index.IndexType.FullText
            index_option = None
        return table_obj.create_index(
            index_on,
            index.IndexInfo(index_on, index_type, index_option),
            conflict_type=ConflictType.Ignore,
        ).error_code

    @staticmethod
    def _indexable_vector_columns(table_obj):
        """The table's vector columns whose element type IVF/HNSW accept.

        `SHOW COLUMNS` renders the declared type as ``embedding(float,1024)``
        (element type, then dimension) or, for an older spelling,
        ``vector,1024,float``. Both put the element type where this reads it;
        an unreadable schema falls back to the configured candidates.
        """
        accepted = ("float", "float32", "int8", "uint8")
        try:
            columns = table_obj.show_columns()
        except Exception:
            return list(vec_indexes_on)
        declared = dict(zip(columns["name"].to_list(), columns["type"].to_list()))
        out = []
        for column in vec_indexes_on:
            kind = str(declared.get(column, "")).replace(" ", "").lower()
            if "(" in kind:
                inner = kind[kind.find("(") + 1 :].rstrip(")")
                element = inner.split(",")[0]
            else:
                element = kind.split(",")[-1]
            if element in accepted:
                out.append(column)
        return out

    def drop_index(self, infinity_obj: RemoteThriftInfinityConnection):
        db_name = db_names[random.randint(0, len(db_names) - 1)]
        db_obj = infinity_obj.get_database(db_name)
        exist_tables = db_obj.list_tables().table_names
        if not exist_tables:
            return ErrorCode.OK
        table_name = exist_tables[random.randint(0, len(exist_tables) - 1)]
        table_obj = db_obj.get_table(table_name)
        exist_indexes = table_obj.list_indexes().index_names
        if not exist_indexes:
            return ErrorCode.OK
        index_name = exist_indexes[random.randint(0, len(exist_indexes) - 1)]
        return table_obj.drop_index(
            index_name, conflict_type=ConflictType.Ignore
        ).error_code
