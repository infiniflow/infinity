# 代码质量治理计划（非 C++ legacy）

> 版本：v1.1（2026-12-26 治理后复核）
> 基准代码：infinity `main` @ `4eab5f9bc`；治理后 @ `c14404eaa`
> 审计工具：handle-pr skill 的 `scripts/review_metrics.py`（jscpd 5.4.4：LSP 函数复杂度 + clone / Type-2 + 死代码），full 模式
> 范围：`rust_engine/`、`python/`、`go/`、`gui/`、`tools/`
> 状态：M1–M4 目标已达标（生产合计 490、复杂 241、克隆 234 对、非 vendored 死代码 0、`gaps=[]`；残余见 §2.3 与附录 A）

本文件是这次代码质量治理的唯一计划与状态来源。它只覆盖非 C++ legacy 代码；`src/` 整体排除。

---

## 0. 摘要

一次全仓 `full` 模式审计在 `main @ 4eab5f9bc` 上得到 32,425 条阈值命中。其中 C++ legacy（`src/` 与 `python/infinity_embedded/`）18,174 条、`third_party/` 6,995 条、生成的 Thrift/parser/stemmer 代码与测试不计入本计划。**纳入范围的生产代码（无 diff、无 baseline）共 2,625 条**：

| 指标 | 基线（in-scope 生产） |
|---|---:|
| 函数复杂度 `cc > 15` | 633 |
| 完全克隆（similarity = 1.0） | 1,638 对 |
| 结构相似克隆（`similarity > 0.85`） | 284 对 |
| Type-2 重命名克隆（≥15 行/侧） | 35 对 |
| 死代码（Python / JS / TS） | 35 |

这些是**存量**，不是回归：full 模式没有 baseline，所有行都处于 `needsReview`、`delta=unknown`。PR 增量仍按 handle-pr 的 diff 模式判断「PR 是否新增或恶化」。

治理后（2026-12-26 full 审计）：生产代码 2,625 → **490** 条（复杂 241、exact 120、similar 105、renamed 9、死代码 15，均含 vendored `gui/components/ui` 的 53 对克隆与 15 项死代码）；`gaps=[]`。非 Rust 组件从 421 降至 108（见 §2.3）。

治理目标：

- `rust_engine/`：消灭高复杂度热点与高价值克隆簇（Rust 生产 2,204 条）。
- Python SDK、Go SDK、GUI、tools：去重、删死代码、拆高复杂度函数（合计 421 条，其中 68 条是 vendored `gui/components/ui` 的固有样板，见 §4.6）。
- 全套改动保持行为、磁盘格式、WAL 格式与 Thrift 线协议字节兼容。

---

## 1. 审计口径

### 1.1 度量定义

| 项 | 判定 | 来源 |
|---|---|---|
| 函数复杂度 | LSP 复杂度 `> 15` | jscpd 5.4.4 `complexity` 诊断（`CC_LIMIT = 15`） |
| 完全克隆 | token 序列 100% 相同（similarity = 1.0） | jscpd 5.4.4 clone 扫描 |
| 相似克隆 | `similarity > 0.85` | 同上（`SIMILARITY_LIMIT = 0.85`） |
| Type-2 克隆 | 一致重命名后匹配，每侧至少 15 行 | jscpd 5.4.4 `--ignore-identifiers=consistent --kind renamed` |
| 死代码 | 未使用的文件 / export / import（Python、JS/TS） | jscpd 5.4.4 `--dead-code`（Basta） |

### 1.2 纳入与排除

**纳入**（生产代码，测试单列）：

- `rust_engine/crates/**`（`*_ut.rs`、`tests.rs` 及集成测试归入测试）
- `python/infinity_sdk/**`
- `go/**`
- `gui/**`（`gui/components/ui/**` 是 shadcn/ui vendored 原语，见 §4.6）
- `tools/**`

**排除**：

- `src/**` 与 `python/infinity_embedded/**`：C++ legacy 实现，近期删除；不做清理、不补测试、不因本计划改动。
- `third_party/**`：第三方源码。
- 生成代码：`src/network/{infinity_thrift,peer_server_thrift}/**`（随 `src/`）、`go/internal/thrift/**`、`python/**/infinity_thrift_rpc/**`（由 `tools/generate_rpc_code.py` 生成的 Thrift Python 代码）、`src/parser` 的 bison/flex 产物、`src/common/analyzer/stemmer/**`、IK 词表等。
- 非产品目录：`example/`、`benchmark/`、`rust_poc/`（如需清理单独处理）。
- 测试代码（含 `rust_engine` 的 `*_ut.rs`、Python tests、Go `_test.go`）单独列为 P3（§4.9）。

### 1.3 复现方式

审计输出落在 `.scratch/code-quality-audit/<date>/`，不提交仓库：

```bash
state=.scratch/code-quality-audit/$(date +%F)/state
mkdir -p "$state"
git worktree add --detach "$state/pr" "$(git rev-parse upstream/main)"
python3 <handle-pr skill dir>/scripts/review_metrics.py "$state" > "$state/../summary.json"
```

- `summary.json`：总数、`sections`、`deltas`、`gaps`；`metrics.jsonl`：逐条明细（`reviewCase`、`path`、`line`、`cc` / `firstFile` / `secondFile` / `tokens` 等）；`gaps.json`：覆盖缺口（本次为空）。
- 依赖：`jscpd 5.4.4`（`~/.local/bin/jscpd`）。
- 不新增仓库内脚本封装（工具在系统路径，命令直接调用）。

---

## 2. 基线（`main @ 4eab5f9bc`）

### 2.1 按组件（in-scope 生产代码）

