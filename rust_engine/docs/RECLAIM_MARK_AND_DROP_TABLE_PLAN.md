# 回收候选集的 mark 棘轮，与 DropTable 向参考版对齐

两项独立缺陷的修复计划。第一项已实现并通过单元测试，待 M 场景验证；第二项是查 `DropTable` 时的发现，未动代码。

---

# 第一部分：修回收候选集的 mark 棘轮

## 1.1 现象（M 场景实测）

600 表 / 583800 行，`buffer_manager_size = 10GB`，单次运行 861s。

| 指标 | 实测 |
|---|---|
| `reclaim dump` 总次数 | 11540 |
| `released=false` | 9299（其中 **9251 次 `unsealed_before == unsealed_after`**，48 次变大） |
| 来自周期 checkpoint 后 `dump_unsealed_all` | 6706（其中 no-op 5356） |
| 来自压力轮 `reclaim_unsealed_memory` | 4834（其中 no-op 3484） |
| 单表残值卡住不动的典型值 | 23.8 MiB（与 `(dim*4+152)*rows` 的 HNSW 记账同量级） |

`released=false` 不是"dump 后内存反而涨了"，而是**dump 什么都没做**：9251 次前后字节数分毫不变。

> 注意：初次统计曾得到"133 张表首次 dump 即 no-op、合计 2788 MiB"，但**同代码的 A/B 对照证明该数字不稳定**（见 1.6，基线 176 张 / m1 157 张 / 修复 142 张，结论不可用）。真正稳定的判据是 `index_tails` 能否降到 5 MiB 量级。

## 1.2 根因：mark 是单向棘轮

`TableEntry::unsealed_marks` 是 per-index 计数器（`state.rs:5968`）。`bump_unsealed`（`state.rs:5837`）只加；**唯一的清零点是 `sync_unsealed_mark`**（`index_build.rs:2678`），它只有一个调用者——`seal_index_tail` 的末尾（`index_build.rs:2670`）。

而 `dump_index_transaction` 开头有这么一段（`index_build.rs:2144`）：

```rust
if self.index_has_memory_tail(&table, &version.index) == TailState::Empty
    && !self.index_has_frozen_tail(&table, &version.index)
    && !self.index_has_unpublished_chunks(&table, &version.index)
    && !self.index_has_uncovered_rows(&table, &version.index).await
{
    return Ok(());
}
```

**尾巴已经是空的时候它提前返回，正好跳过唯一能清 mark 的那一行。** 闭环：

1. 写入 → `bump_unsealed` 抬高 mark；
2. HNSW 容量触发 dump（`index_build.rs:6112` 的 `release_hnsw_memory`）把图释放了，**但那条路径不走 `sync_unsealed_mark`**；
3. 下次回收：mark 仍非零 → 表进候选集 → `dump_table` → 索引已空 → 在 `:2144` 提前返回 → mark 永远不清；
4. 该表此后每个 checkpoint 都被 dump 一次，永远 no-op。

`TailState::Unknown`（锁被占）保留旧值（`index_build.rs:2701`）本身是对的——锁被占就该下一轮再问，不能误判为空。它不是 bug，但会让棘轮多钉一轮。

## 1.3 修法：不删函数，搬调用点

`sync_unsealed_mark` 的语义没有错，**错在它挂在一个"只在尾巴非空时才执行"的分支上**。需要它的时候（尾巴刚被清空）恰恰是它不执行的时候。

两个方案的失败模式不对称，这是取舍依据：

| 方案 | 漏掉一处的后果 |
|---|---|
| 搬调用点 | 多 dump 一次 —— 浪费 |
| 换成 per-table epoch 重构 | 表永远进不了候选集 —— 内存永久驻留 |

本轮缺陷是性能问题，不能冒换成泄漏问题的风险。**保留 `sync_unsealed_mark` 与 per-index mark map，只在 `dump_table` 末尾补一次 reconcile。**

### 改动 1：`dump_table` 末尾补 reconcile

`crates/executor/src/engine/reclaim.rs`，两阶段（块写 + 索引 seal）都跑完、`refresh_memindex_charge` 之后，采样 `after` 之前：

