# SPANN chunk 字节级规格（`chunk_{n}.idx`，version 1，每段树 + delta 链）

本文是 [`SPANN_DESIGN.md`](SPANN_DESIGN.md) §6 的**字节级**展开。唯一实现是
`crates/storage/src/knn_index/spann/{mod.rs,writer.rs}`（`Layout::open` / `Chunk` / `write_*`），
写入端与读取端的每个偏移都可在其中核对；本文与代码冲突时以代码为准并修本文。

> 2026-12-19 更新：与当前实现对齐。旧版本文写的是 `version = 2` / `"SPANN\0\1"` /
> `key ∈ [0, partitions)` DFS 编号 / 每个 chunk 都是整棵树；**实际实现按 metric 分版本：
> L2/IP 为 `VERSION = 1`，cosine（索引内单位球归一化，含质心/半径）为
> `COSINE_UNIT_VERSION = 2`；`MAGIC = "SPANN\0\0\1"`、稳定创建序 key（可稀疏）、
> chunk 可为整树或 delta 页集合**。头部版本号 `u16` 必须等于该 metric 期望版本，
> 否则返回 `SpannError::NeedsRebuild`（旧 `VERSION=1` cosine chunk 的未归一化几何不能
> 套用单位空间 cosine 剪枝，也不能与新 cosine delta 混链；派生数据重建即可，不猜布局）。

---

## 1. 不变量

| # | 不变量 | 说明 |
|---|---|---|
| F1 | 一个 chunk 是不可变文件，创建后不改写 | 发布 = 新文件 + catalog 记录；崩溃后旧链仍完整 |
| F2 | `partitions` 个目录项按 `key` 升序；key 是**稳定创建序 `u32`**，不要求连续 | bulk 建树用 DFS 序（`0..partitions`），之后 `PageTree` 新节点取 `max_key+1`；`slot_of` 先试位置快路径再二分 |
| F3 | `root` 的 key 恒为 `0`；`level = 1` 为叶，向上递增；在整树 chunk 中 `parent.level = child.level + 1`；增量（delta）树由 `PageTree` 只写改动页，分裂叶写成 `level=2`（子叶 `level=1`），不回溯改写未变更祖先页的 `level`，故 delta 链上父子 `level` 不保证严格相差 1；读端只按 `level <= 1` 判叶、否则按 `children` 下降；PageTree 自身的 `MAX_DEPTH` 判定用真实 `leaf_depth`（父链）而非该 `level` | 读取端按 `children` 列表下降或 `level <= 1` 判叶 |
| F4 | 槽位首列是**段内偏移 `u32`**；段号在 chunk 头 `segment` 字段；读取端还原 `segment << 32 \| offset` | writer 拒绝不同 segment 的 id |
| F5 | 叶子槽位行的 `count` 与槽页/列的 `norm/raw_norm/sum/error/codes` 均按成员顺序对齐；`radius` 是成员/子树距离上界 | 读取端不重算 radius，直接使用；writer 写出前重算 |
| F6 | 所有整数/`f32` 小端；CRC32C（Castagnoli，反射多项式 `0x82F63B78`）每节一个 | CRC 覆盖节内容本身，不含头部、节表、节间填充 |
| F7 | 整树 chunk 列出树内全部节点；delta chunk 只列出改写的节点页，子边可以指向本 chunk 不包含的 key（由旧层解析） | `writer::write_dirty` 的 `closed=false` |

---

## 2. 文件生命周期

