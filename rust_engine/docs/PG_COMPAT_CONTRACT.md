# DBX PostgreSQL 兼容契约

Infinity 基线为 `448d5caba0c8c408741120aa2bedc2579c644358`。DBX 基线为
`94a57da4eb46242b57cc95c4db4fb0ed995136e1`，驱动的 PostgreSQL 依赖由外置程序
的锁文件固定。PostgreSQL 14.25 是本次目录及协议对照版本。详细目标和任务见
[改造计划](../../tasks/plan.md)和[任务清单](../../tasks/todo.md)。

## 可复现基线

用 `cargo build --locked -p cli --bin infinity` 重建的服务端二进制 SHA-256 为
`899386ffbde54aebd80e4856532f12280e96f05f89171a52cc4a05d5a08877f2`。
标准客户端读得到中文和基本数据，列别名输出 `c0`，SQL NULL 和实际的 `null`
文本显示相同。指定第二个库或不存在的库仍读到 `default_db`。扩展协议返回
`UnexpectedMessage`，DBX 的连接函数返回成功，但同一连接上的后续查询失败。
这些结果保存在 `.scratch/pg-compat/baseline-enckrt7k/`。

固定的 DBX 驱动在真实 PostgreSQL 上完成了 22 种 SQL 的对应调用，包括两种列结构
查询、表预览和单语句写入。抓包在 `.scratch/pg-compat/oracle-ihgrklj9/`，版本化
样例在 [queries.json](../../tools/pg_compat/fixtures/queries.json)。样例中的
`parse_oids` 是 Parse 显式提供的类型，`parameter_oids` 是 ParameterDescription
返回的实际类型。运行方法见[验收工具](../../tools/pg_compat/README.md)。

| 客户端路径 | 服务端契约 |
| --- | --- |
| 物理连接及查询 | 初始化 SQL 使用 `::text`、`COALESCE`、嵌套函数及无 `FROM` 投影。返回恰好一行三列 OID 25，可逐列解码为 `String`。DBX 还会查询连接身份以订阅 Notice。 |
| 启动时选择数据库 | 显式现有库正常连接，显式未知库报 `3D000`。DBX 表单留空发出 `postgres`。实际省略 Startup 的 `database` 参数才使用 `default_db`。 |
| schema 列表及名称解析 | `pg_namespace` 左连接 `pg_description`，常量 `'pg_namespace'::regclass` 必须可绑定。连接设置路径会查询 `current_setting`、`current_schemas`、数组下标及 `ANY`，再执行 `SET` 和 `RESET`。 |
| 表列表及筛选 | 普通列表和有筛选列表各显式绑定三个 `varchar` 参数。无筛选根表首页及下一页各绑定一个 `varchar`，依赖 `CASE`、关联 `NOT EXISTS`、限定名和分页。即使没有分区也发出这些 SQL。 |
| 列结构 | 常规 PostgreSQL 先走 primary。参数为两个 `text`，结果包含 `name`、`text`、`bool`、`int4`。primary 另需 `LATERAL` 和带排序的聚合。compat 保留注释、默认值和主键检查，可作为首个完整目标。`information_schema` 第三层的列注释恒为 NULL，验收包含有注释的列。 |
| 浏览无主键表 | 首次 SQL 可能拼接 `tableoid`、`ctid` 和 `xmin`。对无系统列返回可恢复错误后，桌面侧栏会原样重试普通 SELECT。已采集带定位器和去掉定位器的 SQL、第二页及筛选，自动重试本身由 T18.1 在 Desktop 验收。 |
| R2 独立写入 | DBX 对 CREATE TABLE 先发 `Parse → Describe → Sync`，后发 `Bind → Execute → Sync`。INSERT、UPDATE 和 DELETE 使用 `Parse → Bind → Describe → Execute → Sync`。四条写入的 Execute 后都直接跟 Sync。schema 设置及重置属于独立周期。 |

## T02 的实施输入

- PG socket 为外部输入边界。协议 v3.0 的帧在分配前检查长度，Startup 上限为
  10,000 字节，普通消息上限为 16 MiB，包含长度字段。校验消息体、计数、终止符、
  UTF-8 以及格式码。长度破坏帧边界时结束连接。能确认帧边界的扩展协议错误在
  合法 Sync 后恢复。保留无 TLS 的 `N` 响应和现有受信任访问边界。
- R0/R1 以绑定后的操作和表达式进行只读校验。对 SQL 副作用和未知效果默认
  拒绝，覆盖嵌套语句、物化执行的 EXPLAIN、用户可调用函数以及写盘命令。
  支持的 `SET/RESET search_path` 仅修改当前连接。数据库选择及 session 绑定
  由 T03 完成，权限函数按实际信任模型表达。
- 对照结果表明，原生 parser 在 `$`、`::`、`||` 和简单 CASE 上已无法完成目标
  查询，原生关联 EXISTS 的简化探针也遇到绑定失败。`sqlparser` 0.62 的 PostgreSQL
  方言可解析原样样例。PG 入口采用该方言做语法解析，并把普通查询 lowering 到
  现有执行器可用的结构。目录、参数、关联和类型转换需补通用的结构化表达式及绑定
  能力。Infinity 专有 SEARCH 由原生语法入口解析，再经过同一执行前策略检查。
- 描述接口以列声明和绑定节点确定逻辑类型、列名、可空性及必要来源。常量、参数和
  函数均可在求值前描述。按 PostgreSQL 规则推导出入站 OID，宽度和时间类型与
  `Batch` 的物理表示分别保留。上报版本 `14.0`，`version()` 同时给出 Infinity
  产品及版本信息。
- 原生目录把 `VARCHAR(n)` 存为无长度约束的 `VARCHAR`。结果描述反映存储中
  可核实的约束。显式 PG `::varchar(n)` 的描述携带长度对应的 typmod。
- 原生库、表及索引 ID 的作用域和宽度不同。兼容目录 OID 采用持久化的递增分配
  映射，以原生对象的完整身份作键，保留 PostgreSQL 内建对象和类型的 OID。T10
  独立记录存储位置、原子分配与恢复、已有目录初始化和旧版本回滚 ADR，并对重启、
  DROP 后重建和并发分配做门禁。
- 初始结果预算为每次执行和每 portal 各 16 MiB，单连接 32 MiB，实例总计
  128 MiB，单连接待发送编码缓冲 1 MiB。执行器在每次追加或合并结果、复制变长
  值及保留中间结果前预留字节。portal 接管结果时转移原预留，释放作用域后归还。
  单行、合并或汇总超限时以 `54000` 退出，持续小批量发送和行数限制也使用同一
  预算。T07 先验证 16 MiB 级普通结果和大于上限的一行，再验证多个暂停 portal
  及慢读连接。现有 `run_select` 会返回完整 `Batch`，因此需要在构建路径新增计量
  接口，单靠 wire 侧分批发送无法满足预分配边界。

## 实施工作量

以一个熟悉 Rust 查询引擎的工程师人日估算。R0 约 9–16 人日，置信度中等，
主要取决于执行前类型、参数 lowering 和有界物化。R1 在 R0 之上再约 16–30 人日，
置信度较低，主要取决于目录的稳定 OID、关联表达式和 DBX 实际回退路径。
R2、R3 沿用 Infinity 的语句级自动提交。每条产生持久写入的 SQL 对应一个事务和
一条 WAL entry，同一条 SQL 内的变更共享一次提交。R3 的取消及行版本验收另行核算。