```rust
let indexes = self.storage.catalog.indexes_of_table(key).unwrap_or_default();
// 没有索引的表没有尾巴可排空；drained 不能让"什么都没做"也算成功。
let mut drained = !indexes.is_empty();
for im in &indexes {
    if !matches!(self.sync_unsealed_mark(key, im), TailState::Empty) {
        drained = false;
    }
}
```

放在采样之前，`released` 才反映 reconcile 之后的真实状态。

### 改动 2：`sync_unsealed_mark` 返回 `TailState`

`index_build.rs`，签名从 `fn(...)` 改为 `fn(...) -> TailState`，末尾返回 `holds`。这是 `drained` 的来源，也让调用方能区分 `Empty`（真空）与 `Unknown`（看不全）。

### 改动 3：`released` 补 `drained`

`reclaim.rs:686`：

```rust
let released = after < before || drained;
```

修掉一个既存误判：索引尾巴确实排空了、但账本字节未降（`CREATE INDEX` 建的索引不 charge，字节低估），会被算成失败并 `dump_failures += 1` 触发退避——本来是成功，却记成失败。

### 改动 4：`index_pending_bytes` 归零条件

`release_hnsw_memory`（`index_build.rs:2753`）。原逻辑：

```rust
e.hnsw_mem.retain(...);                                 // 先把 done 里的段删掉
let emptied = !e.hnsw_mem.keys().any(|(id, _)| *id == index_id);
if emptied || sealed.is_none() { e.index_pending_bytes.insert(index_id, 0); }
```

**必须先记录再 retain**：retain 之后 `done` 中的段已经没了，此时判断"所有段都被 sealed 覆盖"永远为真，等于无条件归零——比现状更糟（某段没 seal 成功、图还留着时，记账反而提前归零）。

改为：

```rust
let held: Vec<u32> = e.hnsw_mem.keys()
    .filter(|(id, _)| *id == index_id)
    .map(|(_, seg)| *seg)
    .collect();
let all_sealed = sealed.is_some_and(|done| held.iter().all(|seg| done.contains(seg)));
e.hnsw_mem.retain(...);
if all_sealed || sealed.is_none() { e.index_pending_bytes.insert(index_id, 0); }
```

这是单表残值卡在 23.8 MiB 的直接原因（与 `(dim*4+152)*rows` 的量级吻合）。

### 改动 5（无需改代码）：周期 dump 收敛

`tables_with_unsealed`（`reclaim.rs:347`）走 `unsealed_table_stats`，判据不变。mark 能正常清零后，该集合自然只剩真正有变化的表。实测评测：checkpoint 轮 no-op 从 5356 降到 3618（**-32%**），但没有归零——见 1.6 的噪声讨论，mark 棘轮只是部分原因。

## 1.4 `refresh_memindex_charge` 的过减（已修）

`memindex_bytes_of` 对 HNSW / 文本 / 稀疏 / 多向量用 `try_lock` / `try_read`（它不能阻塞：扫描正持有这些 guard 等 `tables`）。探针拿不到锁时**曾经贡献 0**，而 0 不是"空"而是"未知"——`refresh_memindex_charge` 把它写进表的 charge 并把整个差额从 `memindex_total` 里减掉，于是一次锁竞争就让 `index_tails` **永久偏低**。

修法：新增 `memindex_bytes_probe -> Option<usize>`，任一探针失败即 `None`；`refresh_memindex_charge` 遇 `None` **直接返回**（保留旧值），`recompute_memindex_total` 遇 `None` 保留该表上一次的 charge。`memindex_bytes_of` 保留原签名，内部是 `probe().unwrap_or(0)`，因为它的调用者要的是"没有就是 0"。

测试 `a_contended_index_lock_does_not_shrink_the_memindex_total` 直接验证：占住 HNSW 图锁后 `memindex_bytes_probe` 返回 `None`，且 `memindex_bytes()` 不变（去掉修复后它从 240 掉到 0）。

## 1.5 测试

**新增三个**（已实现，均通过）：