| 项 | 值 |
|---|---|
| 路径 | `<blocks_root>/db_{db}/tbl_{table}/idx_{index_id}/seg_{segment}/chunk_{chunk_id}.idx` |
| 谁写 | `blocks/engine.rs::publish_index_chunks`（`spann_chunk` 全量流式 / `write_dirty_to` delta） |
| 谁读 | `engine/index_build.rs::load_spann_index` → `FileIndex::open`（惰性：第一次查询/重载时） |
| 目录记录 | catalog 的 `idx_chunk|{db}|{tbl}|{idx}|{seg}|{chunk_id}` + `chunk_info` JSON；**记录就是 manifest** |
| 记录字段（SPANN） | `base_row_id = (segment << 32) \| prefix`，`row_count = 本次从列复制并覆盖的行数`（整树：源快照实际连续前缀 `covered_rows`，而非分配器高水位；delta：`end_offset - prefix`）；所有 live 记录按 base 排序后必须首尾相接从 0 起（`chunk_prefix`） |
| 提交顺序 | 写文件（fsync/rename 或 chunk_store 对象）→ 事务写记录 → 句柄安装；文件在而记录未写 = 孤儿（cleanup 回收） |
| 废弃/回收 | 整树重建后旧记录被 `deprecate_chunks` 标记并删除，旧文件留给 `cleanup_index_chunks`；delta 不废弃旧层 |
| 版本不匹配 | 头部版本必须等于 `expected_version(metric)`（L2/IP=`1`，cosine=`2`）；旧 v1 cosine chunk 或其它不符 → `NeedsRebuild`，整段重建且不可混链；`FileIndex::open` 还会拒绝 `metric/encode/seed` 与目录选项不一致 |

---

## 3. 总体布局

```text
offset 0    header 160 B（含 offset 40 起的 6 项分节表）
offset 160  Sec A  Meta       32 B × partitions
            Sec B  Centroids  dims×4 B × partitions
            Sec C  Children   4 B × child_total
            Sec D  Slots      per-partition 4 KB aligned column groups
            Sec E  Vectors    空（当前只持久化 Rabitq；预留 encode=none）
            Sec F  RowIds     4 B × row_count（独立写出的成员行偏移；整树时覆盖本 chunk 全部行，delta 时仅改写页）
end-32      trailer 32 B（"SPEND\0\0\1" + 6 × CRC32C）
```

- 节顺序固定是 `Section` 枚举：`Meta=0, Centroids=1, Children=2, Slots=3, Vectors=4, RowIds=5`；
- 节起点：除 `Slots` 按 4096 B 对齐外，每节按 8 B 对齐，填充为 0；
- 头部 `header_len` 必须等于 160；`offset + len` 必须在 `[160, trailer_start]` 内（checked_add）。

---

## 4. 头部（160 B）

| 偏移 | 宽度 | 字段 | 含义 |
|---|---|---|---|
| 0 | 8 | `magic` | `b"SPANN\0\0\1"` |
| 8 | 2 | `version` u16 | `1`（当前唯一接受值；旧 `SPANN_FORMAT` 写的 2 已废弃） |
| 10 | 2 | `header_len` u16 | 必须 `160` |
| 12 | 4 | `dims` u32 | 向量维数 `> 0` |
| 16 | 1 | `metric` u8 | `0=l2, 1=ip, 2=cosine` |
| 17 | 1 | `encode` u8 | `0=none`（预留，writer 当前拒绝写）, `1=rabitq` |
| 18 | 1 | `rot_algo` u8 | `1 = block-diagonal RHT`（旋转由 seed 派生，不存矩阵） |
| 19 | 1 | reserve | 0 |
| 20 | 8 | `seed` u64 | 旋转符号种子；与目录记录选项比对 |
| 28 | 4 | `partitions` u32 | 本 chunk 的目录项数，`> 0` |
| 32 | 4 | `segment` u32 | 本 chunk 树所属 segment |
| 36 | 4 | reserve | 0 |
| 40 | 96 | `section table` | 6 × `{offset u64, len u64}` |
| 136 | 4 | `first_key` u32 | 写入时排序后的第一个 key（字节 136..140 保留区被用作此字段；用于诊断；读取不依赖它做区间推算） |
| 140 | 20 | reserve | 0 |

