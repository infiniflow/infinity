# 未落盘内存的回收

"未落盘内存"是两块，合起来是本机制的回收对象：

| 内存形态 | 是什么 | 落盘路径 |
|---|---|---|
| append buffer（`TableEntry::pending_rows`） | 已提交、但还没写进块文件的行 | 块文件的写入 |
| 索引 tail（`text` / `sparse` / `mv` / `hnsw_mem` / `ivf_mem` / `spann_mem`） | 已写入索引、但还没封成 chunk 的部分 | `DumpMemIndex` 事务 |

代码里的字段沿用 `unsealed_*` 前缀，它指的就是"尚未封存"，两块都算。

## 1. 两个目的，两条入口

"未落盘内存该什么时候回收"有两个互不相同的答案，它们由两个事件驱动，各自决定访问哪些表：

| 目的 | 触发 | 选表 | 停点 |
|---|---|---|---|
| **进程内存** | `memory_tick` 发现水位高（`reclaim_memory`） | 全部有 unsealed 的表，**按 unsealed 字节降序** | "未访问表的 unsealed 总和 ≤ `memory_low()`" |
| **重启 gap** | 定时 checkpoint 之后（`dump_unsealed_all`） | 全部有 unsealed 的表 | **不设**，每张都 dump |

两者共用 `dump_table`（一张表：块写入 + 封存每个索引 tail），差别只在选表与停点。

**为什么必须是两个入口。** 配额目标管的是"进程现在占多少内存"，而重启 gap 管的是"下次 open 要重放多少行到每个内存索引"（`recover_mem_index`）。一张没人再写的表永远顶不到水位、也就永远等不到回收，而它的 tail 会随着进程存活一路累积。所以 gap 的上界只能挂在时间轴上——也就是 checkpoint 的节奏上。

## 2. 内存压力：`memory.rs::reclaim_memory`

```
memory_tick()                                 // trigger_loop 的 memory 链，每 tick
  → reclaim_memory()
      if !under_memory_pressure() && !requested:  return 0
      1. release_idle_mappings(usize::MAX)    // 丢 symbol + unmap 全部空闲文件
      2. reclaim_unsealed_memory()            // 按 size 排，dump 到 low 以下
      3. trim_allocator_async()               // 每次压力档都跑（与是否 dump 无关）
```

**压力判据是 `under_memory_pressure()`**：`usage > memory_middle()`（`HIGH_PERCENT` = 80%，或 cgroup `memory.high`）。一个不受任何上限约束的进程（ceiling = 0）永远不算有压力。

三个步骤的顺序各有理由：

- **1 在 2 之前**：unmap 是唯一能立刻归还地址空间的动作，且不依赖 dump。注意它必须先丢 symbol——symbol 握着 `Arc<MappedFile>`，有 symbol 的映射句柄数永远不为 0，只 unmap 什么也释放不了。
- **2 的停点用 `memory_low()`**（`LOW_PERCENT` = 70%）：排到 high 就停会在下一个 tick 立刻重跑，把工作集反复踢掉。
- **3 在最后**：`dump_table` 会分配（编码块、构造封存输出），先 trim 等于把 arena 交回去后又立刻要回来。`mi_collect` 是同步的全 arena 扫描，所以走 blocking pool，并且整轮只调一次（每张表调一次会在它的全局锁上串行化整个 fan-out）。

`unsealed_reclaim_requested` 是**外部显式请求**（运维、测试）的入口，与压力判定是 OR 关系。**写路径不会置这个标志**：写入只更新账本，让下一个 tick 的测量结果变差，而那个结果是唯一的判据。

## 3. 重启 gap：checkpoint 之后

**checkpoint 与 dump 是两个独立事务**（块 vs chunk），所以是两个调用，不是 `checkpoint(dump: bool)` 一个开关：

- `checkpoint()` 只做 `flush_storage`：把行写进块文件、发布 chunk、flush store。它跑在 `storage_chain` 上，与该链的 WAL 定时器一起。
- `dump_unsealed_all()` 对每张有 unsealed 的表调 `dump_table`，把索引 tail 封成 chunk。它跑在**自己的 `dump_chain`** 上。

**为什么 dump 要独立成链。** 两个理由，都与它会阻塞谁有关：

