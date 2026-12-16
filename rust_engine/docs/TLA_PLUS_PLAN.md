# TLA+ 适用场景调研与实施计划

> 目标：在不改变 Rust/C++ 技术栈的前提下，用 TLA+ / PlusCal 对 Infinity 中**并发协议与崩溃一致性**类设计做有界模型检查，把靠测试与 review 才能发现的交错问题前移到设计阶段。
> 范围：仅覆盖协议级不变量；不替代 `cargo test`、loom、Miri/sanitizer、字节门禁与性能门禁。

## 1. 现状与判断

仓库已在 `rust_engine/tla/` 落地 S1–S6 六个 TLA+ 模型与 CI `tla` job（映射、配置、变异与发现见 `rust_engine/tla/README.md`）。启动前已有的并发验证主要是：

| 手段 | 覆盖 | 局限 |
|---|---|---|
| `cargo test --workspace`、`.slt` | 功能、恢复、重启、部分竞态回归 | 只覆盖可枚举的调度顺序；高价值交错往往靠特定窗口触发 |
| loom（`txn/src/lib.rs` 的 `commit_ts_allocation_is_unique_and_ordered`） | `reserve_commit_ts` 的原子预留（ts、`turns`、`Reserved` bottom 同一临界区）与有序 bottom 队列 | 只覆盖单个局部协议；事务、checkpoint、恢复、后台任务尚未建模 |
| `docs/INVARIANT_MATRIX.md` | 逐条不变量到测试的映射 | 说明「已有测试」，不证明任意交错下成立 |
| 字节门禁 / 跨引擎门禁 | 磁盘格式与参考一致 | 不验证控制流层面的活性与崩溃窗口 |

Infinity 的 Rust 引擎已经出现过多类典型的时序/协议缺陷：checkpoint 与 DDL/append 交错、尾巴清理与并发写、行分配跨段、索引覆盖口径、锁序与阻塞池饥饿、后台 dump 与 drop/重启。它们共同的特征是**状态机存在并发交错或崩溃窗口，而单元测试只能抽样**，正是 TLA+ 收益最大的部分。

## 2. 候选场景与优先级

### P0：优先建模（收益最高、边界清楚）

#### S1. 事务提交与可见性协议（`TxnCommit`）

对应代码：`rust_engine/crates/txn/src/lib.rs`（`reserve_commit_ts`、`turn_wait`、`commit_deferred_locked`、`commit_at_deferred_with`、`flush_after_commit`、`finish_bottom`、`wait_visible`、`last_appended`、`kv_clock`）、`notes` 中 `docs/THREADS_TO_TOKIO.md` 对迁移的约束。

建模对象与动作（按真实顺序拆分，不能合并成一步）：

1. `reserve` 是一个临界区：取偶数 `ts`（`prepare_commit_ts += 2`）、加入 `turns`、并把该 ts 以 `Reserved` 状态放入 `bottom_txns`（对应 `GetWriteCommitTS` 的原子登记）。`WriteTurn` drop 在释放 turn 后先取消仍为 `Reserved` 的 bottom 条目，已进入 commit 的条目保持 `Pending`/`Done`。
2. 进入提交序：`turn_wait(ts)` 等待所有更小 ts 的 turn 释放；之后才取 `commit_lock`、`register_bottom`（`Reserved → Pending`）、追加 WAL。
3. 在冲突检查与 WAL 之前：`register_bottom(ts)`、`note_candidate`、冲突检查（`Retry` / `NoRetry`）、可选 aborted。
4. 冲突通过后：`before_wal` 回调可分配 append 的行号范围；构造并串行追加 WAL 帧，更新 `last_appended`；应用 KV/目录批写。
5. turn 释放后的 fsync（`flush_after_commit`）：失败时调用方得到错误，但 `finish_bottom(ts)` 仍然推进队列（条目可能已写入 WAL/磁盘）。
6. 事务持有 `WriteTurn` 期间被 abort/panic 丢弃：`turn_done` 释放 turn；冲突失败也调用 `finish_bottom`（ts 已消耗、留下空位，不回退时钟）。
7. **独立系统写事务**：checkpoint/`cleanup` 的 `write_checkpoint`/`append_cleanup` **先取 `commit_lock`**，再调用 `reserve_commit_ts`（临界区内按 `turns` → `bottom_txns` 加锁取 ts、加入 `turns` 并登记 `Reserved` bottom），随后写 WAL/帧、`note_standalone`、`register_bottom` + `finish_bottom`，**不调用 `turn_wait`**。它们仍可能在 WAL 顺序上越过更小的预留，但 bottom 预留保证 `current_ts` 不会越过该更小 ts。
8. 并发动作：checkpoint（读 `current_ts`、`last_appended`）、cleanup（读 applied/mirrored，见 S3）、读者取 `begin_ts = current_ts + 1`。

核心不变量：

1. `commit_ts` 唯一、严格递增、为偶数；任何成功或失败的 `reserve` 都不复用 ts；中止/丢弃的预留只会在成功提交集合中留下缺口，但不会让时钟倒退或提前越过未完成项。
2. `current_ts` 只在 `bottom_txns` 中**连续已完成**的前缀推进；乱序完成的 bottom 不能先可见，队首未被释放时后来的提交不得卡死或越过它。冲突失败、同步失败、丢弃的 turn 都必须最终从队首移除，不能永久堵住更小的/更大的 waiter。
3. 读者在 `begin_ts` 上可见的集合等于所有 `commit_ts < begin_ts` 且已完成 bottom 的已提交事务的完整效果；不出现某事务部分写入被看见，也不出现相同 `begin_ts` 下集合漂移。
4. 普通提交的 WAL 追加顺序严格跟随 `turn_wait`/commit-ts turn 顺序（不得绕过 `turn_wait`）；`last_appended` 单调且只在真正追加后提升。独立系统写事务不受 turn 约束，仍可持有 `commit_lock` 取得更大的 ts 并越过更小的预留（例如更小预留尚在 `turn_wait` 或等待 `commit_lock`）；模型须显式允许这一顺序并用 `TxnCommitWitness.cfg` 证明其可达，同时检查其后的普通提交、bottom 发布与 checkpoint/cleanup 观测仍然自洽，不得声称所有 WAL 帧一律按 commit ts 排序。物理 WAL 追加/同步代次由 Rust 侧 `append_seq` 与回归测试覆盖。
5. `fsync` 返回错误后：调用方看到错误、时钟仍推进（避免队列卡死），但磁盘上可能存在该帧；这一不确定性由 S3 的恢复语义收口。
6. 预留的原子性：`reserve` 取 ts、加入 `turns` 与登记 bottom 在一个临界区内，普通 writer 只能在 `turn_wait` 后写 WAL；独立 checkpoint/cleanup 虽不等待 turn，但它的 bottom 预留与所有更小预留一起参与 `current_ts` 的连续前缀推进。`SnapshotStable` 检查已取定 `begin_ts` 的读者可见集合不会随后续提交改变。

验收：TLC 在小配置（2 个写事务、1 个独立写、1 个读者、有界步骤）下完成穷举；基础配置包含 `SnapshotStable`，`TxnCommitSnapshot.cfg` 为专项回归，`TxnCommitWitness.cfg` 证明独立写越过更小预留的窗口可达。必须用变异测试证明以下注入会触发具名不变量反例：乱序推进 `current_ts`、跳过未完成 bottom、同步失败后不调用 `finish_bottom`、丢弃 `WriteTurn` 不释放 turn、绕过 `turn_wait` 直接追加 WAL、移除预留时的 bottom 登记（`no_bottom_reservation` 触发 `OrderedDonePrefix`）。