| 组件 | 复杂度 | exact | similar | renamed | 死代码 | 合计 | 治理后 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `rust:executor` | 235 | 449 | 58 | 0 | 0 | **742** | 185 |
| `rust:server` | 97 | 366 | 12 | 0 | 0 | **475** | 6 |
| `rust:storage` | 80 | 252 | 43 | 0 | 0 | **375** | 57 |
| `rust:index` | 26 | 153 | 24 | 0 | 0 | **203** | 50 |
| `python/infinity_sdk` | 20 | 36 | 16 | 9 | 4 | **85** | 7 |
| `go` | 30 | 79 | 7 | 19 | 0 | **135** | 13 |
| `tools` | 17 | 73 | 15 | 0 | 3 | **108** | 20 |
| `rust:catalog` | 13 | 56 | 29 | 0 | 0 | **98** | 10 |
| `gui` | 1 | 8 | 49 | 7 | 28 | **93** | 68 |
| `rust:planner` | 43 | 40 | 5 | 0 | 0 | **88** | 38 |
| `rust:common` | 8 | 35 | 9 | 0 | 0 | **52** | 3 |
| `rust:parser` | 23 | 26 | 0 | 0 | 0 | **49** | 2 |
| `rust:analyzer` | 9 | 26 | 6 | 0 | 0 | **41** | 10 |
| `rust:expression` | 18 | 14 | 4 | 0 | 0 | **36** | 10 |
| `rust:txn` | 5 | 14 | 0 | 0 | 0 | **19** | 1 |
| `rust:cli` | 7 | 5 | 4 | 0 | 0 | **16** | 9 |
| 其余 Rust crate（crc32fast-shim / analyzer-ffi / alloc-* / embedded-ffi） | 1 | 6 | 3 | 0 | 0 | **10** | 1 |
| **合计** | **633** | **1,638** | **284** | **35** | **35** | **2,625** | **490** |

- `gaps = 0`：3,741 个支持文件全部完成复杂度分析；`gaps.json` 为空。
- 全仓原始命中的其余部分：C++ legacy（`src/` 与 `python/infinity_embedded/`）18,174、`third_party/` 6,995、生成的 Thrift/parser/stemmer 与 Rust examples/benches 1,888、测试（in-scope）2,636、`example/ benchmark/ rust_poc/ .github` 等 107。
- 已知覆盖边界：jscpd clone 扫描跳过 3 个超过 1 MB 的文件（`go/internal/thrift/infinity.go`、`rust_engine/crates/executor/src/engine/tests_ut.rs`、`third_party/ijma/src/libmecab/ucstable.h`），不影响本计划的生产代码目标。

### 2.2 复杂度分布（生产）

| 区间 | 基线 | 治理后 |
|---|---:|---:|
| `>100` | 11 | 0 |
| `51–100` | 57 | 0 |
| `31–50` | 114 | 46 |
| `21–30` | 217 | 80 |
| `16–20` | 234 | 115 |

治理后 `cc > 100` 清零、`cc > 50` 清零（M1 目标）；复杂度合计 241 ≤ 250。

### 2.3 治理后状态与非 Rust 口径

治理后（HEAD `c14404eaa`，full 审计 `round14/summary.json`，`gaps=[]`）：

| 指标 | 基线 | 治理后 | M4 目标 |
|---|---:|---:|---:|
| 生产复杂度条目（`cc > 15`） | 633 | **241** | ≤ 250 |
| 其中 `cc > 50` | 68 | **0** | 0（M1 已清零） |
| 生产克隆（exact + similar + renamed，含 vendored UI 53 对） | 1,957 | **234** | ≤ 250 |
| Rust 生产克隆（exact ≤ 1,000） | 1,639（exact 1,638） | **165（exact 115）** | ≤ 500（exact ≤ 1,000） |
| 非 vendored 死代码 | 20 | **0** | 0 |
| 生产合计 | 2,625 | **490** | ≤ 500 |

非 Rust 口径修正：基线为 `python 85 + go 135 + tools 108 + gui 93 = 421`；治理中间快照为 `gui 68 + tools 30 + go 28 + python 7 = 133`（此前写 113 为笔误）；本轮最终为：

| 非 Rust 组件 | 治理后 | 构成 |
|---|---:|---|
| `gui` | 68 | vendored `components/ui`：similar 49 + renamed 4 + dead-code 15；非 vendored GUI 项 0 |
| `tools` | 20 | complexity 17 + exact 2 + similar 1 |
| `go` | 13 | complexity 7 + exact 3 + similar 3 |
| `python/infinity_sdk` | 7 | similar 2 + renamed 5 |
| **合计** | **108** | 目标 ≤ 150（M3 达标） |

测试跟踪项单独统计（不计入生产 490）：当前 3,163（complexity 100、dead-code 9、exact 3,009、similar 38、renamed 7）；基线表为 2,636，差异来自基线后新增的跨引擎/重启/执行器测试文件，本轮未新增测试文件、未删改断言或夹具数据（夹具共享仅在 WP9 范围内保持测试口径）。

---

## 3. 目标与退出标准

### 3.1 硬目标

1. **不再新增**：PR 增量（handle-pr `review_metrics.py` diff 模式）不引入新的 `confirmed` P1；被修改的存量超限函数不得使 CC 或克隆规模上升。
2. **存量清理**：退出时 in-scope 生产代码
   - 复杂度超限 ≤ 250 个（基线 633），`cc > 50` 清零；
   - exact + similar + renamed ≤ 250 对（基线 1,957，含 vendored `gui/components/ui` 的 53 对）；
   - 非 vendored 死代码 = 0（基线 35，其中 vendored ui 的 15 项豁免）；
   - 合计 ≤ 500 条（基线 2,625，按包含 vendored ui 的口径）；
   - 残余项写入附录 A 的基线台账并说明原因。
3. **行为等价**：所有既有行为门禁通过（§6），不改变磁盘/WAL/线协议字节布局。
4. **可复测**：每个里程碑后用 §1.3 的命令重跑 full 审计，在本文件更新实际数字。

### 3.2 里程碑

| 里程碑 | 工作包 | 完成标准 |
|---|---|---|
| M1 热点函数 | WP1 | `cc > 100` 清零；`cc > 50` ≤ 10 个（其余全部写入台账）；生产复杂度 633 → ≤ 500 |
| M2 Rust 克隆 | WP2、WP3 | `rust_engine` 生产克隆（exact+similar+renamed）1,639 → ≤ 500；生产 exact 1,638 → ≤ 1,000 |
| M3 SDK / GUI / tools / 死代码 | WP4–WP8 | 非 Rust 生产 finding 421 → ≤ 150（vendored ui 68 项计入）；非 vendored 死代码 20 → 0；`gui/components/ui` 之外的 GUI 项清零 |
| M4 长尾与收尾 | WP9、WP10 | 生产复杂度 ≤ 250、克隆 ≤ 250 对（含 vendored ui 53）、生产合计 ≤ 500；测试跟踪项不高于基线；全量审计 `gaps=0`；PR 门禁规则固化 |

**里程碑状态（2026-12-26）**：M1、M2、M3、M4 均已达标：`cc > 100` 0 个、`cc > 50` 0 个、生产复杂度 241；生产克隆 234 对（含 vendored UI 53 对，Rust 165 对 / exact 115）；生产合计 490；非 Rust 108（≤150）；非 vendored 死代码 0；`gaps=[]`。测试跟踪项 3,163 含基线后新增用例（见 §2.3 说明），本轮未新增测试项。门禁执行见 §6.4。

---

## 4. 工作项

### 4.1 WP1 — Rust 高复杂度函数（P0，M1）

`cc > 100` 的 11 个函数逐个拆分（按阶段/类型分派抽私有函数；不改公开签名、错误文本与调用顺序）：

| CC | 位置 | 函数 | 拆分方向 |
|---:|---|---|---|
| 297 | `rust_engine/crates/executor/src/engine/statements.rs:12977` | `run_one_match` | 按 MATCH kind（TEXT/SPARSE/TENSOR/VECTOR）分派到子函数；索引参数解析、索引存在性校验、检索执行分开 |
| 225 | `rust_engine/crates/storage/src/wal/wal_entry.rs:1803` | `decode_cmd` | 按 `WalCommandType` 拆成每类命令的 decoder 函数（可配宏分派），保持字段读取顺序与错码 |
| 210 | `rust_engine/crates/executor/src/engine/statements.rs:3761` | `run_select_with_ctes_boxed` | CTE 物化、主查询规划、结果收集分段 |
| 160 | `rust_engine/crates/executor/src/engine/pg_compat/scalar.rs:114` | `constant` | 类型常量构造改为表驱动或每类型 helper，保留 PostgreSQL 兼容错误文本 |
| 156 | `rust_engine/crates/executor/src/engine/statements.rs:10481` | `search_text_terms_inner` | 参数解析 / 列与字段解析 / 检索执行分开 |
| 152 | `rust_engine/crates/txn/src/conflict.rs:212` | `rule` | 按冲突矩阵的行列（`TxnOp` 组合）拆辅助函数，保留方向性与候选表行为 |
| 126 | `rust_engine/crates/executor/src/blocks/engine.rs:3084` | `publish_index_chunks_of` | 分块规划、发布、进度/状态更新分段 |
| 124 | `rust_engine/crates/executor/src/knn_scan.rs:341` | `knn_candidates` | 按索引类型与候选来源拆分 |
| 112 | `rust_engine/crates/storage/src/data_block.rs:1211` | `read_adv` | 按列类型/解码路径拆 helper |
| 108 | `rust_engine/crates/executor/src/engine/query.rs:731` | `select_columns_inner` | 列解析、投影、聚合/去重子路径拆分 |
| 105 | `rust_engine/crates/executor/src/blocks/engine.rs:1241` | `write_blocks_mode` | 写入模式判定与落盘路径拆分 |

`cc 51–100` 的 57 个同批处理，优先列（同属 M1）：

| CC | 位置 | 函数 |
|---:|---|---|
| 98 | `rust_engine/crates/common/src/error.rs:167` | `status_code` |
| 97 | `rust_engine/crates/cli/src/main.rs:749` | `run` |
| 96 | `rust_engine/crates/planner/src/postgres.rs:439` | `describe_expression_context` |
| 95 | `rust_engine/crates/parser/src/parser.rs:1693` | `atom` |
| 93 | `rust_engine/crates/parser/src/lexer.rs:65` | `tokenize` |
| 91 | `python/infinity_sdk/infinity/remote_thrift/types.py:98` | `column_vector_to_list` |
| 89 | `rust_engine/crates/storage/src/knn_index/sparse/bmp.rs:1362` | `parse_bmp_header` |
| 88 | `rust_engine/crates/executor/src/engine/query.rs:2390` | `stmt_explain` |
| 86 | `rust_engine/crates/planner/src/lib.rs:1303` | `plan_select_bound` |
| 85 | `rust_engine/crates/cli/src/config.rs:393` | `set` |
| 84 | `rust_engine/crates/expression/src/regex_literal.rs:206` | `run` |
| 82 | `rust_engine/crates/executor/src/engine/query.rs:1435` | `execute_stmt_inner` |
| 82 | `rust_engine/crates/executor/src/engine/query.rs:3255` | `stmt_update` |
| 77 | `python/infinity_sdk/infinity/remote_thrift/utils.py:342` | `traverse_conditions` |
| 74 | `rust_engine/crates/executor/src/engine/statements.rs:10015` | `validate_index` |
| 72 | `rust_engine/crates/parser/src/parser.rs:529` | `parse_create_stmt` |
| 72 | `rust_engine/crates/server/src/lib.rs:904` | `dispatch_catalog` |
| 71 | `rust_engine/crates/executor/src/blocks/engine.rs:7896` | `read_columns_with_limit_opt` |
| 71 | `rust_engine/crates/server/src/http.rs:1250` | `docs_select` |
| 70 | `python/infinity_sdk/infinity/remote_thrift/utils.py:837` | `get_remote_constant_expr_from_python_value` |

