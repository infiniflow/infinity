# 列级原地 UPDATE（Column Sparse Patch）设计

> 适用代码：`crates/executor/src/blocks/patch.rs`、`crates/executor/src/blocks/engine.rs`、
> `crates/executor/src/engine/{dml,index_build,query,reclaim,state}.rs`、
> `crates/executor/src/engine/pg_compat/locator.rs`、`crates/txn/src/lib.rs`。
>
> 本文档是后续维护与生产启用的基准：设计边界、状态机、锁顺序、持久化契约、
> 恢复语义、S3/对象存储约束和已知非目标都在这里明确写出。代码变更必须同步更新本文档。

## 0. 结论与运营契约

`UPDATE` 只修改“不被索引读取的列 / 只被低基数 secondary 索引读取的列”时，可以用
**列级稀疏覆盖（patch journal）** 替代“删除整行 + 追加整行”：

- RowID 不变、段不增长、整行不重写、不触发普通索引维护；
- WAL 只记录变化列的一个 `Patch` 帧；
- 读路径在解码值之后叠加可见 patch；
- checkpoint 将可折叠的 patch 物化进标准 block 文件，compaction 天然物化；
- PostgreSQL locator 需要的 `xmin` 通过 journal patch 时间戳 + block 本地持久化
  revision 保持正确。

**生产契约（必须遵守）**

1. `SET CONFIG patch_update on` 才启用，默认 `off`。关闭后新 UPDATE 完全走原
   `delete + append` 路径；已有 journal/WAL Patch 仍可读、可折叠。
2. 单表单写者模型：同一数据目录同一时刻只允许一个进程写某张表；不支持多个
   计算节点同时写共享 S3 目录上的同一张表。S3 接入必须配套表级租约/单写路由，
   见 §12。
3. 开启过 `patch_update` 并产生 `PatchV2` WAL 后，旧 Rust build / C++ reference
   不得写打开该目录；降级前必须先回到 `patch_update off` 并完成 checkpoint /
   WAL cleanup，见 §10。
4. 任何持久化 I/O 都必须走 `storage::chunk_store` / `format::write_synced` 抽象，
   不在持表注册表锁时做 I/O；patch 相关 sidecar 均需非空内容才能在持久化后端
   冷缓存恢复后保留。
5. 内存 journal 受 `patch_memory_budget` 监控并触发回收；长读者钉住
   checkpoint 水位时不得错误折叠，只能保守保留并按后续水位回收。

## 1. 目标与非目标

### 目标

- 标量定宽列、`VARCHAR`、`JSON` 文本列的原地更新，写成本与列宽、索引数量无关。
- 快照隔离、事务冲突、崩溃恢复、`DELETE`、`ALTER TABLE`、表 rename/drop、
  compaction、checkpoint 与 PostgreSQL locator 语义与既有路径一致。
- 不改变普通 `INSERT/COPY`、`DELETE + append` 双路径的既有行为与 WAL 编码。
- 在对象存储 profile 下：只产生受控数量的对象更新，不在热点读路径逐行访问对象。

### 非目标

- 不做被 high-card secondary / fulltext / HNSW / IVF / BMP / sparse /
  multi-vector / 表达式索引读取的列的增量索引维护；这类列 UPDATE 必须回退
  `delete + append`。
- 不支持多写者并发写共享对象存储上的同一张表。
- 不修改 C++ 引擎实现，也不让 C++ 引擎解析 `PatchV2` WAL。
- 不引入 RowID 与索引键解耦，不修改 `RowID` 分配语义。
- 不允许向量 / tensor / sparse / multi-vector / 数组 / STRUCT/outline 类型进入 patch。

## 2. 总体架构

```text
UPDATE (patchable)
  │ 写 WAL Patch 帧（只含变化列）
  │ bottom: note_patched_cells -> InMemory PatchJournal
  ▼
PatchJournal (per table, row_id -> cells[column, ts, value])
  │
  ├─ 读路径：decode 行/列时按 read_ts overlay
  ├─ WAL replay：重建 journal；按持久化 floor 跳过已折叠帧
  └─ checkpoint 折叠：按 fold_ts = min(bound, current_ts, alive, active_readers)
        1. 解码时叠加 overlay
        2. 生成新 block 文件（标准 C++ 格式）
        3. 写 block-local row_revisions（仅本块涉及的 revision）
        4. 原子失效 block mapping + 删除 journal cell
        5. 更新/回收 table patch_floor
```

