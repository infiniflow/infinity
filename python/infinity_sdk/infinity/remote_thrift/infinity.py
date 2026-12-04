# Copyright(C) 2023 InfiniFlow, Inc. All rights reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

import logging
from abc import ABC
from dataclasses import dataclass
from typing import Any

from infinity import InfinityConnection
from infinity.common import ConflictType, InfinityException
from infinity.errors import ErrorCode
from infinity.remote_thrift.client import ThriftInfinityClient
from infinity.remote_thrift.db import RemoteDatabase
from infinity.remote_thrift.infinity_thrift_rpc import ttypes
from infinity.remote_thrift.utils import name_validity_check


@dataclass
class ConfigResponse:
    error_code: int
    error_msg: str
    config_name: str
    config_value: Any


class RemoteThriftInfinityConnection(InfinityConnection, ABC):
    def __init__(
        self, uri, logger: logging.Logger = None, timeout: float | None = None
    ):
        super().__init__(uri)
        self.db_name = "default_db"
        self._client = ThriftInfinityClient(uri, logger=logger, timeout=timeout)
        self._is_connected = True

    def __del__(self):
        try:
            if hasattr(self, "_is_connected") and self._is_connected:
                self.disconnect()
        except Exception:
            pass  # Ignore errors in destructor

    @name_validity_check("db_name", "DB")
    def create_database(
        self,
        db_name: str,
        conflict_type: ConflictType = ConflictType.Error,
        comment: str = None,
    ):
        create_database_conflict: ttypes.CreateConflict
        if conflict_type == ConflictType.Error:
            create_database_conflict = ttypes.CreateConflict.Error
        elif conflict_type == ConflictType.Ignore:
            create_database_conflict = ttypes.CreateConflict.Ignore
        elif conflict_type == ConflictType.Replace:
            create_database_conflict = ttypes.CreateConflict.Replace
        else:
            raise InfinityException(
                ErrorCode.INVALID_CONFLICT_TYPE, "Invalid conflict type"
            )

        res = self._client.create_database(
            db_name=db_name, conflict_type=create_database_conflict, comment=comment
        )
        if res.error_code == ErrorCode.OK:
            return RemoteDatabase(self._client, db_name)
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def list_databases(self):
        res = self._client.list_databases()
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    @name_validity_check("db_name", "DB")
    def show_database(self, db_name: str):
        res = self._client.show_database(db_name=db_name)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    @name_validity_check("db_name", "DB")
    def drop_database(
        self, db_name: str, conflict_type: ConflictType = ConflictType.Error
    ):
        drop_database_conflict: ttypes.DropConflict
        if conflict_type == ConflictType.Error:
            drop_database_conflict = ttypes.DropConflict.Error
        elif conflict_type == ConflictType.Ignore:
            drop_database_conflict = ttypes.DropConflict.Ignore
        else:
            raise InfinityException(
                ErrorCode.INVALID_CONFLICT_TYPE, "Invalid conflict type"
            )

        res = self._client.drop_database(
            db_name=db_name, conflict_type=drop_database_conflict
        )
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    @name_validity_check("db_name", "DB")
    def get_database(self, db_name: str):
        res = self._client.get_database(db_name)
        if res.error_code == ErrorCode.OK:
            return RemoteDatabase(self._client, db_name)
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def show_current_node(self):
        res = self._client.show_current_node()
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def cleanup(self):
        res = self._client.cleanup()
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def optimize(self, db_name: str, table_name: str):
        res = self._client.optimize(db_name, table_name)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def alter_index(
        self, db_name: str, table_name: str, alter_index_opt: ttypes.AlterIndexOptions
    ):
        res = self._client.alter_index(db_name, table_name, alter_index_opt)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def test_command(self, command_content: str):
        command = ttypes.CommandRequest()
        command.command_type = "test_command"
        command.test_command_content = command_content
        self._client.command(command)

    def flush_data(self):
        flush_request = ttypes.FlushRequest()
        flush_request.flush_type = "data"
        return self._flush(flush_request)

    def flush_catalog(self):
        flush_request = ttypes.FlushRequest()
        flush_request.flush_type = "catalog"
        return self._flush(flush_request)

    def _flush(self, flush_request: ttypes.FlushRequest):
        # `flush` goes through `retry_wrapper`, which returns a
        # `CommonResponse(TOO_MANY_CONNECTIONS)` once its retries are exhausted
        # instead of raising. Discarding it here made a failed flush look like a
        # successful one.
        res = self._client.flush(flush_request)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def disconnect(self):
        res = self._client.disconnect()
        if res.error_code == ErrorCode.OK:
            self._is_connected = False
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def create_database_snapshot(self, snapshot_name: str, db_name: str):
        res = self._client.create_database_snapshot(
            snapshot_name=snapshot_name, db_name=db_name
        )
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def restore_database_snapshot(self, snapshot_name: str):
        res = self._client.restore_snapshot(
            snapshot_name=snapshot_name, scope="database"
        )
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def create_system_snapshot(self, snapshot_name: str):
        res = self._client.create_system_snapshot(snapshot_name=snapshot_name)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def restore_system_snapshot(self, snapshot_name: str):
        res = self._client.restore_snapshot(snapshot_name=snapshot_name, scope="system")
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def list_snapshots(self):
        res = self._client.list_snapshots()
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def show_snapshot(self, snapshot_name: str):
        res = self._client.show_snapshot(snapshot_name=snapshot_name)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def drop_snapshot(self, snapshot_name: str):
        res = self._client.drop_snapshot(snapshot_name=snapshot_name)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def set_config(self, config_name: str, config_value: Any):
        res = self._client.set_config(config_name, config_value)
        if res.error_code == ErrorCode.OK:
            return res
        else:
            raise InfinityException(res.error_code, res.error_msg)

    def show_config(self, config_name: str):
        res = self._client.show_config(config_name)
        if res.error_code == ErrorCode.OK:
            if res.config_value.string_value is not None:
                config_value = res.config_value.string_value
            elif res.config_value.int_value is not None:
                config_value = res.config_value.int_value
            elif res.config_value.bool_value is not None:
                config_value = res.config_value.bool_value
            elif res.config_value.double_value is not None:
                config_value = res.config_value.double_value
            else:
                config_value = None

            return ConfigResponse(
                error_code=res.error_code,
                error_msg=res.error_msg,
                config_name=res.config_name,
                config_value=config_value,
            )
        else:
            raise InfinityException(res.error_code, res.error_msg)

    @property
    def client(self):
        return self._client
