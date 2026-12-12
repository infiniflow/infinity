# PostgreSQL 兼容基线

从 `rust_engine/` 构建服务端和外置 DBX 探针。探针使用固定 DBX 提交和该版本
的 PostgreSQL 依赖补丁，初次构建需要能访问 Git 与 crates.io。

```bash
cargo build --locked -p cli --bin infinity
cargo build --locked --manifest-path ../tools/pg_compat/dbx-contract/Cargo.toml --target-dir ../.scratch/pg-compat/dbx-contract-target
```

回到仓库根目录运行下列命令。需要 `psql`、根目录的 `uv` 环境及可用的 Docker。
第一个命令通过 Rust 原生 HTTP 入口准备数据，然后从 PG 入口采集基线。第二个
命令启动固定镜像的 PostgreSQL 14，对照测试会通过 DBX 驱动在本次测试库写入数据。
第三个命令验证 PostgreSQL 方言可以解析记录的原样 SQL。

```bash
uv run --no-sync python tools/pg_compat/baseline.py rust_engine/target/debug/infinity --probe .scratch/pg-compat/dbx-contract-target/debug/infinity-dbx-contract
uv run --no-sync python tools/pg_compat/oracle.py .scratch/pg-compat/dbx-contract-target/debug/infinity-dbx-contract
.scratch/pg-compat/dbx-contract-target/debug/infinity-dbx-contract --parse-fixtures
```

运行输出记录在 `.scratch/pg-compat/`。基线的 `psql.jsonl` 与 `dbx.stdout` 逐项
报告结果，`dbx.exit` 保存探针退出码。原始 PG stub 下预期存在查询失败记录。
CI 使用 `--require-probe-success`，在保存记录后以失败退出。
Oracle 的 `wire.jsonl` 包含消息顺序、SQL、参数 OID 和结果类型。两种运行均由
脚本清理自己启动的服务。兼容目标及实测范围见[客户端契约](../../rust_engine/docs/PG_COMPAT_CONTRACT.md)。

在支持启动时选库的构建上，为 `baseline.py` 添加 `--test-startup`，并用外置 DBX
程序作为 `--probe`。脚本用实际的 DBX `ConnectionConfig` 生成 URL，记录显式库、
未知库、留空和空白字段的结果，然后创建真实 `postgres` 库并重验。

在只读版本上可再加 `--test-read-only`。脚本用 `psql` 提交写入、混合语句和包裹
写入的 `EXPLAIN ANALYZE`，检查 `25006`，并通过原生入口对比目录和数据。

加上 `--test-identity` 可验收 DBX 物理连接初始化。探针在两条标准驱动连接上
检查原样初始化 SQL 的三列字符串、不同 backend ID 和服务端实际地址与端口。
随后用固定 DBX 驱动连接并查询。`identity/wire.jsonl` 记录该连接自己的初始化
查询及其成功响应。

`--test-catalog` 验证有界目录查询、同名表跨库的对象身份、重命名、删除重建和重启。
指定 `--probe` 时也会对照 T01 fixtures 核对原样 DBX 的库、schema、表和分页查询，
把实际 SQL 及 Parse OID 记入 `wire.jsonl`。

`--test-columns` 使用同一 DBX 驱动读取空的 42 列表，检查列顺序、可空性、默认值
及向量类型映射。`columns/dbx.stdout` 和 `columns/wire.jsonl` 记录固定驱动返回的
完整列信息及 compat 回退。`desktop.py --column-comments` 准备列注释界面验收用表。

`baseline.py` 和 `oracle.py` 的 `--test-values` 使用同一个 `tokio-postgres` 探针检查
日期、时间、时间戳、带时区时间戳及 `numeric` 的二进制结果。

Linux 上用 `desktop.py` 启动真实 DBX 和 Infinity。先从固定 DBX 提交构建 Desktop，
再用 Xvfb、IceWM、D-Bus 和 AT-SPI 在私有显示环境中执行界面操作。

```bash
uv run --no-sync --with dbus-next==0.2.3 python -u tools/pg_compat/desktop.py rust_engine/target/debug/infinity /path/to/dbx
```

填写脚本输出的 `postgres_port`，即可通过本机记录代理连接。脚本将 SQL 和响应写入
`wire.jsonl`，记录两份二进制的散列，并打印供截图使用的 `display`。脚本的 stdin
接受 `agent-desktop` 参数数组，输入 `null` 后停止自己创建的进程。侧栏分页验收使用
每页 100 张表的设置。

`baseline.py --test-autocommit` 在同一次测试中另启可写监听实例，验证真实 DBX 写入、
标准驱动参数绑定、独立连接读回和重启持久性。`desktop.py --autocommit` 将同一模式
用于隔离的 DBX SQL 编辑器验收。
可写 Desktop 启动同时准备两个数据库中的同名 `grid_rows`，供单语句网格新增、修改、
删除、过期定位和多语句保存拒绝的验收使用。

`baseline.py --test-cancel` 向执行 `SELECT pg_sleep(60)` 的 `psql` 发送 SIGINT。
`cancel.json` 记录 `57014` 和客户端结果。Rust TCP 用例验证同一连接继续查询，并覆盖
错误 secret、扩展协议取消、结果释放与断线清理。

`baseline.py --test-locator` 调用固定版 `dbx-sql-data` 生成网格的 UPDATE、DELETE 和
行数检查 SQL，通过真实客户端校验重复行、旧 `xmin`、并发更新和二进制定位字段。
`row-locator/readback.json` 记录跨库隔离、原生压缩及重启读回结果。

`baseline.py --previous-binary /path/to/older/infinity` 用两个 Rust 二进制轮流打开
同一个隔离目录，核对升级前后的列约束、默认值和注释，验证旧版回退仍可原生读写，
并确认重新升级后保持 OID。前置版本实测使用 `211870787`，证据记录在 `oid-reopen/`。

Infinity 的 `baseline.py --test-values` 和 PostgreSQL 14 的 `oracle.py --test-values`
均输出 `wire-arrays.jsonl`。其中包含真实驱动传输的一维数组二进制结果及带自定义起点的
下标结果，可直接比较两个文件。探针同时断言数组中的空字符串与 NULL、`ANY` 的
真假与未知结果，以及 `ARRAY` 构造器返回的元素。