### 2.1 判定边界

`patch_update_columns` / `patchable_columns_static` 要求：

- 开关打开；
- 目标行不在 append buffer（必须在已落盘 block）；
- 修改列类型可被 patch 编码/解码（排除所有复杂/向量/outline 类型）；
- 修改列不参与任何不允许 patch 的索引；表上若存在表达式索引（`IndexMeta.column`
  为空或列名不是真实列）整表禁用；
- 主键/唯一约束（若未来引擎暴露）必须硬排除；当前 parser 尚无真实主键索引模型，
  以后接入时必须在这里显式拒绝；
- located UPDATE（带 PostgreSQL locator）强制回退 `delete + append`，保证
  locator 对 sequence/xmin 变化敏感。

## 3. 数据模型与可见性

### 3.1 内存 Journal

```rust
PatchCell { column_id: u64, ts: u64, value: Value }
PatchJournal {
  rows: HashMap<row_id, Vec<PatchCell>>, // 每 (row, column) 保留可见版本直到折叠
  columns: HashMap<column_id, usize>,
  cells: usize,
  bytes: usize,
}
```

- 写：同 `(row, column)` 同 ts 幂等替换；不同 ts 保留版本，旧快照读 `ts <= read_ts`。
- 读：`PatchView { journal, read_ts }`，解码时对 `ts <= read_ts` 取最新 cell。
- 折叠：只删除 `ts <= fold_ts` 且 block 已重写的 cell；`fold_ts` 由
  `patch_fold_ts(bound)` 计算：
  `min(bound, current_ts, oldest_alive_ts, oldest_active_read_ts)`。
- **任何新读者必须在 active read registry 同一锁内完成 `read_ts` 采样和注册**
  （`Engine::begin_read_snapshot`），否则可能与 checkpoint 折叠交错。

### 3.2 WAL

- `WalCmd::Patch { db_name, db_id, table_name, table_id, row_ids, columns, block }`。
- `PatchV2 = 116` 是 Rust 引擎扩展帧；只编码变化列与变化行。
- 赋值归一化与 append 路径一致：批量更新在写 journal/WAL 前通过
  `normalize_value_for_column` 把单元格转换成列声明的规范值（`BOOL` 文本转
  `Bool`、整数窄化、`VARCHAR`/`JSON` 保留文本），再叠加 patch 专属的
  `FLOAT` binary32 舍入；`replay_cell_value` 对 `JSON` 列额外保持 compact
  文本形态，避免 JSON 标量文本（如 `123`、`true`、`null`）在 WAL replay 时
  被 `parse_owned_value` 改型。折叠进 block 后同样保持 JSON 文本，与
  append/delete 路径一致。
- WAL 是提交点：先有 durable Patch frame，再发布可见性；bottom 只把 cell 放入
  journal 和更新内存 revision，不做重写。
- Replay 按 `(db_id, table_id)` 稳定身份定位表，按 `{db_id}:{table_id}` 的 block
  replay floor 决定是否应用；rename 后仍能找到原表，同名重建库/表不会误用。

### 3.3 Table patch replay floor

- 当 checkpoint 因长读者只折叠了部分 cell 时，`patch_floor` marker 持久化
  “尚未折叠进 block 的最老 patch ts - 1”；
- 该 floor 同时 cap `mirrored_ts` 和 WAL `drop_sealed_wal_up_to`，保证未物化
  patch 帧在重启后仍可 replay；
- 全部 cell 折叠后删除 marker；drop/rename 时维护对应状态。

### 3.4 Block-local row revisions（PostgreSQL xmin 支撑）

`xmin` 必须同时反映：

1. row 的 `create_ts`（block version，普通 append/compact 写入）；
2. 当前可见 journal patch ts；
3. **已折叠进 block 的最新 patch revision**。

旧方案在每次 patch 提交时重写整表 `row_revisions` sidecar，产生 O(表已 patch 行数)
写放大，且与 block 发布不是同一对象，不适合生产/S3。现设计：

- 内存仍维护 `patch_row_revisions[table_key][row_id] = newest_revision`，
  在 `note_patched_cells`（提交与 replay）仅做 O(变化行) 内存更新，**不写盘**；
- checkpoint 折叠某个 block 时，在 block 目录写 **per-block** `row_revisions`
  （仅本 block 内 row_id 的 `(row_id, revision)` 16 字节记录，按 row_id 排序）；
