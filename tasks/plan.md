# Infinity Rust 服务端 PostgreSQL 兼容层改造计划

日期：2026-12-11。计划评审时已核对文档链接、任务依赖及固定 DBX 提交中的初始化 SQL 原文。T01 产出的客户端契约和协议样例是 T02 的实施输入。各项实施状态及 DBX Desktop 端到端实测记录见 [任务清单](todo.md)。

## 1. 目标与约束

在 **DBX 生产代码、PostgreSQL 驱动、SQL 模板和连接类型均不修改** 的条件下，
让 Infinity Rust 服务端通过 PostgreSQL v3 协议支持 DBX 的连接、SQL 查询、
库表浏览和列结构读取，再逐步覆盖写入和管理操作。

**Rust 引擎是唯一实施与验收对象。C++ 代码已废弃，只允许作为历史参考，
不安排修复、同步实现、双引擎测试或行为对齐。** PostgreSQL 协议规范、真实
PostgreSQL 的兼容语义和未修改的 DBX 客户端共同定义新兼容层的契约；不能为
复现旧 C++ stub 的缺陷而牺牲正确性。现有文档中的双引擎条款不扩大本项目范围。

第一交付目标为只读浏览版本 R1，不宣称完整 PostgreSQL 14 兼容。
原有 HTTP、Thrift、SQL 和持久化格式继续受回归测试保护。

## 2. 已知事实与尚需核实的内容

源码基线：Infinity `448d5caba`，DBX `94a57da4e`。实施前重新记录提交、
工作区差异、构建命令和二进制 SHA-256，固定客户端依赖锁文件。

2026-12-11 对已有 Rust 二进制的实测：

| 项目 | 结果 | 对实施的影响 |
| --- | --- | --- |
| Simple Query、建表和中文数据查询 | 可执行 | 保留查询入口，按交付等级控制写入 |
| 扩展协议查询 | `UnexpectedMessage` | 客户端初始化即可能关闭连接 |
| DBX `connect()` 后 `SELECT 1` | 前者成功，后者连接关闭 | 连接成功不能单独作为验收标准 |
| `pg_database`、`pg_catalog.pg_namespace` | 不存在 | 必须提供可查询的兼容目录 |
| URL 指定不存在的数据库 | 仍读到 `default_db` 数据 | 必须绑定连接级数据库 |
| SQL NULL | 被发送成字符串 `null` | 必须按协议发送长度 `-1` |
| 整数结果及列别名 | OID 为 text，别名曾返回 `c0` | 类型、名称必须来自解析绑定结果 |
| `SHOW TABLE … COLUMNS` | DataRow 字段数不一致 | 描述与结果行必须共用结果模式 |

上述二进制 SHA-256 为
`3e22be5b531bff88e74f87a3f63f49ac3810e16ca5e4e27b0ba4f04b81f09d6a`，
未确认它对应的提交。不能把这些运行现象全部归于当前源码。
原始记录位于 `.scratch/dbx-compat-20261211/rust/`。

基线源码提供的可复用基础：

| 位置（均相对仓库根目录） | 现状 |
| --- | --- |
| `rust_engine/crates/server/src/pg.rs` | 非 Simple Query 命令仅回复 ReadyForQuery；列 OID 固定为 text；启动参数被丢弃；backend key 固定 |
| `rust_engine/crates/executor/src/engine/statements.rs` | 已有 `open_session`、`close_session`、`execute_in_session`、`with_session_async` |
| `rust_engine/crates/executor/src/engine/state.rs` | `QueryResult::Rows` 携带 `Batch` |
| `rust_engine/crates/executor/src/columnar.rs` | 有类型化列缓冲和 NULL 位图，但整数宽度、时间类型等会合并到较宽的存储表示 |
| `rust_engine/crates/planner/src/lib.rs` | `output_schema` 返回列名；尚不能据此认定已有完整的执行前类型描述接口 |
| `rust_engine/crates/executor/src/engine/query.rs` | 支持解析后执行及 session 内 `USE`，以单条 SQL 语句为事务边界 |

必须先核实的高风险项：现有 parser/planner 对参数、PostgreSQL 类型转换、
系统目录查询表达式的覆盖程度、执行前类型推导能力、可取消执行的安全点，以及 DBX
网格保存可经单语句自动提交完成的操作。