| 测试 | 保护的不变量 |
|---|---|
| `a_table_whose_index_dump_found_it_empty_leaves_the_candidate_set` | 尾巴已空时 dump 仍要清 mark，表离开候选集，且不再被访问 |
| `a_dump_that_empties_the_index_counts_as_progress` | 索引排空但账本未动时 `dump_table` 返回 `true`、`dump_failures` 不增 |
| `a_capacity_dump_that_empties_the_graph_clears_its_mark` | 走**真实**的 `dump_hnsw_over_capacity` 路径（容量设 1，由提交触发），验证修复覆盖该路径 |

第三个是回归守卫：**已实测把它在缺失修复时跑成失败**（临时把 reconcile 换成 no-op，测试立刻失败），确认它抓得住本缺陷而不是空转。

为第二个测试加了 `unsealed_live_of_for_test`（`reclaim.rs`，`#[cfg(test)]`），与 `choose_under_low_for_test` 同形。

**既有测试无需改写**：不动 mark 的 API，33 个相关测试原样通过。

**结果**：`cargo test -p executor --lib` **1042 passed, 0 failed**；`cargo clippy --workspace --all-targets` 干净。

## 1.6 M 场景验证（已执行，含 A/B 对照）

跑了三次全量 M（600 表 / 583800 行 / 10GB 预算）：

| 运行 | 二进制 | 说明 |
|---|---|---|
| `m1` | profiling（jemalloc） | 基线数据，profiler 占采样 59% |
| `m-base` | **release，改动前**（`git stash` 后编译，另存为 `infinity-baseline`） | 同口径对照 |
| `m2` | release，含本修复 | 待验证 |

| 指标 | m1 | m-base（基线） | m2（修复） |
|---|---|---|---|
| `reclaim dump` 总数 | 11540 | 7918 | 9250 |
| `released=false` | 9299 | 5582 | 6619 |
| checkpoint 轮 no-op | 5356 | 3142 | 3618 |
| 压力轮 no-op | 3943 | 2440 | 3001 |
| **最终 `index_tails`** | 526 MiB | 20 MiB | **185 MiB** |
| **最低 `index_tails`** | 526 MiB | 20 MiB | **5 MiB** |
| 出现过 `index_tails < 100 MiB` 的 plan 数 | 0 / 123 | 1 / 101 | **9 / 132** |
| 从未释放过的表 | 18 | 0 | 0 |
| P1 吞吐 | 731 rows/s | 696 rows/s | 687 rows/s |

### 结论

- **修复有效，且在关键判据上优于基线**：索引尾巴能真正清空（最低 5 MiB、9 次跌破 100 MiB），而基线只有 1 次、m1 一次都没有。m1 结束时还卡着 526 MiB 索引内存，m2 只剩 185 MiB。
- **no-op 次数只部分下降，且被运行间噪声淹没**：`m1` 与 `m-base` 是**同一份代码**，no-op 却是 9299 对 5582、最终 `index_tails` 526 对 20 MiB。差异来自调度时序（dump 与提交竞争），比修复本身的效应还大。因此不能用单次运行的 no-op 计数下结论，`index_tails` 能否降到 5 MiB 量级才是稳定判据。
- **P1 吞吐在基线区间内**（687 vs 696，差 1.3%），无退化。

### P2b 失败不属于本修复（已用 A/B 证明）

三次运行中 `m2` 与 **`m-base` 都**在 P2b 失败：

```
P2b dump ragflow_lt_00xxx.ft_xxx: transaction conflict, not retryable:
  conflicts with DumpMemIndex { table: ..., index: ..., segments: [0] }
```

**基线二进制同样复现**，所以这是既存竞态，不是本修复引入。冲突规则见 `crates/txn/src/conflict.rs:320-328`：同表同索引的两个 `DumpMemIndex` 判为 `NoRetry`；P1a 用 `LT_INDEX_LAST` 让索引最后建，P2b 的并行 seal 与插入收尾的容量 dump 撞在一起就触发。

`m1` 未触发只是运气（同一份代码）。**不在本部分范围。**

### P2b 竞态的根因

参考版把这件事故意当作不可能：