- block 重写时的文件清理 keep 列表包含 `row_revisions`，避免非 patch 原因的
  block rewrite 误删历史 revision；
- 启动/恢复由 `block_replay_floor` 遍历 block 目录加载 per-block `row_revisions`
  到内存；旧版本表级 `row_revisions` sidecar 若存在，只读合并做升级兼容；
- `RowVersions::xmin` 取 `max(create_ts, visible_journal_patch_ts,
  revision <= read_ts)`，并按 block 缓存 journal handle，避免每行重复获取全局锁；
- block 文件与 revision 文件的发布顺序：先写新 block 文件，再写该 block 的
  revision 文件，最后才更新 `patch_floor`/允许 WAL cleanup。任何中间崩溃都由
  `patch_floor` 保留 WAL 帧，replay 后可重新折叠；
- compaction 产生新 RowID 与新的 `create_ts`（compaction commit ts），旧 block
  及旧 revision 随 retired segment 生命周期清理；旧 locator 指向旧 RowID 自然失效。

### 3.5 PostgreSQL locator

- 定位写入（带表 OID、tid、xmin）先检查 relation OID，再检查
  `RowVersions::xmin(sequence) == locator.xmin`。
- located UPDATE 不走原地 patch（`query.rs` 强制 fallback），更新后新 sequence
  使旧 locator 匹配 0 行；
- 普通 sparse UPDATE 即使 RowID/create_ts 不变，也会改变 `xmin`（journal ts /
  block revision），使之前签发的 locator 失效；
- patch 后签发的新 locator 在其 row 未再更新前保持有效，折叠 + 重启后仍由
  block-local revision 保持有效。

## 4. Secondary index 与 stale 状态机

允许 patch 的 secondary 索引仅限**低基数**（BOOL / JSON 或显式
`cardinality=low`）列；其他 secondary、fulltext/vector/sparse/multi-vector、
表达式索引使该 UPDATE 回退或整表禁用。

状态：

- `stale: HashSet<index_id>`（内存）
- `stale_postings` marker 文件（持久化，内容必须非空，如 `b"1"`）
- `patch_mark_epoch`：每次 mark/提交/pending token 结束递增
- `pending_patch_marks`：in-flight patch 计数

流程：

1. commit 前在 pending token 保护下调用
   `mark_secondary_indexes_stale_for_columns`：
   - marker 检查/写入在**每个表独立的 patch I/O 锁**外完成，不持有 `tables` 锁；
   - 写成功后短暂持 `tables` 锁设置内存 stale 并递增 epoch；
2. 查询看到 stale 或元数据解析错误时，索引路返回 `None`/禁止
   `index_catalog` 宣告该列有可用索引，回退行扫描 + overlay；绝不用 stale
   postings 过滤结果；
3. full build / compaction rebuild 在读取前捕获
   `(epoch, pending_at_build, fresh_read_ts)`；只有同时满足：
   `pending_at_build == 0`、当前 `pending == 0`、`epoch` 未变、无早于 build
   快照的活跃读者/事务，才清除 stale 并删除 marker；
4. marker 读取：只有真正的 `NotFound` 才视为不存在；其他 I/O/解析错误保守视为
   stale；
5. stale 清理删除 marker 同样通过 per-table I/O 锁 + tables 状态检查，不在
   持 `tables` 锁期间做对象删除。

## 5. checkpoint / compaction / DDL

- checkpoint（`write_blocks_mode`）：
  - 按 `fold_ts` 选可折叠行；
  - block 写盘先用 overlay 解码后重编码标准列文件；
  - 若粗过滤 record 发布失败则不折叠 journal cell（保守保留保护）；
  - 折叠前写 per-block `row_revisions`；
  - 持 journal 写锁完成 `block_written`（mapping generation 失效）与
    `journal.fold_rows`，读者只会看到“旧 mapping + overlay”或“新 mapping
    无 journal”，不会看到中间态；
  - segment 尾部最终收敛 `patch_floor`。
- compaction：通过 `cursor.row(seq)` 读取（自动带 overlay），新段获得新 RowID；
  完成后清理 retired segment 的 journal cell（在无活跃读者/事务时），并清理
  对应 floor；旧 revision 文件随旧段目录回收。
