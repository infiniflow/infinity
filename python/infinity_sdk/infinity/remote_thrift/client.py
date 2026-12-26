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
import math
from functools import wraps

from readerwriterlock import rwlock
from thrift.protocol import TBinaryProtocol
from thrift.Thrift import TApplicationException
from thrift.transport import TSocket, TTransport
from thrift.transport.TTransport import TTransportException

from infinity import URI
from infinity.common import InfinityException
from infinity.errors import ErrorCode
from infinity.remote_thrift.infinity_thrift_rpc import InfinityService, ttypes
from infinity.remote_thrift.infinity_thrift_rpc.ttypes import (
    AddColumnsRequest,
    AlterIndexRequest,
    CommonRequest,
    CommonResponse,
    CompactRequest,
    ConfigValue,
    ConnectRequest,
    CreateConflict,
    CreateDatabaseRequest,
    CreateDatabaseSnapshotRequest,
    CreateIndexRequest,
    CreateOption,
    CreateSystemSnapshotRequest,
    CreateTableRequest,
    CreateTableSnapshotRequest,
    DeleteRequest,
    DropColumnsRequest,
    DropConflict,
    DropDatabaseRequest,
    DropIndexRequest,
    DropOption,
    DropSnapshotRequest,
    DropTableRequest,
    DumpIndexRequest,
    ExplainRequest,
    ExportRequest,
    Field,
    GetDatabaseRequest,
    GetTableRequest,
    ImportRequest,
    IndexInfo,
    InsertRequest,
    ListDatabaseRequest,
    ListIndexRequest,
    ListSnapshotsRequest,
    ListTableRequest,
    OptimizeRequest,
    RenameTableRequest,
    RestoreSnapshotRequest,
    SelectRequest,
    SetConfigRequest,
    ShowBlockColumnRequest,
    ShowBlockRequest,
    ShowBlocksRequest,
    ShowColumnsRequest,
    ShowConfigRequest,
    ShowCurrentNodeRequest,
    ShowDatabaseRequest,
    ShowIndexRequest,
    ShowSegmentRequest,
    ShowSegmentsRequest,
    ShowSnapshotRequest,
    ShowTableRequest,
    UpdateRequest,
)

TRY_TIMES = 10


def _validate_timeout(timeout: float | None) -> float | None:
    """Reject a timeout that would defeat its own purpose.

    `None` is the historical behaviour (wait forever) and stays the default.
    Zero, a negative value, NaN or infinity would either busy-loop the socket
    or silently disable the timeout, so they are refused here rather than
    producing a request that hangs the same way the missing timeout did.
    """
    if timeout is None:
        return None
    if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
        raise TypeError(f"timeout must be a number of seconds or None, got {timeout!r}")
    value = float(timeout)
    if not math.isfinite(value) or value <= 0:
        raise ValueError(
            f"timeout must be a positive finite number of seconds, got {timeout!r}"
        )
    return value


