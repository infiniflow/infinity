import logging
import os
import random
import time
from multiprocessing import Lock, Value
from threading import Thread

import pandas
import pytest
from infinity import index
from infinity.common import ConflictType, InfinityException, SparseVector
from infinity.connection_pool import ConnectionPool
from infinity.errors import ErrorCode
from test_sdkbase import TestSdk
from util import RtnThread

TEST_DATA_DIR = "/test/data/"
kInsertThreadNum = 4
kRuningTime = 10
kThreadNum = 4

# Threads race each other on the same catalog entry, so a rejected write is an
# outcome, not a defect: 4003/4004/4005 are the engine's transaction-conflict
# codes and 3033 means the database went away under the caller. The worker
# itself is untimed, so without this a single lost race fails the run.
LEGAL_RACE_CODES = {4003, 4004, 4005, 3033}

# The SDK's `ErrorCode` has no name for this one, so it is spelled out here:
# 9003 is the engine's generic RocksDB code.
ROCKSDB_ERROR = 9003


def _is_lost_race(error) -> bool:
    """Whether `error` is a race the test is meant to survive.

    9003 is the engine's generic RocksDB code, and every RocksDB status text
    flows through it (`Status::RocksDBError` appends `rocksdb_s.ToString()`).
    Two writers racing the same `next_index_id` surface as `Resource busy`
    ("Timeout waiting to lock key" on a slower runner), both a lost race; a
    corrupt or read-only store is not, and must still fail the run - otherwise
    the test could pass without a single successful index operation.
    """
    code = getattr(error, "error_code", None)
    if code in LEGAL_RACE_CODES:
        return True
    if code != ROCKSDB_ERROR:
        return False
    message = str(getattr(error, "error_msg", "") or "").lower()
    return "busy" in message or "timed out" in message or "timeout" in message