#### S2. checkpoint 与并发 append / DDL / compaction（`CheckpointSchema`）

对应代码与文档：`executor/src/engine/admin.rs`（`flush_storage`、`flush_table`）、`executor/src/blocks/engine.rs`（`write_blocks_mode`、`write_blocks_bounded_async`、`write_blocks_flat`、`flush_blocks`）、`executor/src/engine/statements.rs`（`run_commit_bottom`）、`executor/src/engine/dml.rs`（append/update/delete）、`docs/ALTER_CHECKPOINT_RACE.md`。

建模对象：

- 表的列 schema 时间线：列 id 单调、永不复用；每列有 `create_ts` 与 `retired_at`；`schema_at(T)` 只选中 `create_ts <= T` 且（`retired_at` 不存在或 `> T`）的列。
- 表内状态：`pending_rows` 按列 id 存放（含退役列 `retired` 集合与显式 `row_ids`）；`block_rows`/`mirror_rows` 是已落盘行集；`mirrored_floor` 是该表已成功镜像的 bound。
- 表级 `bottom_gate` 串行化同一表上的写块/清尾巴/compaction；不同表可并行。DDL 不是单一动作：**目录/缓冲侧**的 DDL（catalog 更新、`patch_buffered_add_columns`/`patch_buffered_drop_column` 等）与**需要 gate 的块文件侧**（`add_column_files_async` 等待 bottom gate）分开建模，不假设整个 ALTER 都在 gate 内完成。
- 动作序列：
  1. checkpoint 在进入各表 gate **之前**采样全局 `bound_ts`（遍历各表时复用这个值）；之后才为每张表取得 gate。因此某张表取得 gate 时可能已经过了其他表/其它提交，`bound_ts` 可以早于 gate 获取时刻，期间提交的新行留在缓冲。
  2. 由 `schema_at(bound_ts)` 得到 `encode_meta`，用**它**（不是 live `meta`）构造列文件与 `keep` 集合（`version` + 每列文件 + outline）。
  3. 先按 `keep` 清扫块目录中的多余文件（sweep 在写之前）；再写列/outline 文件与 `version`；再发布 `catalog|seg|...`/`catalog|blk|...`；再更新内存 `block_index`、`block_rows`、`mirror_rows`。
  4. 清缓冲：只保留 `row_ids` 不在本次实际写入集合 `written_ids` 中的行（不能按输入集合、不能按 bound、不能清空整个缓冲）；丢弃 `retired_at <= bound_ts` 的退役列单元。
  5. **实际代码行为与完整性分开建模**：`flush_table` 返回 `packable`；`flush_storage` 的 `mirrored_ts.store(bound_ts)` 由 `flush_blocks` 的「所有表都返回 packable」结果驱动（`admin.rs:1468`），并不直接检查未清缓冲是否为空。模型**按实际代码**从「所有表 packable 返回 true」推进 `mirrored_ts`，同时独立维护 `all_written`/镜像完整性（本次应写行是否全在 block、是否仍有 `<= bound` 的未镜像缓冲行/并发提交）作为独立状态并单独断言；二者不一致（packable 返回 true 但完整性不成立）必须作为模型发现，而不是提前把 `mirrored_ts` 的推进条件加强成「完整性成立」来掩盖。非 packable 表的可见查询会合并内存缓冲（`query.rs` 的 snapshot 路径），其快照正确性按合并缓冲后的结果检查，不对没有镜像的表套用「镜像即全部」不变量。
  6. 并发 append/DDL/compaction：块文件部分在 gate 排队，目录/缓冲侧 DDL 可与 gate 交错；commit 在 gate 外完成时其行留在 `pending_rows` 供下一个 bound 使用。
- 崩溃动作与重开（与 S3 共用存储模型接口）。

核心不变量：

1. 任一成功完成的 checkpoint 在 `bound_ts` 上的块镜像包含且仅包含该表 `commit_ts <= bound_ts` 的已提交行；非 packable 表不推进 `mirrored_floor`，未写入的行留在缓冲；独立完整性断言检查每个 packable 表在 bound 上的行是否全部镜像，不能把 `flush_table` 返回的 `packable` 直接当作完整性结论；若实际代码的 `mirrored_ts` 在完整性不成立时仍因 all-packable 返回而推进，模型应暴露该差异；非 packable/有缓冲行的表的可见快照通过缓冲合并得到正确结果。
2. 每个单元格按行记录时的列 id 落盘；`encode_meta` 的列集、`keep`、本次写出的文件与 `version`/catalog 发布内容一致。`DROP COLUMN` 在 bound 之后发生时，bound 仍需要的旧列文件保留；在 bound 之前退役的列不得写出。块目录中允许**保留**不再被 live schema 需要的退役/旧文件（等待 cleanup/删除标记），不要求立即删除；只禁止把保留的旧文件当作当前列读取或让 catalog 引用不存在的文件。
3. 清扫发生在写入之前，且 `keep` 不误删本次要写出的文件；不出现「文件已删/未写但 catalog 已发布」或「catalog 指向缺失文件」的可观察状态。保留的退役文件不得被 live schema 暴露。
4. 清缓冲恰好删除本次 `written_ids`；并发 append 在 gate 外/内交错时行不丢失、不重复，`pending_bytes` 与缓冲一致；退役列单元只在 `retired_at <= bound` 时丢弃；采样 `bound_ts` 早于取得 gate 期间的新提交行不会被本次清缓冲删掉。
5. 崩溃在清扫/写文件/写 catalog/更新内存/清缓冲任意一步后，重开结果要么回到上一完整 checkpoint，要么保留已提交前缀；不出现半写块可读、列错位或已提交行消失。

验收：模型需能表达 `ALTER_CHECKPOINT_RACE.md` 的「三读跨 DDL / 列宽不匹配」一类反例。必须包含**正向可达性见证**：存在 `bound_ts` 在表 gate 之前采样、且目录/缓冲侧 DDL 发生在 gated ADD 文件之前的执行（这类交错是应被覆盖的调度，不能靠把两步合并为原子来测试；合并只删调度，通常不会违反安全不变量）。变异测试必须覆盖：清缓冲用清空/输入集合/`id <= bound` 代替 `written_ids`、`keep` 用 live schema、清扫放在写入之后、清扫漏掉 bound 需要的退役列、用 `packable` 返回值代替独立完整性、非 packable 仍推进 `mirrored_floor`、按 live schema 编码旧 bound 的行、把 `bound_ts` 采样推迟到取得表 gate 之后（仅当存在可达反例时保留为安全变异）。**仅释放 gate 而不清错缓冲不足以作为变异**，模型必须检查清缓冲和文件清扫的语义。

#### S3. WAL、checkpoint 与恢复的崩溃一致性（`WalRecovery`）

对应代码：`storage/src/wal/wal_manager.rs`（`decode_entries`、`replay_since`、`truncate_torn_tail`、`cleanup`）、`storage/src/wal/wal_entry.rs`、`storage/src/catalog/metastore*`（`atomic_write`）、`txn/src/lib.rs`（`applied_ts`、`append_checkpoint_flushed`、`write_checkpoint`、`recover_into_floors`、`apply_split`）、`executor/src/engine/statements.rs`（启动重放与 `cleanup`）、`executor/tests/restart_checkpoint.rs`（`a_checkpoint_after_a_replay_mirrors_the_replayed_rows`、`a_crash_after_a_racing_checkpoint_keeps_every_committed_row`）。