1. `dump_index_transaction` 取 `flush_lock` 的**读**锁，而 `storage_chain` 在 checkpoint 期间持有**写**锁；同一条链上顺序执行才安全，但那样 dump 就跑在 storage 链里。
2. 一次 dump 会封存每张表的索引 tail，大目录上要几分钟。若它跑在 storage 链上，链上的 `flush_per_second` 定时器在这几分钟内不执行——期间提交的每一次写入都不会被 fsync，正好是崩溃会吃掉的那个窗口。

**顺序不能倒**：dump 必须在 checkpoint 返回之后。`dump_chain` 靠一个「已完成 checkpoint 计数」等待，而不是自己按 interval 计时，所以它跟随 checkpoint 而不是与它赛跑，checkpoint 失败（只读节点）也不会触发 dump。

`FLUSH DATA` **不**走这条路径：只调 `checkpoint()`，仍由 `[storage] flush_dumps_mem_index`（默认 off）决定是否 `dump_all_memory_indexes`。这是参考版 `PhysicalFlush` 的语义，跨引擎字节门禁依赖它。

**`dump_unsealed_all` 不受退避影响**：它的目的是让 gap 有上界，跳过一张失败的表就是把 gap 留在那里。退避只作用于压力档。

## 4. 一张表的 dump：`dump_table`

两段，顺序固定：

1. **块写入**，持该表的 bottom gate。上界是这个表自己的最新 append ts（不是 `checkpoint_ts()`——后者是最后一个**已完成**提交的 ts，写入路径从中途调用时会把正要排的行排除掉）。
2. **封存每个索引 tail**，不持 gate。这一步要 `flush_lock` 的读锁。

分成两段是因为锁序：checkpoint 先取 `flush_lock` 再等 gate（`admin.rs` → `flush_table`）。若两段合并，dump 就会持 gate 等 `flush_lock`——与 checkpoint 相反，双方静默挂死。

**全链路 async**：块写入的编码与文件 I/O 在 blocking pool 上（`write_blocks_bounded_locked_async`），等待（gate、`flush_lock`、pool job）全是 `.await`。这是并行 dump 的前提。

## 5. 并行 dump

`dump_in_parallel(keys)` 用 `fanout::map_async`，**并发度 = 表数，没有上限**。

可以无界的原因：
- 每张表有**自己的** bottom gate，两表之间不互斥。
- `dump_index_transaction` 取 `flush_lock` 的**读**锁，多个 dump 可共享。
- 每个等待都是 `.await`，排队中的表只占一个 future，不占线程；真正占线程的只有块写入的 blocking job，而 blocking pool 自己有上限。

代价是 O(表数) 个 future 同时存在。

**并发需要一个前提**：`dump_in_parallel` 走 fan-out 依赖 `engine_handle()` 能拿到 `Arc<Engine>` 自引用。`start_background_tasks` 会通过 `attach_bottom_pool` 装上它；**没有装上时退化为串行循环**（与 `run_commit_bottom` 无 bottom pool 时的行为一致）。所以嵌宿主/测试若不起后台任务，dump 是串行的。

## 6. 每表的失败退避

`TableStat` 带 `dump_failures` 与 `last_attempt_ts`（**单调毫秒**）：连续失败 n 次的表在 `1s × 2^min(n,6)` 内不进候选集。这是唯一给一轮封顶的东西——没有它，一张永远失败的表每轮都会重付一次块写尝试与一次 `list_indexes()`。

时钟必须是单调的：失败的一轮可能一次提交都没有，用 commit ts 表达的 deadline 就永远到不了。

一轮什么都没释放时，整轮的 `unsealed_backoff_until` 也被置上一个 tick 的延迟，避免下一个 tick 立刻重走同一批候选。**这条只作用于压力档**（见 §3）。

## 7. 映射回收不在本模块

`reclaim_unsealed_memory` **不碰映射**。丢 symbol 与 unmap 是 governor 的事（§2 步骤 1），因为只有它知道这一轮需要拿回多少地址空间。一个只有映射、没有 unsealed 数据的表因此不是 dump 的候选——`unsealed_table_stats` 只收 unsealed 非 0 的表。

## 8. WAL

两条路径的 dump 都是**真实事务**：`dump_index_transaction` 里 `txn.commit_at(dump_txn, ts)`，带 `TxnOp::DumpMemIndex`（冲突检测）与 `WalCmd::DumpIndex` 帧。

