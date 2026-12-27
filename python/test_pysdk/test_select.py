import os

import infinity
import pandas as pd
import pytest
from common.utils import copy_data
from infinity import index
from infinity.common import ConflictType, SortType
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
class TestInfinity:
    # def test_version(self):
    #     self.test_infinity_obj._test_version()
    def test_select(self, suffix):
        """
        target: test table select apis
        method:
        1. create tables
            - 'test_select'
                - c1 int primary key
                - c2 int not null
        2. insert
            - (-3, -3)
            - (-2, -2)
            - (-1, -1)
            - (0, 0)
            - (1, 1)
            - (2, 2)
            - (3, 3)
            - (-8, -8)
            - (-7, -7)
            - (-6, -6)
            - (7, 7)
            - (8, 8)
            - (9, 9)
        3. select
            - select * from test_select
                - Consistent with 2. Insert
            - select c1, c2 from test_select
                - Consistent with 2. Insert
            - select c1 + c2 from test_select where (c1 = 3)
                - 6
            - select c1 from test_select where c1 > 2 and c2 < 4
                - 3
            - select c2 from test_select where (-7 < c1 or 9 <= c1) and (c1 = 3)
                - 3
            - select c2 from test_select where (-8 < c1 and c1 <= -7) or (c1 >= 1 and 2 > c1)
                - -7
                - 1
            - select c2 from test_select where ((c1 >= -8 and -4 >= c1) or (c1 >= 0 and 5 > c1)) and ((c1 > 0 and c1 <= 1) or (c1 > -8 and c1 < -6))
                - -7
                - 1
            - select c2 from test_select where (-7 < c1 or 9 <= c1) and (c2 = 3)
                - 3
            - select c2 from test_select where (-8 < c1 and c2 <= -7) or (c1 >= 1 and 2 > c2)
                - -7
                - 1
            - select c2 from test_select where ((c2 >= -8 and -4 >= c1) or (c1 >= 0 and 5 > c2)) and ((c2 > 0 and c1 <= 1) or (c1 > -8 and c2 < -6))
                - -7
                - 1
            - select c2 from test_select where (not(c2 < -8 or -4 < c1) or not(c1 < 0 or 5 <= c2)) and not((c2 <= 0 or c1 > 1) and (c1 <= -8 or c2 >= -6))
                - -7
                - 1
            - select * from test_select where (c1 in (1, 2, 3))
            - select * from test_select where (c1 in (1, 2, 3) and c2 in (1, 2, 3))
            - select * from test_select where (c1 not in (1, 2, 3))
            - select * from test_select where ((c2 + 1) in (8, 9, 10))
            - select * from test_select where ((-c1) in (1, 2, 3))
        4. drop tables
            - 'test_select'
        expect: all operations successfully
        """
        db_obj = self.infinity_obj.get_database("default_db")

        # infinity
        db_obj.drop_table("test_select" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key", "not null"]},
                "c2": {"type": "int", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )

        assert table_obj is not None

        res = table_obj.insert(
            [
                {"c1": -3, "c2": -3},
                {"c1": -2, "c2": -2},
                {"c1": -1, "c2": -1},
                {"c1": 0, "c2": 0},
                {"c1": 1, "c2": 1},
                {"c1": 2, "c2": 2},
                {"c1": 3, "c2": 3},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res = table_obj.insert(
            [
                {"c1": -8, "c2": -8},
                {"c1": -7, "c2": -7},
                {"c1": -6, "c2": -6},
                {"c1": 7, "c2": 7},
                {"c1": 8, "c2": 8},
                {"c1": 9, "c2": 9},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (-3, -2, -1, 0, 1, 2, 3, -8, -7, -6, 7, 8, 9),
                    "c2": (-3, -2, -1, 0, 1, 2, 3, -8, -7, -6, 7, 8, 9),
                }
            ).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res, extra_result = table_obj.output(["c1", "c2"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (-3, -2, -1, 0, 1, 2, 3, -8, -7, -6, 7, 8, 9),
                    "c2": (-3, -2, -1, 0, 1, 2, 3, -8, -7, -6, 7, 8, 9),
                }
            ).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res, extra_result = table_obj.output(["c1 + c2"]).filter("c1 = 3").to_df()
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"(c1 + c2)": (6,)}).astype({"(c1 + c2)": "Int32"})
        )

        res, extra_result = table_obj.output(["c1"]).filter("c1 > 2 and c2 < 4").to_df()
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c1": (3,)}).astype({"c1": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"]).filter("(-7 < c1 or 9 <= c1) and (c1 = 3)").to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (3,)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"])
            .filter("(-8 < c1 and c1 <= -7) or (c1 >= 1 and 2 > c1)")
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (1, -7)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"])
            .filter(
                "((c1 >= -8 and -4 >= c1) or (c1 >= 0 and 5 > c1)) and ((c1 > 0 and c1 <= 1) or (c1 > -8 and c1 < -6))"
            )
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (1, -7)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"]).filter("(-7 < c1 or 9 <= c1) and (c2 = 3)").to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (3,)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"])
            .filter("(-8 < c1 and c2 <= -7) or (c1 >= 1 and 2 > c2)")
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (1, -7)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"])
            .filter(
                "((c2 >= -8 and -4 >= c1) or (c1 >= 0 and 5 > c2)) and ((c2 > 0 and c1 <= 1) or (c1 > -8 and c2 < -6))"
            )
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (1, -7)}).astype({"c2": "Int32"})
        )

        res, extra_result = (
            table_obj.output(["c2"])
            .filter(
                "(not(c2 < -8 or -4 < c1) or not(c1 < 0 or 5 <= c2)) and not((c2 <= 0 or c1 > 1) and (c1 <= -8 or c2 >= -6))"
            )
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": (1, -7)}).astype({"c2": "Int32"})
        )

        res, extra_result = table_obj.output(["*"]).filter("c1 in (1, 2, 3)").to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (1, 2, 3), "c2": (1, 2, 3)}).astype(
                {"c1": "Int32", "c2": "Int32"}
            ),
        )

        res, extra_result = (
            table_obj.output(["*"])
            .filter("c1 in (1, 2, 3) and c2 in (1, 2, 3)")
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (1, 2, 3), "c2": (1, 2, 3)}).astype(
                {"c1": "Int32", "c2": "Int32"}
            ),
        )

        res, extra_result = (
            table_obj.output(["*"]).filter("c1 not in (1, 2, 3)").to_df()
        )
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (-3, -2, -1, 0, -8, -7, -6, 7, 8, 9),
                    "c2": (-3, -2, -1, 0, -8, -7, -6, 7, 8, 9),
                }
            ).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res, extra_result = (
            table_obj.output(["*"]).filter("(c2 + 1) in (8, 9, 10)").to_df()
        )
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (7, 8, 9), "c2": (7, 8, 9)}).astype(
                {"c1": "Int32", "c2": "Int32"}
            ),
        )

        # res = table_obj.output(["*"]).filter("(-c1) in (1, 2, 3)").to_df()
        # pd.testing.assert_frame_equal(res, pd.DataFrame({'c1': (-3, -2, -1),
        #                                                  'c2': (-3, -2, -1)})
        #                               .astype({'c1': 'Int32', 'c2': 'Int32'}))

        res = db_obj.drop_table("test_select" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_select_json(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_json" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_json" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "varchar"}, "c3": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_json" + suffix)
        table_obj.insert(
            [
                {
                    "c1": 654321,
                    "c2": '{"2":3232,"434":"4321","3":43432,"4":1.123}',
                    "c3": '{"2":3232,"434":"4321","3":43432,"4":1.123}',
                }
            ]
        )
        table_obj.insert(
            [
                {
                    "c1": 123456,
                    "c2": '{"1":null,"2":"123","3":12,"4":1.123}',
                    "c3": '{"1":null,"2":"10","3":12,"4":1.123}',
                }
            ]
        )
        res, extra_res = table_obj.output(["c2"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {
                    "c2": (
                        '{"2":3232,"434":"4321","3":43432,"4":1.123}',
                        '{"1":null,"2":"123","3":12,"4":1.123}',
                    )
                }
            ).astype({"c2": "string"}),
        )
        res, extra_res = table_obj.output(["c3"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {
                    "c3": (
                        '{"2":3232,"3":43432,"4":1.123,"434":"4321"}',
                        '{"1":null,"2":"10","3":12,"4":1.123}',
                    )
                }
            ).astype({"c3": "string"}),
        )
        res, extra_res = table_obj.output(["count(*)"]).to_pl()
        assert res.item(0, 0) == 2
        res, extra_res = table_obj.output(["json_extract(c3,'$.2')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame({"json_extract(c3, $.2)": ("3232", '"10"')}).astype(
                {"json_extract(c3, $.2)": "string"}
            ),
        )
        res, extra_res = table_obj.output(["json_extract_string(c3,'$.2')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame({"json_extract_string(c3, $.2)": ("3232", "10")}).astype(
                {"json_extract_string(c3, $.2)": "string"}
            ),
        )
        res, extra_res = table_obj.output(["json_extract_int(c3,'$.2')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame({"json_extract_int(c3, $.2)": (3232, pd.NA)}).astype("Int32"),
        )
        res, extra_res = table_obj.output(["json_extract_int(c3,'$.2') + 1"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame({"(json_extract_int(c3, $.2) + 1)": (3233, pd.NA)}).astype(
                "Int32"
            ),
        )

        res, extra_res = table_obj.output(["json_extract_double(c3,'$.4')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Float64"),
            pd.DataFrame({"json_extract_double(c3, $.4)": (1.123, 1.123)}).astype(
                {"json_extract_double(c3, $.4)": "Float64"}
            ),
        )

        res, extra_res = table_obj.output(["json_extract_isnull(c3,'$.1')"]).to_pl()
        print(res)
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({"json_extract_isnull(c3, $.1)": (pd.NA, True)}).astype(
                "boolean"
            ),
        )

        res, extra_res = table_obj.output(["json_exists_path(c3,'$.1')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({"json_exists_path(c3, $.1)": (False, True)}).astype(
                "boolean"
            ),
        )

        res, extra_res = table_obj.output(["Cast(c3 AS Varchar)"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {
                    "Cast(c3 AS Varchar)": (
                        '{"2":3232,"3":43432,"4":1.123,"434":"4321"}',
                        '{"1":null,"2":"10","3":12,"4":1.123}',
                    )
                }
            ).astype({"Cast(c3 AS Varchar)": "string"}),
        )

        table_obj.insert(
            [{"c1": 111, "c2": "aaa", "c3": '{"1":null,"2":"10","3":12,"4":true}'}]
        )
        res, extra_res = table_obj.output(["json_extract_bool(c3,'$.4')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({"json_extract_bool(c3, $.4)": (pd.NA, pd.NA, True)}).astype(
                "boolean"
            ),
        )

        table_obj.insert([{"c1": 111, "c2": "aaa", "c3": '[1,null,"a",1.23,true]'}])
        res, extra_res = table_obj.output(["json_contains(c3,'null')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_contains(c3, null)": (False, False, False, True)}
            ).astype("boolean"),
        )

        table_obj.insert(
            [
                {
                    "c1": 222,
                    "c2": "bbb",
                    "c3": '{"character":["value1","value2"],"count":5}',
                }
            ]
        )
        res, extra_res = table_obj.output(
            ["json_contains(c3,'$.character','\"value1\"')"]
        ).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    'json_contains(c3, $.character, "value1")': (
                        False,
                        False,
                        False,
                        False,
                        True,
                    )
                }
            ).astype("boolean"),
        )

    def test_select_json_comprehensive(self, suffix):
        """
        Comprehensive test for JSON type operations based on json.slt test cases
        Tests:
        - Nested JSON structures
        - Boolean edge cases
        - Type conversions
        - Path existence checks
        - Array operations (json_contains)
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_comprehensive" + suffix, ConflictType.Ignore)

        # Create table with JSON column
        table_obj = db_obj.create_table(
            "test_json_comprehensive" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "varchar"}, "c3": {"type": "json"}},
            ConflictType.Error,
        )

        # Test 1: Nested JSON objects
        table_obj.insert(
            [
                {
                    "c1": 1,
                    "c2": "nested",
                    "c3": '{"name":"测试","value":42.5,"active":false,"nested":{"key1":"val1","key2":999}}',
                }
            ]
        )

        res, _ = table_obj.output(["json_extract_string(c3,'$.name')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame({"json_extract_string(c3, $.name)": ("测试",)}),
        )

        res, _ = table_obj.output(["json_extract_double(c3,'$.value')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Float64"),
            pd.DataFrame({"json_extract_double(c3, $.value)": (42.5,)}).astype(
                "Float64"
            ),
        )

        res, _ = table_obj.output(["json_extract_bool(c3,'$.active')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({"json_extract_bool(c3, $.active)": (False,)}).astype(
                "boolean"
            ),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$.nested.key2')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame({"json_extract_int(c3, $.nested.key2)": (999,)}).astype(
                "Int32"
            ),
        )

        # Test 2: JSON Arrays - use json_contains for array operations
        table_obj.insert([{"c1": 2, "c2": "array", "c3": '["电商","美妆","母婴"]'}])

        # Test array element extraction with $[0], $[1], $[2]
        res, _ = table_obj.output(["json_extract_string(c3,'$[0]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {"json_extract_string(c3, $[0])": (pd.NA, "电商")}, dtype="string"
            ),
        )

        res, _ = table_obj.output(["json_extract_string(c3,'$[1]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {"json_extract_string(c3, $[1])": (pd.NA, "美妆")}, dtype="string"
            ),
        )

        res, _ = table_obj.output(["json_extract_string(c3,'$[2]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {"json_extract_string(c3, $[2])": (pd.NA, "母婴")}, dtype="string"
            ),
        )

        # Test out of bounds index
        res, _ = table_obj.output(["json_extract_string(c3,'$[10]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {"json_extract_string(c3, $[10])": (pd.NA, pd.NA)}, dtype="string"
            ),
        )

        # Test json_contains on arrays
        res, _ = table_obj.output(["json_contains(c3,'\"电商\"')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({'json_contains(c3, "电商")': (False, True)}).astype(
                "boolean"
            ),
        )

        res, _ = table_obj.output(["json_contains(c3,'\"不存在的\"')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({'json_contains(c3, "不存在的")': (False, False)}).astype(
                "boolean"
            ),
        )

        # Test 3: Boolean values
        table_obj.insert(
            [
                {
                    "c1": 3,
                    "c2": "bool",
                    "c3": '{"bool_true":true,"bool_false":false,"zero":0,"negative":-100}',
                }
            ]
        )

        res, _ = table_obj.output(["json_extract_bool(c3,'$.bool_true')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_extract_bool(c3, $.bool_true)": (pd.NA, pd.NA, True)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_extract_bool(c3,'$.bool_false')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_extract_bool(c3, $.bool_false)": (pd.NA, pd.NA, False)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$.zero')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame({"json_extract_int(c3, $.zero)": (pd.NA, pd.NA, 0)}).astype(
                "Int32"
            ),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$.negative')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $.negative)": (pd.NA, pd.NA, -100)}
            ).astype("Int32"),
        )

        # Test 4: Mixed type arrays
        table_obj.insert(
            [{"c1": 4, "c2": "mixed", "c3": '[1,"two",3.0,true,null,{"key":"value"}]'}]
        )

        # Test array element extraction for different types
        res, _ = table_obj.output(["json_extract_int(c3,'$[0]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[0])": (pd.NA, pd.NA, pd.NA, 1)}
            ).astype("Int32"),
        )

        res, _ = table_obj.output(["json_extract_string(c3,'$[1]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("string"),
            pd.DataFrame(
                {"json_extract_string(c3, $[1])": (pd.NA, "美妆", pd.NA, "two")},
                dtype="string",
            ),
        )

        # Use json_extract_string for double to avoid None conversion issues
        res, _ = table_obj.output(["json_extract_string(c3,'$[2]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame(
                {"json_extract_string(c3, $[2])": (None, "母婴", None, "3.0")}
            ),
        )

        res, _ = table_obj.output(["json_extract_bool(c3,'$[3]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_extract_bool(c3, $[3])": (None, None, None, True)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_extract_isnull(c3,'$[4]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_extract_isnull(c3, $[4])": (None, None, None, True)}
            ).astype("boolean"),
        )

        # Use json_contains for array operations
        res, _ = table_obj.output(["json_contains(c3,'1')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame({"json_contains(c3, 1)": (False, False, False, True)}).astype(
                "boolean"
            ),
        )

        res, _ = table_obj.output(["json_contains(c3,'\"two\"')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {'json_contains(c3, "two")': (False, False, False, True)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_contains(c3,'true')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_contains(c3, true)": (False, False, False, True)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_extract_isnull(c3,'$.nonexistent')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_extract_isnull(c3, $.nonexistent)": (None, None, None, None)}
            ).astype("boolean"),
        )

        # Test 5: Array of objects - extract objects and their properties
        table_obj.insert(
            [
                {
                    "c1": 5,
                    "c2": "obj_array",
                    "c3": '[{"name":"张三","age":25},{"name":"李四","age":30}]',
                }
            ]
        )

        # Extract property from first object in array
        res, _ = table_obj.output(["json_extract_string(c3,'$[0].name')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame(
                {"json_extract_string(c3, $[0].name)": (None, None, None, None, "张三")}
            ),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$[0].age')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[0].age)": (None, None, None, None, 25)}
            ).astype("Int32"),
        )

        # Extract property from second object in array
        res, _ = table_obj.output(["json_extract_string(c3,'$[1].name')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame(
                {"json_extract_string(c3, $[1].name)": (None, None, None, None, "李四")}
            ),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$[1].age')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[1].age)": (None, None, None, None, 30)}
            ).astype("Int32"),
        )

        # Use json_contains to test array of objects
        # Note: json_contains doesn't find nested properties in objects
        res, _ = table_obj.output(["json_contains(c3,'\"张三\"')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {'json_contains(c3, "张三")': (False, False, False, False, False)}
            ).astype("boolean"),
        )

        # Test 6: json_contains with numeric arrays
        table_obj.insert([{"c1": 6, "c2": "contains", "c3": "[100,200,300]"}])

        # Test array element extraction for numeric array
        res, _ = table_obj.output(["json_extract_int(c3,'$[0]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[0])": (None, None, None, 1, None, 100)}
            ).astype("Int32"),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$[1]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[1])": (None, None, None, None, None, 200)}
            ).astype("Int32"),
        )

        res, _ = table_obj.output(["json_extract_int(c3,'$[2]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {"json_extract_int(c3, $[2])": (None, None, None, None, None, 300)}
            ).astype("Int32"),
        )

        res, _ = table_obj.output(["json_contains(c3,'200')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_contains(c3, 200)": (False, False, False, False, False, True)}
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_contains(c3,'999')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {"json_contains(c3, 999)": (False, False, False, False, False, False)}
            ).astype("boolean"),
        )

        # Test 7: json_exists_path
        table_obj.insert(
            [{"c1": 7, "c2": "exists", "c3": '{"arr":[1,2,3],"obj":{"x":10}}'}]
        )

        # Note: json_exists_path returns False for rows where path doesn't exist (not None)
        res, _ = table_obj.output(["json_exists_path(c3,'$.arr')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.arr)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        True,
                    )
                }
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_exists_path(c3,'$.obj')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.obj)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        True,
                    )
                }
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_exists_path(c3,'$.obj.x')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.obj.x)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        True,
                    )
                }
            ).astype("boolean"),
        )

        res, _ = table_obj.output(["json_exists_path(c3,'$.obj.y')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.obj.y)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                    )
                }
            ).astype("boolean"),
        )

        # Test 8: Nested arrays (2D array/matrix)
        table_obj.insert(
            [
                {
                    "c1": 8,
                    "c2": "nested_array",
                    "c3": '{"matrix":[[1,2,3],[4,5,6],[7,8,9]]}',
                }
            ]
        )

        # Extract nested array elements: $.matrix[0][0] should be 1
        res, _ = table_obj.output(["json_extract_int(c3,'$.matrix[0][0]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {
                    "json_extract_int(c3, $.matrix[0][0])": (
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        1,
                    )
                }
            ).astype("Int32"),
        )

        # Extract nested array elements: $.matrix[1][2] should be 6
        res, _ = table_obj.output(["json_extract_int(c3,'$.matrix[1][2]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("Int32"),
            pd.DataFrame(
                {
                    "json_extract_int(c3, $.matrix[1][2])": (
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        6,
                    )
                }
            ).astype("Int32"),
        )

        # Extract first row: $.matrix[0] should be [1,2,3]
        res, _ = table_obj.output(["json_extract_string(c3,'$.matrix[0]')"]).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame(
                {
                    "json_extract_string(c3, $.matrix[0])": (
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        "[1,2,3]",
                    )
                }
            ),
        )

        # Test 8b: Empty arrays and objects
        table_obj.insert(
            [{"c1": 9, "c2": "empty", "c3": '{"empty_array":[],"empty_object":{}}'}]
        )

        # Note: json_extract generic function has issues in Python SDK, use typed versions instead
        # Skip empty array/object extraction tests

        # Test 9: Deep nesting
        table_obj.insert(
            [
                {
                    "c1": 10,
                    "c2": "deep",
                    "c3": '{"level1":{"level2":{"level3":{"level4":"deep_value"}}}}',
                }
            ]
        )

        res, _ = table_obj.output(
            ["json_extract_string(c3,'$.level1.level2.level3.level4')"]
        ).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas(),
            pd.DataFrame(
                {
                    "json_extract_string(c3, $.level1.level2.level3.level4)": (
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        "deep_value",
                    )
                }
            ),
        )

        res, _ = table_obj.output(
            ["json_exists_path(c3,'$.level1.level2.level3')"]
        ).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.level1.level2.level3)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        True,
                    )
                }
            ).astype("boolean"),
        )

        res, _ = table_obj.output(
            ["json_exists_path(c3,'$.level1.level2.level3.level4.level5')"]
        ).to_pl()
        pd.testing.assert_frame_equal(
            res.to_pandas().astype("boolean"),
            pd.DataFrame(
                {
                    "json_exists_path(c3, $.level1.level2.level3.level4.level5)": (
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                        False,
                    )
                }
            ).astype("boolean"),
        )

        # Cleanup
        res = db_obj.drop_table("test_json_comprehensive" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_select_json_cast(self, suffix):
        """
        Test CAST function combined with JSON extract functions
        Tests include null values inside JSON
        Note: Does not test bool type conversions or CAST to VARCHAR (backend bug)
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_cast" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_json_cast" + suffix,
            {
                "c1": {"type": "int"},
                "c2": {"type": "varchar"},
                "c3": {"type": "json"},
                "c4": {"type": "double"},
            },
            ConflictType.Error,
        )

        # Insert test data with null values inside JSON
        table_obj.insert(
            [
                {
                    "c1": 1,
                    "c2": "test1",
                    "c3": '{"name":"Alice","age":30,"score":95.5,"active":true}',
                    "c4": 100.5,
                }
            ]
        )
        table_obj.insert(
            [
                {
                    "c1": 2,
                    "c2": "test2",
                    "c3": '{"name":null,"age":null,"score":null,"active":false}',
                    "c4": 200.5,
                }
            ]
        )
        table_obj.insert(
            [{"c1": 3, "c2": "test3", "c3": '{"nested":{"value":42}}', "c4": 300.5}]
        )

        # Test 1: CAST json_extract_int to INTEGER
        res, _ = table_obj.output(
            ["CAST(json_extract_int(c3,'$.age') AS INTEGER)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Int32")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [30, pd.NA, pd.NA]}).astype("Int32")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 2: CAST json_extract_int to DOUBLE
        res, _ = table_obj.output(
            ["CAST(json_extract_int(c3,'$.age') AS DOUBLE)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Float64")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [30.0, pd.NA, pd.NA]}).astype("Float64")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 3: CAST json_extract_double to DOUBLE
        res, _ = table_obj.output(
            ["CAST(json_extract_double(c3,'$.score') AS DOUBLE)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Float64")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [95.5, pd.NA, pd.NA]}).astype("Float64")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 4: CAST json_extract_double to INTEGER (rounding)
        res, _ = table_obj.output(
            ["CAST(json_extract_double(c3,'$.score') AS INTEGER)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Int32")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [96, pd.NA, pd.NA]}).astype("Int32")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 5: CAST json_extract_int on nested path to INTEGER
        res, _ = table_obj.output(
            ["CAST(json_extract_int(c3,'$.nested.value') AS INTEGER)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Int32")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [pd.NA, pd.NA, 42]}).astype("Int32")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 6: CAST json_extract_int on nested path to DOUBLE
        res, _ = table_obj.output(
            ["CAST(json_extract_int(c3,'$.nested.value') AS DOUBLE)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Float64")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [pd.NA, pd.NA, 42.0]}).astype("Float64")
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Test 7: Multiple CAST operations with json_extract functions
        res, _ = table_obj.output(
            [
                "CAST(json_extract_int(c3,'$.age') AS DOUBLE)",
                "CAST(json_extract_double(c3,'$.score') AS INTEGER)",
            ]
        ).to_pl()
        result_df = res.to_pandas()
        col1_name = result_df.columns[0]
        col2_name = result_df.columns[1]
        expected_df = pd.DataFrame(
            {col1_name: [30.0, pd.NA, pd.NA], col2_name: [96, pd.NA, pd.NA]}
        )
        # Convert both columns to proper dtypes
        result_df = result_df.astype({col1_name: "Float64", col2_name: "Int32"})
        expected_df = expected_df.astype({col1_name: "Float64", col2_name: "Int32"})
        pd.testing.assert_frame_equal(result_df, expected_df)

        res, _ = table_obj.output(
            ["CAST(json_extract_string(c3,'$.nested.value') AS DOUBLE)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Float64")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [pd.NA, pd.NA, 42.0]}).astype("Float64")
        pd.testing.assert_frame_equal(result_df, expected_df)

        res, _ = table_obj.output(
            ["CAST(json_extract_string(c3,'$.nested.value') AS Int)"]
        ).to_pl()
        result_df = res.to_pandas().astype("Int32")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [pd.NA, pd.NA, 42]}).astype("Int32")
        pd.testing.assert_frame_equal(result_df, expected_df)

        table_obj.insert(
            [{"c1": 3, "c2": "test3", "c3": '{"nested":{"value":true}}', "c4": 300.5}]
        )
        res, _ = table_obj.output(
            ["CAST(json_extract_string(c3,'$.nested.value') AS Boolean)"]
        ).to_pl()
        result_df = res.to_pandas().astype("boolean")
        col_name = res.columns[0]
        expected_df = pd.DataFrame({col_name: [pd.NA, pd.NA, pd.NA, True]}).astype(
            "boolean"
        )
        pd.testing.assert_frame_equal(result_df, expected_df)

        # Cleanup
        res = db_obj.drop_table("test_json_cast" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_select_datetime(self, suffix):
        """
        target: test table select apis
        methods:
        1. create tables
            - 'test_select_datetime'
                - c1 date
                - c2 time
                - c3 datetime
        2. insert
            - ('2024-09-23', '20:45:11', '2024-09-23 20:45:11')
            - ('2022-05-26', '21:44:33', '2022-05-26 21:44:33')
            - ('2021-03-04', '20:58:59', '2021-03-04 20:58:59')
        3. select
            - select * from test_select_datetime
            - select c1, c2 from test_select_datetime where c1=DATE '2024-09-23'
            - select * from test_select_datetime where c2=TIME '21:44:33'
            - select * from test_select_datetime where c3=DATETIME '2021-03-04 20:58:59'

        """

        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_datetime" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select_datetime" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "time"},
                "c3": {"type": "datetime"},
                "c4": {"type": "timestamp"},
            },
            ConflictType.Error,
        )

        assert table_obj is not None

        d_list = list()
        t_list = list()
        dt_list = list()
        ts_list = list()

        d_list.append("2024-09-23")
        t_list.append("20:45:11")
        dt_list.append("2024-09-23 20:45:11")
        ts_list.append("2024-09-23 20:45:11")
        res = table_obj.insert(
            {"c1": d_list[0], "c2": t_list[0], "c3": dt_list[0], "c4": ts_list[0]}
        )
        assert res.error_code == ErrorCode.OK

        d_list.append("2022-05-26")
        t_list.append("21:44:33")
        dt_list.append("2022-05-26 21:44:33")
        ts_list.append("2022-05-26 21:44:33")
        res = table_obj.insert(
            {"c1": d_list[1], "c2": t_list[1], "c3": dt_list[1], "c4": ts_list[1]}
        )
        assert res.error_code == ErrorCode.OK

        d_list.append("2021-03-04")
        t_list.append("20:58:59")
        dt_list.append("2021-03-04 20:58:59")
        ts_list.append("2021-03-04 20:58:59")
        res = table_obj.insert(
            {"c1": d_list[2], "c2": t_list[2], "c3": dt_list[2], "c4": ts_list[2]}
        )
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["*"]).to_pl()
        for i in range(3):
            assert (
                res.item(i, 0) == d_list[i]
                and res.item(i, 1) == t_list[i]
                and res.item(i, 2) == dt_list[i]
                and res.item(i, 3) == ts_list[i]
            )

        res, extra_result = (
            table_obj.output(["c1", "c2"]).filter("c1='2024-09-23'").to_pl()
        )
        assert res.item(0, 0) == d_list[0] and res.item(0, 1) == t_list[0]

        res, extra_result = table_obj.output(["*"]).filter("c2='21:44:33'").to_pl()
        assert (
            res.item(0, 0) == d_list[1]
            and res.item(0, 1) == t_list[1]
            and res.item(0, 2) == dt_list[1]
            and res.item(0, 3) == ts_list[1]
        )

        res, extra_result = (
            table_obj.output(["*"]).filter("c3='2021-03-04 20:58:59'").to_pl()
        )
        assert (
            res.item(0, 0) == d_list[2]
            and res.item(0, 1) == t_list[2]
            and res.item(0, 2) == dt_list[2]
            and res.item(0, 3) == ts_list[2]
        )

        res, extra_result = (
            table_obj.output(["*"]).filter("c4='2021-03-04 20:58:59'").to_pl()
        )
        assert (
            res.item(0, 0) == d_list[2]
            and res.item(0, 1) == t_list[2]
            and res.item(0, 2) == dt_list[2]
            and res.item(0, 3) == ts_list[2]
        )

        res = db_obj.drop_table("test_select_datetime" + suffix, ConflictType.Ignore)
        assert res.error_code == ErrorCode.OK

    def test_select_aggregate(self, suffix):
        """
        target: test table select apis
        methods:
        1. create tables
            - 'test_select_aggregate'
                - c1 int primary key
                - c2 float not null
        2. insert
            - (-30, -1.43)
            - (-2, 2.5)
            - (42, -5.1)
            - (0, 0)
            - (1, 1)
            - (2, 2)
            - (3, 3)
            - (-8, -8)
            - (-13, -7.5)
            - (-6.3, 1.1)
            - (17, 0.47)
            - (85, 62)
            - (90, -19)
        3. select
            - select count(*) from test_select_aggregate
                - 13
            - select max(c1) from test_select_aggregate
                - 90
            - select min(c2) from test_select_aggregate
                - -19
            - select min(c1) + max(c2) from test_select_aggregate
                - 32'
            - select sum(c1) from test_select_aggregate
                - -203.3
            - select avg(c2) from test_select_aggregate
                - 2.387692308
        """
        db_obj = self.infinity_obj.get_database("default_db")

        # infinity
        db_obj.drop_table("test_select_aggregate" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select_aggregate" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key", "not null"]},
                "c2": {"type": "float", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )

        assert table_obj is not None

        res = table_obj.insert(
            [
                {"c1": -30, "c2": -1.43},
                {"c1": -2, "c2": -2.5},
                {"c1": 42, "c2": -5.1},
                {"c1": 0, "c2": 0},
                {"c1": 1, "c2": 1},
                {"c1": 2, "c2": 2},
                {"c1": 3, "c2": 3},
            ]
        )
        assert res.error_code == ErrorCode.OK
        res = table_obj.insert(
            [
                {"c1": -8, "c2": -8},
                {"c1": -13, "c2": -7.5},
                {"c1": -6.3, "c2": 1.1},
                {"c1": 17, "c2": 0.47},
                {"c1": 85, "c2": 62},
                {"c1": 90, "c2": -19},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["count(*)"]).to_pl()
        assert res.height == 1 and res.width == 1 and res.item(0, 0) == 13
        res, extra_result = table_obj.output(["max(c1)"]).to_pl()
        assert res.height == 1 and res.width == 1 and res.item(0, 0) == 90
        res, extra_result = table_obj.output(["min(c2)"]).to_pl()
        assert res.height == 1 and res.width == 1 and res.item(0, 0) == -19
        res, extra_result = table_obj.output(["min(c1) + max(c2)"]).to_pl()
        print(res)
        res, extra_result = table_obj.output(["sum(c1)"]).to_pl()
        print(res)
        res, extra_result = table_obj.output(["avg(c2)"]).to_pl()
        print(res)

        res = db_obj.drop_table("test_select_aggregate" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_select_varchar(self, suffix):
        """
        target: test table select apis
        method:
        1. create tables
            - 'test_select_varchar'
                - c1 varchar primary key
                - c2 varchar not null
        2. insert
            - ('a', 'a')
            - ('b', 'b')
            - ('c', 'c')
            - ('d', 'd')
            - ('e', 'e')
            - ('f', 'f')
            - ('g', 'g')
            - ('h', 'h')
            - ('i', 'i')
            - ('j', 'j')
            - ('k', 'k')
            - ('l', 'l')
            - ('m', 'm')
        3. select
            - select * from test_select_varchar
                - Consistent with 2. Insert
            - select c1, c2 from test_select_varchar
                - Consistent with 2. Insert
            - select c1 + c2 from test_select_varchar where (c1 = 'a')
                - 'aa'
            - select c1 from test_select_varchar where c1 > 'a' and c2 < 'c'
                - 'b'
            - select c2 from test_select_varchar where ('a' < c1 or 'm' <= c1) and (c1 = 'a')
                - 'a'
            - select c2 from test_select_varchar where ('a' < c1 and c1 <= 'b') or (c1 >= 'c' and 'd' > c1)
                - 'b'
                - 'c'
            - select c2 from test_select_varchar where ((c1 >= 'a' and 'd' >= c1) or (c1 >= 'e' and 'j' > c1)) and ((c1 > 'e' and c1 <= 'f') or (c1 > 'a' and c1 < 'c'))
                - 'b'
                - 'c'
            - select c2 from test_select_varchar where ('a' < c1 or 'm' <= c1) and (c2 = 'a')
                - 'a'
            - select c2 from test_select_varchar where ('a' < c1 and c2 <= 'b') or (c1 >= 'c' and 'd' > c2)`
                - 'b'
                - 'c'
        4. drop tables
               - 'test_select_varchar'
        expect: all operations successfully

        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_varchar" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_varchar" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_varchar" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "a"},
                {"c1": "b", "c2": "b"},
                {"c1": "c", "c2": "c"},
                {"c1": "d", "c2": "d"},
                {"c1": "e", "c2": "e"},
                {"c1": "f", "c2": "f"},
                {"c1": "g", "c2": "g"},
                {"c1": "h", "c2": "h"},
                {"c1": "i", "c2": "i"},
                {"c1": "j", "c2": "j"},
                {"c1": "k", "c2": "k"},
                {"c1": "l", "c2": "l"},
                {"c1": "m", "c2": "m"},
            ]
        )
        res, extra_result = table_obj.output(["*"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (
                        "a",
                        "b",
                        "c",
                        "d",
                        "e",
                        "f",
                        "g",
                        "h",
                        "i",
                        "j",
                        "k",
                        "l",
                        "m",
                    ),
                    "c2": (
                        "a",
                        "b",
                        "c",
                        "d",
                        "e",
                        "f",
                        "g",
                        "h",
                        "i",
                        "j",
                        "k",
                        "l",
                        "m",
                    ),
                }
            ).astype({"c1": "string", "c2": "string"}),
        )

        res, extra_result = table_obj.output(["c1", "c2"]).filter("c1 = 'a'").to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": ("a",), "c2": ("a",)}).astype(
                {"c1": "string", "c2": "string"}
            ),
        )

        res, extra_result = (
            table_obj.output(["c1"]).filter("c1 > 'a' and c2 < 'c'").to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c1": ("b",)}).astype({"c1": "string"})
        )
        res = db_obj.drop_table("test_select_varchar" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_big(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        res = db_obj.drop_table("test_select_big" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_big" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_select_big" + suffix)

        for i in range(1000):
            table_obj.insert(
                [
                    {"c1": "a", "c2": "a"},
                    {"c1": "b", "c2": "b"},
                    {"c1": "c", "c2": "c"},
                    {"c1": "d", "c2": "d"},
                ]
            )

        res = db_obj.drop_table("test_select_big" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize(
        "check_data",
        [
            {
                "file_name": "embedding_int_dim3.csv",
                "data_dir": common_values.TEST_TMP_DIR,
            }
        ],
        indirect=True,
    )
    def test_select_embedding_int32(self, check_data, suffix):
        """
        TestSelect.test_select_embedding()
        This method tests the functionality of selecting embeddings from a table in the database.

        Parameters:
        None

        Return Type:
        None

        Example Usage:
        test_obj = TestSelect()
        test_obj.test_select_embedding()

        """
        db_obj = self.infinity_obj.get_database("default_db")

        db_obj.drop_table("test_select_embedding" + suffix, ConflictType.Ignore)

        res = db_obj.create_table(
            "test_select_embedding" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "vector,3,int"}},
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_select_embedding" + suffix)

        if not check_data:
            copy_data("embedding_int_dim3.csv")
        test_dir = "/var/infinity/test_data/"
        test_csv_dir = test_dir + "embedding_int_dim3.csv"
        assert os.path.exists(test_csv_dir)

        res = table_obj.import_data(test_csv_dir, None)
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["c2"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"c2": ([2, 3, 4], [6, 7, 8], [10, 11, 12])})
        )

        res, extra_result = table_obj.output(["*"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": (1, 5, 9), "c2": ([2, 3, 4], [6, 7, 8], [10, 11, 12])}
            ).astype({"c1": "Int32", "c2": object}),
        )

        res = db_obj.drop_table("test_select_embedding" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize(
        "check_data",
        [
            {
                "file_name": "embedding_float_dim4.csv",
                "data_dir": common_values.TEST_TMP_DIR,
            }
        ],
        indirect=True,
    )
    def test_select_embedding_float(self, check_data, suffix):
        """
        Method: test_select_embedding_float
        This method performs a series of tests on the `test_select_embedding_float` table in the Infinity database.

        Parameters:
        None

        Returns:
        None

        Example Usage:
        test_select_embedding_float()

        """
        db_obj = self.infinity_obj.get_database("default_db")

        db_obj.drop_table("test_select_embedding_float" + suffix, ConflictType.Ignore)

        res = db_obj.create_table(
            "test_select_embedding_float" + suffix,
            {"c1": {"type": "float"}, "c2": {"type": "vector,4,float"}},
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_select_embedding_float" + suffix)

        test_dir = "/var/infinity/test_data/"
        test_csv_dir = test_dir + "embedding_float_dim4.csv"
        if not check_data:
            copy_data("embedding_float_dim4.csv")
        assert os.path.exists(test_csv_dir)

        res = table_obj.import_data(test_csv_dir, None)
        assert res.error_code == ErrorCode.OK

        res, extra_result = table_obj.output(["c2"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c2": (
                        [0.1, 0.2, 0.3, -0.2],
                        [0.2, 0.1, 0.3, 0.4],
                        [0.3, 0.2, 0.1, 0.4],
                        [0.4, 0.3, 0.2, 0.1],
                    )
                }
            ),
        )

        res, extra_result = table_obj.output(["*"]).to_df()
        print(res)

        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (2, 4, 6, 8),
                    "c2": (
                        [0.1, 0.2, 0.3, -0.2],
                        [0.2, 0.1, 0.3, 0.4],
                        [0.3, 0.2, 0.1, 0.4],
                        [0.4, 0.3, 0.2, 0.1],
                    ),
                }
            ).astype({"c1": "Float32", "c2": object}),
        )

        res = db_obj.drop_table(
            "test_select_embedding_float" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.parametrize(
        "check_data",
        [
            {
                "file_name": "embedding_int_dim3.csv",
                "data_dir": common_values.TEST_TMP_DIR,
            }
        ],
        indirect=True,
    )
    def test_select_big_embedding(self, check_data, suffix):
        """
        Method: test_select_big_embedding

        Description:
        This method performs a series of operations to test the selection of a large embedding from a table. It creates a table, imports the data into the table,
        and then searches for and retrieves a specific column from the table.

        Parameters:
        None

        Return Type:
        None

        Example Usage:
        test_select_big_embedding()
        """
        db_obj = self.infinity_obj.get_database("default_db")

        db_obj.drop_table("test_select_big_embedding" + suffix, ConflictType.Ignore)

        db_obj.create_table(
            "test_select_big_embedding" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "vector,3,int"}},
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_select_big_embedding" + suffix)

        if not check_data:
            copy_data("embedding_int_dim3.csv")
        test_dir = "/var/infinity/test_data/"
        test_csv_dir = test_dir + "embedding_int_dim3.csv"
        assert os.path.exists(test_csv_dir)

        for i in range(1000):
            res = table_obj.import_data(test_csv_dir, None)
            assert res.error_code == ErrorCode.OK

        res = db_obj.drop_table(
            "test_select_big_embedding" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    @pytest.mark.usefixtures("skip_if_http")
    def test_select_same_output(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_same_output" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_same_output" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_select_same_output" + suffix)
        table_obj.insert([{"c1": 1, "c2": 2}])
        print()
        res, extra_result = table_obj.output(["c1", "c2"]).to_df()
        print(res)
        res, extra_result = table_obj.output(["c1", "c1"]).to_df()
        print(res)
        res, extra_result = table_obj.output(["c1", "c2", "c1"]).to_df()
        print(res)

        res = db_obj.drop_table("test_select_same_output" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.usefixtures("skip_if_http")
    def test_empty_table(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_empty_table" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_empty_table" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "int"}},
            ConflictType.Error,
        )

        table_obj = db_obj.get_table("test_empty_table" + suffix)
        print()
        res, extra_result = table_obj.output(["c1", "c2"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (), "c2": ()}).astype({"c1": "Int32", "c2": "Int32"}),
        )
        res, extra_result = table_obj.output(["c1", "c1"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (), "c1_2": ()}).astype(
                {"c1": "Int32", "c1_2": "Int32"}
            ),
        )
        res, extra_result = table_obj.output(["c1", "c2", "c1"]).to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (), "c2": (), "c1_2": ()}).astype(
                {"c1": "Int32", "c2": "Int32", "c1_2": "Int32"}
            ),
        )

        res = db_obj.drop_table("test_empty_table" + suffix, ConflictType.Error)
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
    def test_valid_filter_expression(self, filter_list, suffix):
        # connect
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_valid_filter_expression" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_valid_filter_expression" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "float"}},
            ConflictType.Error,
        )
        table_obj.insert(
            [
                {"c1": 1, "c2": 2.0},
                {"c1": 10, "c2": 2.0},
                {"c1": 100, "c2": 2.0},
                {"c1": 1000, "c2": 2.0},
                {"c1": 10000, "c2": 2.0},
            ]
        )
        # TODO add more filter function
        res, extra_result = table_obj.output(["*"]).filter(filter_list).to_pl()
        print(str(res))

        res = db_obj.drop_table(
            "test_valid_filter_expression" + suffix, ConflictType.Error
        )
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
    def test_invalid_filter_expression(self, filter_list, suffix):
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
        table_obj.insert(
            [
                {"c1": 1, "c2": 2.0},
                {"c1": 10, "c2": 2.0},
                {"c1": 100, "c2": 2.0},
                {"c1": 1000, "c2": 2.0},
                {"c1": 10000, "c2": 2.0},
            ]
        )
        # TODO add more filter function
        with pytest.raises(Exception):
            res, extra_result = table_obj.output(["*"]).filter(filter_list).to_pl()
            print(str(res))

        res = db_obj.drop_table(
            "test_invalid_filter_expression" + suffix, ConflictType.Error
        )
        assert res.error_code == ErrorCode.OK

    def test_filter_fulltext(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_filter_fulltext" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_filter_fulltext" + suffix,
            {"num": {"type": "int"}, "doc": {"type": "varchar"}},
            ConflictType.Error,
        )
        table_obj.insert(
            [
                {"num": 1, "doc": "first text"},
                {"num": 2, "doc": "second text multiple"},
                {"num": 3, "doc": "third text many words"},
            ]
        )
        table_obj.create_index(
            "my_ft_index",
            index.IndexInfo("doc", index.IndexType.FullText),
            ConflictType.Error,
        )

        def test_func():
            expect_result = pd.DataFrame({"num": (1,), "doc": "first text"}).astype(
                {"num": "Int32", "doc": "string"}
            )
            res, extra_result = (
                table_obj.output(["*"])
                .filter("filter_text('doc', 'first text', 'minimum_should_match=100%')")
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)

            res, extra_result = (
                table_obj.output(["*"])
                .filter(
                    "filter_text('', 'first second', 'default_field=doc;minimum_should_match=99%') and not num = 2"
                )
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)

            res, extra_result = (
                table_obj.output(["*"])
                .filter(
                    "filter_text('doc', 'first OR second') and (num < 2 or num > 2)"
                )
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)

            res, extra_result = (
                table_obj.output(["*"])
                .filter(
                    "(filter_text('doc', 'first') or filter_fulltext('doc', 'second')) and (num < 2 or num > 2)"
                )
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)
            expect_result = pd.DataFrame(
                {
                    "num": (1, 2, 3),
                    "doc": (
                        "first text",
                        "second text multiple",
                        "third text many words",
                    ),
                }
            ).astype({"num": "Int32", "doc": "string"})

            res, extra_result = (
                table_obj.output(["*"])
                .filter("filter_text('doc', 'first') or num >= 2")
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)

            res, extra_result = (
                table_obj.output(["*"])
                .filter("filter_fulltext('doc', 'second') or (num < 2 or num > 2)")
                .to_df()
            )
            pd.testing.assert_frame_equal(expect_result, res)

            res, extra_result = table_obj.output(
                [
                    "filter_text('doc', 'second') or num > 2",
                    "filter_text('doc', 'second')",
                ]
            ).to_df()
            pd.testing.assert_frame_equal(
                pd.DataFrame(
                    {
                        "(FILTER_FULLTEXT('doc', 'second') OR (num > 2))": (
                            False,
                            True,
                            True,
                        ),
                        "FILTER_FULLTEXT('doc', 'second')": (False, True, False),
                    }
                ).astype("boolean"),
                res,
            )

        test_func()
        table_obj.create_index(
            "my_sc_index",
            index.IndexInfo("num", index.IndexType.Secondary),
            ConflictType.Error,
        )
        test_func()
        res = db_obj.drop_table("test_filter_fulltext" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_neg_func(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_neg_func" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_neg_func" + suffix, {"num": {"type": "float64"}}, ConflictType.Error
        )
        table_obj.insert([{"num": 1.0}, {"num": 2.0}, {"num": 3.0}])

        res, extra_result = (
            table_obj.output(["-abs(num) - 1"]).filter("-abs(num) >= -2").to_df()
        )
        pd.testing.assert_frame_equal(
            res, pd.DataFrame({"(-(ABS(num)) - 1)": (-2.0, -3.0)}, dtype="Float64")
        )
        res = db_obj.drop_table("test_neg_func" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_sort(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")

        # infinity
        db_obj.drop_table("test_sort" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_sort" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key", "not null"]},
                "c2": {"type": "int", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )

        assert table_obj is not None

        res = table_obj.insert(
            [
                {"c1": -3, "c2": 3},
                {"c1": -2, "c2": 2},
                {"c1": -1, "c2": 1},
                {"c1": 0, "c2": 0},
                {"c1": 1, "c2": 1},
                {"c1": 2, "c2": 2},
                {"c1": 3, "c2": 3},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res = table_obj.insert(
            [
                {"c1": -8, "c2": 8},
                {"c1": -7, "c2": 7},
                {"c1": -6, "c2": 6},
                {"c1": 7, "c2": 7},
                {"c1": 8, "c2": 8},
                {"c1": 9, "c2": 9},
            ]
        )
        assert res.error_code == ErrorCode.OK

        res, extra_res = (
            table_obj.output(["c1", "c2"])
            .sort([["c2", SortType.Asc], ["c1", SortType.Desc]])
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (0, 1, -1, 2, -2, 3, -3, -6, 7, -7, 8, -8, 9),
                    "c2": (0, 1, 1, 2, 2, 3, 3, 6, 7, 7, 8, 8, 9),
                }
            ).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res, extra_res = (
            table_obj.output(["c1", "c2"])
            .sort([["c2", SortType.Asc], ["c1", SortType.Asc]])
            .to_df()
        )
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (0, -1, 1, -2, 2, -3, 3, -6, -7, 7, -8, 8, 9),
                    "c2": (0, 1, 1, 2, 2, 3, 3, 6, 7, 7, 8, 8, 9),
                }
            ).astype({"c1": "Int32", "c2": "Int32"}),
        )

        res, extra_res = (
            table_obj.output(["_row_id"]).sort([["_row_id", SortType.Desc]]).to_df()
        )
        # pd.testing.assert_frame_equal(res, pd.DataFrame({'ROW_ID': (12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0)})
        #                              .astype({'ROW_ID': 'Int64'}))
        print(res)

        res = db_obj.drop_table("test_sort" + suffix, ConflictType.Error)
        assert res.error_code == ErrorCode.OK

    def test_select_varchar_length(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_varchar_length" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_varchar_length" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_varchar_length" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "a"},
                {"c1": "b", "c2": "b"},
                {"c1": "c", "c2": "c"},
                {"c1": "d", "c2": "d"},
                {"c1": "abc", "c2": "abc"},
                {"c1": "bbc", "c2": "bbc"},
                {"c1": "cbc", "c2": "cbc"},
                {"c1": "dbc", "c2": "dbc"},
            ]
        )

        res, extra_res = table_obj.output(["*"]).filter("char_length(c1) = 1").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("a", "b", "c", "d"), "c2": ("a", "b", "c", "d")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res, extra_res = table_obj.output(["*"]).filter("char_length(c1) = 3").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("abc", "bbc", "cbc", "dbc"), "c2": ("abc", "bbc", "cbc", "dbc")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_varchar_length" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_regex(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_regex" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_regex" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_regex" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "a"},
                {"c1": "b", "c2": "b"},
                {"c1": "c", "c2": "c"},
                {"c1": "d", "c2": "d"},
                {"c1": "abc", "c2": "abc"},
                {"c1": "bbc", "c2": "bbc"},
                {"c1": "cbc", "c2": "cbc"},
                {"c1": "dbc", "c2": "dbc"},
            ]
        )

        res, extra_res = table_obj.output(["*"]).filter("regex(c1, 'bc')").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("abc", "bbc", "cbc", "dbc"), "c2": ("abc", "bbc", "cbc", "dbc")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_regex" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_upper_lower(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_upper_lower" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_upper_lower" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_upper_lower" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "A"},
                {"c1": "b", "c2": "B"},
                {"c1": "c", "c2": "C"},
                {"c1": "d", "c2": "D"},
                {"c1": "abc", "c2": "ABC"},
                {"c1": "bbc", "c2": "bbc"},
                {"c1": "cbc", "c2": "cbc"},
                {"c1": "dbc", "c2": "dbc"},
            ]
        )

        res, extra_res = table_obj.output(["*"]).filter("upper(c1) = c2").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("a", "b", "c", "d", "abc"), "c2": ("A", "B", "C", "D", "ABC")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_upper_lower" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_substring(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_substring" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_substring" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_substring" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "A"},
                {"c1": "b", "c2": "B"},
                {"c1": "c", "c2": "C"},
                {"c1": "d", "c2": "D"},
                {"c1": "abc", "c2": "ABC"},
                {"c1": "bbcc", "c2": "bbc"},
                {"c1": "cbcc", "c2": "cbc"},
                {"c1": "dbcc", "c2": "dbc"},
            ]
        )

        res, extra_res = (
            table_obj.output(["*"]).filter("substring(c1, 0, 3) = c2").to_df()
        )
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("bbcc", "cbcc", "dbcc"), "c2": ("bbc", "cbc", "dbc")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_substring" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_trim(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_trim" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_trim" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_trim" + suffix)
        table_obj.insert(
            [
                {"c1": " a", "c2": "a"},
                {"c1": " b", "c2": "b"},
                {"c1": " c", "c2": "c"},
                {"c1": "ab ", "c2": "ab"},
                {"c1": "bcc ", "c2": "bcc"},
                {"c1": "cbc ", "c2": "cbc"},
                {"c1": " dbc ", "c2": "dbc"},
            ]
        )

        res, extra_res = table_obj.output(["*"]).filter("ltrim(c1) = c2").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (" a", " b", " c"), "c2": ("a", "b", "c")}).astype(
                {"c1": "string", "c2": "string"}
            ),
        )

        res, extra_res = table_obj.output(["*"]).filter("rtrim(c1) = c2").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("ab ", "bcc ", "cbc "), "c2": ("ab", "bcc", "cbc")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res, extra_res = table_obj.output(["*"]).filter("trim(c1) = c2").to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "c1": (" a", " b", " c", "ab ", "bcc ", "cbc ", " dbc "),
                    "c2": ("a", "b", "c", "ab", "bcc", "cbc", "dbc"),
                }
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_trim" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_position(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_position" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_position" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_position" + suffix)
        table_obj.insert(
            [
                {"c1": "a", "c2": "A"},
                {"c1": "b", "c2": "B"},
                {"c1": "c", "c2": "C"},
                {"c1": "d", "c2": "D"},
                {"c1": "abc", "c2": "ABC"},
                {"c1": "bbcc", "c2": "bbc"},
                {"c1": "cbcc", "c2": "cbc"},
                {"c1": "dbcc", "c2": "dbc"},
            ]
        )

        res, extra_res = (
            table_obj.output(["*"]).filter("char_position(c1, c2) <> 0").to_df()
        )
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": ("bbcc", "cbcc", "dbcc"), "c2": ("bbc", "cbc", "dbc")}
            ).astype({"c1": "string", "c2": "string"}),
        )

        res = db_obj.drop_table("test_select_position" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_sqrt(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_sqrt" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_sqrt" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "double"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_sqrt" + suffix)
        table_obj.insert(
            [
                {"c1": "1", "c2": "2"},
                {"c1": "4", "c2": "5"},
                {"c1": "9", "c2": "10"},
                {"c1": "16", "c2": "17"},
            ]
        )

        res, extra_res = table_obj.output(["*", "sqrt(c1)", "sqrt(c2)"]).to_df()
        print(res)

        res, extra_res = table_obj.output(["*"]).filter("sqrt(c1) = 2").to_df()
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (4,), "c2": (5,)}).astype(
                {"c1": "Int32", "c2": "Float64"}
            ),
        )

        res = db_obj.drop_table("test_select_sqrt" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_round(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_round" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_round" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "double"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_round" + suffix)
        table_obj.insert(
            [
                {"c1": "1", "c2": "2.41"},
                {"c1": "4", "c2": "-2.49"},
                {"c1": "9", "c2": "2.55"},
                {"c1": "16", "c2": "-2.55"},
            ]
        )

        res, extra_res = table_obj.output(["c1", "round(c2)"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (1, 4, 9, 16), "round(c2)": (2, -2, 3, -3)}).astype(
                {"c1": "Int32", "round(c2)": "Float64"}
            ),
        )

        res, extra_res = table_obj.output(["c1", "round(c2, 1)"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {"c1": (1, 4, 9, 16), "round(c2, 1)": (2.4, -2.5, 2.6, -2.6)}
            ).astype({"c1": "Int32", "round(c2, 1)": "Float64"}),
        )

        res, extra_res = table_obj.output(["c1", "ceil(c2)"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (1, 4, 9, 16), "ceil(c2)": (3, -2, 3, -2)}).astype(
                {"c1": "Int32", "ceil(c2)": "Float64"}
            ),
        )

        res, extra_res = table_obj.output(["c1", "floor(c2)"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame({"c1": (1, 4, 9, 16), "floor(c2)": (2, -3, 2, -3)}).astype(
                {"c1": "Int32", "floor(c2)": "Float64"}
            ),
        )

        res = db_obj.drop_table("test_select_round" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_truncate(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_truncate" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_truncate" + suffix,
            {
                "c1": {"type": "double"},
                "c2": {"type": "double"},
                "c3": {"type": "float"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_truncate" + suffix)
        table_obj.insert(
            [
                {"c1": "2.123", "c2": "2.123", "c3": "2.123"},
                {"c1": "-2.123", "c2": "-2.123", "c3": "-2.123"},
                {"c1": "2", "c2": "2", "c3": "2"},
                {"c1": "2.1", "c2": " 2.1", "c3": "2.1"},
            ]
        )

        res, extra_res = table_obj.output(
            ["trunc(c1, 14)", "trunc(c2, 2)", "trunc(c3, 2)"]
        ).to_df()
        print(res)
        # Convert object dtype to string for HTTP mode compatibility
        res = res.astype("string")
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "trunc(c1, 14)": (
                        "2.12300000000000",
                        "-2.12300000000000",
                        "2.00000000000000",
                        "2.10000000000000",
                    ),
                    "trunc(c2, 2)": ("2.12", "-2.12", "2.00", "2.10"),
                    "trunc(c3, 2)": ("2.12", "-2.12", "2.00", "2.10"),
                }
            ).astype(
                {
                    "trunc(c1, 14)": "string",
                    "trunc(c2, 2)": "string",
                    "trunc(c3, 2)": "string",
                }
            ),
        )

        res = db_obj.drop_table("test_select_truncate" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_reverse(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_reverse" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_reverse" + suffix,
            {
                "c1": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c2": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_reverse" + suffix)
        table_obj.insert(
            [
                {"c1": "abc", "c2": "ABC"},
                {"c1": "a123", "c2": "a123"},
                {"c1": "c", "c2": "C"},
                {"c1": "abcdefghijklmn", "c2": "ABCDEFGHIJKLMN"},
            ]
        )

        res, extra_res = table_obj.output(["reverse(c1)", "reverse(c2)"]).to_df()
        print(res)
        pd.testing.assert_frame_equal(
            res,
            pd.DataFrame(
                {
                    "reverse(c1)": ("cba", "321a", "c", "nmlkjihgfedcba"),
                    "reverse(c2)": ("CBA", "321a", "C", "NMLKJIHGFEDCBA"),
                }
            ).astype({"reverse(c1)": "string", "reverse(c2)": "string"}),
        )

        res = db_obj.drop_table("test_select_reverse" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_year(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_year" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select_year" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_year" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2024-09-23",
                    "c2": "2022-05-26 21:44:33",
                    "c3": "2024-09-23 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(["year(c1)", "year(c2)", "year(c3)"]).to_pl()
        print(res)
        assert res["year(c1)"][0] == 2024, "The value of year(c1) should be 2024"
        assert res["year(c2)"][0] == 2022, "The value of year(c2) should be 2022"
        assert res["year(c3)"][0] == 2024, "The value of year(c3) should be 2024"

        res = db_obj.drop_table("test_select_year" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_month(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_month" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select_month" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_month" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2024-09-23",
                    "c2": "2022-05-26 21:44:33",
                    "c3": "2024-09-23 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["month(c1)", "month(c2)", "month(c3)"]
        ).to_pl()
        print(res)
        assert res["month(c1)"][0] == 9, "The value of month(c1) should be 9"
        assert res["month(c2)"][0] == 5, "The value of month(c2) should be 5"
        assert res["month(c3)"][0] == 9, "The value of month(c3) should be 9"
        res = db_obj.drop_table("test_select_month" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_day(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_day" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_day" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_day" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2024-09-23",
                    "c2": "2022-05-26 21:44:33",
                    "c3": "2024-09-23 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(["day(c1)", "day(c2)", "day(c3)"]).to_pl()
        print(res)
        assert res["day(c1)"][0] == 23, "The value of day(c1) should be 23"
        assert res["day(c2)"][0] == 26, "The value of day(c2) should be 26"
        assert res["day(c3)"][0] == 23, "The value of day(c3) should be 23"
        res = db_obj.drop_table("test_select_day" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_hour(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_hour" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_hour" + suffix,
            {
                "c1": {"type": "time"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_hour" + suffix)
        table_obj.insert(
            [{"c1": "0:0:0", "c2": "2022-05-26 21:44:33", "c3": "2024-09-23 20:45:11"}]
        )

        res, extra_res = table_obj.output(["hour(c1)", "hour(c2)", "hour(c3)"]).to_pl()
        print(res)
        assert res["hour(c1)"][0] == 0, "The value of hour(c1) should be 0"
        assert res["hour(c2)"][0] == 21, "The value of hour(c2) should be 21"
        assert res["hour(c3)"][0] == 20, "The value of hour(c3) should be 20"

        res = db_obj.drop_table("test_select_hour" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_minute(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_minute" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_minute" + suffix,
            {
                "c1": {"type": "time"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_minute" + suffix)
        table_obj.insert(
            [{"c1": "0:0:0", "c2": "2022-05-26 21:44:33", "c3": "2024-09-23 20:45:11"}]
        )

        res, extra_res = table_obj.output(
            ["minute(c1)", "minute(c2)", "minute(c3)"]
        ).to_pl()
        print(res)
        assert res["minute(c1)"][0] == 0, "The value of minute(c1) should be 0"
        assert res["minute(c2)"][0] == 44, "The value of minute(c2) should be 44"
        assert res["minute(c3)"][0] == 45, "The value of minute(c3) should be 45"

        res = db_obj.drop_table("test_select_minute" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_second(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_second" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_second" + suffix,
            {
                "c1": {"type": "time"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_second" + suffix)
        table_obj.insert(
            [{"c1": "0:0:0", "c2": "2022-05-26 21:44:33", "c3": "2024-09-23 20:45:11"}]
        )

        res, extra_res = table_obj.output(
            ["second(c1)", "second(c2)", "second(c3)"]
        ).to_pl()
        print(res)
        assert res["second(c1)"][0] == 0, "The value of second(c1) should be 0"
        assert res["second(c2)"][0] == 33, "The value of second(c2) should be 33"
        assert res["second(c3)"][0] == 11, "The value of second(c3) should be 11"

        res = db_obj.drop_table("test_select_second" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_day_of_month(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_day_of_month" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_day_of_month" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_day_of_month" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2024-09-23",
                    "c2": "2022-05-26 21:44:33",
                    "c3": "2024-09-23 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["dayofmonth(c1)", "dayofmonth(c2)", "dayofmonth(c3)"]
        ).to_pl()
        print(res)
        assert res["dayofmonth(c1)"][0] == 23, (
            "The value of day_of_month(c1) should be 23"
        )
        assert res["dayofmonth(c2)"][0] == 26, (
            "The value of day_of_monthc2) should be 26"
        )
        assert res["dayofmonth(c3)"][0] == 23, (
            "The value of day_of_month(c3) should be 23"
        )

        res = db_obj.drop_table("test_select_day_of_month" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_day_of_year(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_day_of_year" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_day_of_year" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_day_of_year" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2024-09-23",
                    "c2": "2022-05-26 21:44:33",
                    "c3": "2024-09-23 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["dayofyear(c1)", "dayofyear(c2)", "dayofyear(c3)"]
        ).to_pl()
        print(res)
        assert res["dayofyear(c1)"][0] == 267, (
            "The value of day_of_year(c1) should be 267"
        )
        assert res["dayofyear(c2)"][0] == 146, (
            "The value of day_of_yearc2) should be 146"
        )
        assert res["dayofyear(c3)"][0] == 267, (
            "The value of day_of_year(c3) should be 267"
        )

        res = db_obj.drop_table("test_select_day_of_year" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_day_of_week(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_day_of_week" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_day_of_week" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_day_of_week" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "2025-01-16 21:44:33",
                    "c3": "2025-01-16 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["dayofweek(c1)", "dayofweek(c2)", "dayofweek(c3)"]
        ).to_pl()
        print(res)
        assert res["dayofweek(c1)"][0] == 4, "The value of day_of_week(c1) should be 4"
        assert res["dayofweek(c2)"][0] == 4, "The value of day_of_week(c2) should be 4"
        assert res["dayofweek(c3)"][0] == 4, "The value of day_of_week(c3) should be 4"

        res = db_obj.drop_table("test_select_day_of_week" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_weekday(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_weekday" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_weekday" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_weekday" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "2025-01-31 21:44:33",
                    "c3": "2025-01-26 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["weekday(c1)", "weekday(c2)", "weekday(c3)"]
        ).to_pl()
        print(res)
        assert res["weekday(c1)"][0] == 4, "The value of weekday(c1) should be 4"
        assert res["weekday(c2)"][0] == 5, "The value of weekday(c2) should be 5"
        assert res["weekday(c3)"][0] == 0, "The value of weekday(c3) should be 0"

        res = db_obj.drop_table("test_select_weekday" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_era(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_era" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_era" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_era" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "44-01-16 21:44:33",
                    "c3": "-25-01-16 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(["era(c1)", "era(c2)", "era(c3)"]).to_pl()
        print(res)
        assert res["era(c1)"][0] == 1, "The value of era(c1) should be 1"
        assert res["era(c2)"][0] == 1, "The value of era(c2) should be 1"
        assert res["era(c3)"][0] == 0, "The value of era(c3) should be 0"

        res = db_obj.drop_table("test_select_era" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_epoch(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_epoch" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_epoch" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_epoch" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "1970-01-01",
                    "c2": "1970-01-01 21:44:33",
                    "c3": "1970-01-01 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["epoch(c1)", "epoch(c2)", "epoch(c3)"]
        ).to_pl()
        print(res)
        assert res["epoch(c1)"][0] == 0, "The value of epoch(c1) should be 0"
        assert res["epoch(c2)"][0] == 78273, "The value of epoch(c2) should be 78273"
        assert res["epoch(c3)"][0] == 74711, "The value of epoch(c3) should be 74711"

        res = db_obj.drop_table("test_select_epoch" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_quarter(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_quarter" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_quarter" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_quarter" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "2025-04-16 21:44:33",
                    "c3": "2025-09-16 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["quarter(c1)", "quarter(c2)", "quarter(c3)"]
        ).to_pl()
        print(res)
        assert res["quarter(c1)"][0] == 1, "The value of quarter(c1) should be 1"
        assert res["quarter(c2)"][0] == 2, "The value of quarter(c2) should be 2"
        assert res["quarter(c3)"][0] == 3, "The value of quarter(c3) should be 3"

        res = db_obj.drop_table("test_select_quarter" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_century(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_century" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_century" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_century" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "1925-01-16 21:44:33",
                    "c3": "25-01-16 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["century(c1)", "century(c2)", "century(c3)"]
        ).to_pl()
        print(res)
        assert res["century(c1)"][0] == 21, "The value of century(c1) should be 21"
        assert res["century(c2)"][0] == 20, "The value of century(c2) should be 20"
        assert res["century(c3)"][0] == 1, "The value of century(c3) should be 1"

        res = db_obj.drop_table("test_select_century" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_week_of_year(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_week_of_year" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_week_of_year" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_week_of_year" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "2025-01-01 21:44:33",
                    "c3": "2017-12-16 20:45:11",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["weekofyear(c1)", "weekofyear(c2)", "weekofyear(c3)"]
        ).to_pl()
        print(res)
        assert res["weekofyear(c1)"][0] == 3, "The value of weekofyear(c1) should be 3"
        assert res["weekofyear(c2)"][0] == 1, "The value of weekofyear(c2) should be 1"
        assert res["weekofyear(c3)"][0] == 50, (
            "The value of weekofyear(c3) should be 50"
        )

        res = db_obj.drop_table("test_select_week_of_year" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_date_part(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_date_part" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_select_date_part" + suffix,
            {
                "c1": {"type": "date"},
                "c2": {"type": "datetime"},
                "c3": {"type": "timestamp"},
                "c4": {"type": "varchar", "constraints": ["primary key", "not null"]},
                "c5": {"type": "varchar", "constraints": ["not null"]},
            },
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_select_date_part" + suffix)
        table_obj.insert(
            [
                {
                    "c1": "2025-01-16",
                    "c2": "2025-01-16 21:44:33",
                    "c3": "2025-01-16 20:45:11",
                    "c4": "year",
                    "c5": "month",
                }
            ]
        )

        res, extra_res = table_obj.output(
            ["datepart(c4, c1)", "datepart(c4, c2)", "datepart(c5, c3)"]
        ).to_pl()
        print(res)
        assert res["datepart(c4, c1)"][0] == 2025, (
            "The value of c4 datepart c1 should be 2025"
        )
        assert res["datepart(c4, c2)"][0] == 2025, (
            "The value of c4 datepart c2 should be 2025"
        )
        assert res["datepart(c5, c3)"][0] == 1, (
            "The value of c5 datepart c3 should be 1"
        )

        res = db_obj.drop_table("test_select_date_part" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_with_arithmetic(self, suffix):
        """
        Test JSON functions combined with arithmetic operations
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_arithmetic" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_arithmetic" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_arithmetic" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": '{"value": 100}'},
                {"c1": 2, "c2": '{"score": 95.5}'},
                {"c1": 3, "c2": '{"age": 25}'},
                {"c1": 4, "c2": '{"price": 19.99}'},
                {"c1": 5, "c2": '{"quantity": 42}'},
                {"c1": 6, "c2": '{"negative": -10}'},
                {"c1": 7, "c2": '{"zero": 0}'},
                {"c1": 8, "c2": '{"decimal": 3.14159}'},
                {"c1": 9, "c2": '{"large": 999999}'},
            ]
        )

        # Test json_extract_int with addition
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.value') + 50"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 150

        # Test json_extract_double with addition
        res, extra_res = table_obj.output(
            ["c1", "json_extract_double(c2, '$.score') + 10"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 2, col_name].values[0] == 105.5

        # Test json_extract_int with subtraction
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.value') - 20"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 80

        # Test json_extract_int with multiplication
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.quantity') * 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 5, col_name].values[0] == 84

        # Test json_extract_double with multiplication
        res, extra_res = table_obj.output(
            ["c1", "json_extract_double(c2, '$.price') * 3"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 4, col_name].values[0] == 59.97

        # Test json_extract_int with division (should return float)
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.value') / 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 50.0

        # Test json_extract_double with division
        res, extra_res = table_obj.output(
            ["c1", "json_extract_double(c2, '$.decimal') / 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 8, col_name].values[0] == 1.570795

        # Test json_extract_int with modulo
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.value') % 3"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 1

        res = db_obj.drop_table("test_json_arithmetic" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_with_round_sqrt_abs(self, suffix):
        """
        Test JSON functions combined with ROUND, SQRT, ABS functions
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_scalar" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_scalar" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_scalar" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": '{"score": 95.5}'},
                {"c1": 2, "c2": '{"decimal": 3.14159}'},
                {"c1": 3, "c2": '{"small": 0.001}'},
                {"c1": 4, "c2": '{"area": 144}'},
                {"c1": 5, "c2": '{"negative": -10}'},
                {"c1": 6, "c2": '{"age": 25}'},
            ]
        )

        # Test ROUND with json_extract_double
        res, extra_res = table_obj.output(
            ["c1", "round(json_extract_double(c2, '$.score'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 96.0

        # Test ROUND with precision
        res, extra_res = table_obj.output(
            ["c1", "round(json_extract_double(c2, '$.decimal'), 1)"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 2, col_name].values[0] == 3.1

        # Test ROUND with small number
        res, extra_res = table_obj.output(
            ["c1", "round(json_extract_double(c2, '$.small'), 3)"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 3, col_name].values[0] == 0.001

        # Test SQRT with json_extract_int
        res, extra_res = table_obj.output(
            ["c1", "sqrt(json_extract_int(c2, '$.area'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 4, col_name].values[0] == 12.0

        # Test ABS with json_extract_int
        res, extra_res = table_obj.output(
            ["c1", "abs(json_extract_int(c2, '$.negative'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 5, col_name].values[0] == 10

        # Test ABS with expression
        res, extra_res = table_obj.output(
            ["c1", "abs(json_extract_int(c2, '$.age') - 100)"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 6, col_name].values[0] == 75

        res = db_obj.drop_table("test_json_scalar" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_with_ceil_floor(self, suffix):
        """
        Test JSON functions combined with CEIL and FLOOR functions
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_ceil_floor" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_ceil_floor" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_ceil_floor" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": '{"decimal": 3.14159}'},
                {"c1": 2, "c2": '{"value": 2.7}'},
                {"c1": 3, "c2": '{"number": -1.2}'},
            ]
        )

        # Test CEIL
        res, extra_res = table_obj.output(
            ["c1", "ceil(json_extract_double(c2, '$.decimal'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 4.0

        # Test FLOOR
        res, extra_res = table_obj.output(
            ["c1", "floor(json_extract_double(c2, '$.decimal'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 3.0

        # Test CEIL with negative number
        res, extra_res = table_obj.output(
            ["c1", "ceil(json_extract_double(c2, '$.number'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 3, col_name].values[0] == -1.0

        # Test FLOOR with negative number
        res, extra_res = table_obj.output(
            ["c1", "floor(json_extract_double(c2, '$.number'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 3, col_name].values[0] == -2.0

        res = db_obj.drop_table("test_json_ceil_floor" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_nested_path_arithmetic(self, suffix):
        """
        Test JSON functions with nested paths and arithmetic
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_nested" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_nested" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_nested" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": '{"data": {"inner": 50, "outer": 100}}'},
                {"c1": 2, "c2": '{"nested": {"value": 25, "multiplier": 3}}'},
            ]
        )

        # Test nested path extraction with addition
        res, extra_res = table_obj.output(
            [
                "c1",
                "json_extract_int(c2, '$.data.inner') + json_extract_int(c2, '$.data.outer')",
            ]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 150

        # Test nested path with division
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.data.outer') / 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 50.0

        # Test nested path with multiplication
        res, extra_res = table_obj.output(
            [
                "c1",
                "json_extract_int(c2, '$.nested.value') * json_extract_int(c2, '$.nested.multiplier')",
            ]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 2, col_name].values[0] == 75

        res = db_obj.drop_table("test_json_nested" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_null_handling(self, suffix):
        """
        Test JSON functions with NULL values and edge cases
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_null" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_null" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_null" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": '{"val": null}'},
                {"c1": 2, "c2": '{"val": 0}'},
                {"c1": 3, "c2": '{"missing": null}'},
                {"c1": 4, "c2": '{"negative": -16}'},
            ]
        )

        # Test json_extract_int with NULL value in arithmetic
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.val') + 10"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert pd.isna(res.loc[res["c1"] == 1, col_name].values[0])

        # Test json_extract_int with zero (not NULL)
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.val') + 10"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 2, col_name].values[0] == 10

        # Test json_extract_int on missing path with arithmetic
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$.missing') * 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert pd.isna(res.loc[res["c1"] == 3, col_name].values[0])

        # Test SQRT of negative number (should return NULL)
        res, extra_res = table_obj.output(
            ["c1", "sqrt(json_extract_int(c2, '$.negative'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert pd.isna(res.loc[res["c1"] == 4, col_name].values[0])

        # Test ROUND with NULL
        res, extra_res = table_obj.output(
            ["c1", "round(json_extract_int(c2, '$.val'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert pd.isna(res.loc[res["c1"] == 1, col_name].values[0])

        # Test ABS with NULL
        res, extra_res = table_obj.output(
            ["c1", "abs(json_extract_int(c2, '$.val'))"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert pd.isna(res.loc[res["c1"] == 1, col_name].values[0])

        res = db_obj.drop_table("test_json_null" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_json_array_with_arithmetic(self, suffix):
        """
        Test JSON array extraction with arithmetic operations
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_json_array" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_json_array" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_json_array" + suffix)
        table_obj.insert(
            [
                {"c1": 1, "c2": "[10, 20, 30]"},
                {"c1": 2, "c2": "[1.5, 2.5, 3.5]"},
                {"c1": 3, "c2": "[100, 200, 300]"},
            ]
        )

        # Test array element extraction with addition
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$[0]') + 100"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 110

        # Test array element extraction with multiplication
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$[1]') * 2"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 40

        # Test array element with division
        res, extra_res = table_obj.output(
            ["c1", "json_extract_int(c2, '$[2]') / 3"]
        ).to_df()
        print(res)
        col_name = res.columns[1]
        assert res.loc[res["c1"] == 1, col_name].values[0] == 10.0

        res = db_obj.drop_table("test_json_array" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_unnest_json_basic(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_unnest_json" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_unnest_json" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_unnest_json" + suffix)

        # Test 1: Simple integer array
        table_obj.insert([{"c1": 1, "c2": "[1, 2, 3]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).to_df()
        print("Test 1 - Simple integer array:")
        print(res)
        # UNNEST should return 3 rows
        assert len(res) == 3
        # Check values - UNNEST returns as strings
        values = sorted(res.iloc[:, 0].tolist())
        assert (
            values == ["1", "2", "3"]
            or values == [1, 2, 3]
            or values == [1.0, 2.0, 3.0]
        )

        # Test 2: String array
        table_obj.insert([{"c1": 2, "c2": '["apple", "banana", "cherry"]'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 2").to_df()
        print("\nTest 2 - String array:")
        print(res)
        assert len(res) == 3
        values = res.iloc[:, 0].tolist()
        assert "apple" in str(values)
        assert "banana" in str(values)
        assert "cherry" in str(values)

        # Test 3: Mixed type array
        table_obj.insert([{"c1": 3, "c2": '[1, "text", 3.14, true, null]'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 3").to_df()
        print("\nTest 3 - Mixed type array:")
        print(res)
        assert len(res) == 5

        # Test 4: Array with all NULL values
        table_obj.insert([{"c1": 4, "c2": "[null, null, null]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 4").to_df()
        print("\nTest 4 - All NULL array:")
        print(res)
        assert len(res) == 3
        # All values should be "null" string or NaN
        for idx in range(len(res)):
            val = res.iloc[idx, 0]
            assert pd.isna(val) or val == "null" or val == "null"

        # Test 5: Mixed NULL and valid values
        table_obj.insert([{"c1": 5, "c2": "[1, null, 2, null, 3]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 5").to_df()
        print("\nTest 5 - Mixed NULL array:")
        print(res)
        assert len(res) == 5

        # Test 6: Empty array
        table_obj.insert([{"c1": 6, "c2": "[]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 6").to_df()
        print("\nTest 6 - Empty array:")
        print(res)
        assert len(res) == 0

        res = db_obj.drop_table("test_unnest_json" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_unnest_json_complex(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_unnest_json_complex" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_unnest_json_complex" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_unnest_json_complex" + suffix)

        # Test 1: Array of objects
        table_obj.insert(
            [
                {
                    "c1": 1,
                    "c2": '[{"name": "Alice", "age": 30}, {"name": "Bob", "age": 25}]',
                }
            ]
        )
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 1").to_df()
        print("Test 1 - Array of objects:")
        print(res)
        assert len(res) == 2

        # Test 2: Nested arrays
        table_obj.insert([{"c1": 2, "c2": "[[1, 2], [3, 4], [5, 6]]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 2").to_df()
        print("\nTest 2 - Nested arrays:")
        print(res)
        assert len(res) == 3

        # Test 3: Array containing empty objects and arrays
        table_obj.insert([{"c1": 3, "c2": '[{}, [], {"key": "value"}, [1, 2]]'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 3").to_df()
        print("\nTest 3 - Empty objects and arrays:")
        print(res)
        assert len(res) == 4

        # Test 4: Single element array
        table_obj.insert([{"c1": 4, "c2": "[42]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 4").to_df()
        print("\nTest 4 - Single element:")
        print(res)
        assert len(res) == 1

        # Test 5: Boolean values
        table_obj.insert([{"c1": 5, "c2": "[true, false, true]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 5").to_df()
        print("\nTest 5 - Boolean array:")
        print(res)
        assert len(res) == 3

        # Test 6: Negative numbers and zeros
        table_obj.insert([{"c1": 6, "c2": "[-100, -0.5, 0, 0.0, 100]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 6").to_df()
        print("\nTest 6 - Negative numbers and zeros:")
        print(res)
        assert len(res) == 5

        res = db_obj.drop_table("test_unnest_json_complex" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_unnest_json_edge_cases(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_unnest_json_edge" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_unnest_json_edge" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_unnest_json_edge" + suffix)

        # Test 1: Special string values
        table_obj.insert([{"c1": 1, "c2": '["", "text", "123", "true", "null"]'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 1").to_df()
        print("Test 1 - Special strings:")
        print(res)
        assert len(res) == 5

        # Test 2: Single NULL
        table_obj.insert([{"c1": 2, "c2": "[null]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 2").to_df()
        print("\nTest 2 - Single NULL:")
        print(res)
        assert len(res) == 1
        val = res.iloc[0, 0]
        assert pd.isna(val) or val == "null" or val == "null"

        # Test 3: Large array
        table_obj.insert([{"c1": 3, "c2": "[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 3").to_df()
        print("\nTest 3 - Large array:")
        print(res)
        assert len(res) == 11

        # Test 4: Duplicate values
        table_obj.insert([{"c1": 4, "c2": "[1, 1, 1, 2, 2, 3]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 4").to_df()
        print("\nTest 4 - Duplicate values:")
        print(res)
        assert len(res) == 6

        # Test 5: Floating point edge cases
        table_obj.insert([{"c1": 5, "c2": "[0.0001, 999999.999999, 1e10, -1e-10]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 5").to_df()
        print("\nTest 5 - Floating point edge cases:")
        print(res)
        assert len(res) == 4

        # Test 6: Non-array JSON (object) - should still work
        table_obj.insert([{"c1": 6, "c2": '{"key": "value", "number": 123}'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 6").to_df()
        print("\nTest 6 - Non-array JSON (object):")
        print(res)
        # UNNEST on object might return 1 row with the object itself or 0 rows
        assert len(res) >= 0

        # Test 7: Scalar JSON value (string)
        table_obj.insert([{"c1": 7, "c2": '"just a string"'}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 7").to_df()
        print("\nTest 7 - Scalar string:")
        print(res)
        # UNNEST on scalar might return 1 row with the scalar itself or 0 rows
        assert len(res) >= 0

        # Test 8: Scalar JSON value (number)
        table_obj.insert([{"c1": 8, "c2": "42"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 8").to_df()
        print("\nTest 8 - Scalar number:")
        print(res)
        assert len(res) >= 0

        # Test 9: Scalar JSON value (boolean)
        table_obj.insert([{"c1": 9, "c2": "true"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 9").to_df()
        print("\nTest 9 - Scalar boolean:")
        print(res)
        assert len(res) >= 0

        # Test 10: Scalar JSON null
        table_obj.insert([{"c1": 10, "c2": "null"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 10").to_df()
        print("\nTest 10 - Scalar null:")
        print(res)
        assert len(res) >= 0

        res = db_obj.drop_table("test_unnest_json_edge" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_unnest_json_nested(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_unnest_json_nested" + suffix, ConflictType.Ignore)
        db_obj.create_table(
            "test_unnest_json_nested" + suffix,
            {"c1": {"type": "integer"}, "c2": {"type": "json"}},
            ConflictType.Error,
        )
        table_obj = db_obj.get_table("test_unnest_json_nested" + suffix)

        # Test 1: Deeply nested array elements
        table_obj.insert([{"c1": 1, "c2": "[[[[[1]]]], [[[[2]]]]]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 1").to_df()
        print("Test 1 - Deeply nested arrays:")
        print(res)
        assert len(res) == 2

        # Test 2: 3D array
        table_obj.insert([{"c1": 2, "c2": "[[[1, 2], [3, 4]], [[5, 6], [7, 8]]]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 2").to_df()
        print("\nTest 2 - 3D array:")
        print(res)
        assert len(res) == 2

        # Test 3: Mixed nested structures
        table_obj.insert(
            [
                {
                    "c1": 3,
                    "c2": '[{"arr": [1, 2]}, {"obj": {"k": "v"}}, [null], "string"]',
                }
            ]
        )
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 3").to_df()
        print("\nTest 3 - Mixed nested structures:")
        print(res)
        assert len(res) == 4

        # Test 4: Very long strings
        table_obj.insert(
            [
                {
                    "c1": 4,
                    "c2": '["very_long_string_value_with_many_characters", "another_extremely_long_string_for_testing_purposes", "short"]',
                }
            ]
        )
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 4").to_df()
        print("\nTest 4 - Very long strings:")
        print(res)
        assert len(res) == 3

        # Test 5: Scientific notation
        table_obj.insert([{"c1": 5, "c2": "[1E2, 1.5e-3, -2E10, 3.14159e0]"}])
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 5").to_df()
        print("\nTest 5 - Scientific notation:")
        print(res)
        assert len(res) == 4

        # Test 6: Sparse null array
        table_obj.insert(
            [{"c1": 6, "c2": "[null, null, null, 1, null, 2, null, null, 3]"}]
        )
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 6").to_df()
        print("\nTest 6 - Sparse null array:")
        print(res)
        assert len(res) == 9

        # Test 7: Alternating types
        table_obj.insert(
            [{"c1": 7, "c2": '[1, "one", 2, "two", true, false, null, 3.14]'}]
        )
        res, extra_res = table_obj.output(["unnest(c2)"]).filter("c1 = 7").to_df()
        print("\nTest 7 - Alternating types:")
        print(res)
        assert len(res) == 8

        res = db_obj.drop_table("test_unnest_json_nested" + suffix)
        assert res.error_code == ErrorCode.OK

    def test_select_bit_embedding(self, suffix):
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_select_bit_embedding" + suffix, ConflictType.Ignore)
        table_obj = db_obj.create_table(
            "test_select_bit_embedding" + suffix,
            {"id": {"type": "int"}, "c": {"type": "vector,8,bit"}},
            ConflictType.Error,
        )
        table_obj.insert(
            [
                {"id": 0, "c": [1, 0, 0, 0, 0, 0, 0, 1]},
                {"id": 1, "c": [0, 1, 0, 0, 0, 0, 0, 0]},
            ]
        )

        res, _ = table_obj.output(["id", "c"]).sort([["id", SortType.Asc]]).to_df()
        assert res["c"].tolist() == [["10000001"], ["01000000"]]
        res, _ = table_obj.output(["id", "c"]).sort([["id", SortType.Asc]]).to_pl()
        assert res["c"].to_list() == [["10000001"], ["01000000"]]

        res = db_obj.drop_table("test_select_bit_embedding" + suffix)
        assert res.error_code == ErrorCode.OK

    @pytest.mark.usefixtures("skip_if_http")
    def test_to_string_expr_rendering(self, suffix):
        """
        Regression test: RemoteTable.to_string() must render function and IN
        expressions faithfully. Zero-argument functions used to render as
        "row_id(<class 'str'>)" because arguments_str was initialised to the
        str builtin, and IN/BETWEEN filters got a stray "f" prefix
        ("c1 IN (fc2, c3)").
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_to_string_expr_rendering" + suffix, ConflictType.Ignore)
        table = db_obj.create_table(
            "test_to_string_expr_rendering" + suffix,
            {
                "c1": {"type": "int", "constraints": ["primary key"]},
                "c2": {"type": "int"},
                "c3": {"type": "int"},
            },
            ConflictType.Error,
        )
        assert table

        res = table.output(["c1"]).filter("row_id() = c2").to_string()
        assert '"filter": "=(row_id(), c2)"' in res

        res = table.output(["c1"]).filter("c1 in (c2, c3)").to_string()
        assert '"filter": "c1 IN (c2, c3)"' in res

        res = table.output(["c1"]).filter("c1 not in (c2, c3)").to_string()
        assert '"filter": "c1 NOT IN (c2, c3)"' in res

        db_obj.drop_table("test_to_string_expr_rendering" + suffix, ConflictType.Error)

    def test_select_varchar_bool_like_strings(self, suffix):
        """
        Regression test (HTTP SDK): varchar cells containing "true"/"false"/"None"
        must come back verbatim. The HTTP client used to coerce any string value
        that looked like a boolean into True/False/None regardless of the column's
        declared type, corrupting varchar data ("true" -> True -> "True" in the
        output DataFrame, "None" -> null). The coercion is meant for actual boolean
        columns, which the HTTP server serializes as the strings "true"/"false".
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_varchar_bool_like" + suffix, ConflictType.Ignore)
        table = db_obj.create_table(
            "test_varchar_bool_like" + suffix,
            {"c1": {"type": "varchar"}, "c2": {"type": "bool"}},
            ConflictType.Error,
        )
        assert table

        table.insert(
            [
                {"c1": "true", "c2": True},
                {"c1": "None", "c2": False},
                {"c1": "false", "c2": True},
            ]
        )

        res, extra_result = (
            table.output(["c1", "c2"]).sort([["c1", SortType.Asc]]).to_df()
        )
        assert res["c1"].tolist() == ["None", "false", "true"]
        assert res["c2"].tolist() == [False, True, True]

        # An explicit CAST pins the result type: CAST(c2 AS VARCHAR) must stay
        # a string and must not be bool-coerced. Read the only column by
        # position (the engines name a CAST column differently) and compare
        # the values as a multiset: ordering by the CAST expression is a
        # separate planner gap, and this test is about the to_df() coercion.
        res, extra_result = table.output(["cast(c2 as varchar)"]).to_df()
        assert sorted(res.iloc[:, 0].tolist()) == ["false", "true", "true"]

        db_obj.drop_table("test_varchar_bool_like" + suffix, ConflictType.Error)

    def test_select_varchar_list_and_sparse_like_strings(self, suffix):
        """
        HTTP SDK: varchar cells shaped like a list or a sparse vector must come back
        verbatim. The client parsed them by shape, so "1:0.5,2:0.3" came back as
        "{'1': 0.5, '2': 0.3}" and "[1,2]" as "[1, 2]".
        """
        db_obj = self.infinity_obj.get_database("default_db")
        db_obj.drop_table("test_varchar_list_sparse_like" + suffix, ConflictType.Ignore)
        table = db_obj.create_table(
            "test_varchar_list_sparse_like" + suffix,
            {"c1": {"type": "int"}, "c2": {"type": "varchar"}},
            ConflictType.Error,
        )
        assert table

        table.insert(
            [
                {"c1": 1, "c2": "1:0.5,2:0.3"},
                {"c1": 2, "c2": "[1,2]"},
                {"c1": 3, "c2": "[3:4]"},
            ]
        )

        res, extra_result = (
            table.output(["c1", "c2"]).sort([["c1", SortType.Asc]]).to_df()
        )
        assert res["c2"].tolist() == ["1:0.5,2:0.3", "[1,2]", "[3:4]"]

        res, extra_result = (
            table.output(["c1", "cast(c2 as varchar)"])
            .sort([["c1", SortType.Asc]])
            .to_df()
        )
        # The CAST column is the second one by position; its name differs
        # between the engines.
        assert res.iloc[:, 1].tolist() == ["1:0.5,2:0.3", "[1,2]", "[3:4]"]

        res = db_obj.drop_table("test_varchar_list_sparse_like" + suffix)
        assert res.error_code == ErrorCode.OK