建模对象必须区分**两个不同的水位**，不能混用：

- `checkpoint_frame`：WAL 中的 `Checkpoint { max_commit_ts }` 帧，payload 为**奇数**，来自 `synced_ts`（KV/目录 store 的 flush 覆盖范围）；`applied_ts` 读它，只是**KV/catalog 批写的重放下界**，不是每张表的块水位。
- `block_floor[table]`：每张表块文件已覆盖的时间，取块文件 `version` 中 append 的 `create_ts` **与 delete stamp（`version.deleted` 的删除时间戳）二者的最大值**，不能只看 append ts；缺项的 table 从 0 重放。`mirrored_ts`（引擎级）在重开时重置为 0；**按实际代码**，下一次 `flush_storage` 中 `flush_blocks` 的「所有表 `flush_table` 都返回 packable」为 true 时把它设为该 checkpoint 的 bound（`admin.rs:1468`，`blocks/engine.rs:2276`），模型照此推进，同时独立断言「所有表该 bound 的行确实已镜像」；部分表 packable=false 时不推进，且完整性不成立却被推进的差异要作为发现暴露。
- `synced`：KV/目录 store flush 已覆盖的 commit 水位（`TxnManager::flush` 在 flush 前读 `current_ts`，成功后 `synced.fetch_max(covered)`）；`checkpoint_frame` 的奇数 payload 由 `synced_ts | 1` 得到。`cleanup` 的截断还受 `synced` 约束（`drop_sealed_wal_up_to` 内部 `min(applied, synced)`）。
- 恢复对每条记录按两条路径分别判断：catalog/KV 重放看 `ts > applied_ts`；row/block 重放看 `ts > block_floor[table]`（同时覆盖 append 与 delete stamp）。禁止把各表 floor 取全局最大，也禁止把帧水位当作块水位。
- `cleanup` 截断已封存 WAL 段时，上界是 `min(applied_ts, mirrored_ts, synced)`；**持有最新 checkpoint frame 的段永不删除**（`checkpoint_frame_segments` 保护）。WAL-only checkpoint / 轮转 WAL 可以产生新帧或封存段，但不会自动抬高数据已镜像的范围。恢复重放后、下一次镜像前调用 cleanup 是合法且危险的窗口。
- 三种 `wal_flush` 口径（`OnlyWrite` / `FlushAtOnce` / `FlushPerSecond`）分别定义「客户端确认持久」的含义；`fsync` 后返回错误属于未确认但可能已持久的帧。
- 故障类型必须分开定义，不可合并为一个 `crash`：
  - **进程崩溃**：页缓存仍在；所有已完成的 `write` 系统调用（交给内核的 WAL 记录，无论是否 fsync）都保留，进行中的写可能撕裂尾；`OnlyWrite` 的提交在此故障下不丢；
  - **断电**：至少保留已成功 fsync 的前缀与已同步文件，其余未 fsync 的写入可作为**可选的**前缀存活（非确定性），因此 `OnlyWrite`/`FlushPerSecond` 下未 fsync 的尾部可能丢失或部分存活；
  - **未确认但已持久**：fsync 成功但客户端收到错误/超时；
  - **撕裂尾**：文件末尾有不完整帧，重放停在有效前缀并容忍丢弃尾；
  - **日志中部损坏**：坏帧之后仍有字节，`decode_entries` 必须报错终止，不能跳过坏帧读后面。
- 一次提交的 KV/目录应用拆成 `apply_split` 的两个原子批：先 rows 批，再 catalog 批，二者不 flush；崩溃可能停在两者之间，恢复靠重放 catalog 帧幂等补齐。行与 catalog 必须分别建模，不可视为一个原子批。
- 动作：写 WAL 帧（按 commit 顺序）、fsync、`write` 交给内核、checkpoint 数据/flush/写帧/轮转、`cleanup` 截断（受 `min(applied, mirrored, synced)` 与 frame 保护约束）、崩溃/重启（重开时 `mirrored_ts` 重置为 0、从块文件恢复 per-table floor 含 delete stamp）、`recover_into_floors`、重复打开与再次崩溃。

核心不变量：

1. 按所选 `wal_flush` 口径与故障类型分别验证：进程崩溃保留所有已交给内核的 `write`（含未 fsync），断电只保证已 fsync 前缀、未 fsync 尾部按非确定性可选存活；已确认持久的提交在对应故障恢复后仍可见；未提交事务不产生可见行/目录项；未确认但持久的事务必须被规则明确允许恢复，不能出现半条记录。
2. 撕裂尾只截断尾部并保留此前有效前缀；日志中部损坏必须报错停止，绝不跳过坏帧继续读出后面的有效帧。
3. 恢复重放幂等：同一前缀重复重放不改变状态、不重复追加或重复发布；rows 批与 catalog 批分批崩溃后重放得到一致状态。
4. 两个水位各自正确：KV 重放从 `applied_ts` 之上补做，行/删除重放从每表 `block_floor` 之上补做（floor 取 append `create_ts` 与 delete stamp 的最大值）；存在快表和慢表时，重放不会因取全局最大而跳过慢表尾部；缺表 floor 从 0 重放。
5. `cleanup` 在任何交错下只删除被 `min(applied_ts, mirrored_ts, synced)` 覆盖且**不含最新 checkpoint frame 段**的封存段；`mirrored_ts` 在重开时为 0，且按实际代码在所有表 packable 返回 true 时推进（完整性作为独立断言）；不存在「checkpoint 帧覆盖了某提交但该提交只在 WAL、随后重启+cleanup+再崩溃丢行」的路径。覆盖整条 `crash → reopen → cleanup → crash` 序列，而不只验证单次 reopen。
6. checkpoint 帧只声明已落盘的 KV/目录数据（其 payload 来自 `synced`）；WAL-only checkpoint、轮转、跳过重复帧（`last + 2 >= begin_ts` 的 no-op）不把未 flush 的数据或镜像范围冒充为已覆盖；重开后 `mirrored_ts` 不得沿用旧进程的值。

验收（当前实现边界）：`WalRecovery` 用 2 张表（含 `Unpackable={2}` 的非 packable 表与 delete stamp 超过 append floor 的 tx3）、3 个提交、至多 2 次崩溃/重开；`WalRecovery.cfg`/`NonPackable.cfg`/`Mode0.cfg`/`Mode2.cfg`/`AfterReopen.cfg` 分别覆盖 `FlushAtOnce`/`OnlyWrite`/`FlushPerSecond`、packable 差异和 `crash → reopen → cleanup → crash`；`no_mirror_reset` 变异证明重启前非零 `mirrored_ts` 路径可达。已登记的 7 个可复现变异为：`frame_only_cleanup`（`RecoveredRowsExact`）、`frame_only_cleanup_after_reopen`（`RecoveredDoesNotLoseData`，两崩溃历史）、`global_floor`（`FaultHistoryRecovered`，NonPackable 配置）、`skip_bad_record`（`MidCorruptStops`）、`no_mirror_reset`（`ReopenResetsMirrored`）、`walonly_advances_frame`（`FrameFromSynced`）、`floor_ignores_delete`（`BlockFloorCoversEvents`）。当前未单独登记变异的覆盖边界：撕裂尾由 `CrashTornTail` 与 `FaultHistoryRecovered` 见证（无独立撕裂尾变异）；rows/catalog 分批与幂等重放由 `ApplyRows`/`ApplyCatalog`/两次 reopen 状态校验覆盖（无独立回到中间状态变异）；最新帧段保护由 `ProtectedRecordsKept` 及新帧轮转清空保护覆盖（无删除帧段的独立变异）；进程崩溃与断电拆成不同动作与故障历史，但没有把两者合并成故意错误模型的变异。每个变异须展示 TLC 反例轨迹并可在 CI/本地按记录复现。