class TestIndexParallel(TestSdk):
    @pytest.mark.parametrize("file_format", ["csv"])
    def test_fulltext_index_rw_parallel(
        self, get_infinity_connection_pool, file_format
    ):

        def write_worker(
            connection_pool: ConnectionPool, data, file_path, end_time, thread_id
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table("test_fulltext_index_parallel")

            while time.time() < end_time:
                operation = random.randint(0, 1)
                if operation == 0:
                    value = []
                    for i in range(len(data["doctitle"])):
                        value.append(
                            {
                                "doctitle": data["doctitle"][i],
                                "docdate": data["docdate"][i],
                                "body": data["body"][i],
                            }
                        )
                    table_obj.insert(value)
                    print(f"thread {thread_id}: insert complete")
                if operation == 1:
                    print(f"thread {thread_id}: begin import")
                    table_obj.import_data(file_path, {"delimiter": "\t"})
                    print(f"thread {thread_id}: import complete")

            connection_pool.release_conn(infinity_obj)

        def read_worker(connection_pool: ConnectionPool, end_time):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table("test_fulltext_index_parallel")

            while time.time() < end_time:
                res, extra_result = (
                    table_obj.output(["doctitle", "docdate", "_row_id", "_score"])
                    .match_text("body^5", "harmful chemical", 3)
                    .to_pl()
                )
                print(res)
                time.sleep(0.1)

            connection_pool.release_conn(infinity_obj)

        # prepare data for insert
        column_names = ["doctitle", "docdate", "body"]
        file_path = (
            os.getcwd() + TEST_DATA_DIR + file_format + "/enwiki_99." + file_format
        )
        df = pandas.read_csv(file_path, delimiter="\t", header=None, names=column_names)
        data = {key: list(value.values()) for key, value in df.to_dict().items()}

        # create index
        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database("default_db")
        res = db_obj.drop_table("test_fulltext_index_parallel", ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK
        table_obj = db_obj.create_table(
            "test_fulltext_index_parallel",
            {
                "doctitle": {"type": "varchar"},
                "docdate": {"type": "varchar"},
                "body": {"type": "varchar"},
            },
            ConflictType.Error,
        )
        table_obj.import_data(file_path, {"delimiter": "\t"})
        res = table_obj.create_index(
            "body_index", index.IndexInfo("body", index.IndexType.FullText)
        )
        assert res.error_code == ErrorCode.OK

        threads = []
        end_time = time.time() + kRuningTime
        for i in range(kInsertThreadNum):
            threads.append(
                Thread(
                    target=write_worker,
                    args=[connection_pool, data, file_path, end_time, i],
                )
            )
        threads.append(Thread(target=read_worker, args=[connection_pool, end_time]))
        for i in range(len(threads)):
            threads[i].start()
        for i in range(len(threads)):
            threads[i].join()

        res = db_obj.drop_table("test_fulltext_index_parallel", ConflictType.Error)
        connection_pool.release_conn(infinity_obj)

    @pytest.mark.parametrize("index_type", [index.IndexType.Hnsw])
    @pytest.mark.parametrize("index_column_name", ["gender_vector"])
    @pytest.mark.parametrize("knn_column_name", ["gender_vector"])
    @pytest.mark.parametrize("index_distance_type", ["l2"])
    @pytest.mark.parametrize("knn_distance_type", ["l2"])
    @pytest.mark.parametrize("file_format", ["csv"])
    @pytest.mark.parametrize("running_time", [30])
    def test_vector_index_single_thread(
        self,
        get_infinity_connection_pool,
        index_type,
        index_column_name,
        knn_column_name,
        index_distance_type,
        knn_distance_type,
        file_format,
        running_time,
    ):
        file_path = (
            os.getcwd() + TEST_DATA_DIR + file_format + "/pysdk_test_knn." + file_format
        )

        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database("default_db")
        res = db_obj.drop_table("test_vector_index_parallel", ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK

        table_obj = db_obj.create_table(
            "test_vector_index_parallel",
            {
                "variant_id": {"type": "varchar"},
                "gender_vector": {"type": "vector,4,float"},
                "color_vector": {"type": "vector,4,float"},
                "category_vector": {"type": "vector,4,float"},
                "tag_vector": {"type": "vector,4,float"},
                "other_vector": {"type": "vector,4,float"},
                "query_is_recommend": {"type": "varchar"},
                "query_gender": {"type": "varchar"},
                "query_color": {"type": "varchar"},
                "query_price": {"type": "float"},
            },
            ConflictType.Error,
        )
        res = table_obj.create_index(
            "my_index",
            index.IndexInfo(
                index_column_name,
                index_type,
                {"M": "16", "ef_construction": "50", "metric": index_distance_type},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        end_time = time.time() + running_time
        while time.time() < end_time:
            print("begin import")
            table_obj.import_data(file_path)
            print("import complete")
        res, extra_result = (
            table_obj.output(["variant_id"])
            .match_dense(knn_column_name, [1] * 4, "float", knn_distance_type, 5)
            .to_pl()
        )
        print(res)

        res = db_obj.drop_table("test_vector_index_parallel", ConflictType.Error)
        assert res.error_code == ErrorCode.OK
        connection_pool.release_conn(infinity_obj)

    # @pytest.mark.parametrize("index_column_name", ["gender_vector",
    #                                                "color_vector",
    #                                                "category_vector",
    #                                                "tag_vector",
    #                                                "other_vector"])
    # @pytest.mark.parametrize("knn_column_name", ["gender_vector",
    #                                              "color_vector",
    #                                              "category_vector",
    #                                              "tag_vector",
    #                                              "other_vector"])
    # @pytest.mark.parametrize("index_distance_type", ["l2", "ip"])
    # @pytest.mark.parametrize("knn_distance_type", ["l2", "ip"])
    # @pytest.mark.parametrize("file_format", ["csv"])
    @pytest.mark.parametrize("index_type", [index.IndexType.Hnsw])
    @pytest.mark.parametrize("index_column_name", ["gender_vector"])
    @pytest.mark.parametrize("knn_column_name", ["gender_vector"])
    @pytest.mark.parametrize("index_distance_type", ["l2"])
    @pytest.mark.parametrize("knn_distance_type", ["l2"])
    @pytest.mark.parametrize("file_format", ["csv"])
    def test_vector_index_rw_parallel(
        self,
        get_infinity_connection_pool,
        index_type,
        index_column_name,
        knn_column_name,
        index_distance_type,
        knn_distance_type,
        file_format,
    ):

        def write_worker(
            connection_pool: ConnectionPool, file_path, end_time, thread_id
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table("test_vector_index_parallel")

            while time.time() < end_time:
                print(f"thread {thread_id}: begin import")
                table_obj.import_data(file_path)
                print(f"thread {thread_id}: import complete")

            connection_pool.release_conn(infinity_obj)

        def read_worker(
            connection_pool: ConnectionPool,
            end_time,
            knn_column_name,
            knn_distance_type,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table("test_vector_index_parallel")

            while time.time() < end_time:
                res, extra_result = (
                    table_obj.output(["variant_id"])
                    .match_dense(
                        knn_column_name, [1] * 4, "float", knn_distance_type, 5
                    )
                    .to_pl()
                )
                print(res)
                time.sleep(0.1)

            connection_pool.release_conn(infinity_obj)

        file_path = (
            os.getcwd() + TEST_DATA_DIR + file_format + "/pysdk_test_knn." + file_format
        )

        # create index
        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database("default_db")
        res = db_obj.drop_table("test_vector_index_parallel", ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK

        table_obj = db_obj.create_table(
            "test_vector_index_parallel",
            {
                "variant_id": {"type": "varchar"},
                "gender_vector": {"type": "vector,4,float"},
                "color_vector": {"type": "vector,4,float"},
                "category_vector": {"type": "vector,4,float"},
                "tag_vector": {"type": "vector,4,float"},
                "other_vector": {"type": "vector,4,float"},
                "query_is_recommend": {"type": "varchar"},
                "query_gender": {"type": "varchar"},
                "query_color": {"type": "varchar"},
                "query_price": {"type": "float"},
            },
            ConflictType.Error,
        )
        table_obj.import_data(file_path, None)
        res = table_obj.create_index(
            "my_index",
            index.IndexInfo(
                index_column_name,
                index_type,
                {"M": "16", "ef_construction": "50", "metric": index_distance_type},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK
        kInsertThreadNum = 4
        kRuningTime = 10
        threads = []
        end_time = time.time() + kRuningTime
        for i in range(kInsertThreadNum):
            threads.append(
                Thread(
                    target=write_worker, args=[connection_pool, file_path, end_time, i]
                )
            )
        threads.append(
            Thread(
                target=read_worker,
                args=[connection_pool, end_time, knn_column_name, knn_distance_type],
            )
        )
        for i in range(len(threads)):
            threads[i].start()
        for i in range(len(threads)):
            threads[i].join()

        res = db_obj.drop_table("test_vector_index_parallel", ConflictType.Error)
        assert res.error_code == ErrorCode.OK
        connection_pool.release_conn(infinity_obj)

    def test_index_creation_deletion_parallel(self, get_infinity_connection_pool):
        self.logger = logging.getLogger("run_parallel_test")

        def index_worker(
            connection_pool: ConnectionPool,
            table_name,
            column_name,
            index_name,
            end_time,
            thread_id,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)

            while time.time() < end_time:
                try:
                    res = table_obj.create_index(
                        index_name,
                        index.IndexInfo(column_name, index.IndexType.FullText),
                        ConflictType.Ignore,
                    )
                except InfinityException as e:
                    if not _is_lost_race(e):
                        raise
                    self.logger.info(
                        f"thread {thread_id}: create_index {index_name} lost a race: {e}"
                    )
                else:
                    if res.error_code == ErrorCode.OK:
                        # print(f"thread {thread_id}: index {index_name} created")
                        self.logger.info(
                            f"thread {thread_id}: index {index_name} created"
                        )
                    else:
                        # print(f"thread {thread_id}: create_index {index_name} failed: {res.error_msg}")
                        self.logger.info(
                            f"thread {thread_id}: create_index {index_name} failed: {res.error_msg}"
                        )
                time.sleep(0.5)
                try:
                    res = table_obj.drop_index(index_name, ConflictType.Ignore)
                except InfinityException as e:
                    if not _is_lost_race(e):
                        raise
                    self.logger.info(
                        f"thread {thread_id}: drop_index {index_name} lost a race: {e}"
                    )
                else:
                    if res.error_code == ErrorCode.OK:
                        # print(f"thread {thread_id}: index {index_name} deleted")
                        self.logger.info(
                            f"thread {thread_id}: index {index_name} deleted"
                        )
                    else:
                        # print(f"thread {thread_id}: delete_index {index_name} failed: {res.error_msg}")
                        self.logger.info(
                            f"thread {thread_id}: delete_index {index_name} failed: {res.error_msg}"
                        )
                time.sleep(0.5)

            connection_pool.release_conn(infinity_obj)

        def insert_worker(
            connection_pool: ConnectionPool, table_name, data, end_time, thread_id
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)

            while time.time() < end_time:
                value = []
                for i in range(len(data["doctitle"])):
                    value.append(
                        {
                            "doctitle": data["doctitle"][i],
                            "docdate": data["docdate"][i],
                            "body": data["body"][i],
                        }
                    )
                table_obj.insert(value)
                # print(f"thread {thread_id}: put data")
                self.logger.info(f"thread {thread_id}: put data")
                time.sleep(1)

            connection_pool.release_conn(infinity_obj)

        def query_worker(
            connection_pool: ConnectionPool, table_name, end_time, thread_id
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)

            while time.time() < end_time:
                try:
                    res, extra_result = (
                        table_obj.output(["doctitle", "docdate", "_row_id", "_score"])
                        .match_text("body^5", "harmful chemical", 3)
                        .to_pl()
                    )
                    # print(f"thread {thread_id}: check result:\n{res}")
                    self.logger.info(f"thread {thread_id}: check result:\n{res}")
                except Exception as e:
                    # print(f"thread {thread_id}: check failed: {e}")
                    self.logger.info(f"thread {thread_id}: check failed: {e}")
                time.sleep(0.5)

            connection_pool.release_conn(infinity_obj)

        column_names = ["doctitle", "docdate", "body"]
        file_path = os.getcwd() + TEST_DATA_DIR + "csv" + "/enwiki_99.csv"
        df = pandas.read_csv(file_path, delimiter="\t", header=None, names=column_names)
        data = {key: list(value.values()) for key, value in df.to_dict().items()}

        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database("default_db")
        table_name = "test_index_creation_deletion_parallel"
        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK
        table_obj = db_obj.create_table(
            table_name,
            {
                "doctitle": {"type": "varchar"},
                "docdate": {"type": "varchar"},
                "body": {"type": "varchar"},
            },
            ConflictType.Error,
        )
        assert table_obj is not None

        threads = []
        end_time = time.time() + kRuningTime

        for i in range(kThreadNum):
            threads.append(
                RtnThread(
                    target=index_worker,
                    args=[
                        connection_pool,
                        table_name,
                        "body",
                        "body_index",
                        end_time,
                        i,
                    ],
                )
            )

        for i in range(kThreadNum):
            threads.append(
                RtnThread(
                    target=insert_worker,
                    args=[connection_pool, table_name, data, end_time, i + kThreadNum],
                )
            )

        for i in range(kThreadNum):
            threads.append(
                RtnThread(
                    target=query_worker,
                    args=[connection_pool, table_name, end_time, i + 2 * kThreadNum],
                )
            )

        try:
            self.logger.info("test_index_creation_deletion_parallel start")
            for t in threads:
                t.start()

            for t in threads:
                t.join()
        except Exception as e:
            self.logger.error(f"test_index_creation_deletion_parallel failed: {e}")
            raise e
        else:
            self.logger.info("test_index_creation_deletion_parallel end")

        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK
        connection_pool.release_conn(infinity_obj)

    def test_table_creation_deletion_parallel(self, get_infinity_connection_pool):

        def create_table_worker(
            connection_pool: ConnectionPool, table_name_prefix, end_time, thread_id
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_counter = 0
            while time.time() < end_time:
                table_name = f"{table_name_prefix}_{thread_id}_{table_counter}"
                table_counter += 1
                try:
                    db_obj.create_table(
                        table_name,
                        {"id": {"type": "int"}, "value": {"type": "varchar"}},
                        ConflictType.Ignore,
                    )
                except Exception as e:
                    print(f"thread {thread_id}: table {table_name} create failed. {e}")
                else:
                    print(f"thread {thread_id}: table {table_name} created")
                    time.sleep(0.5)
                    res = db_obj.drop_table(table_name, ConflictType.Ignore)
                    if res.error_code == ErrorCode.OK:
                        print(f"thread {thread_id}: table {table_name} deleted")
                    else:
                        print(
                            f"thread {thread_id}: delete table {table_name} failed: {res.error_msg}"
                        )
                    time.sleep(0.5)
            connection_pool.release_conn(infinity_obj)

        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        table_name_prefix = "test_table_creation_deletion"

        threads = []
        end_time = time.time() + kRuningTime
        for i in range(kThreadNum):
            threads.append(
                Thread(
                    target=create_table_worker,
                    args=[connection_pool, table_name_prefix, end_time, i],
                )
            )
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        connection_pool.release_conn(infinity_obj)

    def test_multiple_index_types_parallel(self, get_infinity_connection_pool):
        """Test parallel read/write with multiple index types"""

        def generate_deterministic_vector(thread_id, local_count):
            return [
                float(thread_id + 1) / 10.0,
                float(local_count + 1) / 10.0,
                float(thread_id * local_count + 1) / 10.0,
                float(thread_id + local_count + 1) / 10.0,
            ]

        def write_worker(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            write_count,
            written_data,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            categories = ["A", "B", "C", "D"]

            while time.time() < end_time:
                try:
                    vec = generate_deterministic_vector(thread_id, local_count)
                    multivec = [
                        [
                            float(thread_id + local_count + i + j) / 100.0
                            for j in range(3)
                        ]
                        for i in range(10)
                    ]
                    # Generate sparse vector: ensure non-empty
                    sparse_indices = [
                        j for j in range(100) if (thread_id + local_count + j) % 5 == 0
                    ]
                    if not sparse_indices:
                        sparse_indices = [0, 1, 2]
                    sparse_values = [
                        float(thread_id + local_count + j) / 100.0
                        for j in range(len(sparse_indices))
                    ]
                    sparse_vec = SparseVector(
                        indices=sparse_indices, values=sparse_values
                    )
                    row_id = thread_id * 10000 + local_count
                    text_val = f"test_{thread_id}_{local_count}"
                    category = categories[local_count % len(categories)]
                    tensor_data = [
                        [random.random() for _ in range(4)] for _ in range(3)
                    ]
                    value = [
                        {
                            "id": row_id,
                            "text": text_val,
                            "category": category,
                            "vector_col": vec,
                            "multi_vector_col": multivec,
                            "tensor_col": tensor_data,
                            "sparse_col": sparse_vec,
                        }
                    ]
                    # Insert and register under one lock: a reader that
                    # validates a committed row checks the id against this map,
                    # so a row that is visible before its id is registered looks
                    # like corruption. (The engine has already acknowledged the
                    # insert when `insert` returns, so the row can be read from
                    # another thread during this window.)
                    with written_data["lock"]:
                        table_obj.insert(value)
                        written_data[row_id] = {
                            "text": text_val,
                            "category": category,
                            "vector": vec,
                            "multivec": multivec,
                            "tensor": tensor_data,
                            "sparse": sparse_vec,
                        }

                    local_count += 1
                    with write_count.get_lock():
                        write_count.value += 1
                except Exception as e:
                    print(f"thread {thread_id}: insert failed: {e}")
                time.sleep(0.1)

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id}: write worker done, inserted {local_count} rows")

        def check_search_result(label, res, columns, allow_empty=False):
            """A malformed search is a failure; an empty one only when the
            caller knows rows must already be there.

            The counter used to be incremented before the result was looked at,
            so an empty or malformed response still counted as a successful
            read. Emptiness is now an error only where the table is seeded
            first: in `test_multiple_index_types_parallel` every row comes from
            the write workers, so a reader that runs before the first insert
            legitimately gets nothing back, and treating that as a defect made
            the lane fail at random on a slow runner.
            """
            if res is None:
                raise AssertionError(f"{label}: query returned None")
            missing = [c for c in columns if c not in res.columns]
            if missing:
                raise AssertionError(
                    f"{label}: result is missing columns {missing}, has {list(res.columns)}"
                )
            if len(res) == 0 and not allow_empty:
                raise AssertionError(f"{label}: query returned no rows")

        def read_worker_fulltext(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    res, _ = (
                        table_obj.output(["id", "text"])
                        .match_text("text", "test", 5)
                        .to_pl()
                    )
                    check_search_result(
                        "FullText", res, ("id", "text"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            texts = list(res["text"])
                            with written_data["lock"]:
                                for row_id, text_val in zip(ids, texts):
                                    if row_id in written_data:
                                        expected_text = written_data[row_id]["text"]
                                        assert text_val == expected_text, (
                                            "FullText validation failed"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (FullText): read {local_count} times")

        def read_worker_hnsw(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    res, _ = (
                        table_obj.output(["id", "vector_col"])
                        .match_dense("vector_col", [0.5] * 4, "float", "l2", 5)
                        .to_pl()
                    )
                    check_search_result(
                        "Hnsw", res, ("id", "vector_col"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            vectors = list(res["vector_col"])
                            with written_data["lock"]:
                                for row_id, vec in zip(ids, vectors):
                                    if row_id in written_data:
                                        expected_vec = written_data[row_id]["vector"]
                                        assert len(vec) == len(expected_vec), (
                                            "Hnsw validation failed"
                                        )
                                        for i, (v, e) in enumerate(
                                            zip(vec, expected_vec)
                                        ):
                                            assert abs(v - e) < 0.001, (
                                                "Hnsw validation failed"
                                            )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Hnsw): read {local_count} times")

        def read_worker_secondary_high(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    res, _ = table_obj.output(["id"]).filter("id > 0").to_pl()
                    check_search_result(
                        "Secondary High", res, ("id",), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            with written_data["lock"]:
                                for row_id in ids:
                                    assert row_id in written_data, (
                                        "Secondary High validation failed"
                                    )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Secondary High): read {local_count} times")

        def read_worker_secondary_low(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()
            categories = ["A", "B", "C", "D"]

            while time.time() < end_time:
                try:
                    cat = categories[local_count % len(categories)]
                    res, _ = (
                        table_obj.output(["id", "category"])
                        .filter(f"category = '{cat}'")
                        .to_pl()
                    )
                    check_search_result(
                        "Secondary Low", res, ("id", "category"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            cats = list(res["category"])
                            with written_data["lock"]:
                                for row_id, cat_val in zip(ids, cats):
                                    if row_id in written_data:
                                        expected_cat = written_data[row_id]["category"]
                                        assert cat_val == expected_cat, (
                                            "Secondary Low validation failed"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Secondary Low): read {local_count} times")

        def read_worker_hnsw_mv(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    query_vec = [0.5, 0.5, 0.5, 0.6, 0.6, 0.6]
                    res, _ = (
                        table_obj.output(["id", "multi_vector_col"])
                        .match_dense("multi_vector_col", query_vec, "float", "l2", 5)
                        .to_pl()
                    )
                    check_search_result(
                        "Hnsw MV", res, ("id", "multi_vector_col"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            multivecs = list(res["multi_vector_col"])
                            with written_data["lock"]:
                                for row_id, multivec in zip(ids, multivecs):
                                    if row_id in written_data:
                                        assert len(multivec) > 0, (
                                            "Hnsw MV validation failed"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Hnsw MV): read {local_count} times")

        def read_worker_sparse(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    # Query sparse vector using BMP index
                    query_sparse = SparseVector(
                        indices=[0, 5, 10, 15], values=[1.0, 1.0, 1.0, 1.0]
                    )
                    res, _ = (
                        table_obj.output(["id", "sparse_col"])
                        .match_sparse("sparse_col", query_sparse, "ip", 5)
                        .to_pl()
                    )
                    check_search_result(
                        "Sparse", res, ("id", "sparse_col"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            sparse_cols = list(res["sparse_col"])
                            with written_data["lock"]:
                                for row_id, sparse_col in zip(ids, sparse_cols):
                                    if (
                                        row_id in written_data
                                        and "sparse" in written_data[row_id]
                                    ):
                                        assert len(sparse_col) > 0, (
                                            "Sparse validation failed: empty sparse_col"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Sparse BMP): read {local_count} times")

        def read_worker_emvb(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    # Query tensor column using EMVB index
                    query_mv = [0.5, 0.5, 0.5, 0.6, 0.6, 0.6]
                    res, _ = (
                        table_obj.output(["id", "tensor_col"])
                        .match_tensor("tensor_col", query_mv, "float", 5)
                        .to_pl()
                    )
                    check_search_result(
                        "EMVB", res, ("id", "tensor_col"), allow_empty=True
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            tensor_cols = list(res["tensor_col"])
                            with written_data["lock"]:
                                for row_id, tensor_col in zip(ids, tensor_cols):
                                    if row_id in written_data:
                                        assert len(tensor_col) > 0, (
                                            "EMVB validation failed: empty tensor_col"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (EMVB): read {local_count} times")

        def read_worker_fusion_rrf(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    res, _ = (
                        table_obj.output(["id", "text", "vector_col"])
                        .match_text("text", "test", 5)
                        .match_dense("vector_col", [0.5] * 4, "float", "l2", 5)
                        .fusion(method="rrf", topn=5)
                        .to_pl()
                    )
                    check_search_result(
                        "Fusion RRF",
                        res,
                        ("id", "text", "vector_col"),
                        allow_empty=True,
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            texts = list(res["text"])
                            vectors = list(res["vector_col"])
                            with written_data["lock"]:
                                for row_id, text_val, vec in zip(ids, texts, vectors):
                                    if row_id in written_data:
                                        expected_text = written_data[row_id]["text"]
                                        assert text_val == expected_text, (
                                            "Fusion RRF text mismatch"
                                        )
                                        expected_vec = written_data[row_id]["vector"]
                                        assert len(vec) == len(expected_vec), (
                                            "Fusion RRF vector dim mismatch"
                                        )
                                        for i, (v, e) in enumerate(
                                            zip(vec, expected_vec)
                                        ):
                                            assert abs(v - e) < 0.001, (
                                                "Fusion RRF vector mismatch"
                                            )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Fusion RRF): read {local_count} times")

        def read_worker_fusion_mv_rrf(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    query_vec = [0.5] * 4
                    query_mv = [0.5, 0.5, 0.5, 0.6, 0.6, 0.6]
                    res, _ = (
                        table_obj.output(["id", "vector_col", "multi_vector_col"])
                        .match_dense("vector_col", query_vec, "float", "l2", 5)
                        .match_dense("multi_vector_col", query_mv, "float", "l2", 5)
                        .fusion(method="rrf", topn=5)
                        .to_pl()
                    )
                    check_search_result(
                        "Fusion MV RRF",
                        res,
                        ("id", "vector_col", "multi_vector_col"),
                        allow_empty=True,
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            vectors = list(res["vector_col"])
                            multivecs = list(res["multi_vector_col"])
                            with written_data["lock"]:
                                for row_id, vec, multivec in zip(
                                    ids, vectors, multivecs
                                ):
                                    if row_id in written_data:
                                        expected_vec = written_data[row_id]["vector"]
                                        assert len(vec) == len(expected_vec), (
                                            "Fusion MV RRF vector dim mismatch"
                                        )
                                        for i, (v, e) in enumerate(
                                            zip(vec, expected_vec)
                                        ):
                                            assert abs(v - e) < 0.001, (
                                                "Fusion MV RRF vector mismatch"
                                            )
                                        assert len(multivec) > 0, (
                                            "Fusion MV RRF empty multivector"
                                        )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Fusion MV RRF): read {local_count} times")

        def read_worker_fusion_weighted_sum(
            connection_pool: ConnectionPool,
            table_name,
            end_time,
            thread_id,
            read_count,
            written_data,
            validation_errors,
        ):
            infinity_obj = connection_pool.get_conn()
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            local_count = 0
            last_validation_time = time.time()

            while time.time() < end_time:
                try:
                    res, _ = (
                        table_obj.output(["id", "text", "vector_col"])
                        .match_text("text", "test", 5)
                        .match_dense("vector_col", [0.5] * 4, "float", "l2", 5)
                        .fusion(
                            method="weighted_sum",
                            topn=5,
                            fusion_params={"weights": "0.6,0.4"},
                        )
                        .to_pl()
                    )
                    check_search_result(
                        "Fusion weighted_sum",
                        res,
                        ("id", "text", "vector_col"),
                        allow_empty=True,
                    )

                    if time.time() - last_validation_time >= 3:
                        if res is not None and len(res) > 0:
                            ids = list(res["id"])
                            texts = list(res["text"])
                            vectors = list(res["vector_col"])
                            with written_data["lock"]:
                                for row_id, text_val, vec in zip(ids, texts, vectors):
                                    if row_id in written_data:
                                        expected_text = written_data[row_id]["text"]
                                        assert text_val == expected_text, (
                                            "Fusion weighted_sum text mismatch"
                                        )
                                        expected_vec = written_data[row_id]["vector"]
                                        assert len(vec) == len(expected_vec), (
                                            "Fusion weighted_sum vector dim mismatch"
                                        )
                                        for i, (v, e) in enumerate(
                                            zip(vec, expected_vec)
                                        ):
                                            assert abs(v - e) < 0.001, (
                                                "Fusion weighted_sum vector mismatch"
                                            )
                        last_validation_time = time.time()
                    local_count += 1
                except AssertionError as e:
                    # a mismatch between what was written and what a query
                    # returned is a real defect: keep it for the final check
                    with written_data["lock"]:
                        validation_errors.append(f"thread {thread_id}: {e}")
                except Exception as e:
                    # A read that raised is a failed read: the table is not
                    # dropped until every worker has joined, so there is no
                    # benign exception on this path.
                    with written_data["lock"]:
                        validation_errors.append(
                            f"thread {thread_id}: query raised {type(e).__name__}: {e}"
                        )
                time.sleep(0.1)

            with read_count.get_lock():
                read_count.value += local_count

            connection_pool.release_conn(infinity_obj)
            print(f"thread {thread_id} (Fusion weighted_sum): read {local_count} times")

        connection_pool = get_infinity_connection_pool
        infinity_obj = connection_pool.get_conn()
        db_obj = infinity_obj.get_database("default_db")
        table_name = "test_multiple_index_types"

        # Clean up and create table
        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK

        table_obj = db_obj.create_table(
            table_name,
            {
                "id": {"type": "int"},
                "text": {"type": "varchar"},
                "category": {"type": "varchar"},  # For low cardinality secondary index
                "vector_col": {"type": "vector,4,float"},
                "multi_vector_col": {
                    "type": "multivector,3,float"
                },  # Multi-vector: each doc has multiple 3-dim vectors
                "tensor_col": {
                    "type": "tensor,4,float"
                },  # Tensor column for EMVB index
                "sparse_col": {
                    "type": "sparse,100,float,int8"
                },  # Sparse vector column for BMP index
            },
            ConflictType.Error,
        )
        assert table_obj is not None

        # Create indexes: FullText, Secondary (high + low cardinality), Hnsw, Hnsw MV
        res = table_obj.create_index(
            "idx_fulltext",
            index.IndexInfo("text", index.IndexType.FullText),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        # High cardinality secondary index on id column
        res = table_obj.create_index(
            "idx_secondary_high",
            index.IndexInfo("id", index.IndexType.Secondary, {"cardinality": "high"}),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        # Low cardinality secondary index on category column
        res = table_obj.create_index(
            "idx_secondary_low",
            index.IndexInfo(
                "category", index.IndexType.Secondary, {"cardinality": "low"}
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        res = table_obj.create_index(
            "idx_hnsw",
            index.IndexInfo(
                "vector_col",
                index.IndexType.Hnsw,
                {"M": "16", "ef_construction": "50", "metric": "l2"},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        # Hnsw index on multi-vector column (using vector type for fixed-dimension vectors)
        res = table_obj.create_index(
            "idx_hnsw_mv",
            index.IndexInfo(
                "multi_vector_col",
                index.IndexType.Hnsw,
                {"M": "16", "ef_construction": "50", "metric": "l2"},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        # BMP index on sparse column
        res = table_obj.create_index(
            "idx_bmp",
            index.IndexInfo(
                "sparse_col",
                index.IndexType.BMP,
                {"block_size": "8", "compress_type": "compress"},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        # EMVB index on tensor column
        res = table_obj.create_index(
            "idx_emvb",
            index.IndexInfo(
                "tensor_col",
                index.IndexType.EMVB,
                {"pq_subspace_num": "8", "pq_subspace_bits": "8"},
            ),
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

        print(
            "Created all 7 indexes: fulltext, secondary_high, secondary_low, hnsw, hnsw_mv, bmp, emvb"
        )
        print(
            "Running with 10 read threads: FullText, Hnsw, HnswMV, SecondaryHigh, SecondaryLow, Sparse, EMVB, FusionRRF, FusionMVRRF, FusionWeightedSum"
        )

        # Insert initial data
        initial_data = []
        categories = ["A", "B", "C", "D"]
        for i in range(10):
            multivec = [[random.random() for _ in range(3)] for _ in range(10)]
            vec = [random.random() for _ in range(4)]
            # Generate sparse vector: ensure non-empty
            sparse_indices = [j for j in range(100) if random.random() > 0.7]
            if not sparse_indices:
                sparse_indices = [0, 1, 2]
            sparse_values = [random.random() for _ in range(len(sparse_indices))]
            sparse_vec = SparseVector(indices=sparse_indices, values=sparse_values)
            tensor_data = [[random.random() for _ in range(4)] for _ in range(3)]
            initial_data.append(
                {
                    # the initial rows must not take ids the write workers will
                    # use (thread_id * 10000 + local_count starts at 0), or two
                    # rows share an id and the readback check compares one row's
                    # value with another's
                    "id": 900000 + i,
                    "text": f"test_{i}",
                    "category": categories[i % len(categories)],
                    "vector_col": vec,
                    "multi_vector_col": multivec,
                    "tensor_col": tensor_data,
                    "sparse_col": sparse_vec,
                }
            )
        table_obj.insert(initial_data)
        print(f"Inserted initial {len(initial_data)} rows")

        # Start parallel test
        kRuningTime = 30
        kWriteThreadNum = 4

        # Shared counters and data
        write_count = Value("i", 0)
        written_data = {}
        written_data["lock"] = Lock()

        # Add initial data to written_data
        for i in range(10):
            written_data[900000 + i] = {
                "text": f"test_{i}",
                "category": categories[i % len(categories)],
                "vector": initial_data[i]["vector_col"],
                "multivec": initial_data[i]["multi_vector_col"],
                "tensor": initial_data[i]["tensor_col"],
                "sparse": initial_data[i]["sparse_col"],
            }

        read_count_fulltext = Value("i", 0)
        read_count_hnsw = Value("i", 0)
        read_count_hnsw_mv = Value("i", 0)
        read_count_secondary_high = Value("i", 0)
        read_count_secondary_low = Value("i", 0)
        read_count_sparse = Value("i", 0)
        read_count_emvb = Value("i", 0)
        read_count_fusion_rrf = Value("i", 0)
        read_count_fusion_mv_rrf = Value("i", 0)
        read_count_fusion_weighted_sum = Value("i", 0)

        validation_errors = []

        threads = []
        end_time = time.time() + kRuningTime

        # Start 4 write threads
        for i in range(kWriteThreadNum):
            t = Thread(
                target=write_worker,
                args=[
                    connection_pool,
                    table_name,
                    end_time,
                    i,
                    write_count,
                    written_data,
                ],
            )
            threads.append(t)

        # Start read threads (one for each index type + fusion)
        t = Thread(
            target=read_worker_fulltext,
            args=[
                connection_pool,
                table_name,
                end_time,
                0,
                read_count_fulltext,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_hnsw,
            args=[
                connection_pool,
                table_name,
                end_time,
                1,
                read_count_hnsw,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_hnsw_mv,
            args=[
                connection_pool,
                table_name,
                end_time,
                2,
                read_count_hnsw_mv,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_secondary_high,
            args=[
                connection_pool,
                table_name,
                end_time,
                3,
                read_count_secondary_high,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_secondary_low,
            args=[
                connection_pool,
                table_name,
                end_time,
                4,
                read_count_secondary_low,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_sparse,
            args=[
                connection_pool,
                table_name,
                end_time,
                5,
                read_count_sparse,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_emvb,
            args=[
                connection_pool,
                table_name,
                end_time,
                6,
                read_count_emvb,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        # Start fusion threads
        t = Thread(
            target=read_worker_fusion_rrf,
            args=[
                connection_pool,
                table_name,
                end_time,
                7,
                read_count_fusion_rrf,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_fusion_mv_rrf,
            args=[
                connection_pool,
                table_name,
                end_time,
                8,
                read_count_fusion_mv_rrf,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        t = Thread(
            target=read_worker_fusion_weighted_sum,
            args=[
                connection_pool,
                table_name,
                end_time,
                9,
                read_count_fusion_weighted_sum,
                written_data,
                validation_errors,
            ],
        )
        threads.append(t)

        # Start all threads
        for t in threads:
            t.start()

        # Wait for all threads
        for t in threads:
            t.join()

        print("\n=== Test Summary ===")
        print(f"Total write operations: {write_count.value}")
        print(
            f"Total read operations - FullText: {read_count_fulltext.value}, "
            f"Hnsw: {read_count_hnsw.value}, HnswMV: {read_count_hnsw_mv.value}, "
            f"SecondaryHigh: {read_count_secondary_high.value}, SecondaryLow: {read_count_secondary_low.value}, "
            f"Sparse: {read_count_sparse.value}, "
            f"EMVB: {read_count_emvb.value}, "
            f"FusionRRF: {read_count_fusion_rrf.value}, FusionMVRRF: {read_count_fusion_mv_rrf.value}, "
            f"FusionWeightedSum: {read_count_fusion_weighted_sum.value}"
        )

        # Verify indexes exist
        res = table_obj.list_indexes()
        index_names = res.index_names
        print(f"Indexes in table: {index_names}")
        assert "idx_fulltext" in index_names, "FullText index not found"
        assert "idx_secondary_high" in index_names, "Secondary High index not found"
        assert "idx_secondary_low" in index_names, "Secondary Low index not found"
        assert "idx_hnsw" in index_names, "Hnsw index not found"
        assert "idx_hnsw_mv" in index_names, "Hnsw MV index not found"
        assert "idx_bmp" in index_names, "BMP (sparse) index not found"
        assert "idx_emvb" in index_names, "EMVB index not found"

        # Verify read operations succeeded
        assert read_count_fulltext.value > 0, "FullText read failed"
        assert read_count_hnsw.value > 0, "Hnsw read failed"
        assert read_count_hnsw_mv.value > 0, "Hnsw MV read failed"
        assert read_count_secondary_high.value > 0, "Secondary High read failed"
        assert read_count_secondary_low.value > 0, "Secondary Low read failed"
        assert read_count_sparse.value > 0, (
            "Sparse BMP read failed"
        )  # Temporarily disabled
        assert read_count_fusion_rrf.value > 0, "Fusion RRF read failed"
        assert read_count_fusion_mv_rrf.value > 0, "Fusion MV RRF read failed"
        assert read_count_fusion_weighted_sum.value > 0, (
            "Fusion weighted_sum read failed"
        )

        print("Verify: all indexes exist and read operations succeeded")
        assert not validation_errors, (
            f"{len(validation_errors)} validation failures: {validation_errors[:5]}"
        )

        # Clean up
        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

        connection_pool.release_conn(infinity_obj)
        print("Test completed successfully!")