- `ALTER TABLE ADD/DROP COLUMN` / `CREATE INDEX`：通过 block rewrite / rebuild
  路径自动物化 overlay；表达式索引、仅名字索引使整表禁用 patch。
- `DROP TABLE`：清理内存 journal、floor、revision map；目录回收负责文件。
- `RENAME TABLE`：内存表状态随表名迁移，block 目录按 table id 不变，因此
  block-local revision 文件无需搬移。

## 6. 锁顺序与并发规则

必须保持以下顺序，禁止反转：

1. **禁止持有 `tables` 锁时获取 journal 锁**；需要在锁内读表状态时，先在
   `tables` 锁内克隆 `PatchHandle`/必要字段，释放后再读 journal。
2. 读路径持 journal 读锁覆盖 block map 查找/解码全过程；
   checkpoint fold 持 journal 写锁做 `block_written + fold_rows`。
3. `MIRROR_WRITE_LOCK` 串行化每表 block 文件写；不持 `tables` 锁做文件写，
   不持 `MIRROR_WRITE_LOCK` 时反向获取 `tables`。
4. block cache/映射带 generation：`ensure_block` 在打开映射前后校验 generation，
   变化则重试，禁止把旧映射缓存在新 generation 下。
5. active read 注册与 `patch_fold_ts` 采样使用同一 `active_reads` 锁；
   prune retired cell 在 journal 写锁下再次确认无活跃读者/事务，防止注册窗口竞争。
6. patch marker 写入/删除由每表 `patch_io_lock` 串行化，I/O 不持 `tables` 锁；
   读路径只读内存 stale/索引，不访问 marker I/O。

## 7. 内存、资源与降级

- `PatchJournal.bytes` 估算 cell 值（含字符串 payload）+ 结构开销；
- `patch_memory_budget` 默认 64 MiB：超限时置 `unsealed_reclaim_requested`，
  触发 memory governor 对表做 dump/fold；
- `patch_memory_limit` 默认 256 MiB：硬上限。当前表的 journal 字节达到硬
  上限时，新 `UPDATE` 自动回退 `delete + append`，避免长读者/长事务钉住
  fold 水位时 journal 无界增长；checkpoint 折叠回收后自动恢复 patch；
- 长读者/长事务钉住 fold 水位时，journal/WAL 不能安全折叠，只能保守保留；
  运维需监控 `patch_bytes`、journal cell 数、WAL retained floor；必要时等待
  读者结束或回退开关；
- compaction 清理 retired segment 时同步裁剪旧 row id 的内存 revision 条目；
  旧 block 目录随 retired segment 回收。

## 8. 配置、诊断与可观测行为

- `SET CONFIG patch_update on|off`：运行时开关，默认 off，进程重启恢复 off；
- `SET CONFIG patch_memory_budget <bytes>`：journal 内存预算；
- `EXPLAIN UPDATE`：显示是否走原地 patch 及 `Patched Columns:`；
- 单元/差分测试覆盖：无索引/低基数索引/不同列类型/多行多列/append buffer/
  表达式索引/DDL/compaction/checkpoint/WAL replay/崩溃重开/并发更新/locator；
- 诊断接口（现有测试 helper）：`patch_cell_count`、`patch_bytes`、
  `min_table_patch_floor`、`patch_mark_epoch`。

## 9. 恢复矩阵

| 崩溃/重启点 | block 文件 | journal/WAL | 恢复结果 |
|---|---|---|---|
| Patch WAL 已写、bottom 未跑 | 旧值 | Patch frame durable | replay 重建 journal，读 overlay 正确 |
| checkpoint 写 block 前 | 旧值 | floor 保护 Patch frame | replay 后仍可 fold |
| block 已写、revision 未写 | 新值 | floor 保护 Patch frame/replay journal | xmin 由 replay journal ts 提供，后续 fold 补 revision |
| block/revision 已写、journal 未 fold | 新值 | journal 可能重放 | overlay 值幂等，后续 checkpoint 对齐 |
| fold 完成、floor 未收敛 | 新值 | floor 仍保留 WAL | 重放幂等，收敛后 WAL cleanup |
| 全部折叠、WAL cleanup 后 | 新值 | 无 Patch frame | 启动加载 block-local revision，locator 正确 |
| compaction 后 | 新段新 RowID | Compact frame/断点 | 旧 locator 失效，新段按 create_ts/新 patch 工作 |

## 10. 兼容性与降级