### P1：第二阶段（收益次之，状态空间需控制）

#### S4. MVCC 冲突矩阵与快照结果（`MvccConflict`）

对应代码：`rust_engine/crates/txn/src/conflict.rs`（`TxnOp`、`conflict_between`、`Conflict::{Retry,NoRetry}`）、`txn/src/lib.rs`（`begin`、`begin_visible_snapshot`、`matrix_conflict`、`note_candidate`、`finish_candidate`、`note_kv_commit`、`conflict`、`last_appended`、`kv_clock`）、`executor/src/engine/dml.rs`（`insert_literals` 重试循环与 `RETRY_LIMIT`）。

建模对象：数据无关的抽象表/行/索引对象；事务类型 `Append/Import/Delete/Update/Compact/DumpMemIndex/CreateIndex/DropIndex/AddColumn/DropColumn/CreateTable/DropTable/RenameTable/CreateDatabase/DropDatabase/Snapshot/Cleanup/Checkpoint` 的有限子集；两条独立的时间线：`last_appended_commit_ts`（普通 `begin` 取 WAL 已追加水位；`candidate.ts <= last_appended` 的候选即使 bottom 尚未完成，也作为已写入历史被跳过、不视为并发 writer）与 `begin` 时冻结的 `last_system_kv_commit_ts`/`last_system_commit_ts`（来自 `kv_clock`，会随已提交但未完成 bottom 的进度滞后）。`begin_visible_snapshot` 另行建模：它把 `last_appended_commit_ts` 置为 `begin_ts - 1`（只认已发布快照），冻结时钟也相应调整，因此会与 bottom 未完成的已追加事务冲突。候选过滤顺序固定为：先跳过 `ts <= last_appended_commit_ts` 的候选，再跳过 `kv_commit_ts < begin_ts`，再处理 `== begin_ts` 的冻结时钟比较，最后按 `candidate.begin_ts > commit_ts` 截止；**只有通过过滤的候选 attempt 才进入 `conflict_between(this, previous)` 规则**。

核心不变量（不假设「可串行化」或「重试必然成功」；目标是精确刻画参考实现定义的结果）：

1. **结果与矩阵方向一致**：对 `conflict_between(this, previous)` 的每一条规则，后提交方 `this` 只有在通过候选过滤且矩阵返回 `None` 时才成功；方向性按实际规则建模：`Append` 后提交且并发 `AddColumn/DropColumn/DropTable/RenameTable/DropDatabase` 时得到 `NoRetry`；`AddColumn/DropColumn` 后提交且与仍在途的 `Append/Import` 竞争时得到 `Retry`；`Append` 对 `CreateIndex/DropIndex/Snapshot` 的规则单独区分。
2. **两条冻结水位与过滤顺序决定候选是否进入矩阵**：严格按 `matrix_conflict` 的顺序：`ts <= txn.last_appended_commit_ts` 跳过（普通 `begin` 场景下，即使该候选 bottom 尚未完成也跳过，因为它已追加 WAL、属于历史顺序）；`candidate.kv_commit_ts < txn.begin_ts` 跳过；`== begin_ts` 时用冻结的 `last_system_*` 和 commit ts 比较；`candidate.begin_ts > commit_ts` 截止。`begin_visible_snapshot` 与普通 `begin` 分别建模（前者用已发布水位，会看见在途已追加事务的冲突）。过滤阶段本身不套用 `conflict_between` 规则。
3. `Retry` 重试受 `RETRY_LIMIT` 约束：允许在有限次重试后以 `TxnConflict` 错误结束；不要求无限公平下必然成功，也不声称 `NoRetry` 会重试。`Retry` 与 `NoRetry` 的错误类型和是否消耗新事务 id 可观察并区分。
4. 候选表清理只删除最老活跃 `begin_ts` 之前不可能再产生冲突的项（`kv_commit_ts >= oldest` 保留），不删除仍被活跃快照依赖的候选；`finish_candidate` 在回滚时移除候选、提交时记录 kv commit ts。
5. 对矩阵判定为冲突的两个已提交写事务，不能同时成功（矩阵 `None` 的组合除外——这类组合的允许结果如实记录为参考语义，不在模型中额外禁止）。
6. **独立 oracle 校验**：用一份不依赖 TLA+ 模型控制流的独立 oracle（按 `conflict.rs` 的矩阵真值表/参考判定写成的纯函数或独立 TLA+ spec）对每个 attempt 计算期望结果，再与模型可观察结果逐项比较，避免模型和规则同错。

验收：用模型与 `conflict.rs` 现有表驱动单测相互校验；小配置覆盖 `Append/Delete/Update/AddColumn/DropColumn/CreateIndex/DropIndex/Compact/Snapshot` 的组合与 2–3 个并发事务。变异测试：删掉一条矩阵规则、反转 `(this, previous)` 方向、让普通 `begin` 把已追加但 bottom 未完成的候选误判为冲突、在过滤前就对全部候选套用矩阵、忽略 `last_appended_commit_ts`（让串行客户端被误拒）、候选清理按 `commit_ts` 而不是 `kv_commit_ts` 删除仍活跃候选。对于 `kv_commit_ts == begin_ts` 的冻结时钟边界，必须先给出**可达的 equality witness**（例如通过 `begin_visible_snapshot` 或 pending-bottom 状态，使候选 `candidate.ts > last_appended_commit_ts` 且 `kv_commit_ts == begin_ts`；普通 `begin` 下 `candidate.ts == begin_ts - 1` 会先被 `last_appended` 过滤，不能假设必然可达）：只有存在可达 witness 时才保留 `<` 改 `<=` 的变异；否则不得使用该等价/不可达变异，改为有可达反例的冻结时钟 tie-break 变异或去掉该项。

#### S5. 行 id 分配、段边界与块窗口（`RowAllocator`）

对应代码：`executor/src/engine/state.rs`（`RowRange`、`Allocator`、`ImportCursor`、`MAX_APPEND_ROWS`、`SEGMENT_ROW_CAPACITY`）、`executor/src/engine/statements.rs`（`reserve_rows_at`、`reserve_rows_from`、`reserve_rows_inline`）、`executor/src/blocks/engine.rs`（块槽位与镜像）、`executor/src/engine/admin.rs`（`compact_table`、`compact_segments`）、`docs/MULTI_SEGMENT` 相关说明。

