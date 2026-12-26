import time

import infinity
import pandas as pd
import pytest
from infinity.common import ConflictType, InfinityException, SparseVector
from infinity.errors import ErrorCode

from common import common_values
from python.benchmark.clients.infinity_http import infinity_http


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
@pytest.mark.ubsan
class TestInfinity:
    # def test_version(self):
    #     self.test_infinity_obj._test_version()
    def test_update(self, suffix):
        """
        target: test table update apis
        method:
        1. create tables
            - 'table_4'
                - c1 int primary key
                - c2 int
                - c3 int
        2. insert
            - (1, 10, 100)
            - (2, 20, 200)
            - (3, 30, 300)
            - (4, 40, 400)
        3. delete
            - update table_4 set c2 = 90, c3 = 900 where c1 = 1
            - after:
                - (1, 90, 900)
                - (2, 20, 200)
                - (3, 30, 300)
                - (4, 40, 400)
            - update table_4 set c2 = 80, c3 = 800
            - after:
                - (1, 80, 800)
                - (2, 80, 800)
                - (3, 80, 800)
                - (4, 80, 800)
        4. drop tables
            - 'table_4'
        expect: all operations successfully
        """
        db_obj = self.infinity_obj.get_database("default_db")

        db_obj.drop_table(
            table_name="test_update" + suffix, conflict_type=ConflictType.Ignore
        )

        # infinity
        table_obj = db_obj.create_table(
            "test_update" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key", "not null"]},
                "c2": {"type": "int"},
                "c3": {"type": "int"},
            },
            ConflictType.Error,
        )
        assert table_obj is not None

        res = table_obj.insert(
            [
                {"c1": 1, "c2": 10, "c3": 100},
                {"c1": 2, "c2": 20, "c3": 200},
                {"c1": 3, "c2": 30, "c3": 300},
                {"c1": 4, "c2": 40, "c3": 400},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res = table_obj.update("c1 = 1", {"c2": 90, "c3": 900})
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": (2, 3, 4, 1), "c2": (20, 30, 40, 90), "c3": (200, 300, 400, 900)}
            ).astype({"c1": "Int32", "c2": "Int32", "c3": "Int32"}),
        )

        with pytest.raises(InfinityException) as e:
            table_obj.update(None, {"c2": 90, "c3": 900})
        assert e.type == InfinityException
        assert (
            e.value.args[0] == ErrorCode.COLUMN_NOT_EXIST
            or e.value.args[0] == ErrorCode.SYNTAX_ERROR
        )

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": (2, 3, 4, 1), "c2": (20, 30, 40, 90), "c3": (200, 300, 400, 900)}
            ).astype({"c1": "Int32", "c2": "Int32", "c3": "Int32"}),
        )

        res = db_obj.drop_table("test_update" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_update_empty_table(self, suffix):

        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_empty_table" + suffix, ConflictType.Ignore)

        tb_obj = db_obj.create_table(
            "test_update_empty_table" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}, "c3": {"type": "int"}},
            ConflictType.Error,
        )
        assert tb_obj is not None

        res = tb_obj.update("c1 = 1", {"c2": 90, "c3": 900})
        assert res.error_code == ErrorCode.OK

        res, extra_result = tb_obj.output(["count(*)"]).to_pl()
        assert res.height == 1 and res.width == 1 and res.item(0, 0) == 0

        res = db_obj.drop_table("test_update_empty_table" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @staticmethod
    def _updated_value(index):
        """A value that differs from ``types_example_array[index]``."""
        import numpy as np

        return [
            2,
            126,
            32766,
            2147483646,
            pow(2, 63) - 2,
            11,
            2.2,
            np.float32(2 / 3),
            np.double(2 / 3),
            np.float64(2 / 3),
            "updated varchar",
            False,
            np.array([-1.0, -2.0, -3.0]),
        ][index]

    def test_update_no_row_is_met_the_condition(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        for i in range(len(common_values.types_array)):
            db_obj.drop_table(
                "test_update_no_row_is_met_the_condition" + str(i) + suffix,
                ConflictType.Ignore,
            )

        for i in range(len(common_values.types_array)):
            tb_obj = db_obj.create_table(
                "test_update_no_row_is_met_the_condition" + str(i) + suffix,
                {
                    "c1": {"type": common_values.types_array[i]},
                    "c2": {"type": common_values.types_array[i]},
                },
                ConflictType.Error,
            )
            tb_obj.insert(
                [
                    {
                        "c1": common_values.types_example_array[i],
                        "c2": common_values.types_example_array[i],
                    }
                ]
            )

            before, _ = tb_obj.output(["*"]).to_df()
            row_ids_before, _ = tb_obj.output(["_row_id"]).to_df()
            assert len(before) == 1

            # no row matches the filter, so the statement succeeds but must not
            # touch the row at all: same value and same row id
            res = tb_obj.update("1=0", {"c2": self._updated_value(i)})
            assert res.error_code == ErrorCode.OK

            after, _ = tb_obj.output(["*"]).to_df()
            row_ids_after, _ = tb_obj.output(["_row_id"]).to_df()
            assert len(after) == 1
            assert after.equals(before)
            assert (
                row_ids_after["ROW_ID"].to_list() == row_ids_before["ROW_ID"].to_list()
            )

        for i in range(len(common_values.types_array)):
            db_obj.drop_table(
                "test_update_no_row_is_met_the_condition" + str(i) + suffix,
                ConflictType.Error,
            )

    def test_update_all_row_is_met_the_condition(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        for i in range(len(common_values.types_array)):
            db_obj.drop_table(
                "test_update_all_row_is_met_the_condition" + str(i) + suffix,
                ConflictType.Ignore,
            )

        for i in range(len(common_values.types_array)):
            tb_obj = db_obj.create_table(
                "test_update_all_row_is_met_the_condition" + str(i) + suffix,
                {
                    "c1": {"type": common_values.types_array[i]},
                    "c2": {"type": common_values.types_array[i]},
                },
                ConflictType.Error,
            )
            tb_obj.insert(
                [
                    {
                        "c1": common_values.types_example_array[i],
                        "c2": common_values.types_example_array[i],
                    }
                ]
            )

            before, _ = tb_obj.output(["*"]).to_df()
            row_ids_before, _ = tb_obj.output(["_row_id"]).to_df()
            assert len(before) == 1

            # A predicate over `c1` itself, so no column literal has to be
            # embedded in SQL text (vector values have no SQL literal). A
            # vector column cannot be compared with itself - the C++ binder
            # rejects `c1 = c1` on an embedding with 3013 - so those rows are
            # selected with `is not null`, which still matches on `c1`.
            column_type = common_values.types_array[i]
            predicate = (
                "c1 is not null" if column_type.startswith("vector") else "c1 = c1"
            )
            new_value = self._updated_value(i)
            res = tb_obj.update(predicate, {"c2": new_value})
            assert res.error_code == ErrorCode.OK, predicate

            after, _ = tb_obj.output(["*"]).to_df()
            row_ids_after, _ = tb_obj.output(["_row_id"]).to_df()
            assert len(after) == 1
            # c1 untouched, c2 rewritten
            assert after["c1"].to_list() == before["c1"].to_list()
            assert after["c2"].to_list() != before["c2"].to_list()
            assert (
                row_ids_after["ROW_ID"].to_list() != row_ids_before["ROW_ID"].to_list()
            )

        for i in range(len(common_values.types_array)):
            db_obj.drop_table(
                "test_update_all_row_is_met_the_condition" + str(i) + suffix,
                ConflictType.Error,
            )

    def test_update_table_with_one_block(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_update_table_with_one_block" + suffix, ConflictType.Ignore
        )
        table_obj = db_obj.create_table(
            "test_update_table_with_one_block" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": 2} for _ in range(8192)]
        table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_pl()
        assert insert_res.height == 8192

        # update
        res = table_obj.update("c1 = 1", {"c2": 20})
        assert res.error_code == ErrorCode.OK
        update_res, extra_result = table_obj.output(["c2"]).to_pl()
        assert update_res.height == 8192
        assert update_res["c2"].to_list() == [20] * 8192

        res = db_obj.drop_table(
            "test_update_table_with_one_block" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_update_table_with_two_blocks(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_update_table_with_two_blocks" + suffix, ConflictType.Ignore
        )
        table_obj = db_obj.create_table(
            "test_update_table_with_two_blocks" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": 2} for _ in range(6000)]
        table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        values = [{"c1": 1, "c2": 2} for _ in range(5000)]
        table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        # update
        table_obj.update("c1 = 1", {"c2": 20})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_update_table_with_two_blocks" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_update_before_delete(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_before_delete" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_before_delete" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": 2} for _ in range(8)]
        table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        # delete
        table_obj.delete("c1 = 1")
        delete_res, extra_result = table_obj.output(["*"]).to_df()
        print(delete_res)

        # update
        table_obj.update("c1 = 1", {"c2": 20})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_update_before_delete" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.slow
    def test_update_inserted_long_before(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_update_inserted_long_before" + suffix, ConflictType.Ignore
        )
        table_obj = db_obj.create_table(
            "test_update_inserted_long_before" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": 2} for _ in range(8)]
        table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        time.sleep(60)

        # update
        table_obj.update("c1 = 1", {"c2": 21})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_update_inserted_long_before" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_update_dropped_table(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_dropped_table" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_dropped_table" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )
        res = db_obj.drop_table(
            "test_update_dropped_table" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

        # update
        with pytest.raises(InfinityException) as e:
            table_obj.update("c1 = 1", {"c2": 21})
        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.TABLE_NOT_EXIST

    @pytest.mark.parametrize("types", ["varchar"])
    @pytest.mark.parametrize("types_example_1", ["hello"])
    @pytest.mark.parametrize("types_example_2", [[1, 2, 3]])
    def test_update_invalid_value_1(
        self, types, types_example_1, types_example_2, suffix
    ):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_invalid_value" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_invalid_value" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": types}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": types_example_1}]
        table_obj.insert(values)

        # update
        table_obj.update("c1 = 1", {"c2": types_example_2})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_update_invalid_value" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize("types", ["int", "float"])
    @pytest.mark.parametrize(
        "types_example",
        [
            1,
            1.333,
            "1",
        ],
    )
    def test_update_new_value(self, types, types_example, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_new_value" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_new_value" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": types}},
            ConflictType.Error,
        )

        # insert
        values = [{"c1": 1, "c2": 2}]
        table_obj.insert(values)

        # update
        table_obj.update("c1 = 1", {"c2": types_example})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table("test_update_new_value" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize("types", ["int", "float"])
    @pytest.mark.parametrize("types_example", [pytest.param([1, 2, 3])])
    def test_update_invalid_value_2(self, types, types_example, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_invalid_value" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_invalid_value" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": types}},
            ConflictType.Error,
        )

        # update
        with pytest.raises(InfinityException) as e:
            table_obj.update("c1 = 1", {"c2": types_example})

        assert e.type == InfinityException
        assert e.value.args[0] == ErrorCode.NOT_SUPPORTED_TYPE_CONVERSION

        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_update_invalid_value" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize(
        "filter_list",
        [
            "c1 > 10",
            "c2 > 1",
            "c1 > 0.1 and c2 < 3.0",
            "c1 > 0.1 and c2 < 1.0",
            "c1 < 0.1 and c2 < 1.0",
            "c1 < 0.1 and c1 > 1.0",
            "c1 = 0",
        ],
    )
    @pytest.mark.parametrize("types_example", [1, 1.333])
    def test_valid_filter_expression(self, filter_list, types_example, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_filter_expression" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_filter_expression" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "float"}},
            ConflictType.Error,
        )

        # insert
        for i in range(10):
            values = [{"c1": i, "c2": 3.0} for _ in range(10)]
            table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        # update
        table_obj.update(filter_list, {"c2": types_example})
        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table("test_filter_expression" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize(
        "filter_list",
        [
            pytest.param("c1"),
            pytest.param("_row_id"),
            pytest.param("*"),
            pytest.param("#@$%@#f"),
            pytest.param("c1 + 0.1 and c2 - 1.0"),
            pytest.param("c1 * 0.1 and c2 / 1.0"),
            pytest.param("c1 > 0.1 %@#$sf c2 < 1.0"),
        ],
    )
    @pytest.mark.parametrize("types_example", [1, 1.333])
    def test_invalid_filter_expression(self, filter_list, types_example, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(
            "test_invalid_filter_expression" + suffix, ConflictType.Ignore
        )
        table_obj = db_obj.create_table(
            "test_invalid_filter_expression" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "float"}},
            ConflictType.Error,
        )

        # insert
        for i in range(10):
            values = [{"c1": i, "c2": 3.0} for _ in range(10)]
            table_obj.insert(values)
        insert_res, extra_result = table_obj.output(["*"]).to_df()
        print(insert_res)

        # update
        with pytest.raises(Exception):
            table_obj.update(filter_list, {"c2": types_example})

        update_res, extra_result = table_obj.output(["*"]).to_df()
        print(update_res)

        res = db_obj.drop_table(
            "test_invalid_filter_expression" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.usefixtures("skip_if_http")
    def test_update_sparse_vector(self, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_sparse_vector" + suffix, ConflictType.Ignore)
        table_instance = db_obj.create_table(
            "test_update_sparse_vector" + suffix,
            {
                "id": {"type": "integer"},
                "name": {"type": "varchar"},
                "content": {"type": "varchar"},
                "content_demo_dense": {"type": "vector,4,float"},
                "content_demo_sparse": {"type": "sparse,100,float,int"},
            },
        )

        table_instance.insert(
            [
                {
                    "id": 1,
                    "name": "good",
                    "content": "new content",
                    "content_demo_dense": [1.1, 1.2, 1.3, 1.4],
                    "content_demo_sparse": SparseVector([1, 2, 3], [1.13, 1.56, 2.78]),
                }
            ]
        )

        res, extra_result = table_instance.output(["*"]).to_pl()
        print(res)

        table_instance.update(
            "id = 1", {"content_demo_sparse": SparseVector([1, 2, 3], [1.1, 1.1, 1.1])}
        )

        res, extra_result = table_instance.output(["*"]).to_pl()
        print(res)

        res = db_obj.drop_table(
            "test_update_sparse_vector" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_update_embedding(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_update_embedding" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_update_embedding" + suffix,
            {"c1": {"type": "vector,3,int"}},
            ConflictType.Error,
        )
        assert table_obj
        res = table_obj.insert([{"c1": [1, 2, 3]}])
        assert res.error_code == ErrorCode.OK
        res = table_obj.insert([{"c1": [4, 5, 6]}])
        assert res.error_code == ErrorCode.OK
        res = table_obj.insert([{"c1": [7, 8, 9]}])
        assert res.error_code == ErrorCode.OK

        res = table_obj.update("1 = 1", {"c1": [10, 20, 30]})
        assert res.error_code == ErrorCode.OK
        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c1": ([10, 20, 30], [10, 20, 30], [10, 20, 30])})
        )

        res = db_obj.drop_table("test_update_embedding" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK
