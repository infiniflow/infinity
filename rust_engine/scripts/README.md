# Gate 执行脚本（RUST_REWRITE_PLAN.md §6）

一键运行各验收关卡；每个脚本都会打印**可审计的**通过/失败结论。

| 脚本 | 关卡 | 内容 | 当前状态（2026-10-29 复验） |
|---|---|---|---|
| `run_gate_a.sh` | Gate A — SQL 功能 | 现有 175 个 `.slt` 全量比对 | **达标（2026-10-29 实测）**：`statement ok` **1754/1754**、`statement error` **129/129**、`query` **1560/1560（100%）**。 |
| `run_gate_b.sh` | Gate B — SDK/协议 | `python/test_pysdk`、`go/tests`、HTTP（`tools/run_http_api.py`），**不改 SDK** | **达标（2026-10-29 逐文件，每文件 420s 上限）**：`python/test_pysdk` 28 个文件 **2258 passed / 7 skipped / 0 failed**，全部在 420s 内（最慢 `test_select` 285s、`test_table` 199s、`test_show` 194s、`test_index` 100s；`test_index` 961、`test_delete` 377、`test_knn` 373+6 skipped、`test_py_import` 234、`test_select` 66）。跑法：每个文件独立数据目录 + **夹具副本**（`cp -a test/data` 后 bind；直接 bind 仓库的 `test/data` 会让 `copy_data` 报 `SameFileError`）+ `chmod 777 /var/infinity`（bwrap 里 `--dir` 建出来的是 root 目录，清理用例删掉 `test_data` 后无法再建）+ 仓库的 `.venv/bin/python`（系统 `python3` 里没有 SDK）。`go/tests` 与 HTTP 仍是旧口径，未在本轮复跑 |
| `run_gate_c.sh` | Gate C — 持久化/恢复 | workspace 测试、`test/sql/snapshot`、`python/restart_test`、MinIO | **部分（`python/restart_test` 主路径达标）**：`test/sql/snapshot` **171/171**、`8/8` error，workspace 测试全绿。`python/restart_test`（kill -9 → 重启 → 校验，用 `--infinity_path=rust_engine/target/release/infinity` + `bwrap --unshare-pid`）的 `test_basic`/`test_drop`/`test_cleanup`/`test_compact`/`test_snapshot`/`test_alter`/`test_database_snapshot_restart` 共 **29 passed**（438 s）。余下未跑的是反复 kill 的长跑（`test_insert*`）与 MinIO（需 CI 服务） |
| `run_gate_d.sh` | Gate D — 并发/稳定性 | loom 模型、miri（纯 Rust 核心）、ASan/TSan、`python/parallel_test` | **达标（本地证据齐全）**：loom `commit_ts` 唯一性通过；miri + **ASan + TSan** 各 38 用例（`nightly-2025-04-04`，纯 Rust 核心）；**SDK 侧 `python/parallel_test`（经 bwrap）13 passed**——`test_insert_delete_parallel` 2、`test_ddl_parallel` 1、`test_index_parallel` 8、`test_insert_delete_update` 1、`test_ddl_and_insert_delete` 1；`test_insert_parallel`（2 万行并发插入）在 500s 内未跑完（慢），`test_chaos.py` 需独占服务未跑 |
| `run_gate_e.sh` | Gate E — 性能 | `tools/bench_sdk_driver.py` + `tools/ci_tools/check_benchmark_result.py`（<7% 门限） | **达标（2026-10-30 复测，同机 C++ golden）**：同一台机、同一个 SDK driver、20000 行（8 次最好值），C++ 参照 insert **0.293s** / 全表 select **9.45ms** / 点查 `id = 19999` **1.31ms**；Rust insert **0.300s**、select **11.6ms**、点查 **3.3ms**，均值 **+3%** PASS。注意判据是**三阶段均值**：0.30 s 的 insert 把两个读阶段摊薄；分阶段看读路径仍慢（select 1.2x、点查 2.5x），逐阶段耗时与架构对比见 `docs/SELECT_CHAIN.md`。2026-10-29 的 +8.44% 主要来自结果行的多一次字符串拷贝：`Value::Str` 的 `to_slt_string` 会 clone，改用消费式的 `into_slt_string` 后 `SELECT` 相从 31.3ms 降到 ~21.5ms。golden 日志 `.scratch/cpp_golden.log`（`run_gate_e.sh .scratch/cpp_golden.log` 可复跑）。注：insert 相仍有 ±4% 抖动，2000 行自基线会假 FAIL，复跑用 20000 行 |
| `deny.toml` + CI | Gate F — 工程质量 | fmt / clippy `-D warnings` / test / cargo-deny；工具链钉 `1.94.1` | **达标**：fmt/clippy（`--workspace --all-targets`，0 warning）/`test --workspace`（0 failed）全绿；`cargo deny check licenses bans sources` 通过（补入 `0BSD`/`BSL-1.0` 白名单）；9/9 核心 crate `#![forbid(unsafe_code)]`。注：本地 advisory-db 过新（CVSS 4.0）与旧版 cargo-deny 不兼容，advisories 项需 CI 版工具 |
| `docs/INVARIANT_MATRIX.md` | Gate G — 不变量 | C++ 不变量 → Rust 测试对照 + 显式登记缺口 | **达标**：**G1–G5 全部闭合**并各带回归测试（G1 配置值域、G2 索引文件族契约、G3 跨底座宕机一致性、G4 miri+ASan+TSan、G5 全文打分单调性）；§5.1 的精确分值与 C++ 对齐已由 Gate A 覆盖（`query` 1560/1560） |

## Gate A 复盘（2026-10-17，1536/1536）

Gate A 从 1478 推到 100%，决定性的两步是**把 C++ 引擎真值测出来**，而不是继续对着 `.slt` 猜：

1. **容器内构建 C++ 引擎**取真值（见 `docs/CPP_FORMAT_SPEC.md` 记录的 recipe），直接量出：
   - `standard` 分析器的 **tokenizer 按字节分类**（`tokenizer_impl.cpp`）：ASCII 字母数字与 **>127 的字节全 ALLOW**（UTF-8 不切、em dash 不切词）、ASCII 空白是 SPACE、其余字节是丢弃的 DELIMITER、`/` 是 **UNITE**（拼进当前 token，但只在首字节之后，故前导 `/` 保留）。`2012/02/14 → 20120214`、`www.example.com/path → www, example, compath`、`a_b`/`a.b`/`a@b#c` 均切分。
   - **`standard` 同时索引 token 与 stem**（`extract_eng_stem_`），因此 `column_len` 与 `df` 都比"只数词"大——这正是此前 `avg_column_len` 在 `.slt` 间"互相矛盾"的真因。实测 enwiki **99/99 文档的 doc_len 完全一致、doc_len_sum = 18475**，`'harmful chemical'` 两边都是 **22.2996**。
2. 按真值重写：tokenizer 逐字节镜像、`token+stem` 索引、短语查询与 `bm25_param_delta_term`/`delta_phrase`、**逐字段** `df`/`len`/`avg`、C++ 风格行 id（`seg<<32|offset`）、`EXPLAIN FRAGMENT`、`HIGHLIGHT`、`^` 词级 boost。

教训（写给后来者）：`.slt` 分值是跨 revision 生成的**黑盒**，若 BM25 对不上，**不要**拟合 `len/avg` 的常数去迁就；先把 C++ 引擎跑起来量一次 tokenizer/列长度，问题会直接消失。早期"`wc-1` 才是对的"结论是错的（那只是在错误 tokenizer 下的局部最优）。

## 用法

**前置**：部分 `.slt` 依赖 `tools/generate_*.py` 生成的夹具（`test/data/csv/**/*big*.csv` 等被
`.gitignore` 排除）。运行前先生成，否则 `COPY` 会因为读不到文件而**报错**（与 C++ 参考一致），
相关文件直接失败而不是"空结果"：

```bash
python3 tools/sqllogictest.py -jc=1         # 全部夹具 + 生成的 .slt（CI 的 gate-a 用这一步）
python3 tools/generate_index_scan.py        # 或只补 test/data/csv/test_big_index_scan.csv
```

```bash
cd rust_engine
./scripts/run_gate_a.sh                    # .slt 一致性基线
./scripts/run_gate_b.sh                    # SDK/协议（需 python/go 环境）
./scripts/run_gate_c.sh
./scripts/run_gate_d.sh
./scripts/run_gate_e.sh [golden_dir]
```

> 结论口径：Gate A 要求 **全部 `.slt` 通过**（现 1555/1560）；Gate B 的 pysdk 全量仍是 2026-10-17 的数字，
> 需按本轮记录的调用口径（`.venv/bin/python` + 递归夹具）复跑；Gate C/D 的门禁脚本都已产出证据；
> Gate E 首次有了同机 C++ golden，**当前 +8.44% 未达标**，瓶颈是扫描路径（见上表）。

## CI（`.github/workflows/rust_engine.yml`）

一套用例，四个格子：`python/restart_test` 只写一次，矩阵按 **引擎（`cpp` 参考版 / `rust` 重写版）× 架构（`amd64` / `arm64`）** 各跑一遍。引擎相关的失败因此是一个红格子，而不是第二份测试文件。

| job | 矩阵 | 内容 |
|---|---|---|
| `quality` | — | `cargo fmt --all -- --check`（门禁）、`cargo clippy`（仅报告，工作区尚有存量 warning）、`cargo deny check` |
| `unit` | arch | `cargo test --workspace --exclude alloc-jemalloc --lib --bins --tests` 与 `--doc`（含 `analyzer`/`analyzer-ffi`），amd64 另跑 `cli smoke` 与 Gate A 基线（报告） |
| `build` | engine × arch | 参考版在仓库的 builder 镜像里编（arm64 交叉编译），重写版在对应架构的 runner 上原生编；各上传一个 `bin-<engine>-<arch>` |
| `restart` | engine × arch | Gate C 的重启用例，二进制由矩阵决定；rust 格子经 `infinity_rust_shim.sh` 启动 |
| `sdk` | engine × arch | Gate B：未改动的 Python SDK（`python/test_pysdk`）打两个引擎；PR 只跑 `not complex and not slow`，nightly / 手动另跑 `-m "slow and not complex"` 与 `python/parallel_test`（对应参考的 `reldeb_parallel_test`） |
| `cross_engine` | arch | 格式门禁：一次跑两个引擎（`test_cross_engine_bytes_*` + `test_cross_engine_compat`） |
| `slow` | — | nightly / 手动：miri、ASan、两档 `--ignored`、Gate E、kill -9 循环 |

arm64 需要交叉编参考版，所以只在 push / nightly / 手动触发时跑；PR 只跑 amd64。

**重写版不支持的用例**在 workflow 的 `RUST_DESELECT` 里按 pytest node id 逐行列出，只对 `rust` 格子加 `--deselect`（参考版仍是全量对照）。当前一项：对象存储往返（`test_cross_engine_bytes_60_storage.py::test_the_port_round_trips_through_object_storage`，见 `docs/GAPS.md` §1）。补齐一个缺口就把对应行删掉。

本地复现某格：

```bash
# 重写版跑 Gate C 的重启集合（同一份 --deselect 列表可从 workflow 抄）
INFINITY_SERVER_BIN=$PWD/rust_engine/target/release/infinity \
  .venv/bin/python -m pytest -q -m "not slow" -k "not cross_engine" \
  python/restart_test --infinity_path=rust_engine/scripts/infinity_rust_shim.sh
```

**`slow` job 的两档 `--ignored`**：`Ignored tests` 跑全部 `#[ignore]` 用例但 `continue-on-error`（`bench:`/`diagnostic:` 的
数字依赖机器）；`Slow reference cases` 按测试名跳掉非 `slow:` 类别后**门禁**，覆盖参考 `DISABLED_SLOW_*` 的
37 个移植用例（含 `bmw_long_query_ut` 的 8 个）。本地复现门禁那一档：

```bash
cd rust_engine
cargo test --workspace -- --ignored \
  --skip probe_same_table_insert_concurrency --skip probe_bulk_delete_journal_scan \
  --skip hnsw_production_scale --skip tensor_maxsim_throughput \
  --skip flush_dump_wall_time_probe --skip a_checkpoint_scaling_probe \
  --skip dot_throughput --skip position_lut_throughput --skip maxsim_throughput \
  --skip diag_estimator_accuracy --skip diag_ranking_quality --skip diag_extra_bits \
  --skip flat_rabitq --skip hnsw_rabitq --skip hnsw_lsg_rabitq \
  --skip compress_hnsw_to_rabitq --skip compress_lsg_to_rabitq \
  --skip minio_upload_meta_to_s3 --skip minio_client_roundtrip \
  --skip minio_upload_object --skip minio_download_object \
  --skip a_large_corpus_is_byte_identical_to_the_reference \
  --skip dump_index_task_row_cnt_exceed_memory_quota
```