## 3. 分级交付和能力边界

| 版本 | 必须实现的用户路径 | 暂不承诺的能力 |
| --- | --- | --- |
| R0：连接与查询 | DBX 物理连接初始化 SQL 成功、连接后立即查询、参数绑定、正确类型和 NULL、错误后连接复用 | 桌面数据库树完整可用 |
| R1：只读浏览，首个正式目标 | 服务端禁止 PG 写入。DBX 桌面连接、列库/schema/表、列结构、表格筛选与分页、有类型的空结果、多连接跨库隔离 | 数据网格保存、完整 DDL 编辑器、导入导出、事务、管理页 |
| R2：单语句自动提交写入 | SQL 编辑器中受支持的建表、INSERT/UPDATE/DELETE，准确返回影响行数并可读回已提交结果。PG 批次中的写入限制见 §4.6 | 多语句写入批次、数据网格保存 |
| R3：单语句编辑扩展 | 取消、真实数据定位，以及经实测可走单语句自动提交的 DBX 网格保存 | 跨语句事务、要求整体回滚的多语句网格保存 |

R0/R1 的 PG 入口实行服务端只读。Simple Query 和扩展协议在同一个执行入口
检查解析、绑定所得的语句效果。允许只读查询和明确支持的会话设置，例如
`SET search_path`。对 DDL、DML、持久设置变更、文件写出等有副作用的语句返回
`25006`，未识别的语句或效果返回明确错误。检查覆盖写入 CTE、会实际执行被包裹
语句的命令以及函数副作用。用 `psql -X` 和支持扩展协议的标准客户端直连验证
拒绝结果，再通过原生入口检查数据和目录。DBX 的只读配置用于界面验收。

操作人员在 DBX 选择 PostgreSQL 连接。升级到 R0/R1 后，旧 PG 入口曾接受的写入
需要通过已有原生入口完成，直至交付 R2。部署条件见 §4.7。
没有实现的 PostgreSQL 功能必须明确拒绝，不能把 BEGIN、ROLLBACK、SET、COPY
等命令静默当作成功。`0A000` 表示未支持功能，不能替代本应成功的 R1 必经调用。

## 4. 架构决策

### 4.1 分层及建议改动位置

以下新增路径为设计建议，实施时可依现有模块边界调整。

```mermaid
flowchart TD
    C[未修改的 DBX / tokio-postgres / psql] --> W[PG framing 与连接状态机]
    W --> S[连接 session / statement / portal]
    S --> B[PG SQL 解析、参数绑定、类型描述]
    B --> M[系统目录虚拟关系与兼容函数]
    B --> E[Infinity 原生 AST 与执行器]
    M --> K[现有 catalog 与会话元数据]
    E --> T[带类型及 NULL 的结果]
    M --> T
    T --> F[PG 文本与二进制编码]
    F --> C
```

- `server/src/pg.rs` 保留入口，逐步拆出 `pg/{codec,connection,session,types}.rs`，
  分离消息校验、状态机与值编码；不在网络函数内堆叠目录 SQL 特判。
- 在 executor 增加 `engine/pg_compat/`：提供目录快照、内置函数及 PG 查询到
  引擎执行入口的适配；planner/parser 只承担各自的语法与绑定职责。
- 复用现有 `Batch` 和 validity bitmap。补充独立的、执行前即可获得的列类型
  描述，不能仅从返回的第一行猜类型，也不能按物理缓冲枚举推断全部 SQL 类型。
- 使用现有单一 runtime 和 scheduler；session 上下文必须跨 await 传递。
  不引入第二个 Tokio runtime、线程池或 request 内 `block_on`。

### 4.2 协议状态机

实现 Startup、Simple Query 和扩展查询的完整目标路径：

`Parse → ParseComplete → Describe → ParameterDescription / RowDescription 或 NoData`

`Bind → BindComplete → Execute → DataRow / CommandComplete → Sync → ReadyForQuery`

上述为典型交互，并非要求客户端必须按这一顺序逐条等待；支持流水发送、
Describe statement/portal、Flush、命名与未命名 statement/portal、CloseComplete，
以及 Execute 的行数限制与 PortalSuspended。Describe portal 不发送
ParameterDescription；扩展协议不能对每条输入都发送 ReadyForQuery。

