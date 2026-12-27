import infinity
import pandas as pd
import pytest
from infinity import index
from infinity.common import ConflictType

from common import common_values
from python.benchmark.clients.infinity_http import infinity_http


class TestInfinity:
    @pytest.fixture(autouse=True)
    def setup_and_teardown(self, http, suffix):
        if http:
            self.uri = common_values.TEST_LOCAL_HOST
            self.infinity_obj = infinity_http()
        else:
            self.uri = common_values.TEST_LOCAL_HOST
            self.infinity_obj = infinity.connect(self.uri)

        self.suffix = suffix
        yield

        res = self.infinity_obj.disconnect()
        assert res.error_code == infinity.ErrorCode.OK

    def test_simple_add_columns(self):
        table_name = "test_add_column" + self.suffix
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int"},
                "c2": {"type": "int"},
            },
        )
        assert table_obj is not None

        res = table_obj.insert([{"c1": 1, "c2": 2}])
        assert res.error_code == infinity.ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": [1], "c2": [2]}).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res = table_obj.add_columns({"c2": {"type": "varchar", "default": "default"}})
        assert res.error_code == infinity.ErrorCode.DUPLICATE_COLUMN_NAME

        res = table_obj.add_columns({"c3": {"type": "varchar"}})
        assert res.error_code == infinity.ErrorCode.OK

        res = table_obj.add_columns({"c4": {"type": "varchar", "default": "default"}})
        assert res.error_code == infinity.ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": [1], "c2": [2], "c3": [None], "c4": ["default"]}
            ).astype({"c1": "Int32", "c2": "Int32", "c3": "string", "c4": "string"}),
        )

        table_obj.insert([{"c1": 2, "c2": 3, "c3": "test"}])

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": [1, 2],
                    "c2": [2, 3],
                    "c3": [None, "test"],
                    "c4": ["default", "default"],
                }
            ).astype({"c1": "Int32", "c2": "Int32", "c3": "string", "c4": "string"}),
        )

        db_obj.drop_table(table_name)

    def test_add_column_not_null(self):
        """
        target: test ALTER TABLE ADD COLUMN with NOT NULL constraint
        method:
        1. Create table with data, add a NOT NULL column with default — succeeds, existing rows get the default value
        2. Add a NOT NULL column without default on a table with data — fails (existing rows would be NULL)
        3. Add a NOT NULL column without default on an empty table — succeeds
        """
        table_name = "test_add_column_not_null" + self.suffix
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(table_name, ConflictType.Ignore)

        # 1. Create table with data
        table_obj = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int"},
                "c2": {"type": "varchar"},
            },
        )
        assert table_obj is not None

        res = table_obj.insert(
            [
                {"c1": 1, "c2": "hello"},
                {"c1": 2, "c2": "world"},
            ]
        )
        assert res.error_code == infinity.ErrorCode.OK

        # 2. Add NOT NULL column with default — succeeds, existing rows get default
        res = table_obj.add_columns(
            {
                "c3": {
                    "type": "varchar",
                    "constraints": ["not null"],
                    "default": "default_val",
                }
            }
        )
        assert res.error_code == infinity.ErrorCode.OK

        res, _ = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res.sort_values("c1").reset_index(drop=True),
            pd.DataFrame(
                {
                    "c1": pd.array([1, 2], dtype="Int32"),
                    "c2": pd.array(["hello", "world"], dtype="string"),
                    "c3": pd.array(["default_val", "default_val"], dtype="string"),
                }
            ),
        )

        # 3. Add NOT NULL column without default on table that has data — fails
        res = table_obj.add_columns(
            {"c4": {"type": "int", "constraints": ["not null"]}}
        )
        assert res.error_code != infinity.ErrorCode.OK

        db_obj.drop_table(table_name)

    def test_simple_drop_columns(self):
        table_name = "test_drop_column" + self.suffix
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int"},
                "c2": {"type": "int"},
                "c3": {"type": "varchar"},
            },
        )
        assert table_obj is not None

        res = table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])
        assert res.error_code == infinity.ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": [1], "c2": [2], "c3": ["test"]}).astype(
                {"c1": "Int32", "c2": "Int32", "c3": "string"}
            ),
        )

        res = table_obj.drop_columns("c4")
        assert res.error_code == infinity.ErrorCode.COLUMN_NOT_EXIST

        res = table_obj.drop_columns("c2")
        assert res.error_code == infinity.ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": [1], "c3": ["test"]}).astype(
                {"c1": "Int32", "c3": "string"}
            ),
        )

        table_obj.insert([{"c1": 2, "c3": "test2"}])

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": [1, 2], "c3": ["test", "test2"]}).astype(
                {"c1": "Int32", "c3": "string"}
            ),
        )

        db_obj.drop_table(table_name)

    def test_insert_after_drop_columns(self):
        table_name = "testing_table" + self.suffix
        db_obj = self.infinity_obj.get_database("default_db")

        db_obj.drop_table(table_name, infinity.common.ConflictType.Ignore)

        table_obj = db_obj.create_table(
            table_name,
            {
                "num": {"type": "integer"},
                "body": {"type": "varchar"},
                "vec": {"type": "vector,4,float"},
            },
        )

        table_obj.add_columns(
            {
                "column_name1": {"type": "integer", "default": 0},
                "column_name2": {"type": "float", "default": 0.0},
                "column_name3": {"type": "varchar", "default": ""},
            }
        )
        table_obj.drop_columns(["column_name1"])
        table_obj.insert(
            [
                {
                    "num": 1,
                    "body": "unnecessary and harmful",
                    "vec": [1.0, 1.2, 0.8, 0.9],
                },
                {
                    "num": 2,
                    "body": "Office for Harmful Blooms",
                    "vec": [4.0, 4.2, 4.3, 4.5],
                },
                {
                    "num": 3,
                    "body": "A Bloom filter is a space-efficient probabilistic data structure, conceived by Burton Howard Bloom in 1970, that is used to test whether an element is a member of a set.",
                    "vec": [4.0, 4.2, 4.3, 4.2],
                },
            ]
        )

        result, extra_result = table_obj.output(["*"]).to_df()
        print(result)
        pd.testing.assert_frame_equal(
            result,
            pd.DataFrame(
                {
                    "num": [1, 2, 3],
                    "body": [
                        "unnecessary and harmful",
                        "Office for Harmful Blooms",
                        "A Bloom filter is a space-efficient probabilistic data structure, conceived by Burton Howard Bloom in 1970, that is used to test whether an element is a member of a set.",
                    ],
                    "vec": [
                        [1.0, 1.2, 0.8, 0.9],
                        [4.0, 4.2, 4.3, 4.5],
                        [4.0, 4.2, 4.3, 4.2],
                    ],
                    "column_name2": [0.0, 0.0, 0.0],
                    "column_name3": ["", "", ""],
                }
            ).astype(
                {
                    "num": "Int32",
                    "body": "string",
                    "vec": object,
                    "column_name2": "Float32",
                    "column_name3": "string",
                }
            ),
        )
        db_obj.drop_table(table_name)
        self.infinity_obj.disconnect()

        print("test done")

    def test_add_drop_column_with_index(self):
        table_name = "test_add_drop_column_with_index" + self.suffix
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table(table_name, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            table_name,
            {
                "c1": {"type": "int"},
                "c2": {"type": "int"},
                "c3": {"type": "varchar"},
            },
        )
        assert table_obj is not None

        res = table_obj.create_index(
            "index1", index.IndexInfo("c3", index.IndexType.FullText)
        )
        assert res.error_code == infinity.ErrorCode.OK

        table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])

        res = table_obj.drop_columns("c3")
        assert res.error_code == infinity.ErrorCode.NOT_SUPPORTED

        res = table_obj.drop_columns("c2")
        assert res.error_code == infinity.ErrorCode.OK

        res = table_obj.add_columns({"c2": {"type": "varchar", "default": "test"}})
        assert res.error_code == infinity.ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": [1], "c3": ["test"], "c2": ["test"]}).astype(
                {"c1": "Int32", "c3": "string", "c2": "string"}
            ),
        )

        table_obj.insert([{"c1": 1, "c2": "t1", "c3": "t2"}])

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": [1, 1], "c3": ["test", "t2"], "c2": ["test", "t1"]}
            ).astype({"c1": "Int32", "c3": "string", "c2": "string"}),
        )

        db_obj.drop_table(table_name)