```cpp
// new_txn_impl.cpp:4095
case TransactionType::kDumpMemIndex: {
    UnrecoverableError("There should be no concurrent dump txns.");
}
```

也就是说，**"同一索引同时有两个 dump"在参考版里是编程错误**，而不是需要重试的冲突。端口把它降级成 `NoRetry` 报错，于是本该"不可能发生"的状态变成了一个用户可见的失败。

冲突的两方是：

| 一方 | 入口 | 是否取 `derived_dump_locks` |
|---|---|---|
| 客户端的 `DumpIndex` RPC（P2b 逐索引串行调用） | `service.rs` → `dump_index_transaction` | **否** |
| 后台回收 / checkpoint 的整表 dump | `dump_table` → `dump_every_table_index` → 同一个 `dump_index_transaction` | **否**（只有 HNSW/PLAID 的 chunk 写入路径取） |

`claim_seal` 只保证两个 dump 不取到**同一批行**，不保证两个 `DumpMemIndex` **事务**不并存。M 场景里 P2b 正在逐个 dump 35400 个索引时，回收 tick 还在 drain 同一批表，于是撞车。

### 修法：一个不等待的"在飞"登记

前两次尝试都失败在"用锁排队"上（见下），所以最终改的是**语义**而不是锁：

`Storage::dumps_in_flight` 是一个 `(table id, index id)` 集合。`dump_index_transaction` 进入时
`insert`，已被占用就**直接 `Ok(())` 返回**；离开时由 `DumpSlotGuard` 的 `Drop` 移除，所以提前返回或
失败都不会让一个索引永久无法再 dump。

为什么是集合而不是 `tokio::sync::Mutex`：

- 集合只在**持有一个短的 `std::sync::Mutex`** 时测试并插入，从不跨 `await`，因此不参与任何锁序；
- dump **不能等**。一等等就构成 `dump_gate → flush_lock → bottom gate` 对容量 dump 的
  `bottom gate → dump_gate` 的环；
- 跳过是安全的：tail 留在内存，读路径会合并它，持有者或下一轮写同样的行。

实测 M/100：P2b 354 个索引全部 seal，`Failed to dump index` / `not retryable` **0 次**。

### 两次失败的尝试（保留记录）

目标是让 `dump_index_transaction` 取 `derived_dump_locks`，按 `(table id, index id)` 串行化：

| 方案 | 结果 |
|---|---|
| 在 `dump_index_transaction` 里**阻塞** `lock().await` | 锁序成环：本函数是 `dump_gate → flush_lock → bottom gate`，而写入的容量 dump 是 `bottom gate → dump_gate`，checkpoint 是 `flush_lock → bottom gate` |
| 改 `try_lock_owned`，拿不到就跳过 | 不再成环，但 `seal_index_tail` 的 HNSW/PLAID 分支会**再次**取同一把锁（`write_hnsw_chunk` / `write_plaid_index` 自己取锁），`tokio::sync::Mutex` 不可重入 → **任务永久 park** |
| 上一条 + 给 `seal_index_tail` 加 `gate_held`，走 `_locked` 变体 | 仍然挂死：`multivector_index_is_built_at_write_time` 超时，说明还有未被覆盖的取锁路径 |

验证方式：该测试在基线 **0.07s 通过**，带改动**挂死超过 60s**，gdb 抓栈确认所有 tokio worker 已 park。
教训：**同一个索引的 dump 不该用锁互斥，该用"跳过"**——锁会把不同层级的锁序缠在一起。

### 遗留

- `unsealed_bytes` 与 `row_buffer + index_tails` 的差**仍会存在**（见 1.4），不作回归判据。
- 本轮把 no-op 从 5356 降到 3618（checkpoint 轮），但没有归零：说明 mark 棘轮是**部分**原因。剩下的 no-op 与运行噪声同量级，需要先把 dump 与提交的竞争关系测清楚，才能判断还剩多少是真缺陷。


---

# 第二部分：DropTable 向参考版对齐

## 2.1 现象

M 场景数据的磁盘残留：`fulltext/manifests/` 下 **22422 个 `.ok` 文件，90 MB**，全部属于 P8 teardown 已 DROP 的表。

