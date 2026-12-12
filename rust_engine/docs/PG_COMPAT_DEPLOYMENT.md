# Infinity Rust PostgreSQL 兼容入口部署

## 监听和访问范围

默认 `[network] server_address` 是 `0.0.0.0`，`postgres_port` 是 `5432`。
当前 PG Startup 返回 `AuthenticationOk`，服务器接受连接中声明的用户名。
在受信任的访问范围内，能访问该 PG 端口的客户端可以读取实际存在的数据库。
PG 监听应部署在回环地址、受信任的隧道或具有等效访问限制的私有网络中。

本机 DBX Desktop 可将监听地址设置为 `127.0.0.1`。`server_address` 同时作用于原生入口，
需要从其他主机访问原生服务时，应在防火墙或隧道层单独约束 PG 端口的来源。

```toml
[network]
server_address = "127.0.0.1"
postgres_port = 5432
```

启动后用 `ss -ltn 'sport = :5432'` 查看绑定地址。本机部署应显示 `127.0.0.1:5432`。
通过隧道或私有网络部署时，从允许和不允许的来源分别检查连通性。
当前服务对 TLS 协商回复 `N`。客户端在回环或受信任的隧道内使用 `sslmode=disable`，
要求 PG 自身提供 TLS 的客户端会在握手阶段失败。

## DBX 连接及只读验证

选择 PostgreSQL 连接，填写服务器地址、端口和实际存在的数据库，例如 `default_db`。
DBX 将留空的数据库字段解析为 `postgres`。仅有 `default_db` 时，留空和指定未知库都会收到
`3D000`。当前只读浏览版本在 PG 服务端同时限制 Simple Query 和扩展协议写入。建表、导入和
修改数据使用配置好的原生入口。

用标准客户端连接后核对 `SELECT current_database()`，再用隔离测试表验证写入拒绝。
`--test-read-only` 通过 `psql` 验证 `25006` 并通过原生入口核对数据。Rust PG TCP 测试同时覆盖
扩展协议写入拒绝、状态恢复和数据无变化。 [兼容层测试说明](../../tools/pg_compat/README.md)

固定版本 DBX 的只读配置用于界面验证。

## 查询取消

标准 PG 客户端可以用 `CancelRequest` 取消活动查询。查询在执行器安全点停止后返回
`57014`，连接可继续使用。连接断开也会终止活动读取。写入在进入 WAL 提交准备后会完成
提交处理，并按实际结果报告。可用 `baseline.py --test-cancel` 验证 `psql` 的取消请求。
 [兼容层测试说明](../../tools/pg_compat/README.md)

## 单语句写入

`[network] postgres_autocommit_writes` 默认为 `false`。在受信任的监听范围内设置为
`true` 并重启，可以使用 `CREATE TABLE`、`INSERT ... VALUES`、`UPDATE` 和 `DELETE`
的已支持语法。该设置适用于能够访问 PG 监听且能连接目标数据库的客户端。
每次 Simple Query 只提交一条语句。扩展协议写入在唯一的 Execute 后收到合法 Sync 时提交。
每条产生持久写入的 SQL 使用一个事务和一条 WAL entry。单条 SQL 影响多行时，所有行
属于同一次提交。分别发送的 SQL 各自提交。`RETURNING` 及 `BEGIN`、`COMMIT`、
`ROLLBACK`、`SAVEPOINT` 等跨语句事务命令返回 `0A000`。

收到 `CommandComplete` 后，可以通过独立连接核对写入结果。若收到 `40003`，服务端已进入
WAL 追加阶段，客户端应先查询数据状态再决定是否重试。提交阶段连接中断时，使用同样的核对方式。
WAL 追加前的失败和冲突按实际错误报告。

## 行定位

基表可显式查询 `tableoid`、`ctid` 和 `xmin`。它们分别对应持久关系 OID、物理存储
位置和创建该版本的提交时间戳。`SELECT *` 返回用户列。无版本记录或超出 PG 类型范围
时，对应的定位字段返回 NULL，以保留普通浏览。

单语句 UPDATE 和 DELETE 支持同时等值匹配这三列。系统列验证和目标行读取共用原生
可见性快照，提交时仍参与冲突检查。更新、删除、压缩或表重建后，原定位器可能匹配
零行。DBX 可刷新网格取得当前行定位。 [兼容层测试说明](../../tools/pg_compat/README.md)

固定版 DBX Desktop 已验证单条 INSERT、UPDATE 和 DELETE 的网格保存。旧定位器在
网格中提示行已发生变化。产生多条 SQL 的保存会尝试 `START TRANSACTION`，服务端
返回 `0A000`。实测保存后重新打开表页可继续编辑。

## 兼容性验收记录

| 能力 | 实测范围 |
| --- | --- |
| R0 连接和查询 | 固定 DBX 初始化、显式选库、标准驱动参数、只读限制、类型及 NULL |
| R0 结果内存 | 每次执行 16 MiB，每 portal 16 MiB，每连接驻留 32 MiB，实例驻留 128 MiB。单连接编码缓冲 1 MiB。验证大结果、挂起 portal、并发慢读和断线释放 |
| R1 Desktop 浏览 | schema、侧栏分页和筛选、空宽表列信息、列注释、重复行及重连 |
| R2 SQL 编辑器 | 开启写入后，支持的单条建表及 DML、影响行数和独立连接读回。一条持久写入 SQL 一条 WAL entry，失败后前序独立提交可在重启后读回 |
| R3 Desktop 网格及取消 | 单条插入、修改、删除、旧定位器、跨库同名表、多语句事务错误及提交准备前后取消 |

Rust CI 的 `pg-compat` 检查使用固定版 DBX 依赖和 Rust 构建产物。相同探针已在本地
运行。Desktop 证据通过私有显示会话收集。固定版 DBX 的列结构通过 compat 查询读取，
包含原生注释及默认值。结果物化、驻留预算和发送背压的实测记录见任务清单 T07。
[任务清单](../../tasks/todo.md)

## 升级和回退

切换二进制前停止监听并排空连接，保留配置和完整的目录、数据及 WAL 备份。
升级后先开启默认只读模式，核对连接、目录身份和数据。结束当前实例后，可用引入
OID 映射前的 Rust 版本重新打开同一目录，继续使用旧版支持的原生接口。实测切回新版
后，旧版重命名过的表沿用原 OID。 [OID 回退验收](PG_COMPAT_OID_ADR.md#升级和回退验收)