每连接维护 statement/portal 表及资源上限。Parse/Describe 不执行查询、DDL 或
DML。Bind 保存经类型校验的值，不能用字符串替换 `$1`。通常由 Execute
开始执行，R2 的扩展写入推迟到 Sync。
Parse 拒绝多个非空 statement。Simple Query 在执行前解析整条消息并校验批次，
获准执行的语句各自发送结果和 CommandComplete。扩展查询在 Sync 前遇到可恢复
错误时丢弃消息，收到合法 Sync 后发送 ReadyForQuery。推迟到 Sync 的写入在该
次 Sync 内发送执行结果或可恢复的 ErrorResponse，随后发送 ReadyForQuery。
批次契约见 §4.6。

错误至少有合法的 `S`、`C`、`M` 字段；按实际语义区分 `42601`、`42P01`、
`42703`、`3D000`、`22P02`、`26000`、`08P01`、`0A000`，支持可得的位置和细节。
畸形帧、超大帧、负长度、截断字符串和越界字段不能导致进程 panic 或无限分配。

T07 交付结果内存边界。Simple Query 和扩展协议均通过能在分配前计量的执行器
输出接口，限制单次执行的结果物化大小，同时限制单 portal、单连接及服务实例
汇总的结果驻留字节数。预算覆盖中间的结果合并、已暂停的 Batch 和待发送的
编码缓冲，行数限制只控制当前 Execute 的发送进度。优先使用有界批次，若现有
算子需要物化完整结果，必须在增长时计量并以 `54000` 终止超限结果。T01 记录
预算口径、数值和有界批次可行性。如果现有执行器无法在物化期间约束结果，先补
执行器接口，再完成 T07。测试按实际计量验证结果内存，不以进程 RSS 代替计量。

向 socket 分批发送并等待可写，待发送数据有独立的字节上限。测试覆盖大结果、
多个暂停的 portal、并发慢读和停止读取的客户端，验证限额生效及正常客户端仍
可查询。完成、Close、隐式事务结束的 Sync、错误及断线均释放对应结果预算。
挂起后继续 Execute 的用例放在同一隐式事务内验证。T14 负责后续执行器取消，
与 T07 的背压和断线清理分别验收。

### 4.3 会话、名称与数据库

- 解析 user、database、application_name、client_encoding、options。仅当 Startup
  消息省略 `database` 参数时使用 `default_db`，作为 Infinity 的缺省规则。显式
  库名按实际目录解析，不存在时返回 `3D000`。