次序是有意的：写 chunk → `sync_index_chunk_files`（逐文件 `sync_all` + 逐目录 `sync_dir`）→ 才写帧。先屏障再写记录，否则断电后会出现"记录存在但文件读到全零"，而这是 open 路径唯一无法识别的状态。

**重放只恢复元数据**：`WalCmd::DumpIndex` 的重放只调 `publish_index_segments`，因为帧里只有 `chunk_id / base_name / base_row_id / row_count / term_count / index_size`。所以 WAL 保证的是"记录与文件的原子性配对"，不是"dump 可重放"：

| 组件 | 在 WAL 里 | 崩溃后 |
|---|---|---|
| chunk 文件 | 否 | 靠 `commit_at` 之前的 fsync：记录在则文件在 |
| chunk 元数据 | `DumpIndex` 帧 | 重放 |
| append buffer 的行 | `Append` 帧 | 重放回内存；再由 `recover_mem_index` 按 chunk gap 建索引 |

**写放大**：每个 dump 花一个 commit ts 并写一帧。定时 checkpoint 现在会 dump 所有有 tail 的表，N 张表 → 每个 checkpoint 最多多出 N 帧。正确性不受影响（checkpoint 之后 WAL 可裁剪），但 `checkpoint_interval` 短且表多时写放大明显，这也是 `flush_dumps_mem_index` 当初默认 off 的原因。

## 9. 配置

```toml
[buffer]
buffer_manager_size = "4GB"     # 上限；水位由它的百分比派生
recovery_budget     = "0s"      # open 时填 gap 的时间预算；0 = 不限
```

| 项 | 默认 | 说明 |
|---|---|---|
| `buffer_manager_size` | 物理内存的 90%（有 cgroup 上限时按它） | `memory_low` = 70%，`memory_middle` = 80%，critical = 90% |
| `recovery_budget` | `0` | `recover_mem_index` 的时间预算 |

**没有"未落盘配额"这个键**。内存压力由进程水位判定，重启 gap 由 checkpoint 节奏界定——两者都不需要额外阈值。

## 10. 约束

| 约束 | 原因 |
|---|---|
| 写路径的检查只记账，不排水 | 在表自己的 bottom half 里取别的表的 gate 会成环；dump 也会把块写与索引封存放进语句延迟 |
| `budget_bytes()` 是 `memindex_total + Σ unsealed_bytes` | 用候选集求和会漏掉不在候选集里的表，退出线就偏了 |
| `reclaim_unsealed_memory` 不碰映射 | 见 §7 |
| `FLUSH DATA` 语义不变 | 参考版只 checkpoint；字节门禁比对 `flush_data()` 之后的目录 |
| dump 在 checkpoint 返回之后 | `flush_lock` 不可重入，见 §3 |

## 11. 测试

| 测试 | 断言 |
|---|---|
| `dump_unsealed_all_takes_every_table_regardless_of_pressure` | 无压力时也 dump 全部表；行仍可读 |
| `a_checkpoint_dumps_and_a_flush_does_not` | `flush()` 不封索引 tail；`checkpoint()` + `dump_unsealed_all()` 封 |
| `dumps_run_in_parallel` | 并发峰值 > 1（探针；串行实现只能到 1） |
| `the_dump_chain_follows_a_completed_checkpoint` | 计数递增才 dump；单独一个 checkpoint 不封 tail |
| `the_pressure_round_selects_a_sole_table_over_the_watermark` | 唯一的超水位表会被选中（先判停再减） |
| `a_pressure_pass_trims_even_with_nothing_to_dump` | 只读引擎在压力下也 trim |
| `pressure_reclaim_includes_a_table_an_import_is_staging_into` | 导入中的表仍是候选，只 dump 已提交部分 |
| `a_failing_table_is_excluded_and_a_write_brings_it_back` | 退避窗口内不是候选；过期后是；写入清零计数 |
| `a_round_that_releases_nothing_defers_the_next` | 退避闸短路一整轮 |
| `a_requested_round_runs_without_pressure` | 显式请求绕过水位判定 |
| `a_table_with_an_index_dumps_every_tail_not_just_the_largest` | 选中即封全部 tail |
| `reclaim_does_not_hold_the_bottom_gate_while_taking_flush_lock` | dump 与 checkpoint 并发不死锁 |
| `one_scan_reclaims_several_tables_and_their_indexes` | 一轮覆盖多表 |