建模对象：按**表化身**（table incarnation：drop 后重建是新化身）隔离的分配状态；两种分配路径分别建模——`INSERT` 在提交 turn 内的 `before_wal` 走 `reserve_rows_at`/inline，`COPY`/`IMPORT` 通过队列走 `reserve_rows_from` 并由 `ImportCursor` 预先占用整段；段容量、单次 append 最大行数、跨段拆分为最多 2 个 range。**TLA+ 模型不要把 32 位段移位值直接算术化**：标准 TLC 整数算术有范围限制，模型用 `(segment, offset)` 元组或小步长编码（例如段容量 3、步长 8）表示行 id，验证跨段/序号映射逻辑；真实 `segment << 32 | offset` 的打包/解包另用 Rust 单测验证。配置约束每次 append 的行数 `<= 段容量`（例如段容量 3、append 3 行），通过**当前段已有部分填充**使一次 append 跨两段；段号步长（模型中的 8）大于容量，不能把段基址当连续 `base + k`。并发提交按 commit ts 排序；checkpoint 只取已提交前缀；`compact_segments` 把合并段中的存活行**重新编号到新段**（新段号 = 现有最大段号 + 1，旧段成为待回收垃圾），而不是仅删除子集。不同表化身的数值 id 可以复用（例如新表从段 0 开始），由化身边界隔离，不要求全局永不复用。

核心不变量：

1. 同一表化身上行 id 三元组 `(segment, offset)` 与 `segment << 32 | offset` 唯一、不复用；offset 不越界；新段号单调递增。drop/recreate 后新化身与旧化身数值 id 可能重叠，但化身边界必须隔离：旧化身的行/chunk/索引不再被新化身查询或引用，新化身不得从旧化身状态继续分配。
2. 在 `append_rows <= segment_capacity` 的约束下，任意一次 append 的 range 数不超过 2，每个 range 合法且按 `RowRange::seq_at` 取到的第 k 行跨段时跳到正确的段基址；模型用元组/步长 8 编码验证跳变逻辑，真实高 32 位 `segment << 32 | offset` 打包由 Rust 单测覆盖。若未来放宽该约束导致可能触及第 3 段，必须先在模型中发现并修正契约。
3. 同一块窗口内 `seq == first_id + slot` 的稠密槽位断言在并发 append/COPY/compaction/checkpoint 交错下成立；块编码使用的正是该窗口内实际行数与顺序。
4. checkpoint 看到的已提交 append 集合是提交序的稠密前缀（按各自进入点），未提交的 inline/queued 分配不进入镜像；bottom 完成顺序不改变行号归属。
5. compaction 后：合并存活行在新段连续分配，旧段及墓碑/索引引用按清理协议失效，不出现复用旧 id、索引仍指向被回收段或新段与旧段范围重叠。

验收：TLC 配置限制 1–2 张表化身、段容量 {2,3}、每次 append 行数 `<= 段容量`、从部分填充的段构造跨两段 append、段号步长取 8（大于容量，避免 TLC 整数溢出）、2–3 个提交者，并包含 inline 与 queued 两种路径；同时新增 Rust 单测验证真实 `(segment << 32) | offset` 打包/解包与跨段跳变一致。变异测试：`seq_at` 用 `base + k` 跨段、把段号步长当作容量步长、把 compaction 当作原段删子集、drop/recreate 不隔离化身（新表读到旧表 chunk/继续旧段号）、让 checkpoint 看到未提交分配、让 COPY 的段占用与 inline 分配重叠。

#### S6. 内存索引配额与后台 dump 生命周期（`MemIndexLifecycle`）

对应代码：`executor/src/engine/index_build.rs`（`memindex_bytes_probe`、`refresh_memindex_charge`、`recompute_memindex_total`、`claim_dump_slot`、`dump_index_transaction`、`dump_in_parallel`）、`executor/src/bg_task.rs`、`executor/src/engine/reclaim.rs`、`docs/PARALLEL_ASYNC.md` §4.2/§5.1/§5.2/§6.13、`docs/RECLAIM_MARK_AND_DROP_TABLE_PLAN.md`。

建模对象：

- 每索引独立状态，计数对象与 `memindex_bytes_probe` 实际覆盖的族一致：text、sparse、multi-vector、HNSW（`max(per-insert charge, graph.mem_usage())`，不是两者相加）、SPANN（未发布 tail `spann_mem.mem_usage()` 与已发布 handle `spann.mem_usage()`）、IVF rows、secondary `approx_bytes()`，以及 probe 的 `charged`/pending 项；PLAID/SMVE/EMVB tail 不计入配额。**secondary 的 `sealing` 冻结尾巴**（seal 失败保留、可读待重试）与 probe 的 measured charge 分开建模：冻结尾巴不计入/或计入按 probe 实际口径明确写出，不得用 probe 等式反推冻结尾巴已释放或已计费。索引状态机：空/有尾巴/正在 dump（由 `(qualified_table, index)` 的 `claim_dump_slot` 独占）/已封存/已发布/已 drop；`flush_lock` 的读锁允许不同索引并行 dump，与 checkpoint 的发布写锁互斥；同一索引同时只能有一个 dump claim，guard 释放后另一轮才能开始。
- **三类计数状态分开建模，不混为一个变量**：① 每表缓存 charge（`entry.memindex_bytes`，probe 所得的历史值）；② 全局 delta 累积（`memindex_total` 由 `refresh_memindex_charge` 按新旧缓存差做 `fetch_add/fetch_sub`）；③ 全量 sweep（`recompute_memindex_total` 在 checkpoint 重新 probe 每张表并改写 total）。`probe`（`try_read` 失败返回 `None`）失败时保留旧缓存值，不当作 0、不扣减 total；只有 probe 成功时 delta/sweep 才能更新该表。dump 前的 staging import 标记在 `flush_lock` 下二次确认。
- 封存失败路径：seal 写 segment/chunk 失败时冻结的尾巴必须**保留**（`all_written` 为 false 时不从 `sealing` 中移除），供下一轮重试；claim 释放但占用/行不丢失，不发布部分 chunk。
- 并行回收 `dump_in_parallel`：受 `2 * workers` 上限约束的并行 dump、单索引 claim、跨表并发；drop table/index 与排队中/执行中的 dump 竞争；append 与 seal 的并发；chunk 覆盖由 `covered` 集合/逐项 offset 决定（可含空洞，不是用连续区间近似）。

核心不变量：

1. **计数保守且静默收敛**：在静默点且每张表的 probe 都成功时，对 probe 定义的计费对象执行 `recompute_memindex_total` 后，total 等于逐索引实际内存（按上述各族的 probe 估计口径）之和且 `memindex_total == Σ per-table charge`；探针失败（索引锁被占用）时**保留该表旧缓存值、继续累计其它成功表**（不把失败表计为 0、不扣减、也不中止整轮 sweep），下一轮 probe 成功时收敛；只用增量更新时也必须在下一次成功的全量 sweep 后收敛。并发期间允许短暂偏差，但不得系统性漏记实际占用到允许无限增长。
2. 每个 dump 的封存行集合恰好是其 claim 对应的索引尾巴中已分配行；dump 期间并发 append 的行要么进入本次 chunk、要么留下继续计费，不重复、不丢失；chunk 的覆盖记录包含空段/offset 集合的真实口径；seal 失败时冻结尾巴保留可重试，不丢失行、不提前释放占用。
3. 同一索引不会并发两个 dump；不同索引可并行（受 worker 上限约束）；drop table/index 后，排队中或迟到的 dump 不再发布 chunk、不复活索引，且其占用在静默点归零；staging import 存在时 dump 不封存部分段。
4. 后台单消费者队列的 outstanding 计数在正常/失败/panic 路径都回到 0（`drain` 可结束）；`dump_in_parallel` 不超过配额/worker 上限；drop 与 dump 的竞争不留下孤儿 chunk 或重复计费；失败 seal 的 guard 释放后可再次 claim 重试。