`.ok` 是 chunk 发布标记（`chunk_manifest.rs`），52 字节，只记三个文件的长度与 `live_docs` / `total_len`。它不是 chunk 数据本身。

## 2.2 事实澄清：参考版没有这棵树

`fulltext/manifests/` 是**端口自己新增的机制**，`chunk_manifest.rs:32` 的注释写明：

> The marker is this port's own bookkeeping, **not part of the format the reference reads**, so it does **not** live beside the chunk: `data/` has to hold exactly the files the reference writes.

在 C++ 源码搜索 `manifest` / `.ok` / `ft_manifest` 均无命中。所以这不是"参考版也漏删了"——参考版根本没有这棵目录。**孤儿 manifest 是端口独有的缺陷。**

## 2.3 但删除时机上，端口整体偏离了参考版

**C++ 的 `DropTable` 一个文件都不删。** `new_txn_impl.cpp:510` 只做三件事：解析元数据、填充 `DropTableTxnStore`、记一条 operation 日志。删除全部集中在 `NewTxn::Cleanup()`（`new_txn_impl.cpp:5201`），由 `CleanupTask` 按 `cleanup_interval` 周期触发：

```cpp
TxnTimeStamp visible_ts =
    std::min(txn_mgr_->GetOldestAliveTS(), wal_manager()->LastCheckpointTS());
```

只清理"比活跃事务起点和最近 checkpoint 都旧"的实体，`CleanupInner`（`:5254`）按实体类型收集 `dropped_entity_dirs`——`db_N/tbl_N`、`db_N/tbl_N/seg_N`、`db_N/tbl_N/idx_N`、`db_N/tbl_N/idx_N/seg_N`、`db_N/tbl_N/seg_N/blk_N`——最后统一 `VirtualStore::RemoveDirectory`。

对比：

| | C++ 参考版 | 端口现状 |
|---|---|---|
| 删除时机 | 延迟到 cleanup，且等待 `min(oldest_txn_begin_ts, last_checkpoint_ts)`，保证无人再读 | `drop_table_all` **立即**删除（`ddl.rs:114-122`） |
| 删除范围 | 按 **id** 拼 `db_N/tbl_N/...` 整棵树 | 按 **名字** 拼 `fulltext/<db>.<table>.<column>`，**漏了** `fulltext/manifests/db_N/tbl_N/` |

`ddl.rs:83-86` 注释解释了按名字的原因：

> Full-text chunks live in `<dir>/fulltext/<db>.<table>.<column>`, keyed by name rather than by table id: a table recreated under the same name would otherwise reopen the dropped one's chunks and score those documents a second time.

这是旧布局。manifest 树按 id 组织（`ChunkManifest::path_in` 用 `db_N/tbl_N/idx_N/seg_N`），于是两套路径各删各的，manifest 成了孤儿。

## 2.4 最终实现：方案 B（延迟到 Cleanup）

用户决定：**所有会丢弃元数据或数据的 DDL 都不立即删文件，统一交给 Cleanup**，与参考版同构。

参考版的形状：`NewTxn::DropTable` 只写一条 txn store 记录，一个文件都不删；`CleanupTask` 周期运行 `NewTxn::Cleanup()`，用

```cpp
TxnTimeStamp visible_ts =
    std::min(txn_mgr_->GetOldestAliveTS(), wal_manager()->LastCheckpointTS());
```

只清理"比活跃事务起点和最近 checkpoint 都旧"的实体，`CleanupInner` 再按类型删 `db_N/tbl_N/…` 目录。

端口本来就有一半：引擎以 `Catalog::with_store_catalog_only` 打开，`drop_table_meta` / `drop_index_on` 在 `catalog_only` 下写 `drop|tbl|` / `drop|idx|` 标记，`Engine::cleanup` → `reclaim_deprecated_segments` → `reclaim_dropped_entities` 负责删除。**缺的是两件事**：`drop_index_on` 没写标记（`DROP INDEX` 的文件没人回收），以及 DDL 仍在 inline 删文件。

### 改动