- 首版 DBX 连接表单要求填写实际存在的库，例如 `default_db`。普通 PostgreSQL
  连接留空或仅填空白时，DBX 会在构造 URL 时请求 `postgres`。仅有 `default_db`
  的实例返回 `3D000`。若用户创建了真正的 `postgres` 库，留空连接该库。T01
  固定这些预期，T03 验证原始 Startup 与 DBX 构造的 URL，T15 验证实际表单。
  [DBX 默认数据库规则](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-types/src/models/connection.rs#L1211)
  [DBX URL 构造](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-types/src/models/connection.rs#L1533)
- 每物理连接创建独立 engine session，验证库存在后注册，断开、错误和取消时
  正确清理；不能修改全局 `current_db` 来切换 PG 连接数据库。
- PG 视角：Infinity database 对应 PG database；当前库的原生表映射到
  `public` schema；提供 `pg_catalog` 和 `information_schema` 虚拟 schema。
  PG `public.t` 解析为当前 Infinity 库的 `t`，不能按原生的 `db.table` 语义误读。
- `SET/SHOW/RESET search_path`、`current_schema()`、`current_schemas()`、
  `current_database()` 必须相互一致。处理 DBX 的 `"$user"`、`pg_temp` 和 DEFAULT
  形式，不因路径中不存在的 schema 就改变目标库。
- 保持 PG 标识符折叠及双引号语义；建立明确的物理表名解析规则，不能因大小写
  模糊匹配把写操作指向另一张表。会话 search_path 不改变原生 SDK 的命名规则。

### 4.4 类型、绑定和执行前描述

新增逻辑结果描述契约：列名、逻辑类型、PG OID、typmod、可空性，以及可得的
来源关系 OID/attnum；来源未知可用协议允许的 0，不伪造关系来源。
同一结果描述驱动 Describe、RowDescription 与 DataRow。

第一批覆盖 bool、int2/int4/int8、float4/float8、text/varchar、oid、
name、元数据查询所需的数组和 NULL；按 DBX 的实际需求补 numeric、日期、
时间和 timestamp 的编码。时间 epoch、时区、浮点特殊值都以 PostgreSQL 为准。
PG `name`/内部 `char`、oid 和数组不能简单当作 text，因为客户端按 OID 解码。

支持 Parse 的类型 OID和 OID=0 推导、ParameterDescription、Bind 的文本/二进制
参数，以及 0/1/N 格式码规则。描述类型与参数、结果字节编码一致。
对于已公布的类型，不能忽略客户端请求的二进制格式而发送文本。

Infinity 向量、稀疏向量、tensor 首期可明确映射为 text 展示；不声称兼容
pgvector。若使用自定义 OID，必须同时实现 `pg_type` 查询及客户端类型发现，
否则暂不公布自定义 OID。空结果及全 NULL 列仍必须有稳定的逻辑类型。

### 4.5 系统目录和 SQL 兼容

采用基于 catalog 的只读虚拟关系，目录行与原生库表同源。支持语义级查询，
不匹配 DBX 的完整 SQL 字符串。普通表和目录的 OID 在重连及重启后保持稳定；
由持久化对象身份映射，避免截断 ID 或无碰撞检查的哈希。内部 DROP/重建后
对象身份变化必须反映在 OID 和缓存失效中。优先不改变既有存储格式；如需
持久化新增映射，另写 ADR 并验证升级/回滚，不能隐藏在协议补丁中。
OID 键空间、原子分配和检查点回滚语义见 [OID 设计记录](../rust_engine/docs/PG_COMPAT_OID_ADR.md)。

| 目录/函数组 | 首期用途与语义要求 |
| --- | --- |
| `pg_database`、`pg_namespace`、`pg_description` | 列库、schema、注释；未记录的注释返回 NULL |
| `pg_class`、`pg_attribute`、`pg_type`、`pg_attrdef` | 列表、列结构、类型、默认值；提供真实对象行 |
| `pg_inherits`、`pg_index`、`pg_constraint`、`pg_depend`、`pg_sequence`、`pg_enum` | DBX 查询可能 JOIN 的关系；仅在对应能力确实不存在时提供有正确模式的空关系 |
| `information_schema.columns` 等 | DBX 已有的列结构回退路径；不靠伪装版本强迫客户端回退 |
| `pg_backend_pid`、`inet_server_addr`、`host`、`inet_server_port`、`current_setting` | 初始化 identity；backend id 每连接唯一，地址/端口来自实际 socket |
| `version`、`current_database`、`current_schema`、`current_schemas`、`format_type`、`obj_description`、`col_description`、`pg_table_is_visible` | 连接信息、名称解析、类型和注释展示 |

此表是静态代码得出的起始清单，不是完整兼容范围。T01 通过 DBX 真实路径固定
必经 SQL、绑定类型和结果模式，补齐权限函数、`pg_get_expr`、regclass 等依赖。
不存在的外键或分区可返回空集合；已有的原生索引不能仅为避免报错而全部隐藏。
权限函数只可表达已明确的身份与权限模型，不能一律返回 true。

R0 的 T08 实现 DBX 初始化 SQL 所需的无 `FROM` 表达式、嵌套调用、`::text` 和
`COALESCE` 的解析、绑定和执行，并提供相应函数。验收用 PostgreSQL 扩展协议
原样执行下列 SQL，读取恰好一行，将三列分别解码为 Rust `String`，核对连接
ID、服务端地址和端口。实际 DBX 连接也须记录此调用成功，随后执行用户查询。
DBX 的初始化查询是尽力执行的操作，后续 `SELECT 1` 单独通过无法覆盖这项检查。
[初始化 SQL](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-driver-postgres/src/postgres.rs#L2820)
[初始化调用](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-driver-postgres/src/postgres.rs#L3115)

```sql
SELECT pg_backend_pid()::text, COALESCE(host(inet_server_addr()), 'unix'), COALESCE(inet_server_port()::text, current_setting('port'))
```

需评估的语法包括 `$n`、`::`、schema 限定名、CASE、JOIN/LEFT JOIN、
EXISTS、ILIKE、ANY、数组与下标、regclass、聚合和 LATERAL。
即使某个目录为空，查询仍会经历解析和绑定，空表不能代替语法支持。
R1 可采用 DBX 已有的合法列结构 fallback，但只有实际端到端通过后才算达标。

T01 同时收录普通表列表及 `list_table_roots_page_filtered` 生成的有类型查询。
无筛选且带页大小时，即使库里没有分区，也会走根表分页 SQL。T12 调用实际驱动
路径，对非分区数据分别验证第一页、下一页和带筛选请求，核对顺序、匹配结果和
页边界，确保运行了无筛选根表及有筛选普通列表两个分支。
[DBX 侧栏分派](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-core/src/schema/mod.rs#L3280)
[DBX 驱动分支](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-driver-postgres/src/postgres.rs#L4227)

优先扩展现有 AST/binder；T01 必须比较直接扩展与引入成熟 PG parser 后 lowering
的代价。如果原生 AST 无法承载目标查询，先补公共执行契约，再选解析依赖。
不另造一套按 SQL 文本识别的“目录解释器”，也不把带用户参数的 SQL 拼接回
原生解析器。Infinity 专有 SEARCH 语法应保持可用，解析分流规则必须有测试。

### 4.6 事务、取消和数据定位

Infinity 以单条 SQL 语句为事务单位。每条产生持久写入的 SQL 创建一个事务，并生成
一条 WAL entry。同一条 SQL 的全部持久变更共享这次提交，包括多行 `INSERT ... VALUES`
的所有行，以及一次 `UPDATE` 产生的删除旧行和追加新行。多条 SQL 各自提交，每条
产生持久写入的 SQL 各有独立的事务 ID、提交时间戳和 WAL entry。WAL 可以批量刷盘，
每条 WAL entry 仍独立记录和重放。Simple Query 消息、扩展协议 Sync 和 DBX 保存
操作定义请求接收或执行的时点，事务边界由 SQL 语句确定。
R2 和 R3 对含写入的请求统一采用下表的单语句契约。
[PostgreSQL 14 协议流程](https://www.postgresql.org/docs/14/protocol-flow.html)
[Infinity 执行循环](../rust_engine/crates/executor/src/engine/query.rs#L539)

| R2 请求 | 执行和失败边界 |
| --- | --- |
| Simple Query 包含写入 | 先解析、分类并校验整条消息。仅允许一条非空语句。写入后还有第二条语句时，在运行任何语句前返回 `0A000`，前序写入零生效。 |
| 扩展查询周期包含写入 | 一个周期仅允许一次完整执行的 Execute，其下一条消息必须是合法 Sync。收到该 Sync 后才执行写入。中间插入合法的非终止消息时返回 `0A000` 并丢弃待写入，收到 Sync 后恢复。畸形消息按协议处理。提前断开或收到 Terminate 时丢弃待写入并关闭连接。 |
| 两个请求各自结束并提交 | 两次 Simple Query 或两个分别以 Sync 结束的扩展周期是独立请求。后一请求失败时，前一个已成功提交的写入保留。 |

扩展写入使用有界的待执行状态，记录本周期已经出现的 Execute 和已验证的绑定。
若已执行一条只读语句，后续写入也超出单语句范围。待写入期间遇到 Close、
Describe 或 Flush 等消息时，按上表拒绝，避免其响应越过尚未完成的 Execute。
T01 核对 DBX 锁定驱动的实际消息顺序，T16 用原客户端证明 SQL 编辑器写入适配
该流程，并用真 TCP 验证 `Execute → Close → Sync` 的剩余响应依次为
ErrorResponse、ReadyForQuery，写入零生效且后续查询可用。只读流水路径按已声明
的只读语义执行。`BEGIN`、`COMMIT`、`ROLLBACK` 和 `SAVEPOINT` 以 `0A000`
拒绝，恢复到可接收新请求时发送 `ReadyForQuery(I)`。T17 直接核对 WAL entry，
覆盖一条语句影响多行、两条独立写入及后续请求失败后前一次提交仍可读回。

R2 的写入若返回查询结果，受支持的实现须在提交前处理可能失败的类型编码和结果
配额检查。T16 区分已确认无副作用的失败、已确认提交和结果未知，分别定义客户端
可见结果和重试条件。现有 DELETE 路径在 WAL 追加后仍可能因提交后处理失败返回
错误。记录 WAL 追加、持久化和可见性，以实际状态判定结果。提交后的传输中断，或
服务端故障后无法确认结果时，由客户端通过独立连接复查数据库状态，再决定是否
重试。故障注入覆盖 WAL 追加前和追加后的提交后处理，核对独立连接的读回结果及
重启后的持久状态。 [DELETE 提交路径](../rust_engine/crates/executor/src/engine/dml.rs#L1241)

ReadyForQuery 使用空闲状态 `I`。BackendKeyData 使用每连接
标识及随机 secret，CancelRequest 仅能取消匹配的活动操作；取消必须传到
执行器并在安全点停止，不能只向客户端回成功。超时、客户端断开和取消不能
破坏 WAL/提交顺序。若已经进入不可取消的提交阶段，记录提交状态并按上述规则
报告结果。写入取得 WAL 提交顺序后，在分配行号和构造 WAL 条目之前判断取消。

DBX 对符合条件的无主键基表会把 `tableoid`、`ctid`、`xmin` 拼成隐藏的
`__DBX_ROWID` 列。R1 可通过原样查询返回真实定位信息，也可对未支持的系统列
返回可恢复的 SQL 错误，由 DBX 侧栏现有流程去掉定位列重试一次。T18.1 和 T15
以无主键、含重复行且超过一页的表验证首开、翻页和筛选。采用重试时留存两次
SQL、错误和返回结果，确认重复行正确展示，且查询失败未导致连接中断。
[DBX 预览投影](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-sql-data/src/data_grid_sql.rs#L5028)
[DBX 侧栏重试](https://github.com/t8y2/dbx/blob/94a57da4e/apps/desktop/src/composables/useSidebarDataOpenRuntime.ts#L544)

R3 对更新和删除使用真实关系身份、行位置和行版本。以 DBX 的
`tableoid = …::oid AND ctid = …::tid AND xmin = …::xid` 谓词验收，验证旧
`xmin` 在并发更新、同位置替换或压缩后匹配零行，原定位器不能修改新版本行。
新定位器须恰好修改目标行，且不触及内容相同的其他行。

固定版本 DBX 的网格保存按实际生成的语句数选择调用。T19 用原样客户端分别验收
`executeBatch` 的单语句保存，以及多语句进入 `executeInTransaction` 时的拒绝与
独立连接读回。只有实际通过的操作才能写入网格编辑支持矩阵。
[固定版本 DBX 网格保存路径](https://github.com/t8y2/dbx/blob/94a57da4e/apps/desktop/src/composables/useDataGridEditor.ts#L2815)
[DBX 编辑谓词](https://github.com/t8y2/dbx/blob/94a57da4e/crates/dbx-sql-data/src/data_grid_sql.rs#L4750)

### 4.7 连接策略与发布

默认配置的 `server_address` 为 `0.0.0.0`，PG 目前直接返回 `AuthenticationOk`。
在服务端具备实际认证之前，交付范围限于回环地址、受信任的隧道或具有等效访问
限制的私有网络。部署文档必须给出绑定及访问限制的配置和验证方法，说明在该
边界内可访问 PG 端口的用户可以读取数据。R1 的写入限制适用于 PG 入口，原生
HTTP/Thrift 入口遵循各自部署边界。未实现 TLS 时，SSLRequest 回复 N，要求
TLS 的客户端应连接失败。发布验收使用隔离配置，记录监听地址和访问路径。
[默认监听配置](../conf/infinity_conf.toml#L6)
[PG 启动响应](../rust_engine/crates/server/src/pg.rs#L178)
[只读部署与直连验证](../rust_engine/docs/PG_COMPAT_DEPLOYMENT.md)

`server_version` 用于表达所选 PG 兼容基线，`version()` 同时标识 Infinity
产品版本；二者规则在 T01 固定。不能通过随意降低版本或冒充其他引擎来绕过
DBX 路径。增加 PG 功能配置/回退开关时应保持原 Simple Query 与 SDK 的回归，
回退前排空连接；不把已有 PG 扩展会话无声切换成旧 stub。

## 5. 实施顺序与里程碑

详细任务和验收状态见 [todo.md](todo.md)。T01 的实施输入见
[DBX 客户端契约](../rust_engine/docs/PG_COMPAT_CONTRACT.md)。

| 阶段 | 任务 | 退出条件 |
| --- | --- | --- |
| G0 需求基线 | T01 | 固定 DBX 必经调用、SQL/类型清单和缺口，确定 parser 路线及 PG 写入请求支持范围 |
| G1 正确查询 R0 | T02—T08 | DBX 初始化 SQL、PG 只读限制、结果内存上限、类型、NULL 和错误恢复通过 |
| G2 浏览基础 | T09—T11 | 名称解析、目录关系及 SQL 表达式可执行，完成最难目录查询的先行验证 |
| G3 只读浏览 R1 | T12、T13、T18.1、T15 | DBX 默认库场景、侧栏分页、列结构、无主键表浏览及既定部署条件通过 |
| G4 自动提交 R2 | T16、T17 | 单语句写入与影响行数通过。每条产生持久写入的 SQL 单独提交一个事务并生成一条 WAL entry。违规写入批次零副作用，提交前后故障报告与实际数据状态一致 |
| G5 编辑扩展 R3 | T14、T18.2、T19 | 取消、`xmin` 定位校验、可达的单语句网格保存及多语句拒绝通过。沿用 R2 的语句级事务和 WAL 边界 |
| G6 发布 | T20 | 所宣称等级的自动测试、真实客户端验证和文档全部完成 |

T01 先完成客户端契约及复杂目录查询试验。T02 与 T04 可随后分别启动。T03
依赖 T02，T05 与 T06 依赖 T02/T04。T05 用单元测试验证参数槽、类型绑定和
格式解码。T07.0 依赖 T03/T05/T06，交付扩展协议状态机。T07.1 交付结果物化
计量，T07.2 依赖 T07.0 和 T07.1，交付驻留和发送上限。三个子任务通过后，T07
用标准客户端直连验收参数绑定和连接恢复，并验收内存上限和释放。T08 完成 R0
的 DBX 初始化验收。T09 与协议实现可按接口独立排期。T10—T13、T18.1 与 T15
汇合形成 R1，其中目录转换复用 T08 提供的表达式能力。
T14 取消实现可晚于 R1，R1 记录停止查询的实际能力。
T18.1 验收无主键表的只读流程，T18.2 交付编辑定位。

不以“某端口能连上”或“探针部分成功”作为阶段完成。每个检查点留下失败项、
可复现命令、基线和输出，不需要人为等待确认才能继续已授权的后续实施。

## 6. 验收与回归

### 6.1 自动化层级

1. codec 单元测试：长度、NULL、各种格式码、错误字段、数据行字段数；
   fuzz/property 测试覆盖消息截断与状态序列。
2. 真 TCP 协议测试覆盖分包/粘包、消息流水、Close/Sync、PortalSuspended、
   多连接隔离、慢客户端和结果内存边界。Parse/Describe 对写语句无副作用，
   写入及取消分阶段按 §4.6 验证。
3. 标准客户端：`psql -X`、上游 `tokio-postgres`；能与 PostgreSQL 比较的
   类型、错误和协议用例，在真实 PostgreSQL 上生成预期结果。
4. DBX 原样消费：在 Infinity 的 `tools/pg_compat/` 新增独立测试程序，依赖
   固定 DBX checkout 的 `dbx-driver-postgres`，保持 DBX 的必要依赖补丁及锁定
   版本。验证原样物理连接初始化、普通/带 schema 查询，并调用库表列元数据 API
   与 `list_table_roots_page_filtered`。已有 DBX example 用于辅助诊断。
5. 未修改的 DBX Desktop 使用固定版本，记录数据库显式填写/留空/未知库、展开
   库/schema、表分页与筛选、列结构、空表和含重复行的无主键表首开/翻页/筛选，
   验证复连和错误后查询，保存截图和日志。只读实测记录见 T15。

测试库至少包含两个数据库及同名表、空表、全 NULL 列、字符串 `null`、
宽表、边界整数、浮点、日期、Infinity 向量列；数据通过原生入口准备，
不因 R1 尚不支持 PG 写入而绕过只读结果验证。

### 6.2 构建和输出约定

实施时在 `rust_engine/` 运行以下既有检查，缺少 sccache 按项目要求安装配置。

```bash
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all -- --check
```

服务端协议聚焦测试使用 `cargo test -p server pg::tests`。
每阶段先跑对应聚焦测试，阶段收尾再跑必要回归；有失败先定位，不能不断重跑
掩盖问题。任何服务端改造后都启动新编译的 Rust 二进制并运行实际查询。

所有数据、WAL、快照、日志和测试结果放在
`.scratch/pg-compat/<run-id>/`，保存代码提交、dirty diff、客户端版本、配置、
二进制哈希和失败输出。启动与验收脚本进入 `tools/pg_compat/`，不放 `.scratch/`。
测试程序负责停止自己创建的实例，不影响已有服务。

## 7. 风险、工作量与决策点

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| 目录查询所需 SQL 远多于预估 | R1 工期扩大 | T01 先选最复杂列结构及分页查询试验，按语法/函数拆缺口 |
| Describe 缺少执行前类型 | 空表、全 NULL、二进制解码错误 | 将类型契约作为前置任务，不靠结果值推断 |
| public schema 与原生 db.table 冲突 | 串库或定位错误 | PG 专属名称解析，跨库同名表测试为硬门禁 |
| 客户端尝试把多条写入语句放进同一事务 | 客户端预期整批原子保存 | R2 和 R3 均在写入前拒绝跨语句事务和含写入的多语句协议批次。网格保存仅验收可用的单语句路径 |
| 参数被拼接回 SQL | 错误绑定或额外执行 | 结构化参数 AST/绑定槽，不做文本替换 |
| 执行器一次物化结果 | 慢客户端或暂停 portal 累积结果 | T07 在执行器分配前计量并限制结果物化，限制驻留和编码缓冲 |
| DBX 版本更新改变目录 SQL | 原有客户端路径退化 | 固定版本门禁，升级时比较 SQL/类型清单并重新验收 |
| 为兼容引入存储迁移 | 升级与回滚风险 | OID 映射优先使用现有持久身份，必须迁移时独立设计 |

T01 为中等规模调研，其他任务以 1—5 个主要文件为一个实现单元；语法、
类型、目录函数超出一个单元时继续拆分。不能在未确认 SQL 覆盖前承诺整个
项目的日历工期。T01 的交付必须附 R0、R1 的人日区间、依赖和置信度。

已定事项：仅 Rust、DBX 不改、R1 先行、C++ 不参与门禁。
实施前必须通过 T01 固定的设计事项：PG parser/lowering 路线、逻辑类型接口、
目录 OID 策略、结果内存预算、DBX 实际扩展写入消息顺序，以及 R1 无主键表依赖。
这些决定及对应验收样例写入客户端契约，作为 T02 的实施输入。

## 8. 更新记录

- 2026-12-11：建立计划。按用户说明将 Rust 设为唯一目标，排除旧 C++ 的
  同步维护；采用服务端兼容方案，替代此前验证报告中建议修改 DBX 的路线。
- 2026-12-11：根据静态评审细化只读边界、写入批次、初始化 SQL、默认数据库、
  portal 内存、侧栏分页和无主键表验收。
- 2026-12-11 补齐 R2 写入消息顺序与提交故障验收，明确 T05 和 T07 的验证顺序。
- 2026-12-11 开始实施。协议、只读查询及系统目录的阶段证据见任务清单。
- 2026-12-11 明确执行器取消与 WAL 提交准备的边界。真实客户端及数据库读回证据见 T14。
- 2026-12-11 按 Infinity 的语句级事务设计修订 R3、T17 和 T19。每条有持久写入的 SQL 对应一条 WAL entry。
- 2026-12-11 明确单条 SQL 内的全部持久变更共享一次事务提交，多条 SQL 各有独立的 WAL entry。T17 以 WAL 中的事务 ID、提交时间戳和重启读回验证边界。
- 2026-12-11 将语句级事务和 WAL 验证列入 R2 门禁。R3 沿用同一契约，并增加取消与网格编辑验收。
- 2026-12-11 完成 R0 至 R3 的本地验收。结果预算、固定客户端、原生接口及重启回退的证据见 [任务清单](todo.md)。