验收：限制 2 表 × 2 索引、每个尾巴少数行、显式 dump/drop/seal 失败与重试动作、有界并行度；包含一个不可计费族索引以验证其不进入配额等式，并包含 SPANN/HNSW 的 `max` 估计与 secondary 冻结尾巴（sealing）场景。变异测试：探针失败返回 0 并扣减全表 charge、**探针失败时中止整轮 sweep/放弃更新其它表**（正确行为是保留失败表旧值并继续其它表）、同一索引同时两个 dump、dump 前把整表 charge 清零、只做增量从不做全量 sweep（在静默点仍不收敛）、用 cache/delta 代替 sweep 做静默等式、把 HNSW 两估计相加而不是取 `max`、漏计 SPANN 内存、把 secondary 冻结尾巴与 measured charge 混为同一项、seal 失败时丢弃冻结尾巴或提前释放 charge、drop 后迟到 dump 仍发布 chunk、用连续区间近似 chunk 覆盖（漏掉/多算空洞）。

### P2：按需再做

| 场景 | 说明 |
|---|---|
| Catalog DDL 与缓存 epoch（`table_cache`/`index_cache`、`ddl_epoch`、`capture` 绕过） | 可与 S2 合并建模，单独做优先级低；若 DDL 缓存再出现竞态再立 spec |
| 索引文件族发布/合并/清理 | 状态主要是目录集合与引用计数，适合先写小型不变式测试；若出现多写者交错再 TLA+ |
| 锁序 / 阻塞池饥饿 / 异步调度 | 优先用现有 clippy 规则、loom 与专门死锁测试；TLA+ 可对锁获取顺序做小模型（`tables → mirror`、`commit → flush_lock` 等），但收益不如前六项，且更容易与真实调度偏离 |
| 查询计划/执行流水线 | 语义正确性用 SQL 逻辑测试与差分门禁，不适合 TLA+ |

### 明确不建模的内容

- SQL 解析/表达式语义、类型系统、索引算法精度（HNSW/全文打分）。
- Rust 内存模型、数据竞争、`unsafe`、MMAP 生命周期：继续由 loom/Miri/sanitizer 与代码审查覆盖。
- 性能、吞吐与分配器行为：由 benchmark、profile 和门禁覆盖。
- 参考实现也未承诺的性质（例如 checkpoint 跨表原子性、跨表事务原子性）只作为显式假设/契约边界记录，不写成必须成立的不变量；S2/S3 中模型的「单表/逐表」抽象也必须写明。

## 3. 目录、工具与规范

### 3.1 目录布局

```
rust_engine/tla/
  README.md                 # 运行方式、建模约定、当前结果与发现
  TxnCommit/
    TxnCommit.tla           # 纯 TLA+ 模型与不变量
    TxnCommit.cfg           # 主配置（CI）
    TxnCommitSnapshot.cfg   # 快照稳定性专项回归（应通过）
    TxnCommitWitness.cfg    # 独立写越预留窗口可达性见证（预期 exit 12）
    README.md               # 变量/动作 → Rust 代码映射、假设、变异记录
  CheckpointSchema/
    CheckpointSchema.tla / .cfg / Witness.cfg / DdlWitness.cfg /
    GateDdlWitness.cfg / README.md
  WalRecovery/
    WalRecovery.tla / .cfg / NonPackable.cfg / Mode0.cfg / Mode2.cfg /
    AfterReopen.cfg / README.md
  MvccConflict/
    MvccConflict.tla / .cfg / EqualityWitness.cfg /
    SnapshotWitness.cfg / ExhaustWitness.cfg / OvertakeWitness.cfg / README.md
  RowAllocator/
    RowAllocator.tla / .cfg / Compact.cfg / README.md
  MemIndexLifecycle/
    MemIndexLifecycle.tla / .cfg / README.md
```

约定：

- 每个 spec 必须有 `.tla` + `.cfg`；配置只放小常数，优先使用显式有限集合（如 `Rows = {1, 2}`）而不是大区间；需要穷举枚举的循环、重试、崩溃、时钟步数都显式设上界（如 `MaxRetries = 2`、`MaxCrashes = 2`、有限模型值时钟）。
- 每个 spec 的 `README.md` 固定包含：建模对象、动作与代码位置映射、不变量列表、假设与未覆盖项、TLC 配置边界、已枚举状态图是否完整、变异测试记录（注入的变异、对应反例轨迹/可复现命令）。
- 用 PlusCal 时把算法直接嵌在 `.tla` 内（标准 `--algorithm` 注释块），不单独维护 `.pcal`；CI 将 `.tla` 复制到 `.scratch/tla/<spec>/` 后运行 `pcal.trans -nocfg` 重译该副本，并把重译输出与仓库内 `.tla` 做 diff，确保生成的 TLA+ 与嵌入算法同步（拒绝陈旧产物）。
- 活性/progress 属性必须写明公平性假设（哪条动作/进程是 weak fairness 或 strong fairness）；活性运行使用独立 `.cfg`，**不启用 symmetry reduction**（对称约化与公平性/活性组合结果不可靠）；安全配置负责状态穷举。
- 变异测试记录必须指出该变异**违反的具体不变量/属性名**以及 TLC 反例轨迹；不能只记录「TLC 失败」。**不要把「把两个可交错步骤合并为原子」当作安全变异**：它只删调度、通常仍满足安全不变量；对这类交错（如独立写越过更小预留、目录 DDL/gated ADD 文件）应使用正向可达性见证/覆盖断言证明模型到达过该窗口，安全变异则选真正会破坏具名不变量的改动。模型与实现同步：当协议改变（时间戳规则、冲突矩阵、checkpoint 边界、WAL 恢复下界、行号规则）时，同一提交更新对应 spec 与映射表；spec 不是一次性文档。

### 3.2 工具安装

沿用本机偏好：通用工具装系统目录，不在仓库里封装 wrapper 脚本。

- `tla2tools.jar` 安装到 `/opt/tlaplus/`：当前固定 `v1.8.0`，SHA-256 `b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7`；TLC 直接用 `java -cp /opt/tlaplus/tla2tools.jar tlc2.TLC -config ...` 运行；PlusCal 用同版本 `pcal.trans`（当前六个模型为纯 TLA+，未使用 PlusCal）。
- 可选：Apalache 用于状态空间更大的符号检查；先不作为必需依赖，只有 TLC 超时且模型确实值得再用时引入。
- **输出目录**：TLC 的 `states/`、日志、反例轨迹等全部写到仓库 `.scratch/tla/<spec>/`（或用 TLC 的 `-metadir` 指到该目录），不得写仓库根目录或 `/tmp`；`.gitignore` 排除 `.scratch/` 之外的任何生成物，仓库只提交 `.tla`/`.cfg`/README 和有意保存的最小反例记录。

### 3.3 CI 接入

- 独立 CI job（如 `tla_models`），逐个 spec 用 TLC 直接运行（无仓库内 wrapper），限制单 spec 时长与状态数；任一不变量失败即失败。
- 判定通过要求 **TLC 完整枚举完状态空间**（输出完成状态统计，不能是超时/截断后的“未报错”）；超时视为未通过，需缩小配置或拆分模型。
- 若使用 PlusCal：CI 把 `.tla` 复制到 `.scratch/tla/<spec>/`，对其运行 `pcal.trans -nocfg`，并将重译结果与仓库内 `.tla` 对比（不修改仓库文件）。
- 变异测试不依赖未来是否发现真实 bug：每个 spec 至少登记一组可复现变异，记录在 README；CI 可（或在阶段验收时手动）对固定变异运行并确认 TLC 给出反例**且明确指向预期的具名不变量/属性**；失败时保存反例轨迹到 `.scratch/tla/`。
- 初期先随 PR 手动运行，稳定后再设为必需检查。

