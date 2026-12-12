# Infinity Rust PostgreSQL 兼容层任务清单

依据 [plan.md](plan.md)。日期为 2026-12-11。计划评审已核对文档链接、任务依赖及固定 DBX 提交中的初始化 SQL 原文。
实施范围为 Infinity Rust。每项在聚焦验证通过并保存证据后勾选。DBX Desktop 端到端实测记录见 T15、T16 和 T19。
以下新增模块与测试名均为计划名称。每项预计主要改动 1—5 个文件，超出则拆分。

## T01：固定客户端契约及高风险试验

- [x] 完成 T01。见 [DBX 客户端契约](../rust_engine/docs/PG_COMPAT_CONTRACT.md)及[协议样例](../tools/pg_compat/fixtures/queries.json)。
- 交付：固定 Rust/DBX 提交和锁定依赖；从 DBX 的连接、sidebar、表结构、表格
  读取路径提取 SQL、参数 OID、结果模式，区分必经调用与可选探测。
- [x] 固定原样物理连接初始化 SQL 和三列 `String` 结果。记录 DBX 表单填写
  `default_db`、留空（URL 指向 `postgres`，在仅有 `default_db` 时返回
  `3D000`）、填写未知库（`3D000`）的预期，并区分真正省略 Startup 参数时
  的服务端缺省行为。
- [x] 记录普通列表与 `list_table_roots_page_filtered` 的两类 SQL fixtures，
  包括无分区库的第一页、下一页、有筛选请求和各自的绑定类型。采集无主键表
  首开、去掉 `__DBX_ROWID` 的重试、翻页和筛选所需 SQL。
- [x] 固定兼容入口的写入判定和部署条件，核对 DBX 单语句写入的 Execute 后
  是否直接发送 Sync。确定 T07 的单次结果、portal、连接、实例及编码
  缓冲预算，记录分配前计量位置及大结果测试规模。
- 验收：用新编译 Rust 二进制重现旧探针问题；完成最复杂列结构与表分页 SQL
  的解析/绑定试验；记录 parser、类型、系统列、OID 决策及 R0/R1 人日区间。
- 验证：标准客户端复现记录、SQL 功能缺口表；检查 DBX 工作区没有新增适配差异。
- 依赖：无。规模：M。
- 文件：`rust_engine/docs/PG_COMPAT_CONTRACT.md`、
  `tools/pg_compat/README.md`、`tools/pg_compat/fixtures/queries.json`、
  `tasks/plan.md`、`tasks/todo.md`。

## T02：消息 framing 和合法错误响应

- [x] 完成 T02。协议单测和 TCP 恢复通过。实际 DBX 驱动可解码 `0A000`，同一连接仍可发起后续请求。
- 交付：分离 codec，完整解码帧长和消息体；定义合法错误编码及状态转换。
- 验收：截断/负长度/超长/未知消息不 panic；错误可被标准客户端解析；
  扩展错误后的丢弃状态仅在 Sync 后恢复。
- 验证：codec 单测及协议属性测试；运行 `cargo test -p server pg`。
- T02 以 T01 交付的客户端契约和协议样例为实施输入。规模：M。
- 文件：`server/src/pg.rs`、`server/src/pg/codec.rs`、
  `server/src/pg/connection.rs`、`server/tests/pg_compat.rs`（均在 `rust_engine/crates/` 下）。

## T03：按连接绑定数据库

- [x] 完成 T03。TCP 测试验证会话隔离与断线清理，固定 DBX 配置生成的 URL 通过四种选库用例。
- 交付：解析启动参数，验证数据库，注册/清理 engine session，分配连接身份。
- 验收：Startup 省略 `database` 时选择 `default_db`；显式未知库报 `3D000`。
  DBX 连接配置显式填 `default_db` 成功，留空或空白在仅有 `default_db` 的
  实例返回 `3D000`，填不存在的库也返回 `3D000`。另建真实 `postgres` 后，
  留空连接该库。两个库的同名表不串读，断线后清理 session。
- 验证：以原始 Startup、DBX `ConnectionConfig` 生成的 URL 和双连接 TCP 测试
  验收。用 `psql -X` 连接不同库读回各自数据。
- 依赖：T02。规模：M。
- 文件：`server/src/pg/{session,connection}.rs`、
  `executor/src/engine/statements.rs`、`server/tests/pg_compat.rs`。

## T04：执行前的逻辑列类型描述

- [x] 完成 T04。parser、planner 和 executor 聚焦测试通过。用 PostgreSQL `\gdesc` 对照投影类型，确认空表和含 NULL 行的结果描述一致，描述 INSERT 无写入。
- 交付：在 binder/executor 暴露不执行语句的列描述接口，保留逻辑类型、别名、
  可空性和可得的来源；适配既有 Batch。
- 验收：空表/全 NULL/表达式结果描述稳定；int2/float4/时间等不因物理存储
  合并而误报类型；Describe 写语句没有副作用。
- 验证：planner/executor 聚焦单测及对 PostgreSQL 的类型描述比对。
- 依赖：T01。规模：M。
- 文件：`planner/src/binder.rs`、`planner/src/column.rs`、
  `executor/src/engine/pg_compat/{mod,describe}.rs`、对应测试模块。

## 检查点 A

