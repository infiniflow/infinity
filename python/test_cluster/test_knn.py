import os
import time

import common_values
from infinity.common import ConflictType
from infinity.errors import ErrorCode
from infinity_cluster import InfinityCluster


class TestKnn:
    def test_knn(self, cluster: InfinityCluster):
        with cluster:
            cluster.add_node("node1", "conf/leader.toml")
            cluster.add_node("node2", "conf/follower.toml")

            print("init nodes")
            cluster.set_leader("node1")
            cluster.set_follower("node2")
            time.sleep(1)

            infinity1 = cluster.client("node1")
            infinity2 = cluster.client("node2")

            db_obj = infinity1.get_database("default_db")

            test_csv_dir = common_values.TEST_DATA_DIR + "csv/tmp_20240116.csv"
            print(f"import file: {test_csv_dir}")
            assert os.path.exists(test_csv_dir)
            if not os.path.exists(common_values.TEST_TMP_DIR):
                os.makedirs(common_values.TEST_TMP_DIR)

            db_obj.drop_table("test_knn", ConflictType.Ignore)
            table_obj = db_obj.create_table(
                "test_knn",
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
            res = table_obj.import_data(test_csv_dir, None)
            assert res.error_code == ErrorCode.OK

            leader_result, _ = (
                table_obj.output(["variant_id", "_row_id"])
                .match_dense("gender_vector", [1.0] * 4, "float", "ip", 10)
                .to_pl()
            )
            print(leader_result)
            assert len(leader_result) > 0, "leader KNN returned no rows"

            time.sleep(1)
            db_obj_2 = infinity2.get_database("default_db")
            table_obj_2 = db_obj_2.get_table("test_knn")
            follower_result, _ = (
                table_obj_2.output(["variant_id", "_row_id"])
                .match_dense("gender_vector", [1.0] * 4, "float", "ip", 10)
                .to_pl()
            )
            print(follower_result)

            # The follower must see the imported rows and return the same
            # neighbours as the leader for the same query.
            assert len(follower_result) > 0, "follower KNN returned no rows"
            assert follower_result.height == leader_result.height, (
                f"leader returned {leader_result.height} rows, "
                f"follower {follower_result.height}"
            )
            # `_row_id` in the request is the SDK's spelling of the `ROW_ID`
            # function; the response column carries the function's name, as
            # `test_update.py` does (`output(["_row_id"]).to_df()["ROW_ID"]`).
            # Reading `_row_id` raised a `ColumnNotFound` at the comparison and
            # hid whether the two nodes agreed at all.
            assert list(follower_result.columns) == list(leader_result.columns), (
                f"leader columns {leader_result.columns}, "
                f"follower {follower_result.columns}"
            )
            row_id_column = next(
                (c for c in leader_result.columns if c.upper() == "ROW_ID"), None
            )
            assert row_id_column is not None, (
                f"no ROW_ID column in the KNN result: {leader_result.columns}"
            )
            assert (
                follower_result[row_id_column].to_list()
                == leader_result[row_id_column].to_list()
            ), "follower and leader disagree on the KNN ordering"
            assert (
                follower_result["variant_id"].to_list()
                == leader_result["variant_id"].to_list()
            )

            res = db_obj.drop_table("test_knn", ConflictType.Error)
            assert res.error_code == ErrorCode.OK