## 4. 实施阶段与交付

### 阶段 0：基础设施与样板

交付：

1. `rust_engine/tla/` 目录、工具安装说明、README 模板与 TLC 输出到 `.scratch/tla/` 的约定。
2. 选 S1 做一个最小可运行样板（2 个写事务、1 个读者，覆盖 reserve/turn/register_bottom/冲突/WAL/可见性），跑通 TLC 与 CI job。
3. 建立变异测试方法：对样板注入至少 1 个已知错误，确认 TLC 给出反例并记录可复现命令及被违反的具名属性，再还原；同时确认 CI 检查枚举完整性与 PlusCal 嵌入算法的新鲜度校验（`.scratch` 副本重译 diff）。

验收：CI 能运行样板、完整枚举通过、记录变异反例及其违反的具名属性；文档说明如何本地复现与查看反例。

### 阶段 1：核心协议（S1 + S2）

交付：

1. `TxnCommit` 完整模型：原子预留（取 ts、`turns`、`Reserved` bottom 同一临界区）、分阶段的 turn/bottom 注册/冲突/WAL/apply/fsync 失败路径、独立 checkpoint/cleanup 写事务先取 `commit_lock` 再预留并在 WAL 顺序上越过更小预留、checkpoint/cleanup 观测水位、丢弃 turn 与中止路径。
2. `CheckpointSchema` 完整模型：schema 时间线、列 id 归属、`pending_rows` 精确清缓冲、`encode_meta`/`keep`/清扫顺序、catalog/version 发布、bound 在表 gate 之前采样、目录/缓冲 DDL 与 gated ADD 文件分离、`flush_table` 返回值与镜像完整性独立、bottom gate、非 packable 表与并发 DDL/append/compaction。
3. 每项的 Rust 映射表、假设清单与变异记录；对现有代码走查，记录模型与实现的差异（真实缺陷 / 抽象差异 / 契约边界）。

验收：

- 两个 spec 的 TLC 配置完整枚举通过（无超时/截断）。
- 指定变异（见 S1/S2 验收列表）均能稳定触发**预期具名不变量/属性**的反例并可复现；
- 现有相关测试（`txn`、`executor` 的 checkpoint/alter/allocator 用例）仍全部通过。

### 阶段 2：恢复与数据布局（S3 + S5）

交付：

1. `WalRecovery`：两个水位（奇数 checkpoint 帧/applied 与每表 block floor，floor 含 append `create_ts` 与 delete stamp 最大值）、`synced` 截断上限、重开重置 `mirrored_ts`、按实际代码 all-packable 返回推进 `mirrored_ts` 并独立断言完整性（含重启前 `mirrored_ts` 非零的全 packable 运行）、WAL-only checkpoint 与轮转、三种 `wal_flush`、进程崩溃/断电（内核写 vs 可选未 fsync 存活）/未确认持久/撕裂尾/中部损坏、`apply_split` 的 rows/catalog 分批、`cleanup = min(applied, mirrored, synced)` 与 frame 段保护、`crash → reopen → cleanup → crash`。
2. `RowAllocator`：表化身隔离（允许跨化身数值复用）、inline INSERT 与队列 COPY/IMPORT（`ImportCursor` 整段占用）、append 行数 `<= 段容量` 且从部分填充段跨两段、模型用元组/步长 8（不用 2^32）验证跳变并新增真实 `segment << 32 | offset` 的 Rust 打包单测、`RowRange` 序号映射、compaction 重编号到新段、并发 checkpoint 前缀与块稠密窗口。
3. 把模型中的不变量补成可执行断言或针对性单测（能直接单测的部分，例如 `RowRange::seq_at`、真实位打包、段切换、重放幂等、两水位恢复）。

验收：小配置完整枚举通过；S1/S2 的正向可达性见证与 S3/S5 全部指定变异（含跨 `crash → reopen → cleanup → crash` 的帧水位变异、全局最大 floor 变异、可达 equality witness 要求）有效；恢复与分配相关单测覆盖模型揭示的边界。

### 阶段 3：冲突与内存索引生命周期（S4 + S6）

交付：

1. `MvccConflict`：参考矩阵的方向性、普通 `begin` 跳过已追加但 bottom 未完成候选、`begin_visible_snapshot` 差异、冻结 WAL/KV 水位、候选过滤顺序与边界、`Append`/schema 变更双向结果、`Retry`/`NoRetry` 与 `RETRY_LIMIT` 耗尽，并用独立 oracle 校验；不宣称比参考更强的隔离性质。
2. `MemIndexLifecycle`：每索引 dump claim、并行回收上限、`flush_lock` 读写分工、probe 失败保留旧 charge 并继续其它表、cache/delta/sweep 三类状态分离、probe 定义的计费对象（含 SPANN、HNSW max 估计、secondary frozen tail 分离）且 probe 全成功时静默等式、失败 seal 保留冻结尾巴可重试、drop 与迟到 dump 竞争、chunk 覆盖集合口径。
3. 形成「新增并发协议时先写/改 TLA+ 模型」的评审清单，接入设计文档流程。

验收：两模型完整枚举通过；S4/S6 变异测试均命中预期具名属性；至少在一个现有/后续设计变更上完成一次「先改模型验证、后改代码」的预演。

## 5. 结果闭环与防漂移

- **反例处理**：真实缺陷 → 修复代码 + 增加确定性回归测试；模型偏差 → 修正 spec 并在 README 的「假设与差异」记录；超出契约 → 明确写入不变量边界，不静默忽略。
- **双向映射**：每条 TLA+ 不变量尽量对应一个单测名或代码注释锚点；每条关键协议分支（时间戳、turn/bottom、gate、清理、两个恢复水位、行号、dump claim）在 README 有对应动作映射。
- **复审触发条件**：修改 `txn` 提交/可见性、冲突矩阵、checkpoint/compaction、WAL/recovery/cleanup、行分配器、内存索引生命周期时，检查并更新对应 spec。
- **成功判据**（不依赖「未来某次恰好发现真实 bug」）：
  1. 至少 3 个 P0/P1 spec 在 CI 常态运行，**完整枚举通过**，且每个都有经证实可复现的变异检测记录（每个变异记录预期失败的具名属性）；
  2. 每个 spec 的假设、边界、不变量与代码映射齐备，PlusCal 嵌入算法（若用）在 CI 中经 `.scratch` 副本重译校验新鲜；
  3. 新成员能按 README 在本地跑通并读懂一个 spec，不需要额外口头上下文；相关设计变更至少完成一次先模型验证再改代码的预演。

## 6. 风险与约束

| 风险 | 应对 |
|---|---|
| 模型与实现漂移 | 每个 spec 固定映射表，协议改动同一提交更新；CI 跑 spec 与 PlusCal 新鲜度检查 |
| 状态空间爆炸 | 小常数、显式有限集合、对称集（仅用于安全性配置）、数据无关抽象；必要时拆分 spec；TLC 完整枚举超时先缩配置，再考虑 Apalache |
| 抽象过度，漏掉真实分支 | 从真实代码路径提取动作与假设；用已知缺陷与固定变异做反向验证；每项 README 明记假设与未覆盖项 |
| 活性属性误用 | 活性单独配置、关闭 symmetry reduction；只对真正需要公平性的协议写活性属性 |
| 团队学习成本 | 从两个小 spec 起步，PlusCal 模板 + 走查示例；不要求一次覆盖全系统 |
| 把 TLA+ 当代码正确性证明 | 明确边界：只验证协议级不变量，代码级竞争仍靠 loom/Miri/sanitizer/测试 |