- [x] 启动、错误帧、会话隔离、空结果类型的聚焦测试通过；最难目录 SQL
  的缺口已经列出，未把这一风险留到协议完成以后。

## T05：结构化参数解析与绑定

- [x] 完成 T05 的标量参数路线。已验证显式与推导 OID、`$1` 和 `$10`、绑定后的 NULL 和原样文本。统一 wire 接入由 T07 验收，目录数组表达式由 T11.4 扩展。
- 交付：AST 参数槽，Parse OID 与 OID=0 推导，文本/二进制入参解码。
- 验收：`$1`/`$10` 正确区分；NULL 与包含引号、分号的文本不改变语句结构；
  类型、参数数量及格式码错误返回可恢复的明确错误。
- 用 parser、binder 和解码单测覆盖读写 AST 的参数槽、类型推导与文本/二进制
  格式。用绑定后的 AST 断言参数值保留原有语句结构。标准客户端直连在 T07 验收。
- 依赖：T02、T04。规模：M。
- 文件：`parser/src/{ast,parser}.rs`、`planner/src/binder.rs`、
  `server/src/pg/types.rs`、对应参数测试模块。

## T06：协议值编码与 Simple Query 正确性

- [x] 完成 T06。
- [x] 已接入 Simple Query 的整批只读检查、基础列描述、SQL NULL 和逐语句命令标签。
  `psql` 直连拒绝 DDL、DML、混合语句和 `EXPLAIN ANALYZE` 包裹的写入。原生入口
  回查数据及目录一致。基础标量的二进制编码有字节级测试。
- [x] 普通 SELECT 已用 PostgreSQL AST 和结构化绑定值生成原生查询。覆盖标量常量转换、
  单表 `public` 限定名和参数化筛选。旧式 SHOW 保留文本列，身份函数和目录查询分别在 T08、T11 验收。
- [x] `date`、`time`、`timestamp`、`timestamptz`、`numeric` 支持文本和二进制绑定。
  `--test-values` 通过真实驱动对比 Infinity 与 PostgreSQL 14.25 的二进制结果，字节一致。
- [x] 文本和二进制支持一维 `name[]`、`text[]`、`int2[]`、`int4[]`、`int8[]`
  及 `int2vector`。真实驱动核对空数组、NULL 元素、含转义字符串、非 1 起点的
  数组下标和 INT4 边界。对照文件为 `.scratch/pg-compat/baseline-dktmeian/wire-arrays.jsonl`
  和 `.scratch/pg-compat/oracle-eu5nj5cy/wire-arrays.jsonl`，内容一致。
- 交付：复用 validity bitmap，按逻辑类型编码文本/二进制，修复列名、
  字段数和逐 statement 命令标签。建立两种协议共用的执行前语句效果检查，
  R0/R1 启用服务端只读。Simple Query 预检整条消息，再执行获准的语句。
- 验收：SQL NULL 与字符串 null 区分；所公布 OID 的字节格式正确；
  空结果和多个只读 statement 的结果边界正确。DDL、DML 和带副作用的
  查询报 `25006`，会话设置按支持清单执行。
- 验证：类型边界、NULL、浮点精度和多语句测试，与 PostgreSQL 编码比对。
  `psql -X` 直连验证写入被拒绝，再由原生入口检查表和数据。扩展协议的
  同一规则在 T07 验证，DML 影响行数由 T16 验收。
- 依赖：T02、T04。规模：M。
- 文件：`server/src/pg/{types,codec}.rs`、`server/src/pg.rs`、
  `server/tests/pg_compat.rs`、必要的 executor 描述接口。

## T07：扩展查询和 portal 生命周期

- [x] 完成 T07。Simple Query 和扩展协议的超限请求均返回 `54000`，随后可继续查询。
  结果预算、慢读及断线的 TCP 联合验收见 `.scratch/pg-compat/release-G2SXXE/pg-test.log`。
- 按以下子任务交付扩展协议状态机、结果物化、驻留和发送背压。
- 验收：`query`/`query_typed`/`prepare` 及流水请求均成功；Parse 不执行写入；
  Execute 行数限制、PortalSuspended、关闭及错误后 Sync 恢复正确。标准
  客户端通过扩展协议直接提交写入时收到 `25006`，再查原生数据确认零副作用。
- 子任务完成后，用标准客户端经真实 TCP 验证参数绑定和完整调用序列。
  覆盖 OID 推导、NULL、二进制参数、引号与分号仍作为参数值、错误后 Sync 恢复，
  以及以下内存测试。
- T07.0 依赖 T03、T05、T06。各子任务规模为 S 或 M。
- 文件：`server/src/pg/{session,connection}.rs`、
  `executor/src/engine/pg_compat/mod.rs`、`server/tests/pg_compat.rs`。

### T07 子任务

- [x] T07.0 实现扩展协议状态机。依赖 T03、T05、T06。实现命名/未命名
  statement 与 portal，处理 Parse、Bind、Describe、Execute、Close、Flush、Sync，
  接入 T06 的共用写入检查。用消息序列测试验证流水处理、挂起与续读、错误后
  恢复。主要改动为 PG session、connection 和协议测试。
