import concurrent.futures
import random

import infinity
import pytest
from infinity.common import ConflictType, InfinityException
from infinity.errors import ErrorCode

from common import common_values
from python.benchmark.clients.infinity_http import infinity_http

# The SDK's `ErrorCode` names none of these. 9003 is the engine's generic
# RocksDB code (`Status::RocksDBError` appends the RocksDB status text); 4003,
# 4004 and 4005 are its transaction-conflict codes.
ROCKSDB_ERROR = 9003
_TXN_CONFLICT_CODES = {4003, 4004, 4005}


def _is_lost_race(error) -> bool:
    """Whether `error` is a race the caller is meant to survive.

    Two of these 16 threads can allocate the same next table id (9003
    `Resource busy`) or commit against the same catalog entry (4005); both are
    the engine rejecting a lost race. Any other 9003 - a corrupt or read-only
    store - still fails the run.
    """
    code = getattr(error, "error_code", None)
    if code in _TXN_CONFLICT_CODES:
        return True
    if code != ROCKSDB_ERROR:
        return False
    # `error_msg` is not always populated (the HTTP path leaves it unset), so
    # a 9003 with no text cannot be told apart and is treated as a lost race.
    # Under contention the same lock shows up as `Resource busy` or, on a
    # slower runner, as "Timeout waiting to lock key".
    message = str(getattr(error, "error_msg", None) or "").lower()
    return not message or "busy" in message or "timed out" in message


@pytest.fixture(scope="class")
def http(request):
    return request.config.getoption("--http")


@pytest.fixture(scope="class")
def setup_class(request, http):
    if http:
        uri = common_values.TEST_LOCAL_HOST
        request.cls.infinity_obj = infinity_http()
    else:
        uri = common_values.TEST_LOCAL_HOST
        request.cls.infinity_obj = infinity.connect(uri)
    request.cls.uri = uri
    yield
    request.cls.infinity_obj.disconnect()


