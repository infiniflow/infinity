import infinity
import pytest
from infinity.common import ConflictType
from infinity.errors import ErrorCode

from common import common_values
from python.benchmark.clients.infinity_http import infinity_http
from python.parallel_test.connection_pool import ConnectionPool


@pytest.mark.usefixtures("http")
@pytest.mark.usefixtures("suffix")
class TestInfinity:
    @pytest.fixture(autouse=True)
    def setup(self, http):
        if http:
            self.uri = common_values.TEST_LOCAL_HOST
            self.infinity_obj = infinity_http()
        else:
            self.uri = common_values.TEST_LOCAL_HOST
            self.infinity_obj = infinity.connect(self.uri)
        assert self.infinity_obj

    def teardown(self):
        res = self.infinity_obj.disconnect()
        assert res.error_code == ErrorCode.OK

    # @pytest.mark.skip(reason = "cluster fail")
    @pytest.mark.usefixtures("skip_if_local_infinity")
    def test_connection_pool(self, suffix):
        connection_pool = ConnectionPool(uri=self.uri, max_size=8)
        assert len(connection_pool.free_pool_) == 8

        infinity_obj = connection_pool.get_conn()
        _ = connection_pool.get_conn()  # It's safe for user to not releasing (due to exception or some other reasons) a connection created by ConnectionPool
        _ = connection_pool.get_conn()  # It's safe for user to not releasing (due to exception or some other reasons) a connection created by ConnectionPool
        assert infinity_obj
        assert len(connection_pool.free_pool_) == 5

        infinity_obj.drop_database(
            "my_database" + suffix, conflict_type=ConflictType.Ignore
        )
        db = infinity_obj.create_database("my_database" + suffix)
        assert db

        res = infinity_obj.list_databases()
        print(res.db_names)
        assert res is not None

        res.db_names.sort()

        assert "default_db" in res.db_names
        assert "my_database" + suffix in res.db_names

        infinity_obj.drop_database(
            "my_database" + suffix, conflict_type=ConflictType.Error
        )

        connection_pool.release_conn(infinity_obj)
        assert len(connection_pool.free_pool_) == 6

        external_infinity_obj = infinity.connect(self.uri)
        connection_pool.release_conn(external_infinity_obj)
        assert (
            len(connection_pool.free_pool_) == 7
        )  # It's safe for user to release a connection not created by ConnectionPool

        try:
            connection_pool.release_conn(infinity_obj)
        except Exception as e:
            print(e)
        else:
            assert "no exception when double release" == 0
        connection_pool.destroy()
