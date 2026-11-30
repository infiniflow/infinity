import random
import time
from threading import Lock, Thread

from infinity.common import ConflictType
from infinity.connection_pool import ConnectionPool
from infinity.errors import ErrorCode

kRunningTime = 30
kNumThread = 4


class TestInsertDeleteUpdate:
    def test_insert_delete_update_parallel_vec(self, get_infinity_connection_pool):
        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_name = "default_db"
        table_name = "parallel_insert_delete_update_test"
        db_obj = infinity_obj.get_database(db_name)
        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK
        table_obj = db_obj.create_table(
            table_name,
            {"tag": {"type": "int"}, "c1": {"type": "vector,4,float"}},
            ConflictType.Error,
        )
        connection_pool.release_conn(infinity_obj)

        failures = []
        ops = {"insert": 0, "delete": 0, "update": 0, "search": 0}
        lock = Lock()

        threads = []
        end_time = time.time() + kRunningTime
        for i in range(kNumThread):
            threads.append(
                Thread(
                    target=random_exec,
                    args=[connection_pool, end_time, i, failures, ops, lock],
                )
            )
        for i in range(len(threads)):
            threads[i].start()
        for i in range(len(threads)):
            threads[i].join()

        assert not failures, (
            f"{len(failures)} operation(s) failed; first few: {failures[:5]} "
            f"(ops: {ops})"
        )
        empty = [
            name for name in ("insert", "delete", "update", "search") if not ops[name]
        ]
        assert not empty, f"no worker ever ran {empty}"

        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database(db_name)
        table_obj = db_obj.get_table(table_name)
        res, extra_result = table_obj.output(["tag", "c1"]).to_df()
        # The count is not deterministic, but every surviving row came from an
        # insert and still satisfies the column types the table declared.
        assert set(res["tag"].unique()) <= set(range(10)), res["tag"].unique()
        assert all(len(v) == 4 for v in res["c1"]), res["c1"].head()
        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK


def insert(table_obj):
    value = []
    for i in range(100):
        value.append(
            {
                "tag": random.randint(0, 9),
                "c1": [
                    random.random(),
                    random.random(),
                    random.random(),
                    random.random(),
                ],
            }
        )
    return table_obj.insert(value).error_code


def delete(table_obj):
    return table_obj.delete(f"tag = {random.randint(0, 9)}").error_code


def updata(table_obj):
    # `update` takes a dict of assignments, not a list of row dicts.
    return table_obj.update(
        f"tag = {random.randint(0, 9)}", {"tag": 0, "c1": [0.0, 0.0, 0.0, 0.0]}
    ).error_code


def search(table_obj):
    res, extra_result = table_obj.output(["tag", "c1"]).to_df()
    for tag in res["tag"].unique():
        assert tag in range(10), f"a row carries tag={tag}"
    return ErrorCode.OK


def random_exec(
    connection_pool: ConnectionPool, end_time, thread_id, failures, ops, lock
):
    infinity_obj = connection_pool.get_conn()
    db_name = "default_db"
    table_name = "parallel_insert_delete_update_test"
    db_obj = infinity_obj.get_database(db_name)
    table_obj = db_obj.get_table(table_name)

    def record(name, func):
        # A concurrent worker is allowed to see a row it did not write; it is
        # not allowed to get an error code, and it is not allowed to crash the
        # thread (a raised exception would end the worker silently).
        assert name in ops
        try:
            code = func(table_obj)
        except Exception as e:  # noqa: BLE001 - reported, not swallowed
            failures.append(f"thread {thread_id} {name}: {e!r}")
            return
        if code != ErrorCode.OK:
            failures.append(f"thread {thread_id} {name}: error_code={code}")
        with lock:
            ops[name] += 1

    while time.time() < end_time:
        rand_v = random.randint(0, 3)
        if rand_v == 0:
            record("insert", insert)
        elif rand_v == 1:
            record("delete", delete)
        elif rand_v == 2:
            record("update", updata)
        else:
            record("search", search)
    connection_pool.release_conn(infinity_obj)