- [x] T07.1 在结果物化时计量。依赖 T01、T04、T06。用有界批次或在 Batch
  增长、合并前扣减预算。覆盖 Simple Query 与扩展协议的结果生产，达到
  配额后返回 `54000` 并释放已占用预算。用超过上限的大结果确认物化期间
  峰值受限，并覆盖单个超大行。主要改动为执行器的 PG 结果入口、结果构建和测试。
  单表列扫描、常量、虚拟目录和通用执行器的行解码与结果合并已接入预算。
  真 TCP 验证 SELECT DISTINCT 和原生向量 SEARCH 的小结果可执行，大结果在
  物化时返回 `54000`。`SHOW TABLES`、`DESCRIBE` 通过有界目录快照读取，真实
  TCP 测试确认超限时停止复制元数据、返回 `54000`，且连接仍可查询。向量候选合并及
  精确扫描的 top-n 收集器在增长前计量。稀疏搜索计量临时 BMP、索引探测和结果合并的
  缓冲。真实 TCP 测试用一行数据触发按词项范围分配的上限，确认提前返回 `54000`，
  同一连接仍能完成小型稀疏查询。改动前后的测试记录见
  `.scratch/pg-compat/sparse-materialization/`。多向量搜索在 PLAID 质心分数、候选和
  重排、SMVE 投影、EMVB 探测缓冲与命中行复制前计量。旧版和新版用 `psql` 执行相同
  的 SMVE 查询。新版在 2,048 个查询向量的投影超限时返回 `54000`，单向量查询仍返回
  相同记录。证据见 `.scratch/pg-compat/multivector-materialization/`。
  PostgreSQL 表达式转换、列扫描回退与原生执行共用一次预算。TCP 测试覆盖大常量的
  `SELECT DISTINCT` 回退、全文布尔树中只命中一行的大短语位置列表，以及错误后继续
  查询。WAND 工作区和 top-k、全文词项位置列表、rank-feature 载荷及命中行复制均已
  接入计量。证据见 `.scratch/pg-compat/fallback-budget/`。
  融合接管子查询行，在分配候选槽、重排张量及复制结果投影前计量。`psql` 用相同的
  大张量比较改动前后，改动后格式展开超限返回 `54000`，小张量保持相同排名；TCP
  同时验收了错误后的张量重排和 RRF。证据见 `.scratch/pg-compat/fusion-materialization/`。
  `SHOW SNAPSHOTS` 和 `SHOW SNAPSHOT` 异步读取清单，并在读入及解析 JSON 前计量。
  指定名称时仅读取对应清单。`EXPLAIN AST` 与跨表计划的调试格式化在输出增长时计量，
  TCP 测试验收了超限清单和 AST 转义输出返回 `54000`，同一连接随后可读取小快照和
  小计划。证据见 `.scratch/pg-compat/native-introspection-budget/`。
  全文字段回退按倒排游标计量候选，只读取候选或否定查询所需的可见行。分词逐行产出，
  只回读最终命中。真实 TCP 测试覆盖 BM25 与布尔评分下的大 n-gram 文档超限及小查询
  恢复。证据见 `.scratch/pg-compat/field-text-budget/`。
  查询触发的 EMVB 尾部训练在分配残差和训练矩阵前计量，聚焦测试确认超限时缓存保持
  空置。`EXPLAIN` 和 `EXPLAIN FRAGMENT` 的向量及张量展开按输出增长计量。全文过滤
  计量游标跳表、候选和掩码，查询触发的重建按文档预留分词与暂存索引空间。
  IVF 和 BMP 冷加载在解码前预留空间，BMP 聚焦用例确认超限后不发布读者，可在预算
  足够时打开同一文件。最终验证见 `.scratch/pg-compat/release-G2SXXE/`。
- [x] T07.2 约束 portal 驻留和 socket 发送。依赖 T07.0 和 T07.1。
  限制 statement 和 portal 数量，以及单 portal、单连接和实例合计的驻留
  结果，并限制待发送缓冲。用小行数
  Execute、多 portal 挂起、并发慢读和一方断线来验证结果计量、背压、正常
  连接进展，以及完成、Close、Sync、错误、断线后的资源释放。主要改动为
  PG session、connection 和 TCP 测试。
  多 portal 驻留、Close/Sync 释放和单帧上限均通过。两个慢读连接同时保留各自批次，
  第三个连接可正常执行，两条慢读连接分别断开后依次释放各自预算。

## T08：DBX 初始化函数与 R0 验收

- [x] 完成 T08 的初始化函数及客户端验收。
- [x] 在 R0 补齐初始化 SQL 所需的无 `FROM` 表达式、嵌套调用、`::text`、
  `COALESCE` 的解析与绑定。修改 parser、binder 和表达式相关测试，先于函数
  集成验收，复用的通用转换能力供 T11.1 使用。
- [x] 提供 identity SQL 所需函数、产品版本及初始会话参数。外置程序通过
  扩展协议用 `query_one` 原样执行计划 §4.5 的 SQL，断言恰好一行三列并对
  每列 `try_get::<_, String>`，校验连接 ID、实际服务端地址和端口。核对两条
  独立物理连接的 ID 不同。保留实际 DBX 建连时该调用成功的服务端记录，随后
  用同一物理连接执行用户查询。
- 验证：Infinity 外置 DBX 合约测试程序固定依赖来源并保存完整输出，覆盖
  SQL 原样调用、实际建连及后续查询这三步。