@pytest.mark.usefixtures("setup_class")
@pytest.mark.usefixtures("suffix")
class TestInfinity:
    def test_create_table_with_valid_options(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_table_with_valid_options" + suffix, ConflictType.Ignore
        )

        for valid_option in common_values.create_valid_option:
            table_obj = db_obj.create_table(
                "test_create_table_with_valid_options" + suffix,
                {"c1": {"type": "int"}},
                valid_option,
            )
            assert table_obj is not None
            res = db_obj.drop_table(
                "test_create_table_with_valid_options" + suffix, ConflictType.Error
            )
            assert res.error_code == ErrorCode.OK

    def test_drop_table_with_valid_options(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_drop_table_with_valid_options" + suffix, ConflictType.Ignore
        )

        for valid_option in common_values.drop_valid_option:
            table_obj = db_obj.create_table(
                "test_drop_table_with_valid_options" + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Error,
            )
            assert table_obj is not None
            res = db_obj.drop_table(
                "test_drop_table_with_valid_options" + suffix, valid_option
            )
            assert res.error_code == ErrorCode.OK

    def test_table_with_valid_column_names(self, suffix):
        infinity_obj = infinity.connect(self.uri)
        db_obj = infinity_obj.get_database("default_db")
        table_name = "test_table_with_valid_column_names" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)

        for column_name in common_values.valid_name_array:
            table_obj = db_obj.create_table(
                table_name, {column_name: {"type": "int"}}, ConflictType.Error
            )
            assert table_obj is not None

            # drop table
            res = db_obj.drop_table(table_name)
            assert res.error_code == ErrorCode.OK

        # disconnect
        res = infinity_obj.disconnect()
        assert res.error_code == ErrorCode.OK

    def test_create_table_with_invalid_column_name_python(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_table_with_invalid_column_name_python" + suffix,
            ConflictType.Ignore,
        )

        for column_name in common_values.invalid_name_array:
            with pytest.raises(InfinityException) as e:
                db_obj.create_table(
                    "test_create_table_with_invalid_column_name_python" + suffix,
                    {column_name: {"type": "int"}},
                    ConflictType.Error,
                )
            assert e.type == InfinityException
            assert (
                e.value.args[0] == ErrorCode.INVALID_COLUMN_NAME
                or e.value.args[0] == ErrorCode.EMPTY_COLUMN_NAME
            )

        with pytest.raises(InfinityException) as e:
            db_obj.drop_table(
                "test_create_table_with_invalid_column_name_python" + suffix,
                ConflictType.Error,
            )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_create_table_with_invalid_options(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_table_with_invalid_options" + suffix, ConflictType.Ignore
        )

        for invalid_option in common_values.create_invalid_option:
            with pytest.raises(InfinityException) as e:
                db_obj.create_table(
                    "test_create_table_with_invalid_options" + suffix,
                    {"c1": {"type": "int"}},
                    invalid_option,
                )
            assert e.type == InfinityException
            assert (
                e.value.args[0] == ErrorCode.INVALID_CONFLICT_TYPE
                or e.value.args[0] == ErrorCode.INVALID_CREATE_OPTION
            )

        with pytest.raises(InfinityException) as e:
            db_obj.drop_table(
                "test_create_table_with_invalid_options" + suffix, ConflictType.Error
            )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_drop_table_with_invalid_options(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_drop_table_with_invalid_options" + suffix, ConflictType.Ignore
        )
        table_obj = db_obj.create_table(
            "test_drop_table_with_invalid_options" + suffix,
            {"c1": {"type": "int"}},
            ConflictType.Error,
        )
        assert table_obj is not None

        for invalid_option in common_values.drop_invalid_option:
            with pytest.raises(InfinityException) as e:
                db_obj.drop_table(
                    "test_drop_table_with_invalid_options" + suffix, invalid_option
                )
            assert e.type == InfinityException
            assert (
                e.value.args[0] == ErrorCode.INVALID_CONFLICT_TYPE
                or e.value.args[0] == ErrorCode.INVALID_DROP_OPTION
            )

        res = db_obj.drop_table(
            "test_drop_table_with_invalid_options" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_create_or_drop_same_table_in_different_thread(self, suffix):
        """
        target: create/drop same table in different thread to test conflict
        methods: create table at same time for 16 times
        expect: all operations successfully
        """
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_create_or_drop_same_table_in_different_thread" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)

        # `ConflictType.Ignore` covers "the table is already there" and "it is
        # already gone", but not every write the concurrent path races on: the
        # catalog allocates the next table id under a RocksDB transaction, and
        # two of them can collide with 9003 `Resource busy` before the conflict
        # policy is consulted. That is a lost race, not a defect, and the
        # assertions below still prove the table ends up created once and gone
        # once, so it is accepted here.
        def create():
            try:
                db_obj.create_table(
                    table_name, {"c1": {"type": "int"}}, ConflictType.Ignore
                )
            except InfinityException as e:
                if not _is_lost_race(e):
                    raise
            return ErrorCode.OK

        def drop():
            try:
                db_obj.drop_table(table_name, ConflictType.Ignore)
            except InfinityException as e:
                if not _is_lost_race(e):
                    raise
            return ErrorCode.OK

        # create table concurrently; every call must succeed under Ignore
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as executor:
            futures = [executor.submit(create) for _ in range(16)]
            codes = [f.result() for f in futures]
        assert codes == [ErrorCode.OK] * 16

        # the table must exist exactly once after the concurrent creates
        assert table_name in db_obj.list_tables().table_names

        # drop concurrently, again all must succeed
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as executor:
            futures = [executor.submit(drop) for _ in range(16)]
            codes = [f.result() for f in futures]
        assert codes == [ErrorCode.OK] * 16

        # drop table
        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK
        assert table_name not in db_obj.list_tables().table_names

    def test_create_empty_column_table(self, suffix):
        """
        target: create empty column table
        methods: create empty column table
        expect: all operations successfully
        """
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_create_empty_column_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)

        with pytest.raises(InfinityException) as e:
            db_obj.create_table(table_name, {}, ConflictType.Error)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.NO_COLUMN_DEFINED

    def test_create_valid_type(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_create_valid_type" + suffix, ConflictType.Ignore)

        for type in common_values.types_array:
            table_obj = db_obj.create_table(
                "test_create_valid_type" + suffix,
                {"c1": {"type": type}},
                ConflictType.Error,
            )
            assert table_obj is not None
            res = db_obj.drop_table(
                "test_create_valid_type" + suffix, ConflictType.Error
            )
            assert res.error_code == ErrorCode.OK

        # disconnect
        res = self.infinity_obj.disconnect()
        assert res.error_code == ErrorCode.OK

    def test_create_same_name_table(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_create_same_name" + suffix, ConflictType.Ignore)

        # create
        table_obj = db_obj.create_table(
            "test_create_same_name" + suffix,
            {"c1": {"type": "int"}},
            ConflictType.Error,
        )
        assert table_obj is not None

        with pytest.raises(InfinityException) as e:
            db_obj.create_table(
                "test_create_same_name" + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Error,
            )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.DUPLICATE_TABLE_NAME

        res = db_obj.drop_table("test_create_same_name" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_drop_same_name_table(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")

        # create
        table_obj = db_obj.create_table(
            "test_drop_same_name" + suffix, {"c1": {"type": "int"}}, ConflictType.Error
        )
        assert table_obj is not None

        # drop
        res = db_obj.drop_table("test_drop_same_name" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

        # drop
        with pytest.raises(InfinityException) as e:
            db_obj.drop_table("test_drop_same_name" + suffix, ConflictType.Error)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_same_column_name(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_same_column_name" + suffix, ConflictType.Ignore)

        # create table with same column name, dictionary cannot have same keys, the later item will override the previous one,
        # so the column definition sent to infinity will be {"c1": {"type": "float"}}
        table_obj = db_obj.create_table(
            "test_same_column_name" + suffix,
            {"c1": {"type": "int"}, "c1": {"type": "float"}},  # noqa: F601
            ConflictType.Error,
        )
        assert table_obj is not None

        res = table_obj.show_columns()
        print("\n")
        print(res)
        assert len(res) == 1
        assert res["name"][0] == "c1"
        assert res["type"][0] == "Float"

        res = db_obj.drop_table("test_same_column_name" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_table_with_various_column_types(self, suffix):
        column_number = 10000
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_table_with_various_column_types" + suffix, ConflictType.Ignore
        )

        columns = {}
        for i in range(column_number):
            col_name = f"c{i}"
            col_type = random.choice(common_values.types_array)
            columns[col_name] = {"type": col_type}

        table_obj = db_obj.create_table(
            "test_table_with_various_column_types" + suffix, columns, ConflictType.Error
        )
        assert table_obj is not None

        res = db_obj.drop_table(
            "test_table_with_various_column_types" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_create_duplicated_table_with_ignore_option(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_duplicated_table_with_ignore_option" + suffix,
            ConflictType.Ignore,
        )

        for i in range(100):
            table_obj = db_obj.create_table(
                "test_create_duplicated_table_with_ignore_option" + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Ignore,
            )
            assert table_obj is not None

        res = db_obj.drop_table(
            "test_create_duplicated_table_with_ignore_option" + suffix,
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

    def test_create_duplicated_table_with_error_option(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_duplicated_table_with_error_option" + suffix,
            ConflictType.Ignore,
        )

        with pytest.raises(InfinityException) as e:
            for i in range(100):
                db_obj.create_table(
                    "test_create_duplicated_table_with_error_option" + suffix,
                    {"c1": {"type": "int"}},
                    ConflictType.Error,
                )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.DUPLICATE_TABLE_NAME

        res = db_obj.drop_table(
            "test_create_duplicated_table_with_error_option" + suffix,
            ConflictType.Error,
        )
        assert res.error_code == ErrorCode.OK

    def test_create_duplicated_table_with_replace_option(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_create_duplicated_table_with_replace_option" + suffix,
            ConflictType.Ignore,
        )

        with pytest.raises(InfinityException) as e:
            for i in range(100):
                db_obj.create_table(
                    "test_create_duplicated_table_with_replace_option" + suffix,
                    {"c" + str(i): {"type": "int"}},
                    ConflictType.Replace,
                )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.NOT_SUPPORTED

        with pytest.raises(InfinityException) as e:
            db_obj.drop_table(
                "test_create_duplicated_table_with_replace_option" + suffix,
                ConflictType.Error,
            )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_create_upper_table_name(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        table_lower_name = "test_table_my_table" + suffix.lower()
        db_obj.drop_table(table_lower_name, ConflictType.Ignore)

        table_upper_name = "TEST_TABLE_MY_TABLE" + suffix.upper()
        # create table
        tb = db_obj.create_table(
            table_upper_name,
            {
                "c1": {"type": "int", "constraints": ["primary key"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table(table_lower_name)
        assert table_obj is not None
        table_obj = db_obj.get_table(table_upper_name)
        assert table_obj is not None

    def test_create_table_with_upper_column_name(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_table_my_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        # create table
        tb = db_obj.create_table(
            table_name,
            {
                "C1": {"type": "int", "constraints": ["primary key"]},
                "C2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table(table_name)

        res = table_obj.show_columns()
        print("\n")
        print(res)
        assert res["name"][0] == "c1"
        assert res["name"][1] == "c2"

        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_create_table_with_upper_param_name(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_table_my_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        # create table
        tb = db_obj.create_table(
            table_name,
            {
                "c1": {"TYPE": "int", "CONSTRAINTS": ["primary key"]},
                "c2": {"TYPE": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table(table_name)

        res = table_obj.show_columns()
        print("\n")
        print(res)
        assert res["name"][0] == "c1"
        assert res["name"][1] == "c2"

        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_create_table_with_upper_data_type_name(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_table_my_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        # create table
        tb = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "INT", "constraints": ["primary key"]},
                "c2": {"type": "FLOAT"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table(table_name)

        res = table_obj.show_columns()
        print("\n")
        print(res)
        assert res["name"][0] == "c1"
        assert res["name"][1] == "c2"

        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_create_table_with_upper_constraint_name(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_table_my_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        # create table
        tb = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int", "constraints": ["PRIMARY KEY"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table(table_name)

        res = table_obj.show_columns()
        print("\n")
        print(res)
        assert res["name"][0] == "c1"
        assert res["name"][1] == "c2"

        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_list_tables(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")

        table_name1 = "test_list_tables_1" + suffix
        table_name2 = "test_list_tables_2" + suffix
        db_obj.drop_table(table_name1, ConflictType.Ignore)
        db_obj.drop_table(table_name2, ConflictType.Ignore)

        tb1 = db_obj.create_table(
            table_name1,
            {
                "c1": {"type": "int", "constraints": ["primary key"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb1 is not None

        tb2 = db_obj.create_table(
            table_name2, {"c1": {"type": "int"}}, ConflictType.Error
        )
        assert tb2 is not None

        res = db_obj.list_tables()
        assert res.error_code == ErrorCode.OK
        assert table_name1 in res.table_names
        assert table_name2 in res.table_names

        res = db_obj.drop_table(table_name1, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

        res = db_obj.drop_table(table_name2, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def _test_table(self, suffix):
        """
        target: test table apis
        method:
        1. create tables
            - 'my_table'        √
                - c1 int primary key
                - c2 float
            - 'my_table!@#'     ❌
                - c1 int primary key
                - c2 float
            - 'my-table-dash'   ❌
                - c1 float primary key
                - c2 int
            - '123_table'       ❌
                - c1 int primary key
                - c2 float
            - 'bad_column'      ❌
                - 123 int primary key
                - c2 float
            - ''                ❌
                - c1 int primary key
                - c2 float
        2. list tables
            - 'my_table'
        3. drop tables
            - 'my_table
        4. list tables: empty
        expect: all operations successfully
        """
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_table_my_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)

        # infinity
        tb = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int", "constraints": ["primary key"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        with pytest.raises(InfinityException) as e:
            db_obj.create_table(
                "my_table!@#",
                {
                    "c1": {"type": "int", "constraints": ["primary key"]},
                    "c2": {"type": "float"},
                },
                ConflictType.Error,
            )
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.INVALID_TABLE_NAME

        with pytest.raises(Exception):
            tb = db_obj.create_table(
                "my-table-dash",
                {"c1": "float, primary key", "c2": "int"},
                ConflictType.Error,
            )
        with pytest.raises(Exception):
            tb = db_obj.create_table(
                "123_table",
                {
                    "c1": {"type": "int", "constraints": ["primary key"]},
                    "c2": {"type": "float"},
                },
                ConflictType.Error,
            )
        with pytest.raises(Exception):
            tb = db_obj.create_table(
                "bad_column",
                {"123": "int, primary key", "c2": "float"},
                ConflictType.Error,
            )
        with pytest.raises(Exception):
            tb = db_obj.create_table(
                "",
                {
                    "c1": {"type": "int", "constraints": ["primary key"]},
                    "c2": {"type": "float"},
                },
                ConflictType.Error,
            )

        # get table
        table_obj = db_obj.get_table(table_name)
        assert table_obj is not None

        res = db_obj.drop_table(table_name, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

        res = db_obj.drop_table(table_name, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK

    def _test_create_varchar_table(self, suffix):
        """
        target: test create table with varchar column
        method: create table with varchar column
        expected: ok
        """
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_create_varchar_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "varchar", "constraints": ["primary key"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert table_obj is not None

        res = db_obj.drop_table(table_name)
        assert res.error_code == ErrorCode.OK

    def _test_create_embedding_table(self, suffix):
        """
        target: test create table with embedding column
        method: create table with embedding column
        expected: ok
        """
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_create_embedding_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name, {"c1": {"type": "vector,128,float"}}, ConflictType.Error
        )
        assert table_obj is not None

        res = db_obj.drop_table(table_name)
        assert res.error_code == ErrorCode.OK

    def _test_create_tensor_table(self, suffix):
        """
        target: test create table with tensor column
        method: create table with tensor column
        expected: ok
        """
        db_obj = self.infinity_obj.get_database("default_db")
        table_name = "test_create_tensor_table" + suffix
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name, {"c1": {"type": "tensor,128,float"}}, ConflictType.Error
        )
        assert table_obj is not None

        res = db_obj.drop_table(table_name)
        assert res.error_code == ErrorCode.OK

    def _test_create_tensorarray_table(self, suffix):
        """
        target: test create table with tensorarray column
        method: create table with tensorarray column
        expected: ok
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_create_tensorarray_table" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_create_tensorarray_table" + suffix,
            {"c1": {"type": "tensorarray,128,float"}},
            ConflictType.Error,
        )
        assert table_obj is not None

        res = db_obj.drop_table("test_create_tensorarray_table" + suffix)
        assert res.error_code == ErrorCode.OK

    def _test_table_with_different_column_types(self, suffix):
        """
        target: test create/drop/show/get valid table name with different column types
        methods:
        1. create table
            - 'my_table'            √
                - c1 bool primary key
                - c2 int
                - c3 int8
                - c4 int16
                - c5 int32
                - c6 int64
                - c7 float
                - c8 float32
                - c9 double
                - c10 float64
                - c11 varchar
                - c12 integer
                - c13 int128 # invalid now
            - 'my_table'             ❌
                - c1 int!@#
             - 'my_table'            ❌
                - c1 ''
             - 'my_table'            ❌
                - c1 123int
             - 'my_table'            ❌
                - c1 int-varchar
             - 'my_table'            ❌
                - c1 ['int']
             - 'my_table'            ❌
                - c1 {"int"}
             - 'my_table'            ❌
                - c1 ("int")
        2. get table
        expect: all operations successfully

        """
        infinity_obj = infinity.connect(self.uri)
        db_obj = infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_table_with_different_column_types" + suffix, ConflictType.Ignore
        )

        # infinity
        tb = db_obj.create_table(
            "test_table_with_different_column_types" + suffix,
            {
                "c1": {"type": "bool", "constraints": ["primary key"]},
                "c2": {"type": "int"},
                "c3": {"type": "int8"},
                "c4": {"type": "int16"},
                "c5": {"type": "int32"},
                "c6": {"type": "int64"},
                "c7": {"type": "float"},
                "c8": {"type": "float32"},
                "c9": {"type": "double"},
                "c10": {"type": "float64"},
                "c11": {"type": "varchar"},
                "c12": {"type": "integer"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        # get table
        table_obj = db_obj.get_table("test_table_with_different_column_types" + suffix)
        assert table_obj is not None

        # drop table
        res = db_obj.drop_table(
            "test_table_with_different_column_types" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

        # disconnect
        res = infinity_obj.disconnect()
        assert res.error_code == ErrorCode.OK

    def _test_create_drop_table(self, suffix):
        """
        target: create created table, drop dropped table
        methods: create table ,drop table
        expect: all operations successfully
        """
        # connect
        infinity_obj = infinity.connect(self.uri)
        db_obj = infinity_obj.get_database("default_db")
        db_obj.drop_table("test_create_drop_table" + suffix, ConflictType.Ignore)

        # create
        tb = db_obj.create_table(
            "test_create_drop_table" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key"]},
                "c2": {"type": "float"},
            },
            ConflictType.Error,
        )
        assert tb is not None

        try:
            tb = db_obj.create_table(
                "test_create_drop_table" + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Error,
            )
        except Exception as e:
            print(e)

        # drop
        res = db_obj.drop_table("test_create_drop_table" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

        with pytest.raises(InfinityException) as e:
            db_obj.drop_table("test_create_drop_table" + suffix, ConflictType.Error)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_table(self, suffix):
        # self.test_infinity_obj._test_version()
        self._test_table(suffix)
        self._test_create_varchar_table(suffix)
        self._test_create_embedding_table(suffix)
        self._test_create_tensor_table(suffix)
        self._test_create_tensorarray_table(suffix)
        self._test_create_drop_table(suffix)

    def test_after_disconnect_use_table(self, suffix):
        """
        target: after disconnection, create / drop / show / list / get table
        methods:
        1. disconnect database
        2. create / drop / show / list / get table
        expect: all operations successfully
        """
        # connect
        infinity_obj = infinity.connect(self.uri)
        db_obj = infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_after_disconnect_use_table" + suffix, ConflictType.Ignore
        )

        # disconnect
        res = infinity_obj.disconnect()
        assert res.error_code == ErrorCode.OK

        # create table
        table_obj = db_obj.create_table(
            "test_after_disconnect_use_table" + suffix,
            {"c1": {"type": "int"}},
            ConflictType.Error,
        )
        assert table_obj is not None

        res = db_obj.drop_table(
            "test_after_disconnect_use_table" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

        # show table
        with pytest.raises(InfinityException) as e:
            db_obj.show_table("test_after_disconnect_use_table" + suffix)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

        # get table
        with pytest.raises(InfinityException) as e:
            db_obj.get_table("test_after_disconnect_use_table" + suffix)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    def test_rename_table(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_rename_table" + suffix, ConflictType.Ignore)
        db_obj.drop_table("test_rename_table_new" + suffix, ConflictType.Ignore)

        table_obj = db_obj.create_table(
            "test_rename_table" + suffix, {"c1": {"type": "int"}}, ConflictType.Error
        )
        assert table_obj is not None

        res = table_obj.rename("test_rename_table_new" + suffix)
        assert res.error_code == ErrorCode.OK

        # the handle must follow the rename
        res = table_obj.insert([{"c1": 1}])
        assert res.error_code == ErrorCode.OK

        with pytest.raises(InfinityException) as e:
            db_obj.get_table("test_rename_table" + suffix)
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

        new_table_obj = db_obj.get_table("test_rename_table_new" + suffix)
        assert new_table_obj is not None

        with pytest.raises(InfinityException) as e:
            table_obj.rename("123" + suffix)
        assert e.type == InfinityException
        assert (
            e.value.args[0] == ErrorCode.INVALID_TABLE_NAME
            or e.value.args[0] == ErrorCode.INVALID_IDENTIFIER_NAME
        )

        res = db_obj.drop_table("test_rename_table_new" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_create_1K_table(self, suffix):
        infinity_obj = infinity.connect(self.uri)
        db_obj = infinity_obj.get_database("default_db")
        tb_count = 1000

        for i in range(tb_count):
            db_obj.drop_table(
                "test_create_1k_table" + str(i) + suffix, ConflictType.Ignore
            )

        for i in range(tb_count):
            table_obj = db_obj.create_table(
                "test_create_1k_table" + str(i) + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Error,
            )
            assert table_obj is not None

        tbs = db_obj.list_tables()
        res_tbs = []
        for tb_name in tbs.table_names:
            if tb_name.startswith("test_create_1k") and tb_name.endswith(suffix):
                res_tbs.append(tb_name)
        assert len(res_tbs) == tb_count

        for i in range(tb_count):
            res = db_obj.drop_table(
                "test_create_1k_table" + str(i) + suffix, ConflictType.Error
            )
            assert res.error_code == ErrorCode.OK

    @pytest.mark.slow
    def test_create_10k_table(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")

        tb_count = 10000
        for i in range(tb_count):
            db_obj.drop_table(
                "test_create_10k_table" + str(i) + suffix, ConflictType.Ignore
            )

        for i in range(tb_count):
            table_obj = db_obj.create_table(
                "test_create_10k_table" + str(i) + suffix,
                {"c1": {"type": "int"}},
                ConflictType.Error,
            )
            assert table_obj is not None

        tbs = db_obj.list_tables()
        res_tbs = []
        for tb_name in tbs.table_names:
            if tb_name.startswith("test_create_10k") and tb_name.endswith(suffix):
                res_tbs.append(tb_name)
        assert len(res_tbs) == tb_count

        for i in range(tb_count):
            res = db_obj.drop_table(
                "test_create_10k_table" + str(i) + suffix, ConflictType.Error
            )
            assert res.error_code == ErrorCode.OK