- 既有 Append/Delete/Checkpoint WAL 格式与普通 insert/delete 行为不变；
- `PatchV2` 只有 Rust 新引擎能解析；旧 build/C++ 遇到未知帧会停止解码/截断，
  因此：
  - 未开启 `patch_update` 的目录可安全回退旧版本；
  - 开启后必须先执行 `SET CONFIG patch_update off`，等待/触发 checkpoint 折叠
    所有 patch，完成 WAL cleanup 并确认无 `PatchV2` 帧后再降级；
  - 后续可加 catalog format capability marker，使新引擎显式拒绝不兼容目录；
- 表级 legacy `row_revisions` sidecar（旧中间版本）在打开时只读合并兼容；
  新写入只写 block-local revision，不再更新表级 sidecar；
- `update_patches.slt` 是 Rust-only 用例，由 `tools/sqllogictest.py` 的
  `skipped_files` 让 C++ runner 跳过。

## 11. S3 / 对象存储契约

### 11.1 已具备的接口基础

- block、index chunk、`patch_floor`、`stale_postings`、block-local
  `row_revisions` 都通过 `chunk_store` / `format::write_synced` 逻辑路径访问；
  `PersistentChunkStore` 可把逻辑路径映射到对象存储对象；
- 稳态数据是标准 block/chunk 文件，不保留长期自定义 overlay；
- 读热路径的 overlay 在内存中完成，不按 row/cell 访问对象存储；
- checkpoint 一次折叠多个 patch 行后批量写 block，写放大从“每行 UPDATE ×
  索引数”降为“每 touched block”。

### 11.2 生产接入 S3 的前提（当前工程约束）

1. **单表单写者/租约**：当前 journal、`active_reads`、stale、revision 缓存是
   进程内状态。多计算节点共享 S3 时必须保证同一表只有一个 writer，或后续把
   状态迁入共享 manifest/版本化元数据；本实现不承诺多节点并发写同一表。
2. **对象发布契约**：`PersistentChunkStore` 必须提供对象 PUT/GET/DELETE 的
   原子单对象语义与重试/失败处理；block 文件和对应的 block-local revision/
   marker/floor 的跨对象发布依赖上述顺序 + replay floor，不依赖跨对象事务。
   未来对象存储后端应实现版本化 key + catalog 原子指针切换/条件写，避免
   原地覆盖对象在失败重试下出现旧/新混合。
3. **不持有全局锁做对象 I/O**：marker 写入/删除已移出 `tables` 锁到每表
   `patch_io_lock`；其余 marker/floor 写路径也禁止在持 `tables` 锁时调用
   `write_synced`/`remove`。S3 延迟高时不会阻塞整库查询。
4. **不要依赖本地目录语义**：patch 相关检查不得只用 `Path::is_file()` 判断
   对象存在；统一走 `chunk_store` 读取/存在性检查（NotFound 与读错误区分）。
   当前 `mark_secondary_indexes_stale_for_columns` 已优先检查本地缓存并回退
   到 store；现有 Rust `PersistenceManager` 仍以本地 workspace + `pm|object|`
   映射为主，接入真实远端 S3 时需替换其对象发布/读取/删除实现。
5. **对象放大控制**：
   - row revision 仅随 touched block 写 per-block 文件（不再每次 patch 重写整表）；
   - patch floor 仅在 checkpoint 改变时写；
   - stale marker 只在缺失时写一次、rebuild 成功清除时删除；
   - block 列文件可继续按现有格式重写；后续可优化为只重写变化的列文件。
6. **WAL 与对象存储**：WAL Patch frame 必须先于可见性 durable；floor 未收敛前
   WAL cleanup 不得删掉对应 sealed 段。接入 S3 时需把 WAL 封段上传、目录/对象
   生命周期与 patch floor 统一起来。

## 12. 演进路线（非本次阻塞项）

- 将 `patch_floor` / `stale_postings` / revision 元数据合并进单一 versioned
  table manifest，由一次 catalog 条件写发布；
- catalog 写入 engine format capability，旧版本打开含 `PatchV2` 目录时明确拒绝；
- 对象存储后端支持 generation/ETag 条件写与失败重试，读路径按 block 懒加载
  revision，减少内存常驻；
- 硬内存上限下自动回退 `delete + append` 或 journal spill-to-disk；
- 低基数 secondary index 增量维护（非目标，单独设计索引键与 RowID 解耦）。