- 依赖：T07。规模：M。
- 文件：表达式切片涉及 parser、binder 及对应测试。函数和客户端验收切片
  涉及 `executor/src/engine/pg_compat/functions.rs`、
  `tools/pg_compat/dbx-contract/{Cargo.toml,Cargo.lock,src/main.rs}` 和契约文档。

## 检查点 B：R0

- [x] DBX 和标准 PG 客户端连接后立即查询、参数绑定、NULL、空结果及
  错误恢复通过。原样初始化 SQL 返回三个可解码的字符串。两种协议的只读
  门禁、结果内存上限及释放均通过新编译 Rust 服务的直连测试。

## T09：PG schema 与 search_path

- [x] 验证物理表的 `public.t` 映射、每连接的 search_path、SET/SHOW/RESET、
  `current_schema()` 和 `current_schemas()`。新编译的 Rust 服务通过标准 PG
  驱动测试，以及固定版本 DBX 的 `execute_query_with_schema` 调用和普通预览分页。
- [x] 按当前 search_path 验证 `pg_catalog` 目录与同名物理表的选择顺序。
- [x] `information_schema` 限定名已通过真实 DBX 列结构回退查询。目录名继承同一 search_path 解析规则。
- 交付：当前库 public 映射、目录 schema、PG 名称解析和 SET/SHOW/RESET。
- 验收：`public.t` 不被解释为 Infinity 库 public；DBX 设置/恢复路径成功；
  中文、大小写和含引号标识符解析无歧义。
- 验证：实际 `execute_query_with_schema` 调用及同名表跨连接测试。
- 依赖：T03、T04、T01 的解析路线。物理 schema 和会话能力是 T10 的前置。规模：M。
- 文件：`executor/src/engine/pg_compat/{mod,names,functions}.rs`、
  `server/src/pg/session.rs`、对应测试。

## T10：稳定 OID 及虚拟目录关系

- [x] 完成 T10。
- [x] `pg_database`、`pg_namespace`、`pg_class` 提供有类型的目录关系，读取有界
  RocksDB 快照。固定 DBX 驱动 `list_databases` 成功。`--test-catalog` 覆盖
  跨库同名表、原生索引、重命名、DROP/重建及重启后 OID。
- [x] `pg_attribute`、`pg_type`、`pg_attrdef`、`pg_index`、`pg_constraint` 和 `pg_depend`
  读取同一原生目录快照。直连读取列类型、默认值、索引属性序号和依赖，核对行为与原生 DDL 一致。
- [x] 旧版 `211870787` 创建带 `NOT NULL`、默认值和注释的目录。当前版生成 OID 后，
  旧版重新打开目录并读写、重命名。切回当前版后原 OID 仍为 16384，新增表获得独立
  OID，旧约束、默认值、注释及两条数据可读回。证据见
  `.scratch/pg-compat/baseline-qag25w5y/oid-reopen/readback.json`。
- 交付：库/schema/表/列/类型的虚拟关系及稳定 OID 映射，接入 catalog 快照。
- 验收：重连/重启后身份稳定；DDL 后数据更新；无对象类型提供正确空模式，
  真实存在的索引、默认值和约束不得被伪造或隐藏。
- 验证：catalog 原生入口和 PG 入口互查；重启及 DROP/重建测试。
- 依赖：T04、T09 的物理 schema 和会话能力。规模：M。
- 文件：`executor/src/engine/pg_compat/{catalog,oid}.rs`、
  `planner/src/binder.rs`、catalog 访问接口、对应测试。

## T11：目录查询的 SQL 语义

- [x] 完成 T11。T01 的 22 个 fixtures 通过真实 TCP 逐项执行，核对已支持查询的
  参数与列 OID。`columns_primary` 保留 `0A000` 证据，固定版 DBX 的 compat
  路径返回真实列。只读监听拒绝四条写入 SQL，独立读回证明零生效。
  记录见 `.scratch/pg-compat/baseline-u9f4njif/catalog-fixtures.jsonl`。
- 交付：按 T01 清单补类型转换、JOIN、CASE、EXISTS、ILIKE、数组、ANY、
  regclass 等语义，按以下子任务单独实施。
- 验收：同义 SQL 的空白/别名/参数变化仍有效；空虚拟关系也能通过绑定；
  普通表与目录查询复用语义，不按 DBX SQL 整串匹配。
- 验证：T01 SQL fixtures 全量执行，缺项逐项保留；原生 SEARCH 语法回归。
- 依赖：T05、T10。规模：每个子任务 S/M，禁止合并为一个大实现提交。
- 文件：parser、expression、planner 的对应语义模块及聚焦测试。

### T11 子任务

- [x] T11.1 扩充目录所需的类型转换、限定名、类型别名。改 parser AST/parser、
  binder 及测试（不超过 4 个主文件），依赖 T05/T08/T10。基于 T08 已交付
  的 `::text` 与 `COALESCE`，补 `::regclass`、目录限定名及非法转换验证，
  保留原生 SEARCH 测试。
- [x] `regclass` 转换通过实际 schema 列表、带引号的表定位及转回 OID 和文本的直连验证。
- [x] T11.2：JOIN/LEFT JOIN 与相关 EXISTS。改 binder、subquery lowering、
  对应执行算子及测试（不超过 4 个主文件）；依赖 T11.1。以真实 DBX 表列表
  的空/非空目录输入验证 NULL 扩展和过滤结果。