`Layout::open` 的拒绝清单：文件短于 `160+32`；magic 不符；version != 1（`NeedsRebuild`）；
header_len != 160；dims == 0；metric/encode 越界；partitions == 0；
`first_key + partitions` 溢出 u32；trailer magic 不符；每节范围越界；每节 CRC32C 不符；
`Meta` 节长度 != `partitions × 32`。

---

## 5. Section A：目录（32 B × partitions，按 key 升序）

| 偏移 | 宽度 | 字段 | 含义 |
|---|---|---|---|
| 0 | 4 | `key` u32 | 稳定创建序 key；root = 0；不要求连续 |
| 4 | 2 | `level` u16 | 1 = 叶；向上递增；增量 sideways split 可产生同层节点 |
| 6 | 2 | `count` u16 | 槽位数（叶 = 成员行数；bulk 建树的枝可能写入子质心码数；增量树的枝为 0） |
| 8 | 4 | `radius` f32 | 成员/子树到本节点质心的距离上界 |
| 12 | 4 | `centroid_off` u32 | Sec B 内字节偏移（= 该分区顺序序号 × dims × 4） |
| 16 | 4 | `slots_off` u32 | Sec D 内字节偏移（页起点，4 KB 对齐） |
| 20 | 4 | `children_off` u32 | Sec C 内 **u32 元素**偏移（不是字节） |
| 24 | 2 | `children_len` u16 | 子节点数（叶为 0） |
| 26 | 6 | reserve | 0（结构体实际写到 26，其余保留） |

- `count` / `children_len` `u16` → 单分区成员/子数上限 65535，`Options::validate` 限制 `max_partition_size ≤ 65535`。
- 查找：`Chunk::slot_of(key)` 先试 `key < partitions && key_at(key)==key`，否则在 Sec A 上按 `u32` 二分。

---

## 6. Section B / C / E / F

- **B Centroids**：每分区 `dims × f32`，原始空间（未旋转）；按 Sec A 顺序连续排列，`centroid_off` 是字节偏移。1536d：6 KB/质心。
- **C Children**：每子 `u32`，同一父连续；`children_off` 以 u32 元素计。
- **E Vectors**：当前恒为长度 0（`encode=none` 的完整向量落盘未实现，writer 拒绝 `Encode::None`；内存算法层仍支持用于对照测试）。将来启用需同时 bump `VERSION`。
- **F RowIds**：每个行偏移 `u32`（段内偏移，读取端拼 `segment<<32`），升序。
  - **整树 chunk**：列出该树全部叶成员的 `row_off`（`write_to`/`write_keys` 的 `index.row_ids()`）。
  - **delta chunk**：只列出被改写页的成员（`write_dirty` 的 `parts.flat_map(members)`）。
  - **注意**：delta 的 Sec F 不是整树覆盖，不能用来判断该段覆盖范围；覆盖前缀由 catalog chunk 记录的 `(base_row_id,row_count)` 连续区间给出（§2，`SPANN_DESIGN.md` I11）。读取端 `FileIndex::row_ids()` 只对独立整树 chunk 有意义；链上请用 `ChunkChain::row_ids()/coverage()/covers()`（走可达叶的槽位列）。

---

## 7. Section D：slot 页（列组）

每个分区起点 4 KB 对齐，长度不补齐（下一页自己补齐）；页内按列分段：

```text
row_off  : u32[count]    叶：段内行偏移；bulk 枝可能存子 key
norm     : f32[count]    ‖o − c‖（旋转空间）
raw_norm : f32[count]    ‖o‖²（ip/cosine 用）
sum      : f32[count]    码中 1 的个数
error    : f32[count]    ⟨u, û⟩
codes    : u8[count][ceil(dims/8)]   1-bit 符号码（按维顺序，bit0 在前）
```

- 每成员：`4 + 4×4 + ceil(dims/8)` 字节；1536d = `4 + 16 + 192 = 212 B`；128d = 36 B。
- `SlotView` 从 Sec D 切片按列直接取 `f32`/`codes`；查询时 `QueryCode.code_f32` 与 `codes` 做按字节掩码 `f32x8` 乘加，不构建 `Code` 分配。
- 4 KB 对齐使页级 mmap/预取/归还（`madvise(DONTNEED)`）以分区页为粒度；`quote` 页大小：128 成员 @1536d = 27,136 B ≈ 7 页。