## 7. 当前实施状态

| 计划项 | 状态 | 产物 |
|---|---|---|
| 阶段 0：目录、工具、CI、变异方法 | 已完成 | `rust_engine/tla/README.md`；`tla2tools.jar` v1.8.0 装入 `/opt/tlaplus`；`rust_engine.yml` `tla` job；变异在 `.scratch` 副本上复现 |
| S1 `TxnCommit` | 已完成 | 主配置完整枚举 4,611 distinct states；`SnapshotStable` 在基础配置中成立，`TxnCommitSnapshot.cfg` 为专项回归，`TxnCommitWitness.cfg` 证明独立写越预留可达；5 个变异命中具名不变量 |
| S2 `CheckpointSchema` | 已完成 | 3,893 distinct states；bound-before-gate、DDL split 与 gate-内 split 正向可达性见证；分阶段 DDL（可与 checkpoint 交错）、写入从缓冲输入派生、写入输入/崩溃文件独立不变量；5 个变异 |
| S3 `WalRecovery` | 已完成 | 主配置 387,153 / 非 packable 206,033 / Mode0 325,983 / Mode2 587,661 / AfterReopen 387,153 distinct states；Mode0 无后台 fsync、Mode2 有 TimerFsync、双水位、delete stamp、synced、frame 段保护（新帧轮转清空保护）、按故障历史、reopen 重置与两次崩溃归约；实际登记的 7 个变异与未单独变异的边界见 S3 验收段（`frame_only_cleanup`/`frame_only_cleanup_after_reopen`/`global_floor`/`skip_bad_record`/`no_mirror_reset`/`walonly_advances_frame`/`floor_ignores_delete`） |
| S4 `MvccConflict` | 已完成 | 392,265 distinct states；独立 oracle；Snapshot/Cleanup 规则、循环竞争者与 RetryLimit 耗尽、仅由 standalone 来源且 decision=Retry 的 snapshot 预留被 cleanup 越过的真实 begin 交错可达见证；equality witness 未出现，删除 `<→<=` 变异；5 个可达变异 |
| S5 `RowAllocator` | 已完成 | 主配置 7,685 / Compact 940 distinct states；checkpoint 可与在途分配并发且只镜像已发布时钟前的行、Compact 要求已发布时钟、化身重置不变量、`state.rs` 真实 32 位打包 Rust 单测通过；5 个变异 |
| S6 `MemIndexLifecycle` | 已完成 | 1,731,672 distinct states（~15s）；probe/SPANN/HNSW max、cache/delta/sweep、claim/batch 槽位、`flush_lock` 写侧 staging（shared-read 竞争变异）、决定性 staging 检查、带空洞 chunk 覆盖、真实 drop 后迟到 publish 与 seal 重试覆盖；16 个变异 |

实现约定：

- 六个模型均为纯 TLA+（无 PlusCal 嵌入算法），因此当前不做 `pcal.trans` 重译；“新增 PlusCal 时嵌入 `.tla` 并在 `.scratch` 副本重译 diff”的规则保留在 §3.1。
- 模型只检查安全不变量；当前没有活性属性配置。后续加入活性时按 §3.1 使用独立公平性 `.cfg`、不启用 symmetry reduction。
- `TxnCommit` 的预留/bottom 协议已与 `SnapshotStable` 对齐：`reserve_commit_ts` 在一个临界区完成取 ts、加入 `turns` 与登记 `Reserved` bottom，独立 checkpoint/cleanup 也走同一预留路径；Rust 回归测试为 `txn/src/tests.rs` 的 `a_standalone_checkpoint_cannot_publish_past_a_reserved_turn`。
- `TxnCommit` 的 Rust 回归测试（`txn/src/tests.rs`）覆盖：独立 checkpoint 不能越过预留 turn、独立写同步后较小预留追加仍需 fsync、cleanup 追加不隐藏更小并发候选、WAL I/O 走 owned 串行操作不释放 writer、非延迟 commit 取消完成 bottom、延迟 commit 取消不提前发布、丢弃预留 turn 排空已 Done 的 standalone bottom，以及 snapshot 预留被 cleanup 越过时的真实 begin 冲突；`loom` 在锁内取 `fetch_add` 并断言 `ts > clock`，镜像同一原子预留与有序 bottom 队列。
- Executor 的 admitted 工作（insert/update/delete/import/compact/ADD-DROP COLUMN commit+effects 以及 UPDATE 索引、DROP COLUMN 清理）由 `run_admitted` 拥有为运行时任务；`Engine` 现在以 `Arc<EngineInner>` 句柄提供无 fallback 的 owned 任务，并传递 session/read_ts/`OBSERVED_WAL_PROGRESS`（共享进度与取消状态）/pending txn id（从调用方取走恰好一次）；调用方 future 被取消只丢弃结果通道，行/索引/DDL 文件效果与 `BottomGuard` 仍执行完到 bottom 完成，`Engine::close` 会等待所有 admitted 任务完成；测试覆盖 insert 行与重启、ADD COLUMN 文件与重启及 close 排空。
- `note_standalone` 使用真实 `begin_ts`（checkpoint/cleanup 的 `current_ts+1`）写入冲突候选，候选清理水位取 `min(最老活跃 begin_ts, current_ts+1)` 以保留未发布候选；`append_seq_by_ts` 映射已移除，提交直接携带 append 返回的物理序号做同步，OnlyWrite 不再累积无界映射；`stage_import` 使用 `flush_lock` 写锁。
- 物理 WAL 持久化前沿：`WalManager::appended_seq` / `TxnManager::wal_synced_seq` / `Candidate.append_seq` 对应 `txn/src/tests.rs` 的两条回归；WAL 追加/轮转通过 `WalLog::run_owned` 的 owned 串行任务执行，不阻塞 runtime worker，也不在调用方取消时释放 writer；不放入 S1 的可见性模型。
- CI `tla` job 为每个步骤设 `timeout-minutes`，使用 `-Djava.io.tmpdir="$PWD/.scratch/tla/tmp"`，并覆盖 WalRecovery 的 Mode0/Mode2/AfterReopen 配置；工具与输出均不进仓库。
- 反例/见证复现：witness 配置直接重跑即生成 `.scratch/tla/<Spec>/*-TTrace-*.tla`；变异按各 spec README 记录在 `.scratch/tla/mutants/<Spec>/<mutant>/` 修改副本后直接跑 TLC，预期 exit 12 与指定不变量。
- 当前明确未覆盖：活性/公平性（仅有界安全不变量）；S1 的 payload/冲突矩阵与 WAL 文件布局；S4 的 `Import`/`DumpMemIndex`/`OptimizeIndex`/表库 DDL 与 `Other` 回退；S6 的后台单消费者队列排空活性（只建模 batch 上限与队列状态）和真实字节数；S3 的封存段文件名与 frame 段扫描实现。
- `MvccConflict` 的 equality-branch unreachable 结论是当前有界模型的结论，若状态空间/配置变化需重新检查。