- [x] 目录 INNER/LEFT JOIN、空关系的 NULL 扩展及相关 EXISTS 已通过直连和真实 DBX 分页验证。
- [x] T11.3：CASE、ILIKE 和目录标量函数调用，复用 T08 的 COALESCE。改 expression、
  binder、兼容函数及测试（不超过 4 个主文件）；依赖 T11.1。验证三值逻辑、
  字符串过滤以及正确结果类型，不用假常量代替元数据。
- [x] 目录 CASE、IN、LIKE/ILIKE 及注释函数已支撑真实驱动的列表与带筛选分页。
  固定版 DBX 用 `text[]`、search_path 可见性及 schema `USAGE` 查到预期表名补全。
- [x] T11.4：数组、ANY、数组下标与 regclass 对象解析。改参数/类型绑定、
  表达式求值、OID 解析及测试（不超过 4 个主文件）；依赖 T11.1/T10。
  验证空数组、NULL 元素、二进制数组与对象不存在时的错误。
- [x] 有真实原生索引的 `pg_index.indkey` 支持 `int2vector` 的零起点下标和 `ANY`。
- [x] T11.5：按选定 R1 路径补 LATERAL、聚合或集合返回函数。先由 T01
  确定必需集合；各算子独立一个子提交，每次不超过 5 个主文件。依赖
  T11.2—T11.4，验收以列结构 fixtures 正确结果为准。若 DBX 合法 fallback
  已覆盖 R1，可记录这些算子暂不需要，但不能修改客户端强制选择 fallback。
  实施的是 compat 路径使用的相关标量子查询、格式函数和整数位运算。DBX 自行从
  使用 LATERAL 的 primary 转入 compat，列结构验收不依赖 primary 的聚合查询。

## 检查点 C

- [x] 最复杂的目标列结构 SQL 或客户端合法 fallback 已可真实执行；
  OID、名称与类型语义明确，没有用空表或版本伪装掩盖查询缺口。

## T12：列库、列 schema、列表

- [x] 完成 T12。
- [x] 固定 DBX 驱动的 `list_databases`、`list_tables` 和带筛选的侧栏分页返回预期数据。
- [x] 真实驱动发送有绑定类型的根表查询。非分区库的无筛选第一页为 `a,b`，下一页为 `c,d`。
- [x] 真实驱动的 `list_schemas` 返回 `public`。T12 的六条查询和 Parse OID 与
  T01 fixtures 一致，`--test-catalog` 会保存并核对实际线上的 SQL 和参数类型。
- 交付：目录函数与注释语义，覆盖 DBX 表筛选、分页和对象列表必经请求。
- 验收：库表集合与原生 catalog 一致；分页无漏项/重项；注释 NULL 和权限
  语义真实，系统 schema 显隐符合客户端查询。
- 验证：外置 DBX 合约测试调用 `list_databases`、`list_schemas`、`list_tables`
  以及 `list_table_roots_page_filtered`。非分区 fixture 含超过两页的表，
  验证无筛选的第一页、下一页和带筛选的请求，检查排序、分页边界和过滤结果。
  记录各请求实际发出的 SQL 与绑定类型，对照 T01 fixtures。
- 依赖：T08、T10 的库表目录，以及 T11 中实现 `regclass`、JOIN、EXISTS 和筛选的切片。规模：M。
- 文件：`executor/src/engine/pg_compat/{catalog,functions}.rs`、
  外置 DBX 合约测试及 fixtures。

## T13：列结构、类型及回退路径

- [x] 完成 T13。
- [x] 固定 DBX 原样 `get_columns` 通过 `information_schema` 回退返回列顺序、逻辑类型、
  可空性和默认值。`--test-columns` 验证空的 42 列表包含全部列，向量按 text 展示，
  并由 `col_description` 读回原生列注释。
- [x] 直连通过 `pg_attribute`、`pg_type` 和 `pg_attrdef` 核对原生列类型和默认值，
  并通过 `pg_index` 与 `pg_depend` 核对实际索引关联。
- [x] 固定版 DBX 的 `get_columns` 原样执行 compat SQL，返回 42 列及原生注释。
  未修改的 Desktop 在网格列标题显示 `display label`；记录见
  `.scratch/pg-compat/desktop-kvpnxd36/`。旧版创建的持久 `NOT NULL` 已在 T10
  核对。旧布局约束 fixture 重开后通过 `pg_constraint` 与 information_schema
  读回实际 PRIMARY KEY 和 UNIQUE 元数据。
- 交付：列元数据、类型格式化、默认值/注释/约束，支持实际目录查询依赖。
- 验收：DBX `get_columns` 返回真实列顺序、类型、NULL 及默认值；
  向量按文档表示展示；空表与宽表不丢列、不报字段数不匹配。
- 验证：DBX primary/compat/information_schema 路径记录；至少一个合法路径
  成功，前置探测失败不能破坏连接或事务。
- 依赖：T10—T12。规模：M。
- 文件：`executor/src/engine/pg_compat/{catalog,functions,describe}.rs`、
  外置合约测试及 fixtures。

## T14：取消查询