---

## 8. trailer（32 B）

| 偏移 | 宽度 | 字段 |
|---|---|---|
| 0 | 8 | magic `b"SPEND\0\0\1"` |
| 8 | 24 | 6 个 CRC32C（u32 小端），顺序 Meta/Centroids/Children/Slots/Vectors/RowIds |

CRC-32C 校验参照向量 `crc32c("123456789") == 0xE306_9283`（单测 `crc32c_matches_the_reference_vector`）；
流式写入时每节边写边累计 CRC（`writer::write_to/write_dirty_to`），内存 `write` 与之逐字节一致
（`streaming_and_in_memory_writes_agree`）。

---

## 9. 读取端校验与拒绝语义

`Layout::open(bytes)`：
1. 长度 ≥ `160+32`；magic、version（!=1 → `NeedsRebuild`，其余错 → `Corrupt`）、header_len、字段范围；
2. trailer magic；逐节 `[offset, offset+len)` 在头部与 trailer 之间（checked_add）；逐节 CRC32C；
3. `Meta` 节长度 = `partitions × 32`。

`FileIndex::open(path, opts)` 额外检查：
- 文件映射成功；
- `header.metric == opts.metric && header.encode == opts.encode && header.seed == opts.seed`；
- `header.segment` 与调用方段的对应关系由 `load_spann_index` 校验（`chunk.segment() == segment`）。

**链级校验（executor，`load_spann_index` / 发布）**：
- 该 segment 所有 live 记录必须都有可打开且 segment 匹配的 chunk；任一失败整段拒绝；
- 记录的 `(base_row_id,row_count)` 必须经 `chunk_prefix` 校验为从段 0 起的连续区间，其末端 = `covered`；
- `ChunkChain` 合并后 `meta(0)` 必须存在且 `dangling()` 为空；否则整段不加载（回退精确扫）；
- delta 发布时新链须 `dangling` 为空且可达叶成员数 = 旧成员数 + `moved`。

---

## 10. delta chunk 与链解析

- `writer::write_to`/`write_keys(closed=true)`：整树，所有子边必须在本 chunk 内。
- `writer::write_dirty(_to)`（`closed=false`）：只写给出 key 集合的页；读者经 `ChunkChain`：
  - `owners: Vec<(key, newest_layer)>`，按 key 升序；每层按 `keys()` 构建，先到先得（层数组 newest-first）；
  - 解析任意 key：二分 owners → 取对应层 `FileIndex::meta/centroid/children/slots/slot_members/slot_row_ids`；
  - 下降从 `chain.root()`（key 0）开始，`children` 边逐个解析；被 merge 掉而只存在于旧层的叶不可达，不影响链的覆盖计数（`walk_leaves` 从 root 可达）；
  - 新增节点 key 恒大于所有历史 key（`max_key()+1`），不会与旧层冲突。
- 每个 delta chunk 都带自己的 catalog 记录（新行范围 `[prefix, prefix+len)`）；链的覆盖前缀 = 记录连续区间之和 = `FileChain::covered`。

---

## 11. 复现

```bash
cd rust_engine
env -u CXX -u CC cargo test -p storage spann --lib      # 格式/链/映射一致性（21 个用例）
env -u CXX -u CC cargo test -p index   spann --lib      # 算法层（63 passed, 2 ignored）
env -u CXX -u CC INFINITY_RESOURCE_PATH=... cargo test -p executor spann --lib
                                                        # 端到端（36 passed, 4 ignored）
```

（`test/sql/*.slt` 仍不加入 SPANN：C++ 引擎无 SPANN 实现，共享套件会红；端到端覆盖在执行层 Rust 用例。）