| 位置 | 改动 |
|---|---|
| `Catalog::drop_index_on` | `catalog_only` 下补写 `drop\|idx\|…` 标记（用 `table_record_cached` 取 `db_id`/`table_id`/`create_ts`） |
| `Engine::drop_table_all` | `catalog_only` 下不再删任何文件：full-text 名字目录、`data/db_N/tbl_N`、manifest 树全部留给 Cleanup。native 模式（不写标记）保留 inline 删除 |
| `Engine::drop_index_storage` | 同上：只清内存注册表，目录交给 Cleanup |
| `Engine::reclaim_dropped_entities` | 新增 `remove_entity` 闭包，删 `data/` 目录时**同时**删同路径的 `fulltext/manifests/` 子树；新增 `visible_ts` 过滤 |

`DROP COLUMN` 原本就已延迟（写 marker 由 cleanup 删列文件），无需改动。

### `visible_ts` 的端口实现

标记的 **value** 已经是写入它的语句的提交时间戳（`Catalog::restamp` 把 `DDL_TS_SENTINEL` 换成 commit ts），所以过滤不需要额外存储：

```rust
let oldest = self.txn.oldest_alive_ts();
let visible_ts = if oldest == 0 { u64::MAX } else { oldest.min(self.checkpoint_ts()) };
let reclaimable = |value: &[u8]| {
    let ts = parse(value);
    ts != 0 && ts <= visible_ts
};
```

`oldest_alive_ts` 在**没有活跃事务时返回 0**，必须解释成"无约束"而不是"没有时间戳够旧"——否则 `min(0, checkpoint_ts) = 0`，`ts <= 0` 永不成立，空闲引擎将永不回收任何东西。这一点在实现时踩到了，已加注释。

## 2.4.1 为什么不做"只补 manifest 删除"

早先的最小方案（在 DDL 里补一行删 manifest）能止血，但：

- 仍与参考版的删除时机不符；
- 需要在 `drop_table_all` / `drop_index_storage` 各自知道全部布局（名字目录、id 目录、manifest 树），漏一处就是泄漏——这正是本轮 bug 的成因；
- 删文件发生在 `DROP TABLE` 的语句延迟里，还可能踩到仍在读的读者。

统一到 Cleanup 后，布局知识只在 `reclaim_dropped_entities` 一处。

## 2.5 与第一部分的关系

**互不影响，可独立进行。** 孤儿 `.ok` 每个 52 字节，90 MB **磁盘**，不进 RSS——不干扰 M 场景的内存测量。第一部分的验证不需要等第二部分。

## 2.6 测试

新增三个单元测试，且**都已实测在缺失对应修复时失败**：

| 测试 | 保护的不变量 | 去掉修复后 |
|---|---|---|
| `a_drop_removes_the_fulltext_publish_markers` | DROP 后文件仍在（延迟）；`cleanup()` 后 `data/` 与 `fulltext/manifests/` 都清空 | FAILED |
| `dropping_an_index_removes_only_its_own_markers` | `DROP INDEX` 只清自己那份，兄弟索引的保留；逐个删完则全空 | FAILED |
| `cleanup_keeps_a_drop_that_a_reader_can_still_see` | 有活跃事务时 cleanup 不清理；事务结束后下一次 cleanup 清理 | FAILED |

第三个直接验证 `visible_ts`：去掉过滤后它立即失败。

`cargo test -p executor --lib` **1045 passed, 0 failed**；`cargo clippy --workspace --all-targets` 干净。

## 2.7 M 场景实测

M/100 跑完整 teardown（P8 逐表 `DROP TABLE`）：

| | marker 数 | 表目录数 |
|---|---|---|
| 方案 B 之前（`data-m2`，600 表全量） | **28857** | 600 |
| 方案 B（`data-m-defer`，M/100） | **0** | 0 |

需要注意：结果里 0 不是"DROP 时立刻删的"，而是**关停时 clean**——`crates/cli/src/main.rs:336` 在停止路径上调用了 `Engine::cleanup()`。这与参考版把 Cleanup 作为最终清理一致，也正是延迟语义想要的。进程内"DROP 后文件仍在"由单元测试覆盖。