- [x] 完成 T14。`psql` 的取消请求收到 `57014`。Rust TCP 用例验证 Simple Query
  与扩展协议取消后可复用连接，错误 secret 和空闲取消不会影响下一次请求，
  取消及断线均可回收已计量结果。执行器测试验证列式扫描拾取取消，事务测试
  验证等待 WAL 提交准备的写入可撤销，进入准备后仍提交并可在重启后读回。
- 交付：CancelRequest、随机 secret、执行器安全点，并把取消接入 T07 已实现的
  结果资源清理。
- 验收：错误 secret 不影响其他连接；长查询在安全点停止后连接可复用；
  取消释放相关结果资源，写入提交结果不因取消被误报。
- 验证：双连接取消、断线及取消/提交竞态测试。
- 依赖：T07、T08；完整取消至少是 R3 门禁。规模：M，执行器安全点可拆子任务。
- 文件：`server/src/pg/{connection,session}.rs`、executor 查询上下文、
  scheduler 取消接口、`server/tests/pg_compat.rs`。

## T15：DBX Desktop 只读验收 R1

- [x] 完成 T15 的未修改 DBX Desktop 界面验收和只读部署说明。R1 发布门禁见检查点 D。
- [x] 留空和未知库分别显示 `postgres`、`absent_db` 的 `3D000`，显式 `default_db`
  建连成功。完成断开重连、多库同名表、带类型的空结果、列结构和服务端只读直连验收。
- [x] 在侧栏设每页 100 张表，加载首批 100 张及第二批 9 张，再用界面搜索筛出 `page_101`。
  本次实测的 PG 原生监听和记录代理均仅绑定 `127.0.0.1`。截图、SQL、结果和二进制哈希在
  `.scratch/pg-compat/desktop-y9brfu0q/`，详见 `acceptance.json`、`wire.jsonl` 和 `listeners.txt`。
  当前执行器取消仍由 T14 交付。
- 交付：固定版本 DBX 的真实界面验证、支持矩阵和部署条件。
- 验收：连接、库树、schema、列表筛选/分页、列结构、表格查询和空结果通过；
  多库同名表无串读；失败后复查和重连可用，停止查询能力据实记录。
- 验证：记录 DBX 表单显式填写 `default_db`、留空和填写未知库的结果，
  展开侧栏验证第一页、下一页和筛选。打开含重复行的无主键基表并验证后续
  翻页和筛选，按 T18.1 留存真实定位投影或现有重试的证据。保存界面截图、
  SQL 与错误日志。另以标准客户端直连重验服务端只读，记录实际监听和访问条件。
- 依赖：T07、T08、T12、T13、T18.1。
- 规模：M。文件：`tools/pg_compat/` 验收入口、fixtures、契约文档、运行证据索引。

## 检查点 D：R1

- [x] 未修改 DBX 的只读浏览全路径通过，完成核心/协议/SDK 回归。
  部署文档写明监听、信任边界和数据库填写规则。两种协议直连验证零写入，
  侧栏分页与无主键重复行的首开、翻页和筛选均有 Desktop 实测记录。

## T16：自动提交 DDL/DML，R2

- [x] 完成 T16。`postgres_autocommit_writes` 默认关闭，仅在显式开启的 PG 监听上启用。
- 交付：受支持 SQL 的 PG lowering、命令标签、影响行数及必要的 RETURNING。
- [x] Simple Query 在执行前校验整条消息。用「有效写入 + 后续报错语句」及
  「有效写入 + 后续有效语句」验证请求整体拒绝，首条写入零生效。
- [x] 扩展协议仅接受写入 Execute 后紧接合法 Sync，随后返回写入结果和
  ReadyForQuery。测试 `Execute → Close → Sync`、插入 Describe 或 Flush、
  第二个 Execute、Sync 前协议错误、Terminate 和断线。确认零写入。可恢复的
  拒绝用例从 Execute 起仅收到 ErrorResponse 和 ReadyForQuery，后续查询可用。
  分属两个已结束请求时，后一个报错，前一个已提交结果保留。
- [x] 在未修改 DBX 的 SQL 编辑器逐条提交建表、INSERT/UPDATE/DELETE，
  检查影响行数和提交可见性。单语句执行失败无部分持久化，事务命令返回
  `0A000`。如支持 RETURNING，提交前处理结果配额和可能失败的编码，验证超限时
  无副作用。
- [x] 界面、命令标签和直连读回证据在 `.scratch/pg-compat/desktop-vt7r9ik3/`。
  固定 DBX 驱动、标准驱动绑定和重启读回见 `.scratch/pg-compat/baseline-3d3l8y0p/autocommit/`。
- [x] 区分已确认无副作用的失败、已确认提交和结果未知，明确各自的客户端结果及
  重试条件。分别在 WAL 追加前、WAL 已追加后的提交后处理注入故障，并覆盖提交后
  传输中断。用独立连接和重启核对可见性及持久状态，确认客户端结果与实际状态一致。
  事务层故障注入验证追加前失败及追加并同步后的错误，后者可从 WAL 恢复；PG 适配按
  WAL 阶段分类，结果未知时返回 `40003`。TCP 用例验证合法 Sync 后断线仍可独立读回写入。
