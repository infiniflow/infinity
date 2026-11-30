import pathlib
import time

import pandas as pd
import pytest
from infinity import index
from infinity.common import ConflictType
from infinity.errors import ErrorCode
from infinity_runner import InfinityRunner, infinity_runner_decorator_factory

from common import common_values


class TestAlter:
    @pytest.mark.ubsan
    def test_alter_simple(self, infinity_runner: InfinityRunner):
        table_name = "test_alter1"
        config = "test/data/config/restart_test/test_alter/1.toml"

        infinity_runner.clear()
        uri = common_values.TEST_LOCAL_HOST

        decorator = infinity_runner_decorator_factory(config, uri, infinity_runner)

        @decorator
        def part1(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")
            db_obj.drop_table(table_name, ConflictType.Ignore)
            table_obj = db_obj.create_table(
                table_name,
                {
                    "c1": {"type": "int"},
                    "c2": {"type": "int"},
                    "c3": {"type": "varchar"},
                },
            )
            res = table_obj.create_index(
                "index1", index.IndexInfo("c3", index.IndexType.FullText)
            )
            assert res.error_code == ErrorCode.OK

            table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])

            res = table_obj.add_columns(
                {"c4": {"type": "varchar", "default": "default"}}
            )
            assert res.error_code == ErrorCode.OK

            res = table_obj.drop_columns(["c2"])
            assert res.error_code == ErrorCode.OK

            table_obj.insert([{"c1": 2, "c3": "test", "c4": "test2"}])

        @decorator
        def part2(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)

            res, extra_result = table_obj.output(["*"]).to_df()
            pd.testing.assert_frame_equal(
                res,
                pd.DataFrame(
                    {
                        "c1": [1, 2],
                        "c3": ["test", "test"],
                        "c4": ["default", "test2"],
                    }
                ).astype(
                    {
                        "c1": "Int32",
                        "c3": "string",
                        "c4": "string",
                    }
                ),
            )

            db_obj.drop_table(table_name)

        part1()
        part2()

    @pytest.mark.ubsan
    @pytest.mark.parametrize(
        "flush, flush_mid",
        [
            (False, False),
            (True, False),
            (True, True),
        ],
    )
    def test_alter_complex(
        self, infinity_runner: InfinityRunner, flush: bool, flush_mid: bool
    ):
        config = "test/data/config/restart_test/test_alter/1.toml"
        table_name = "test_alter2"

        infinity_runner.clear()
        uri = common_values.TEST_LOCAL_HOST

        decorator = infinity_runner_decorator_factory(config, uri, infinity_runner)

        @decorator
        def part1(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")
            db_obj.drop_table(table_name, ConflictType.Ignore)
            table_obj = db_obj.create_table(
                table_name,
                {
                    "c1": {"type": "int"},
                    "c2": {"type": "int"},
                    "c3": {"type": "varchar"},
                },
            )
            res = table_obj.create_index(
                "index1", index.IndexInfo("c3", index.IndexType.FullText)
            )
            assert res.error_code == ErrorCode.OK

            table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])

            if flush and flush_mid:
                infinity_obj.flush_data()

            res = table_obj.add_columns({"c4": {"type": "varchar", "default": "tttt"}})
            assert res.error_code == ErrorCode.OK

            res = table_obj.drop_columns(["c2"])
            assert res.error_code == ErrorCode.OK

            res = table_obj.add_columns({"c2": {"type": "float", "default": 0.0}})
            assert res.error_code == ErrorCode.OK

            table_obj.insert([{"c1": 2, "c3": "test2", "c4": "tttt2", "c2": 1.0}])

            res = table_obj.add_columns({"c5": {"type": "int", "default": 0}})
            assert res.error_code == ErrorCode.OK

            if flush:
                infinity_obj.flush_data()

        @decorator
        def part2(infinity_obj):
            time.sleep(1)  # wait some time or match_text is not available

            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            res, extra_result = table_obj.output(["*"]).to_df()
            pd.testing.assert_frame_equal(
                res,
                pd.DataFrame(
                    {
                        "c1": [1, 2],
                        "c3": ["test", "test2"],
                        "c4": ["tttt", "tttt2"],
                        "c2": [0.0, 1.0],
                        "c5": [0, 0],
                    }
                ).astype(
                    {
                        "c1": "Int32",
                        "c3": "string",
                        "c4": "string",
                        "c2": "Float32",
                        "c5": "Int32",
                    }
                ),
            )

            infinity_obj.cleanup()

            dropped_column_dirs = pathlib.Path("/var/infinity/data").rglob("1.col")
            assert len(list(dropped_column_dirs)) == 0

            res = table_obj.list_indexes()
            assert len(res.index_names) == 1

            data, _, _ = table_obj.output(["*"]).to_result()
            assert len(data) == 5
            assert len(data["c1"]) == 2

            data_dict, _, _ = (
                table_obj.output(["c1"])
                .match_text(fields="c3", matching_text="test", topn=1)
                .to_result()
            )
            assert data_dict == {"c1": [1]}

            db_obj.drop_table(table_name)

        part1()
        part2()

    @pytest.mark.ubsan
    def test_alter_cleanup_simple(self, infinity_runner: InfinityRunner):
        table_name = "test_alter3"
        config = "test/data/config/restart_test/test_alter/3.toml"

        infinity_runner.clear()
        uri = common_values.TEST_LOCAL_HOST

        decorator = infinity_runner_decorator_factory(config, uri, infinity_runner)

        data_dir = "/var/infinity/data"

        @decorator
        def part1(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")
            db_obj.drop_table(table_name, ConflictType.Ignore)

            table_obj = db_obj.create_table(
                table_name,
                {
                    "c1": {"type": "int"},
                    "c2": {"type": "int"},
                    "c3": {"type": "varchar"},
                },
            )
            table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])

            res = table_obj.drop_columns(["c2"])
            assert res.error_code == ErrorCode.OK

            infinity_obj.flush_data()
            infinity_obj.cleanup()

            dropped_column_dirs = pathlib.Path(data_dir).rglob("1.col")
            # find the column file with the column idx = 1
            assert len(list(dropped_column_dirs)) == 0

            # contain "0.col" or "2.col"
            column_dirs = pathlib.Path(data_dir).rglob("[02].col")
            assert len(list(column_dirs)) == 2

            res = table_obj.drop_columns(["c3"])
            assert res.error_code == ErrorCode.OK

        part1()

        @decorator
        def part2(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")

            dropped_column_dirs = pathlib.Path(data_dir).rglob("1.col")
            assert len(list(dropped_column_dirs)) == 0

            db_obj.drop_table(table_name)

        part2()

    @pytest.mark.ubsan
    def test_restart_after_alter_and_checkpoint(self, infinity_runner: InfinityRunner):
        table_name = "test_alter4"
        config = "test/data/config/restart_test/test_alter/1.toml"

        infinity_runner.clear()
        uri = common_values.TEST_LOCAL_HOST
        data_dir = "/var/infinity/data"

        decorator = infinity_runner_decorator_factory(config, uri, infinity_runner)

        @decorator
        def part1(infinity_obj):
            db_obj = infinity_obj.get_database("default_db")
            db_obj.drop_table(table_name, ConflictType.Ignore)
            table_obj = db_obj.create_table(
                table_name,
                {
                    "c1": {"type": "int"},
                    "c2": {"type": "int"},
                    "c3": {"type": "varchar"},
                },
            )
            table_obj.insert([{"c1": 1, "c2": 2, "c3": "test"}])

            res = table_obj.add_columns({"c4": {"type": "varchar", "default": "tttt"}})
            assert res.error_code == ErrorCode.OK
            res = table_obj.drop_columns(["c2"])
            assert res.error_code == ErrorCode.OK

            # `infinity_obj.flush_data()` returns `None` (it discards the
            # response), so the alter calls are the ones whose code matters.
            infinity_obj.flush_data()

            res = table_obj.drop_columns(["c3"])
            assert res.error_code == ErrorCode.OK

            infinity_obj.flush_data()

            # The surviving columns must still be readable before the restart,
            # including the added one that never existed in the original schema.
            rows, _ = table_obj.output(["c1", "c4"]).to_df()
            assert rows["c1"].tolist() == [1], f"{rows}"
            assert rows["c4"].tolist() == ["tttt"], f"{rows}"

        part1()

        @decorator
        def part2(infinity_obj):
            infinity_obj.cleanup()

            dropped_column_dirs = pathlib.Path(data_dir).rglob("1.col")
            assert len(list(dropped_column_dirs)) == 0

            dropped_column_dirs = pathlib.Path(data_dir).rglob("2.col")
            assert len(list(dropped_column_dirs)) == 0

            # Column files reaching zero is not enough: read the table back and
            # confirm the data survived the drop/flush/restart sequence.
            db_obj = infinity_obj.get_database("default_db")
            table_obj = db_obj.get_table(table_name)
            rows, _ = table_obj.output(["c1", "c4"]).to_df()
            assert rows["c1"].tolist() == [1], f"{rows}"
            assert rows["c4"].tolist() == ["tttt"], f"{rows}"
            # the dropped columns must be gone from the schema
            schema = table_obj.show_columns()
            assert schema["name"].to_list() == ["c1", "c4"], schema

        part2()