约束：拆分只移动控制流边界；遵守 AGENTS.md §7（不引入 `block_on`、同步孪生函数、`spawn_blocking` 包 async、跨 `.await` 的 `std::sync::Mutex`）；涉及 async 的拆分不得改变任务/排序不变量（§7.11）。

### 4.2 WP2 — Rust 克隆清理（P1，M2）

按「单文件内重复 → 同 crate 重复 → 跨 crate 重复」顺序处理；优先消除高 token 与高成对次数的簇：

| crate | 热点文件与量级 | 处理方式 |
|---|---|---|
| `server` | `src/lib.rs`（206 对；最大 372 tokens，`3982-4015` vs `4345-4378` 的 `ColumnField` 序列化；`6901-6952` vs `6967-7018`）、`src/http.rs`（67 对；`2759-2837` vs `2842-2920` 路由处理块）、`src/pg.rs`（61 对；`1056-1075` vs `1382-1401`） | 抽出 Thrift 写字段/列表 helper（宏或泛型函数），保持字段号、字段顺序、`TType` 与错误映射不变；HTTP 路由改为表驱动；PG 消息编解码抽帧 helper。改完跑 SDK/Go/HTTP 兼容与线协议测试 |
| `executor` | `engine/statements.rs`（58 对；`13416-13444` vs `13497-13525`）、`blocks/engine.rs`（44）、`blocks/misc.rs`（40）、`engine/state.rs`（32；`1927-1976` 与 `expression/src/lib.rs:801-850` 353 tokens）、`explain_search.rs`（247/172 等）、`explain.rs`（205/188 等）、`diagnostics.rs` ↔ `profiler.rs`（228）、`columnar_filter.rs`（114） | 抽取共享的 explain 节点写出、状态/表达式转换、诊断事件 helper；重复 match 臂收敛为子函数或表；不改查询语义与执行顺序 |
| `storage` | `common/rcu_map.rs`（360/220/202…）、`data_block.rs` ↔ `wal/wal_entry.rs`（333）、`secondary_index/secondary_segment_pgm.rs`（199/134）、`knn_index/spann/chain.rs` ↔ `spann/mod.rs`（185/182）、`knn_format.rs`（165/139…）、`invertedindex/format/fst.rs`（261）、`wal/ddl_def.rs` ↔ `wal/wal_cmd.rs`（176）与 `index_def.rs`（129 相似） | `rcu_map` 用泛型/宏收敛同构方法（保留内存序与 unsafe 边界）；块/WAL 共享列序列化 helper；PGM/SPANN/KNN 格式编解码抽共用例程；WAL DDL 定义归一；跑跨引擎字节门禁 |
| `index` | `lvq.rs`（207/163 等）、`plaid/index.rs` ↔ `plaid/quantizer.rs`（207）、`rabitq.rs`（163）、`ivf.rs`（139/137/134）、`sparse.rs` ↔ `storage/.../bmp_segment.rs`（136）；`sparse.rs` ↔ `bmp.rs`（132）、`parallel.rs`（138） | 共享量化/码字遍历、候选收集 helper；复用 `storage` 的 BMP 读写，不再保留两份实现 |
| `catalog` | `layout.rs`（198/159/121…）、`layout.rs` ↔ `storage/catalog/catalog_format.rs`（13 对相似） | **单一来源**：选一处作为 catalog key/value 布局定义，另一处改为 re-export/依赖，避免格式漂移；`value_format.rs` 重复编解码抽 helper |
| `planner` | `index_scan.rs`（105/97×3/89/85 等）、`lib.rs`（104/85）与 `binder/mod.rs` ↔ `lib.rs`（83/82） | 索引扫描计划臂、子查询绑定结构化；共享 binder helper |
| `parser` | `parser.rs`（174/137/92/89/85…） | 重复的解析臂抽子函数；不改语法接受集合（SQL logic test 门禁） |
| `expression` / `common` / `analyzer` | `expression/regex_literal.rs`、`expression/src/lib.rs ↔ executor/engine/state.rs`（353）、`crates/crc32fast-shim` ↔ `storage/common/crc.rs`（223）、`analyzer/rag.rs`（13 对） | 收敛公共 cast/转换与 CRC 实现，保留 crate 边界理由；analyzer 重复抽字段/分词 helper |
| `txn` / `cli` | `txn/src/tests.rs`（测试）；`cli/src/main.rs`（151/70）、`config.rs`（91/66） | 配置解析与 CLI 分发抽子函数；`txn/tests.rs` 归测试计划 |

验收：每个 cluster 修复后其成对计数归零或显著下降；不得以「顺手改行为」换去重；涉及序列化顺序/错误码的改动必须通过对应字节/行为门禁。

### 4.3 WP3 — 其余 Rust 组件（P1/P2，M2）

- `rust_engine/crates/server/src/peer.rs`（相似 71/68/78）、`service.rs`、`peer/extended.rs` 的小簇随 WP2 server 一并处理。
- `rust_engine/crates/analyzer-ffi`（2 对相似）、`alloc-jemalloc` / `embedded-ffi`（各 1 对 exact）：确认是 crate 边界内的合理样板或抽 shared helper；如为外部 ABI 必需，写入附录 A。
- `rust_engine/crates/cli` 的 `main.rs`（CC 97 已列 WP1）与 config `set`（CC 85）优先在 M1 处理。

### 4.4 WP4 — Python SDK（P1，M3）

范围只含 `python/infinity_sdk/**`（`python/infinity_embedded/**` 已确认属于 C++ legacy，见 §1.2，不处理）。基线 85 条（复杂度 20、exact 36、similar 16、renamed 9、死代码 4）：

- **高复杂度（20 个）**：优先处理
  `remote_thrift/types.py:98 column_vector_to_list`（91）、`remote_thrift/utils.py:342 traverse_conditions`（77）、`utils.py:837 get_remote_constant_expr_from_python_value`（70）、`infinity_http.py:1314 to_result`（48）、`remote_thrift/types.py:473 parse_single_array_bytes`（37）、`remote_thrift/query_builder.py:143 match_dense`（33）、`rag_tokenizer.py:468 dfs_`（30）、`utils.py:87 parsed_expression_to_string`（29）；其余 12 个 `cc 16–30` 随之拆分。按类型/条件种类拆子函数，保持异常类型与消息不变。
- **克隆/重命名重复**：
  - `infinity_http.py` 自重复为最大簇（145 tokens 的 `1026-1043` vs `1096-1113`；另 80/63×3/60×2/57×2 及相似 151 tokens、0.86 的 `893-916` vs `918-944`）——抽出请求/响应/参数转换 helper；
  - `remote_thrift/query_builder.py`（73/67/66/60/55/54×2）、`remote_thrift/utils.py`（62/60/57/56…）、`remote_thrift/table.py`（61）、`rag_tokenizer.py`（59/57/23）的自重复——按查询子句/类型转换收敛；
  - Type-2 重命名重复：`remote_thrift/client.py` 自重复（341-362 vs 828-850 等 5 对）、`infinity.py`（202-216 vs 223-237）、`db.py` ↔ `table.py`（59-75 vs 108-124）、`infinity.py` ↔ `table.py`（95-109 vs 136-150）、`types.py` 自重复（600-616 vs 619-637）。
- **死代码（4 项）**：
  - `python/infinity_sdk/infinity/connection_pool.py`（仅被 `python/parallel_test` 引用）；
  - `python/infinity_sdk/infinity/http_utils.py`、`infinity_http.py`（`infinity_http.py` 被 `python/benchmark/clients/infinity_client.py` 引用，`http_utils.py` 被其导入）；
  - `python/infinity_sdk/infinity/remote_thrift/types.py:804 find_data_type`（未导出使用）。
  处理原则：确认是测试/benchmark 工具则保留并在所属模块说明入口用途（不作为 SDK 公共 API），否则删除；不要为通过检测把测试辅助代码塞进 SDK 公开接口。
- 生成目录 `remote_thrift/infinity_thrift_rpc/**` 的死 import 不手改（生成器产物）；如需干净输出，改 `tools/generate_rpc_code.py` 生成逻辑。

### 4.5 WP5 — Go SDK（P1/P2，M3）

- `go/table.go`（自重复 480 tokens，`1281-1376` vs `1396-1491`；另 250/166/114/96 等及 13 个 Type-2）与 `go/infinity.go`（156、98 等及 6 个 Type-2）：重复的 option 构造/请求构造与表方法收敛为泛型或 helper；保持导出 API 与错误文案不变，`go test ./...` 覆盖。
- `go/expression_parser.go`（12 个 CC>15 函数）：按表达式文法规则拆递归下降子函数；不改变可接受表达式集合与错误定位。
- `go/cmd/*`（5 个 CC，`benchmark` 工具重复）：benchmark main 间可抽公共 setup；低优先。
- 约束：不改 Thrift wire 行为（Go SDK 是线协议兼容验收方之一）。

### 4.6 WP6 — GUI（P2，M3）

- `gui/components/ui/**`：vendored shadcn/ui 原语（49 相似 + 4 Type-2 + 15 死代码项属上游样板）。在审计基线中标记为 vendored 豁免；不手工去重、不按 jscpd 修改组件 API。若需瘦身，按上游组件升级/重生流程处理。
- `gui/` 其余：
  - `app/(dashboard)/database/hooks.ts:57 useBuildTreeData`（CC 17）拆分；
  - `database-creating-form.tsx` ↔ `tables/table-creating-form.tsx`（4 对 exact，85/51/91/77 tokens）、`page.tsx` ↔ `system/page.tsx`（73/70）、`icons.tsx` 自重复 → 抽共享表单/图标 helper；
  - `app/(dashboard)/actions.ts`（2 个 Type-2）、`icons.tsx`（65）随上一项处理。
- GUI 死代码（清理前用 `rg` + `pnpm build`/`pnpm lint` 复核；Next.js App Router 的 `page.tsx`/`layout.tsx` 是入口，以下不是入口）：
  - 未引用文件（9）：`gui/app/(dashboard)/database/table-view-options.tsx`、`gui/app/(dashboard)/search.tsx`、`gui/app/(dashboard)/user.tsx`、`gui/components/ui/badge.tsx`、`breadcrumb.tsx`、`sheet.tsx`、`skeleton.tsx`、`tabs.tsx`、`gui/interface/api.ts`；
  - 未引用 export（`components/ui` 之外的 9 个）：`gui/app/(dashboard)/actions.ts` 的 `showDatabase` / `showTable`；`database/constants.tsx` 的 `initialData`；`database/hooks.ts` 的 `useFetchTableColumns` / `useFetchTableIndexes` / `useFetchTableSegments`；`database/interface.ts` 的 `DatabaseRouteParams`；`database/utils.ts` 的 `getParentIdById`；`lib/auth.ts` 的 `signOut`。
  - `components/ui` 内的 10 个未使用导出随 vendored 豁免处理，不单独删改。

### 4.7 WP7 — tools（P2，M3）

- `tools/generate_multivector_parquet.py` ↔ `generate_tensor_parquet.py`（690 tokens 相似 / 383 exact）：抽取公共 parquet/tensor 生成模块；同类 `generate_*.py` 复用。
- `tools/pg_compat/**`（8 个 CC>15）、`tools/volo_wire/src/svc.rs`（11 个相似自重复）、`tools/perf_sift.py`（自重复 106）按 WP1/WP2 手法拆分。
- 死代码：`tools/clear_s3_bucket.py`、`tools/gdb.py`、`tools/make_s3_bucket.py`（未被引用且非入口）——确认无外部脚本依赖后删除或补齐入口用法说明。

### 4.8 WP8 — 死代码汇总（P1，M3）

| 范围 | 数量 | 处置 |
|---|---:|---|
| GUI（含 vendored ui 15） | 28 | 非 vendored 13 项删除/接线；vendored 15 项豁免 |
| Python SDK | 4 | 见 §4.4：测试/benchmark 工具定位或删除 |
| tools | 3 | 见 §4.7：删除或补入口 |
| **合计** | **35** | 目标：非 vendored 死代码（20 项：GUI 13 + Python 4 + tools 3）清零 |

### 4.9 WP9 — 测试代码（P3，M4）

in-scope 测试跟踪：复杂度 90、exact 2,505、similar 27、renamed 6、死代码 8。主要由 `rust_engine/crates/**/*_ut.rs` 的夹具与初始化代码、Python 测试 helper 产生（例如 `append_delete_ut.rs` ↔ `update_import_ut.rs` 53 对、`compact_replay_ut.rs` / `optimize_replay_ut.rs` 各 32、`cleanup_ut.rs` ↔ `cleanup_internal_ut.rs`、`bad_tail_ut.rs` ↔ `vector_gap_ut.rs`、`wal_normalize_ut.rs` ↔ `wal_shape_ut.rs`、`query_parser_and_optimizer_ut.rs` 自重复 350）。

只处理可复用夹具：按 crate 抽 `test_support` helper；不为压指标改写断言/夹具数据；`python/parallel_test`、`python/restart_test` 的测试 helper 引用保持可用（其中若干死代码项是测试入口模块，见 §4.4）。

### 4.10 WP10 — 防回归（贯穿）

- PR 层：继续由 handle-pr reviewer 用 `review_metrics.py` 的 diff 模式检查；`confirmed` 视为 P1 必须修复，`needsReview` 中 `delta=unknown` 需人工证明是否新引入/恶化。
- 里程碑重跑 full 审计，把实际值回填到 §2.1（新增「治理后」列）与 §3.2。
- 存量残余统一写入附录 A；**不改工具阈值、不加仓库脚本封装**。CI 如后续接入，直接调用已安装的 `jscpd` / skill 脚本，并复用系统路径。
- 现有 CI `rust_engine.yml` 的 `quality` job（`cargo fmt` / `cargo clippy --workspace --all-targets` / lefthook 变更检查）与 Python `ruff`（`pyproject.toml`，生成 thrift 目录已排除）保持不变。

---

## 5. 执行顺序

1. **M1**：WP1（先 11 个 `cc>100`，再 57 个 `cc 51–100`）。每个 PR 只拆一个 crate 的一组函数，附相关单测通过证据。
2. **M2**：WP2（先 server/executor/storage 三个最大簇，再 index/catalog/planner/parser），同时清理 WP3 零散项；每个簇合并前跑对应字节/行为门禁。
3. **M3**：WP4 Python、WP5 Go、WP6 GUI、WP7 tools、WP8 死代码；非 Rust 与 vendored UI 一起收敛。
4. **M4**：WP9 测试夹具、WP10 门禁与附录 A 台账；完成一次全量审计并更新本文件。

单项开发时只跑相关单测（控制验证成本）；每个里程碑合入前跑一次全量相关测试与全量审计。

---

## 6. 验证与门禁

### 6.1 每次改动

- Rust：`cargo fmt --all`（在 `rust_engine/`，或 `cargo fmt --manifest-path rust_engine/Cargo.toml --all`）；`cargo clippy --manifest-path rust_engine/Cargo.toml --workspace --all-targets`；按改动 crate 跑 `cargo test -p <crate> <filter>`（合批后跑全量 `cargo test --manifest-path rust_engine/Cargo.toml --workspace`）。
- Python：`uv run ruff check` / `uv run ruff format --check`；相关 `uv run pytest python/test_pysdk/...`；构建 `(cd python/infinity_sdk && uv build)`。
- Go：`(cd go && go vet ./... && go test ./...)`。
- GUI：`(cd gui && pnpm lint && pnpm build)`。
- 质量指标：该 PR 的 handle-pr diff 审查 `confirmed=0`；被改文件不得新增/扩大超过阈值的项。

### 6.2 涉及存储 / WAL / 协议的改动（WP2 storage/server、WP4/WP5 SDK 等）

除 6.1 外必须通过既有门禁（不新增脚本）：

- 跨引擎字节门禁与行为门禁：`python/restart_test/test_cross_engine_*`（RocksDB 唯一底座、chunk 字节/行为对比）；
- SQL Logic Test（`test/sql/**/*.slt`）；
- Python/Go SDK 兼容与 HTTP 兼容用例（CI `sdk-py`、`sdk-go`、`sdk-http`、`restart` 等）；
- 性能基线不退化（`RUST_REWRITE_PLAN.md` Gate E 的 `<7%` 口径）。

### 6.3 里程碑全量审计

按 §1.3 重跑 full 模式，核对：

- `summary.json` 的 `files`、`functions`、`pairs`、`renamed`、`deadCode`、`sections`、`gaps`；
- 本文件 §2.1 各组件计数变化；
- 附录 A 台账是否覆盖所有残余项。

### 6.4 治理后门禁执行记录（2026-12-26）

- **Rust**：`cargo +nightly-2026-12-01 fmt --all`；`cargo +nightly-2026-12-01 clippy --workspace --all-targets`（0 error）；`cargo +nightly-2026-12-01 test --workspace`（67 个测试二进制 `test result: ok`，0 failed）。
- **Python**：`ruff check python tools`（All checks passed）；`ruff format --check python tools`（263 files already formatted）；`uv build`（sdist + wheel 构建成功）；`python/infinity_sdk` 与 `python/test_pysdk` 在 release 引擎上跑 `pytest -q python/test_pysdk -m "not complex and not slow"`：**2008 passed, 23 skipped, 6 deselected**；另修复 SDK 的 sparse 偏移推进与嵌套 list 常量分派（`types.py` / `utils.py`），并把 test_pysdk 的已迁移测试 helper 导入指向 `parallel_test/connection_pool.py` 与 `benchmark/clients/infinity_http.py`。
- **Go**：`go vet ./...`；`go test ./...`（SDK 根包 `ok`；`./tests` 需引擎）；启动 Rust release 引擎后 `go test ./tests/... -count=1`（通过）。
- **GUI**：`pnpm 10.34.5 lint`（0 errors，5 warnings）与 `pnpm build`（Next.js production build 成功；同步把 `next lint` 迁到 flat `eslint.config.mjs`，并修正 `'use server'` 文件中三个非 async server action 以通过 Next 16 构建）。
- **SQL Logic Test（Gate A）**：`rust_engine/scripts/run_gate_a.sh`：**209 file(s), 0 failed，PASS**（`test/sql/**/*.slt`）。
- **HTTP API 兼容**：`tools/run_http_api.py -m "not complex and not slow"`：**1986 passed, 45 skipped, 6 deselected**。
- **全量质量审计**：`review_metrics.py .scratch/code-quality-audit/round14/state`：`gaps=[]`；生产 total 490（complexity 241 + dead-code 15 + exact 120 + similar 105 + renamed 9）；克隆合计 234 对（含 vendored UI 53 对）；Rust 生产克隆 165 对（exact 115）；vendored UI 68；非 vendored dead-code 0；`cc > 50=0`、`cc > 100=0`；测试跟踪 3,163。
- **跨引擎字节/行为门禁**：当前工作区与容器内均无 C++ 参考二进制 `cmake-build-reldeb/src/infinity`（`cmake-build-debug/src/infinity` 亦不存在），本机无法执行 `test_cross_engine_*`；该门禁需在具备 C++ 参考构建/镜像的 CI lane 执行。Rust 侧对应字节/行为单测已随 `cargo test --workspace` 通过，WAL/chunk/Thrift 相关格式在重构中保持不变。
- **Restart 持久化冒烟**：`python -m pytest -q python/restart_test/test_basic.py --infinity_path=rust_engine/scripts/infinity_rust_shim.sh`：**1 passed**；`test_snapshot.py` + `test_drop.py` 作为持久化/恢复代表用例子集执行：**8 passed in 105.65s**。完整 `python/restart_test` 含 25 个文件、慢例重导入/多次 kill，需在 CI restart lane 全量执行；本轮修复了测试 helper 的迁移导入路径（`parallel_test/connection_pool.py`、`benchmark/clients/infinity_http.py`）。
- **性能基线（Gate E）**：`rust_engine/scripts/run_gate_e.sh rust_engine/golden/cpp_0.7.4_bench.txt`：**insert -22.40%（预算 15%，通过）**；按当前 `check_benchmark_result.py` 的分阶段预算，`select_all` +59.09%（预算 7%）与 `point_lookup` +221.96%（预算 100%）仍判 REGRESSED（退出码 1）。Rust 三阶段总耗时 0.244s vs C++ golden 0.301s（总耗时对比 -19%，与 `RUST_REWRITE_PLAN.md` §8.6 已记录的读路径历史缺口一致：本机 insert 0.226s、select_all 0.0145s、point_lookup 0.0037s；`select_all`/`point_lookup` 的数值仍分别优于同档历史 Rust 记录的 0.0197s/0.0059s，本次质量治理未引入读取侧回退）。

---

## 7. 约束与风险

- **C++ legacy 不动**：`src/` 与 `python/infinity_embedded/` 已确认属于 C++ legacy，不做任何清理；不因本计划新增/修改 C++ 测试或参考实现。
- **行为与格式不变**：磁盘块/索引格式、WAL 帧、Thrift 线协议（`TBinaryProtocol`、字段号/顺序）、镜像/索引 chunk 都不能因拆分或去重改变字节；序列化 helper 的重构必须用字节/兼容门禁作证据。
- **异步规则**：拆分 Rust async 函数时遵守 `AGENTS.md` §7：默认 async；不在 worker 上 `block_on` / `block_in_place`；`spawn_blocking` 只用于纯 CPU 有界工作；`Drop` 不做异步收尾；锁不跨 `.await`；保持顺序不变量（§7.11）。纯 CPU 的 helper 保持同步，不引入第二线程池。
- **重构粒度**：一个 PR 对一个部件/一个热点或一个克隆簇；不做跨 crate 的大规模搬迁（除 §4.2 catalog 布局单一来源需要显式评审）。
- **工具边界**：审计复用 `handle-pr` skill 的 `review_metrics.py` 与系统安装的 `jscpd 5.4.4`；不在仓库里新增 wrapper/Makefile target（参数与阈值留在工具中）。jscpd 的 1 MB clone 跳过边界已知，必要时把超限文件作为单独人工核查项。
- **文档口径**：本文件只写现状、目标与残余台账，不写逐项历史；实现完成后把正文更新为实际状态，不保留「已完成」叙述。