- 验证：比对客户端消息序列，以独立连接读取、目录检查和重启后数据检查判定
  副作用，覆盖至少一次成功写入后立即再执行独立失败请求。R2 的事务与 WAL
  边界由 T17 验收。
- 依赖：T15。规模：M。
- 文件：PG lowering 模块、executor DDL/DML 入口、写入聚焦测试及合约 fixtures。

## T17：验证单条 SQL 的事务与 WAL 边界，R2

- [x] 完成 T17。执行器测试读取了实际 WAL。两行 INSERT 占一条记录，UPDATE 的
  两行删除及两行追加共占另一条记录。两条记录的事务 ID 不同，提交时间戳按语句提交
  顺序递增。随后因 `NOT NULL` 校验失败的多行 INSERT 保持 WAL 记录数为两条，重启
  可读回前两条语句的结果。TCP 测试覆盖两种协议的事务命令拒绝及 `ReadyForQuery(I)`。
  [WAL 验收测试](../rust_engine/crates/executor/src/engine/pg_compat/write.rs#L517)
- 交付：沿用语句级事务和既有 WAL 提交顺序。每条产生持久写入的 SQL 对应一个事务
  和一条 WAL entry。同一条 SQL 内的多项变更共享一次提交，分属多条 SQL 的变更
  各自提交并生成独立的 WAL entry。
- 验收：解析实际 WAL，核对各语句的 WAL entry 数量、事务 ID、提交时间戳和记录内的
  命令。失败语句无部分写入，前一条已提交语句可独立读回，重启后结果一致。故障注入
  沿用 T16 的测试，R3 的取消测试见 T14。
- 两种协议均验证跨语句事务命令返回 `0A000`、非法写入批次零生效，以及恢复后收到
  `ReadyForQuery(I)`。
- 依赖：T16。规模：S。文件：PG 执行器测试、协议测试和部署说明。

## T18：真实行定位与系统列

- [x] 完成 T18。
- 交付：按 DBX 的 `tableoid`/`ctid`/`xmin` 投影及写入谓词定义契约，
  对接真实主键、关系身份、行位置和版本，明确压缩/更新/删除后的生命周期。
- 验收：R1 表格读取不因系统列失败；无主键和重复行不能误编辑；
  不伪造主键、不用不稳定的显示行号定位写入。
- 验证：相同行值、多次更新及 compaction 前后的定位与并发编辑测试。
- 依赖：T10、T13；编辑部分依赖 T16、T17。规模：M，读/写部分分开提交。
- 文件：PG 名称绑定、executor 查询投影/行身份接口、目录模式、对应测试。

### T18 子任务与前置关系

- [x] T18.1 验收无主键基表浏览。依赖 T10/T13。用尚无定位器缓存的 DBX 连接打开
  含重复行且超过一页的表，
  让 DBX 首次请求 `tableoid`/`ctid`/`xmin` 的 `__DBX_ROWID` 投影。可返回真实
  定位值，或在定位列未支持时返回可恢复的 SQL 错误并验证原客户端去掉投影重试
  一次成功。核对翻页和筛选结果、行数和重复行，不用手工改 SQL 代替客户端重试。
  最多 4 个主文件。本项是 T15 的输入。
  实测 `dbx_duplicates_trace` 的原样定位投影返回 `42703`，随后同一连接成功
  执行去定位列的请求。首开、翻页和筛选依次返回 100、25 和 2 行，重复行在首开及
  筛选结果中均可见。SQL、响应和截图见 T15 的运行目录。
- [x] T18.2 验收编辑定位。依赖 T16/T17 及 T18.1。按 DBX 生成的三列谓词
  测试 UPDATE/DELETE。并发更新、行被替换或压缩后，以旧定位器尝试修改，
  特别验证相同 `tableoid`/`ctid` 而 `xmin` 不同时匹配零行。以当期定位器
  重试，确认只修改目标行且重复值行未受影响。最多 5 个主文件，作为 T19 前置。
  固定版 DBX SQL 生成器实测 UPDATE、DELETE 及各自的 `COUNT(*)` 检查。保留当前
  `tableoid` 与 `ctid`，仅替换为上一版 `xmin`，两种写入均影响零行。两条并发的
  定位 UPDATE 合计影响一行。同名跨库表保持原行。原生压缩移动 8 行，旧定位匹配
  零行，新定位在重启后可读回。运行记录为 `.scratch/pg-compat/baseline-2dai172o/row-locator/`。

## T19：DBX 数据网格的单语句保存，R3

- [x] 完成 T19。固定版 DBX Desktop 实测单条 UPDATE、INSERT 和 DELETE，协议返回
  `UPDATE 1`、`INSERT 0 1` 和 `DELETE 1`。以旧定位器保存时，网格报告行已被
  其他会话修改。两条 UPDATE 一起保存时，`START TRANSACTION` 收到 `0A000`，
  两处编辑均未生效。重连后网格值与独立连接一致，`pg_compat_second` 的同名表
  保留原行。截图、协议和独立读回见 `.scratch/pg-compat/desktop-msoz4qrd/`。
- 交付：用固定 DBX 版本验收能走单语句自动提交路径的新增、修改、删除。
- 验收：同名库表和重复行不误修改，过期 `xmin` 匹配零行，单条语句影响多行时整体
  成功或失败。对进入 `executeInTransaction` 的多语句保存验证明确拒绝和零生效；
  取消及断线的最终状态可核实，刷新后值与数据库一致。
- 验证：外置合约测试、DBX Desktop 实际操作及重连检查。
- 依赖：T14、T17、T18。规模：M。
- 文件：外置 DBX 编辑验收程序、fixtures、支持矩阵和证据索引。

## T20：按等级交付及维护门禁

- [x] 完成 T20 的本地交付验收及 CI 配置。本地已运行工作流中的兼容性探针，当前分支的 GitHub Actions 托管运行待触发。
- [x] 固定客户端兼容检查纳入 Rust CI 的必需任务。用本地 Rust 二进制跑通该任务的
  全部探针，工作流通过 `actionlint`。配置、二进制哈希及结果见
  `.scratch/pg-compat/baseline-r793jprk/`。
- [x] 验证 OID 映射前后的 Rust 二进制交替打开同一目录。部署说明已记录回退流程与
  实测能力。Rust 工作区全目标检查、全量测试、Clippy 及格式检查通过。
- [x] 新构建通过固定版 DBX 和标准 PG 客户端全部探针，包含 OID 回退与重启读回。
  原生 SDK 经 Thrift 批量插入，HTTP 更新后两种入口读回一致，重启后 SDK 仍可读回。
  证据见 `.scratch/pg-compat/baseline-f3rowa4z/` 和
  `.scratch/pg-compat/workspace-statement-wal-GciWhdXO/native-sdk/acceptance.json`。
- [x] 加入稀疏及多向量计量前，Rust 工作区全目标检查、Clippy、格式检查和全量测试复跑通过。首次全量
  运行在 HNSW 并发自查询用例记录一次未命中，复跑通过。两次日志保存在
  `.scratch/pg-compat/workspace-statement-wal-GciWhdXO/`。
- 加入稀疏及多向量计量后，固定 DBX 的全部探针、标准 PG 直连、Rust 全目标检查、Clippy
  和格式检查通过。全量测试包含新的稀疏、SMVE TCP 用例与 PLAID 预算测试，三项均通过。
  HNSW 并发自查询再次记录未命中，单独复验通过。客户端运行见 `.scratch/pg-compat/baseline-gdin_2k0/`，
  构建与回归日志见 `.scratch/pg-compat/multivector-materialization/`。
- 加入预算沿用、全文和融合计量后，Rust 全量测试 2,608 项通过、86 项忽略，包含
  HNSW 并发自查询。全目标检查、Clippy、格式检查及固定 DBX 全部探针通过。工作区
  回归与实时查询记录见 `.scratch/pg-compat/fusion-materialization/`，固定客户端
  运行见 `.scratch/pg-compat/baseline-ztncs3vg/`。
- 加入原生元数据、全文字段回退和 EMVB 训练计量后，Rust 全量测试有 2,610 项通过、
  86 项忽略、1 项失败。唯一失败为 HNSW 重启后的自查询，诊断记录确认目标行仍在内存图中，
  标签数和可见行数均为 3,375。新增 PostgreSQL 用例、全目标检查、Clippy、格式检查、
  `psql` 字段回退和固定 DBX 探针均通过。记录见 `.scratch/pg-compat/field-text-budget/`
  和 `.scratch/pg-compat/baseline-3e9y9z38/`。
- [x] 最终运行通过 Rust 全目标检查、Clippy、格式检查及工作区全量测试。全量测试
  2,613 项通过、86 项忽略，含此前偶发未命中的 HNSW 重启自查询。扩展协议大结果
  和两个慢读连接补验后，23 项 PG 聚焦测试通过。新构建通过 `psql`、固定版 DBX 探针、
  OID 回退、原生 HTTP 和 Thrift SDK 重启读回。实测使用固定版 Desktop 的阶段证据
  见 T15、T16 和 T19。记录见 `.scratch/pg-compat/release-G2SXXE/` 与
  `.scratch/pg-compat/baseline-c2gfsnh0/`。后者的 `build.json` 记录已提交版本和二进制哈希。
- 交付：与所选等级一致的能力矩阵、升级/回退说明、固定客户端兼容 CI。
- 验收：该等级所有门禁通过；HTTP/Thrift/原生 SQL 与存储回归通过；
  DBX 生产代码无改动，C++ 不参与维护和验收。
- 验证：`cargo check --workspace --all-targets`、`cargo test --workspace`、
  `cargo clippy --workspace --all-targets`、`cargo fmt --all -- --check`；
  启动新构建 Rust 服务并运行标准客户端、外置 DBX 与界面验收。
- 依赖：交付 R1 时 T15。R2 再要求 T16、T17。R3 再要求 T14、T18.2、T19。
- 规模：M。文件：现有 Rust CI、`tools/pg_compat/`、兼容文档和发布说明。

## 最终检查点

- [x] R0 至 R3 的本地验收已完成。能力边界见 [部署说明](../rust_engine/docs/PG_COMPAT_DEPLOYMENT.md)。
- [x] 构建、测试、兼容矩阵、运行配置、提交与二进制哈希均可追溯。
- [x] 测试输出位于 `.scratch/pg-compat/<run-id>/`，仓库内验收脚本位于 `tools/pg_compat/`。
- [x] 本轮自建实例已停止，交付范围为 Rust 兼容层、测试工具及文档。