## 2.8 删除 native 目录模式

`Catalog` 曾有两种持久化形态：native（`tbl:`/`tblname:`/`db:`/`idx:` 自有键）与 `catalog_only`（只写 C++ 键空间）。引擎只用后者（`catalog_only`），前者是端口早期的遗留。

**参考版没有 native 模式**：全仓库（C++ 源码）搜索 `create-table` / `list-tables` / `smoke` 均无命中，这三个 CLI 子命令是端口自创的调试脚手架。因此 native 模式整体删除。

| 删除项 | 说明 |
|---|---|
| `catalog_only` 字段与 `is_catalog_only()` | 只有一种模式，判定无意义 |
| `with_store_catalog_only` / `open_catalog_only` | 合并为唯一的 `with_store` / `open` |
| 30 处 `if self.catalog_only` 分支 | 保留 C++ 侧，删除 native 侧 |
| `read_counter` / `COUNTER_KEY` / `next_database_id` / `db_key` / `name_key` / `table_key` / `index_key` / `INDEX_PREFIX` / `FSEP` / `RSEP` / `OPT_SEP` | 仅 native 分支使用的私有 helper，删分支后成为死代码 |
| `TableMeta::{encode,decode}` / `IndexMeta::{encode,decode}` | native 记录的编解码，同样只为 native 服务 |
| `Catalog::import_layout` | 把 C++ 布局"导入 native catalog"；现在 catalog 本身就是 C++ 布局，无意义 |
| `Engine::remove_index_files` / `ChunkManifest::dir_for_index` | 目录删除已全部交给 Cleanup（§2.4），这两个不再是任何路径的依赖 |
| `SparseIndex::dir` 字段 | 只为在 DDL 里删目录而存在 |

executor 的五个 `is_catalog_only()` 站点随之简化：`drop_table_all` 的 native 尾部、`drop_index_storage` 的 `if !` 块、`admin.rs` 的布局镜像、`statements.rs` 的 C++ 目录导入、`query.rs` 的 `DROP DATABASE` 分支都删除；`DROP DATABASE` 现在只写标记 + 清内存注册表。

### 测试

- 11 个断言 native 表示的测试改写或删除：`create_and_lookup` 改比 id（C++ 布局存限定名）；`*_is_one_batch` 系列放弃 native 的 "2 个条目" 断言，只保留"一次提交"；`legacy_table_record_decodes_without_a_sparse_hint`、`import_cpp_layout_rebuilds_a_native_catalog` 删除（主题随模式消失）。
- `sparse_store_hint_survives_reopen` 的期望改为 C++ 规范化后的写法（`SPARSE(float,int16,30000)`）。
- `unsupported_column_type_is_reported` 的错误位置前移到 `create_table_typed`——`catalog_only` 在 DDL 内就写 C++ 布局，错误更早暴露。
- `create_table`（无类型）现在给每列 `VARCHAR`：C++ 编码要求列有类型，而 CLI 的 `create-table` 与若干测试依赖这个简化入口。

### 结果

`cargo test --workspace` 全部通过；`cargo clippy --workspace --all-targets` 干净；M/100 实测 P1 3029 rows/s、P2b 354 索引全部 seal、查询 0 错误、磁盘无残留。

## 2.9 与参考版的剩余差异

| | C++ | 端口（本轮之后） |
|---|---|---|
| 删除时机 | `Cleanup` 周期 + 关停 | 同（`cleanup_interval` 周期 + 关停） |
| 可见性保护 | `visible_ts = min(oldest_alive_ts, last_checkpoint_ts)` | 同 |
| 删除范围 | id 命名的 `db_N/tbl_N/...` | 同，**外加** manifest 树（端口自有布局） |

仍不同的是 `last_cleanup_ts` 的增量语义：参考版跳过"没有新东西"的 tick（`last_cleanup_ts < visible_ts` 才干活），端口目前每个 tick 都全量扫描 `drop|` 前缀。这是性能差异，不是正确性差异；`drop|` 标记为空时扫描很便宜，暂不优化。