class ThriftInfinityClient:
    def __init__(
        self,
        uri: URI,
        *,
        try_times: int = TRY_TIMES,
        logger: logging.Logger = None,
        timeout: float | None = None,
    ):
        # Every call shares one transport/protocol pair, so calls must be
        # exclusive: with a reader lock two threads interleave
        # `readMessageBegin` and split each other's replies (seen as
        # "unknown result" or a client that waits forever).
        self.lock = rwlock.RWLockWrite()

        # A per-socket I/O timeout in seconds, applied before every open and
        # `Connect` (including reconnects). `retry_wrapper` still retries a
        # transport failure, so this bounds one attempt, not the whole RPC.
        self.timeout = _validate_timeout(timeout)

        self.session_id = -1
        self.uri = uri
        self.transport = None
        self._reconnect()
        self._is_connected = True

        self.session_i = 0
        self.try_times = try_times
        self._init_logger(logger)

    def _init_logger(self, logger):
        if logger is not None:
            self.logger = logger
            return
        self.logger = logging.getLogger("ThriftInfinityClient")
        self.logger.setLevel(logging.DEBUG)
        if not self.logger.handlers:
            formatter = logging.Formatter(
                "%(asctime)s - %(threadName)s - %(levelname)s - %(message)s"
            )
            ch = logging.StreamHandler()
            ch.setFormatter(formatter)
            self.logger.addHandler(ch)

    def __del__(self):
        try:
            if hasattr(self, "_is_connected") and self._is_connected:
                self.disconnect()
        except Exception:
            pass  # Ignore errors in destructor

    def _reconnect(self):
        if self.transport is not None:
            self.transport.close()
            self.transport = None
        # self.transport = TTransport.TFramedTransport(TSocket.TSocket(self.uri.ip, self.uri.port))  # async
        socket = TSocket.TSocket(self.uri.ip, self.uri.port)
        if self.timeout is not None:
            # `setTimeout` takes milliseconds and applies to every read/write
            # on the socket, so a server that accepts TCP but never answers
            # `Connect` (or a later RPC) fails instead of blocking forever.
            socket.setTimeout(self.timeout * 1000.0)
        self.transport = TTransport.TBufferedTransport(socket)  # sync
        self.protocol = TBinaryProtocol.TBinaryProtocol(self.transport)
        # self.protocol = TCompactProtocol.TCompactProtocol(self.transport)
        self.client = InfinityService.Client(self.protocol)
        try:
            self.transport.open()
        except Exception:
            # A failed open leaves a half-initialised transport behind; close
            # it so the socket is released before the exception propagates
            # (`retry_wrapper` will call `_reconnect` again).
            self._close_transport_after_failure()
            raise

        # version: 0.2.0.dev2, client_version: 1
        # version: 0.2.0.dev3, client_version: 2
        # version: 0.2.0.dev4, client_version: 3
        # version: 0.2.0.dev5, client_version: 4
        # version: 0.2.0.dev6, client_version: 5
        # version: 0.2.0.dev7, client_version: 6
        # version: 0.2.0.dev8, client_version: 7
        # version: 0.2.0, client_version: 8
        # version: 0.2.1.dev5, client_version: 9
        # version: 0.2.1, client_version: 10
        # version: 0.3.0.dev1, client_version: 11
        # version: 0.3.0.dev3, client_version: 12
        # version: 0.3.0.dev4, client_version: 13
        # version: 0.3.0.dev5, client_version: 14
        # version: 0.3.0.dev6, client_version: 15
        # version: 0.3.0.dev7, client_version: 16
        # version: 0.3.0.dev8 and 0.3.0, client_version: 17
        # version: 0.4.0.dev1, client_version: 18
        # version: 0.4.0.dev2, client_version: 19
        # version: 0.4.0.dev3, client_version: 20
        # version: 0.4.0.dev4, client_version: 21
        # version: 0.4.0.dev5 and 0.4.0, client_version: 22
        # version: 0.5.0.dev1, client_version: 23
        # version: 0.5.0.dev2, client_version: 24
        # version: 0.5.0.dev3, client_version: 25
        # version: 0.5.0.dev4 and 0.5.0.dev5, client_version: 26
        # version: 0.5.0.dev6 and 0.5.0.dev7 and 0.5.0 and 0.5.1 and 0.5.2, client_version: 27
        # version: 0.6.0.dev1 and 0.6.0.dev2, client_version: 28
        # version: 0.6.0.dev3, client_version: 29
        # version: 0.6.0.dev4 and 0.6.0.dev5, client_version: 30
        # version: 0.6.0.dev6, client_version: 31
        # version: 0.6.0.dev7 and 0.6.0 and 0.6.1 and 0.6.2 and 0.6.3 and 0.6.4 and 0.6.5 and 0.6.6 and 0.6.7, client_version: 32
        # version: 0.6.8 and 0.6.9 and 0.6.10, client_version: 33
        # version: 0.6.13, client_version: 34
        # version: 0.6.15, client_version: 35
        # version: 0.7.0, 0.7.1, 0.7.2, client_version: 36
        # version: 0.7.3, 0.7.4, 0.7.5, client_version: 37
        try:
            res = self.client.Connect(ConnectRequest(client_version=37))  # 0.7.5
        except TApplicationException as e:
            # `Connect` bypasses `retry_wrapper`, so the mapping lives here too.
            self._close_transport_after_failure()
            raise InfinityException(
                ErrorCode.PROTOCOL_ERROR,
                f"protocol error from server: {e.message or e}",
            ) from e
        except Exception:
            # Includes the transport timeout this client just configured: the
            # handshake did not complete, so release the socket before the
            # caller sees the error.
            self._close_transport_after_failure()
            raise
        if res.error_code != 0:
            self._close_transport_after_failure()
            raise InfinityException(res.error_code, res.error_msg)
        self.session_id = res.session_id

    def _close_transport_after_failure(self):
        """Release the transport after a failed open or Connect.

        `transport`/`client` are nulled so a later `_reconnect` (from
        `retry_wrapper`) does not try to close the same dead socket twice.
        """
        transport = self.transport
        self.transport = None
        self.client = None
        if transport is not None:
            try:
                transport.close()
            except Exception:
                pass

    def retry_wrapper(func):
        @wraps(func)
        def wrapper(self, *args, **kwargs):
            for i in range(self.try_times):
                try:
                    with self.lock.gen_wlock():
                        old_session_i = self.session_i
                        # A previous attempt may have failed to reconnect and
                        # left `client` as None (see `_close_transport_after_failure`).
                        # Rebuild it here, under the same write lock, so the next
                        # RPC does not call a method on None.
                        if self.client is None:
                            self._reconnect()
                        ret = func(self, *args, **kwargs)
                        break
                except TTransportException as e:
                    with self.lock.gen_wlock():
                        if old_session_i == self.session_i:
                            try:
                                self._reconnect()
                            except (TTransportException, OSError) as reconnect_error:
                                # The server is still down. This is the same
                                # class of failure as the one that brought us
                                # here, so stay inside the retry loop instead of
                                # letting it escape: `client` is None now, and
                                # the next iteration rebuilds it.
                                self.logger.debug(
                                    f"Tried {i} times, reconnect failed: {reconnect_error!s}"
                                )
                                continue
                            self.session_i += 1
                            self.logger.debug(
                                f"Tried {i} times, session_id: {self.session_id}, session_i: {self.session_i}, exception: {e!s}"
                            )
                except TApplicationException as e:
                    # The server could not decode the request or does not know
                    # the method: a protocol failure, not an application one.
                    # Retrying the same bytes cannot succeed, and the statement
                    # may already have run, so surface it as `InfinityException`
                    # and stop (`PARALLEL_ASYNC.md` §6.4 / O12).
                    raise InfinityException(
                        ErrorCode.PROTOCOL_ERROR,
                        f"protocol error from server: {e.message or e}",
                    ) from e
                except Exception:
                    raise
            else:
                return CommonResponse(
                    ErrorCode.TOO_MANY_CONNECTIONS,
                    f"Try {self.try_times} times, but still failed",
                )
            return ret

        return wrapper

    @retry_wrapper
    def create_database(
        self,
        db_name: str,
        conflict_type: CreateConflict = CreateConflict.Error,
        comment: str = None,
    ):
        db_comment: str
        if comment is None:
            db_comment = ""
        else:
            db_comment = comment
        return self.client.CreateDatabase(
            CreateDatabaseRequest(
                session_id=self.session_id,
                db_name=db_name,
                db_comment=db_comment,
                create_option=CreateOption(conflict_type=conflict_type),
            )
        )

    @retry_wrapper
    def drop_database(
        self, db_name: str, conflict_type: DropConflict = DropConflict.Error
    ):
        return self.client.DropDatabase(
            DropDatabaseRequest(
                session_id=self.session_id,
                db_name=db_name,
                drop_option=DropOption(conflict_type=conflict_type),
            )
        )

    @retry_wrapper
    def list_databases(self):
        return self.client.ListDatabase(ListDatabaseRequest(session_id=self.session_id))

    @retry_wrapper
    def show_database(self, db_name: str):
        return self.client.ShowDatabase(
            ShowDatabaseRequest(session_id=self.session_id, db_name=db_name)
        )

    @retry_wrapper
    def get_database(self, db_name: str):
        return self.client.GetDatabase(
            GetDatabaseRequest(session_id=self.session_id, db_name=db_name)
        )

    @retry_wrapper
    def create_table(
        self,
        db_name: str,
        table_name: str,
        column_defs,
        conflict_type: CreateConflict = CreateConflict.Error,
        properties: list = None,
    ):
        return self.client.CreateTable(
            CreateTableRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                column_defs=column_defs,
                create_option=CreateOption(
                    conflict_type=conflict_type, properties=properties
                ),
            )
        )

    @retry_wrapper
    def drop_table(
        self,
        db_name: str,
        table_name: str,
        conflict_type: DropConflict = DropConflict.Error,
    ):
        return self.client.DropTable(
            DropTableRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                drop_option=DropOption(conflict_type=conflict_type),
            )
        )

    @retry_wrapper
    def rename_table(self, db_name: str, table_name: str, new_table_name: str):
        return self.client.RenameTable(
            RenameTableRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                new_table_name=new_table_name,
            )
        )

    @retry_wrapper
    def list_tables(self, db_name: str):
        return self.client.ListTable(
            ListTableRequest(session_id=self.session_id, db_name=db_name)
        )

    @retry_wrapper
    def show_table(self, db_name: str, table_name: str):
        return self.client.ShowTable(
            ShowTableRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def show_columns(self, db_name: str, table_name: str):
        return self.client.ShowColumns(
            ShowColumnsRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def get_table(self, db_name: str, table_name: str):
        return self.client.GetTable(
            GetTableRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def create_index(
        self,
        db_name: str,
        table_name: str,
        index_name: str,
        index_info: IndexInfo,
        conflict_type: CreateConflict = CreateConflict.Error,
        index_comment: str = "",
    ):
        return self.client.CreateIndex(
            CreateIndexRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                index_name=index_name,
                index_comment=index_comment,
                index_info=index_info,
                create_option=CreateOption(conflict_type=conflict_type),
            )
        )

    @retry_wrapper
    def drop_index(
        self,
        db_name: str,
        table_name: str,
        index_name: str,
        conflict_type: DropConflict = DropConflict.Error,
    ):
        return self.client.DropIndex(
            DropIndexRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                index_name=index_name,
                drop_option=DropOption(conflict_type=conflict_type),
            )
        )

    @retry_wrapper
    def show_index(self, db_name: str, table_name: str, index_name: str):
        return self.client.ShowIndex(
            ShowIndexRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                index_name=index_name,
            )
        )

    @retry_wrapper
    def list_indexes(self, db_name: str, table_name: str):
        return self.client.ListIndex(
            ListIndexRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def insert(self, db_name: str, table_name: str, fields: list[Field]):
        return self.client.Insert(
            InsertRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                fields=fields,
            )
        )

    @retry_wrapper
    def import_data(
        self, db_name: str, table_name: str, file_name: str, import_options
    ):
        return self.client.Import(
            ImportRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                file_name=file_name,
                import_option=import_options,
            )
        )

    @retry_wrapper
    def export_data(
        self,
        db_name: str,
        table_name: str,
        file_name: str,
        export_options: dict,
        columns: list[str],
    ):
        return self.client.Export(
            ExportRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                columns=columns,
                file_name=file_name,
                export_option=export_options,
            )
        )

    @retry_wrapper
    def select(
        self,
        db_name: str,
        table_name: str,
        select_list,
        highlight_list,
        search_expr,
        where_expr,
        group_by_list,
        having_expr,
        limit_expr,
        offset_expr,
        order_by_list,
        total_hits_count,
    ):
        return self.client.Select(
            SelectRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                select_list=select_list,
                highlight_list=highlight_list,
                search_expr=search_expr,
                where_expr=where_expr,
                group_by_list=group_by_list,
                having_expr=having_expr,
                limit_expr=limit_expr,
                offset_expr=offset_expr,
                order_by_list=order_by_list,
                total_hits_count=total_hits_count,
            )
        )

    @retry_wrapper
    def explain(
        self,
        db_name: str,
        table_name: str,
        select_list,
        highlight_list,
        search_expr,
        where_expr,
        group_by_list,
        limit_expr,
        offset_expr,
        sort_list,
        explain_type,
        having_expr=None,
    ):
        return self.client.Explain(
            ExplainRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                select_list=select_list,
                highlight_list=highlight_list,
                search_expr=search_expr,
                where_expr=where_expr,
                group_by_list=group_by_list,
                having_expr=having_expr,
                limit_expr=limit_expr,
                offset_expr=offset_expr,
                order_by_list=sort_list,
                explain_type=explain_type,
            )
        )

    @retry_wrapper
    def delete(self, db_name: str, table_name: str, where_expr):
        return self.client.Delete(
            DeleteRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                where_expr=where_expr,
            )
        )

    @retry_wrapper
    def update(self, db_name: str, table_name: str, where_expr, update_expr_array):
        return self.client.Update(
            UpdateRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                where_expr=where_expr,
                update_expr_array=update_expr_array,
            )
        )

    @retry_wrapper
    def disconnect(self):
        res = None
        if not self._is_connected:
            return CommonResponse(ErrorCode.OK, "Already disconnected")
        try:
            res = self.client.Disconnect(CommonRequest(session_id=self.session_id))
        except Exception as e:
            res = CommonResponse(ErrorCode.CLIENT_CLOSE, str(e))
        self.transport.close()
        self._is_connected = False
        return res

    @retry_wrapper
    def show_segments(self, db_name: str, table_name: str):
        return self.client.ShowSegments(
            ShowSegmentsRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def show_segment(self, db_name: str, table_name: str, segment_id: int):
        return self.client.ShowSegment(
            ShowSegmentRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                segment_id=segment_id,
            )
        )

    @retry_wrapper
    def show_blocks(self, db_name: str, table_name: str, segment_id: int):
        return self.client.ShowBlocks(
            ShowBlocksRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                segment_id=segment_id,
            )
        )

    @retry_wrapper
    def show_block(self, db_name: str, table_name: str, segment_id: int, block_id: int):
        return self.client.ShowBlock(
            ShowBlockRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                segment_id=segment_id,
                block_id=block_id,
            )
        )

    @retry_wrapper
    def show_block_column(
        self,
        db_name: str,
        table_name: str,
        segment_id: int,
        block_id: int,
        column_id: int,
    ):
        return self.client.ShowBlockColumn(
            ShowBlockColumnRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                segment_id=segment_id,
                block_id=block_id,
                column_id=column_id,
            )
        )

    @retry_wrapper
    def show_current_node(self):
        return self.client.ShowCurrentNode(
            ShowCurrentNodeRequest(session_id=self.session_id)
        )

    @retry_wrapper
    def optimize(self, db_name: str, table_name: str):
        return self.client.Optimize(
            OptimizeRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def alter_index(
        self, db_name: str, table_name: str, alter_index_opt: ttypes.AlterIndexOptions
    ):
        return self.client.AlterIndex(
            AlterIndexRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                alter_index_options=alter_index_opt,
            )
        )

    @retry_wrapper
    def add_columns(self, db_name: str, table_name: str, column_defs: list):
        return self.client.AddColumns(
            AddColumnsRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                column_defs=column_defs,
            )
        )

    @retry_wrapper
    def drop_columns(self, db_name: str, table_name: str, column_names: list):
        return self.client.DropColumns(
            DropColumnsRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                column_names=column_names,
            )
        )

    @retry_wrapper
    def cleanup(self):
        return self.client.Cleanup(CommonRequest(session_id=self.session_id))

    @retry_wrapper
    def dump_index(self, db_name: str, table_name: str, index_name: str):
        return self.client.DumpIndex(
            DumpIndexRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                index_name=index_name,
            )
        )

    # @retry_wrapper
    # def restore_table_snapshot(self, db_name: str, snapshot_name: str):
    #     return self.client.RestoreTableSnapshot(RestoreTableSnapshotRequest(session_id=self.session_id,
    #                                                                         db_name=db_name,
    #                                                                         snapshot_name=snapshot_name))

    @retry_wrapper
    def create_table_snapshot(self, db_name: str, table_name: str, snapshot_name: str):
        return self.client.CreateTableSnapshot(
            CreateTableSnapshotRequest(
                session_id=self.session_id,
                db_name=db_name,
                table_name=table_name,
                snapshot_name=snapshot_name,
            )
        )

    @retry_wrapper
    def command(self, command: ttypes.CommandRequest):
        command.session_id = self.session_id
        return self.client.Command(command)

    @retry_wrapper
    def flush(self, flush_request: ttypes.FlushRequest):
        flush_request.session_id = self.session_id
        return self.client.Flush(flush_request)

    @retry_wrapper
    def compact(self, db_name: str, table_name: str):
        return self.client.Compact(
            CompactRequest(
                session_id=self.session_id, db_name=db_name, table_name=table_name
            )
        )

    @retry_wrapper
    def create_database_snapshot(self, db_name: str, snapshot_name: str):
        return self.client.CreateDatabaseSnapshot(
            CreateDatabaseSnapshotRequest(
                session_id=self.session_id, db_name=db_name, snapshot_name=snapshot_name
            )
        )

    @retry_wrapper
    def create_system_snapshot(self, snapshot_name: str):
        return self.client.CreateSystemSnapshot(
            CreateSystemSnapshotRequest(
                session_id=self.session_id, snapshot_name=snapshot_name
            )
        )

    @retry_wrapper
    def restore_snapshot(self, snapshot_name: str, scope: str):
        return self.client.RestoreSnapshot(
            RestoreSnapshotRequest(
                session_id=self.session_id, snapshot_name=snapshot_name, scope=scope
            )
        )

    @retry_wrapper
    def list_snapshots(self):
        return self.client.ListSnapshots(
            ListSnapshotsRequest(session_id=self.session_id)
        )

    @retry_wrapper
    def show_snapshot(self, snapshot_name: str):
        return self.client.ShowSnapshot(
            ShowSnapshotRequest(session_id=self.session_id, snapshot_name=snapshot_name)
        )

    @retry_wrapper
    def drop_snapshot(self, snapshot_name: str):
        return self.client.DropSnapshot(
            DropSnapshotRequest(session_id=self.session_id, snapshot_name=snapshot_name)
        )

    @retry_wrapper
    def set_config(self, config_name: str, config_value: any):
        if isinstance(config_value, str):
            value = ConfigValue(string_value=config_value)
        elif isinstance(config_value, bool):
            # `bool` is a subclass of `int`, so this arm must come first: with
            # the `int` arm ahead of it every boolean was sent as an integer
            # and the server rejected the value as a type mismatch
            value = ConfigValue(bool_value=config_value)
        elif isinstance(config_value, int):
            value = ConfigValue(int_value=config_value)
        elif isinstance(config_value, float):
            value = ConfigValue(double_value=config_value)
        else:
            raise ValueError(f"Unsupported type: {type(config_value)}")

        return self.client.SetConfig(
            SetConfigRequest(
                session_id=self.session_id, config_name=config_name, config_value=value
            )
        )

    @retry_wrapper
    def show_config(self, config_name: str):
        return self.client.ShowConfig(
            ShowConfigRequest(session_id=self.session_id, config_name=config_name)
        )