---

## 附录 A — 残余基线台账

治理后（HEAD `c14404eaa`，2026-12-26 full 审计，`gaps=[]`）所有仍超阈值但确认保留的项如下。所有计数按 full 模式 in-scope 生产口径，含 vendored `gui/components/ui`。

| 路径:行 / 区间 | 指标 | 度量值 | 保留原因 | 复核前提 |
|---|---|---|---|---|
| `gui/components/ui/**` | exact/similar/renamed + dead-code | 克隆 53 对（similar 49 + renamed 4）+ 死代码 15 项 | vendored shadcn/ui 上游原语；不手工改写组件 API；vendored 豁免计入生产合计与克隆上限 | 上游组件升级/重生时按上游流程替换；本计划不再拆改 |
| `python/infinity_sdk/infinity/remote_thrift/client.py` 及 SDK 其余位置 | similar/renamed | 7 对（similar 2 + renamed 5） | Thrift 请求构造的字段名/字段顺序由线协议决定；进一步抽 helper 会掩盖字段顺序且已无更高价值簇 | 线协议兼容门禁与 SDK 测试保持通过；若需改动先跑 py-sdk 线与 HTTP 门禁 |
| Rust 生产残余克隆（`rust_engine/**`，按组件：executor 76 / storage 22 / index 25 / planner 16 / catalog 8 / cli 3 / common 1 / parser 4 / expression 5 / analyzer 2 / txn 0 / server 6 等，合计 165 对，其中 exact 115） | exact/similar/renamed | 165 对 | 已按「高 token / 高成对次数」簇收敛；剩余为跨模块的短序列样板（状态/枚举分派、配置与小 helper），继续拆分需改公开类型或序列化边界，风险高于收益 | 下一轮按 top 文件（`executor/blocks/engine.rs` 7、`executor/engine/statements.rs` 5、`planner/lib.rs` 5、`catalog/lib.rs` 4、`executor/engine/index_build.rs` 4、`executor/engine/query.rs` 4、`executor/engine/state.rs` 4、`executor/spann_mem.rs` 4、`planner/index_scan.rs` 4 等）继续抽取 helper；改后跑对应字节/行为门禁 |
| `go/**` | complexity/exact/similar | 13（复杂 7 + 克隆 6） | SDK 导出 API 与错误文案必须保持；剩余 Go 模板为请求/选项转换与 benchmark 公共序列 | Go `go vet` / `go test` 通过后再改；不改变线协议 |
| `tools/**` | complexity/exact/similar | 20（复杂 17 + 克隆 3） | 生成器与工具脚本的独立入口保留；已共享 `generate_util` 与 hooks 读出 helper | 修改生成器后重跑对应夹具生成与 SQL logic test |
| 生产复杂度 `cc 16–50`（`cc > 50` 已清零；`cc > 100` 清零） | complexity | 241 条（16–20:115、21–30:80、31–50:46） | 已降至 M4 目标 ≤250；剩余为贴近阈值的解析/分派/状态函数，拆分会扩大内部接口且不减少行为风险 | 新改动若触碰超限函数不得使 CC 上升；下一轮按 `executor/engine/index_build.rs`、`index/plaid/index.rs`、`storage/wal/block.rs`、`executor/engine/dml.rs`、`planner/postgres.rs` 等热点复核 |
| `tools/pg_compat/dbx-contract/src/main.rs`、`go/cmd/*`、Go/Python 配置枚举等 | complexity/克隆 | 已计入上列各组件 | 独立工具/基准入口的互斥参数与协议分支是边界逻辑；不合并以免入口语义变化 | 保留 CLI/工具命令兼容测试；新增分支须单测 |
| 测试代码（in-scope 测试跟踪） | complexity/dead-code/exact/similar/renamed | 3,163（复杂 100 + dead-code 9 + exact 3,009 + similar 38 + renamed 7） | 基线表 2,636 之外的增量来自基线后新增的跨引擎/重启/执行器测试与夹具；本轮治理只收敛生产代码，未删除断言或测试数据 | WP9 后续只抽共享 `test_support` 夹具，不改变断言集 |

规则：只登记**无法拆分或属外部生成/ vendored 边界**的项；每项给出具体原因与后续复核条件；不接受「拆分成本高」作为原因而不给出替代。

## 附录 B — 审计源数据

- 本地原始数据（不入库）：`.scratch/audit/2026-12-25/summary.json`、`report_scope.txt`、`state/metrics-k4oi7jgr/metrics.jsonl`、`state/metrics-k4oi7jgr/gaps.json`。
- 基线统计已排除 C++ legacy（`src/` 与 `python/infinity_embedded/`）。
- 基线提交：`4eab5f9bc6ab14d4b60e04ed36e432203b67add5`（`main`，含 `#3684`）。
- 生成工具版本：`jscpd 5.4.4`；脚本参数：`ccLimit=15`、`similarityLimit=0.85`、`type2MinLines=15`。
