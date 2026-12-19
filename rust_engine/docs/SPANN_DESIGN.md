# SPANN 索引设计（Rust 引擎，生产版）

> 状态：2026-12-19 定稿（与当前实现逐项核对，取代 2026-11-18 的 `ver = 3` 跨段草案）
>
> 参考实现：
>
> - CockroachDB C-SPANN：`~/codebase/cockroach/pkg/sql/vecindex/{cspann,vecstore,vecencoding}`
> - SPFresh / SPTAG：`~/codebase/SPFresh/AnnService`（含 `inc/Core/SPANN/ExtraDynamicSearcher.h`、`src/Core/SPANN/SPANNIndex.cpp`）
> - turbopuffer 工程实践：`ann-v3`（层级聚类 + RaBitQ + 误差界重打分）、`dynamic-vector-rescoring`（按误差区间动态决定重打分集合）、`native-filtering`（过滤下沉）
>
> 字节级布局见 [`SPANN_FORMAT.md`](SPANN_FORMAT.md)，基准见 [`SPANN_BENCH.md`](SPANN_BENCH.md)。
>
> 本文的"现状"两字都指当前仓库代码；标为"路线图"的内容尚未实现。

---

## 0. 结论摘要

1. **每个 segment 独立一棵 SPANN 树**。这是与 Cockroach 跨分区树、旧草案 `ver = 3` 跨段单树的主要区别，也是 Infinity 的硬约束：
   - segment 是行号与生命周期（封存、compaction、落对象存储）的单位；
   - 一个 segment 的树、质心、槽位页和 chunk 文件完全自包含，未来上 S3 时按 segment 独立上传/缓存/并行查询；
   - **只有活跃（末尾）segment 可以被修改**；封存 segment 的树不变，直到 compaction 重编号或 `optimize` 触发整段重建。

2. **持久化单位是 chunk，逻辑单位是分区**。chunk 是不可变文件，装一棵树的**全部或部分**分区（按稳定 key 列出）；一个 checkpoint 可以只追加一个 **delta chunk**（只含改动过的叶子/父节点页），新层按 key **覆盖**旧层。提交点是 **catalog 的 chunk 记录**——没有额外的 manifest / CURRENT 对象：记录按 chunk_id 单调递增，读取端把记录倒序拼成 `ChunkChain`，每个 key 取最新一层。

3. **写路径分三层**：
   - `SpannTail`：未发布行的内存树（`IncIndex`，稳定 key、插入 = 一次下降 + 追加码，满叶入 fixup 队列）；
   - checkpoint：把 tail 里的行分派进已发布树的 `PageTree`（页缓存 + 脏页预算），只写脏页为 delta chunk；changed 之外的分区字节不动；
   - 后台/显式重建：整段重新建树（`spann_write_chunk`），用于首次发布、无链可扩展、链层数超上限、死行比例超标、compaction 重编号后。

4. **查询 = 每个 segment 一棵树做 best-first 下降 + 各树结果归并后精确重打分**：
   - 1-bit RaBitQ 码 + 误差界用于候选排序与剪枝；
   - 搜索返回 `(id, lower, upper)` 区间候选，执行层按 turbopuffer 式动态区间选择只精确重打分可能进入 top-n 的行（`lower ≤ 第 n 小 upper`），`candidate_budget` 仅作为旧池上限与截断保护；
   - **覆盖率以"目录记录的行区间前缀"为准**，不按行号枚举树内成员：删除行不会让查询退化到遍历所有叶子页；未覆盖的行按区间枚举后精确扫，代价只与缺口成正比。

5. **质量/成本契约**（沿用并修订 §0.1）：
   - 常驻与行数解耦：文件态只驻留表头、分节表、owner 表（`4 B/分区` 量级）与旋转参数；槽位页是 page cache，`release_pages` 可归还；
   - 写入 = 一次下降 + 一次编码；不在插入路径做 k-means；
   - 分裂/合并是分区级 `O(CAP · dim)`（PageTree 用有界页缓存与脏页预算）；
   - 质心分裂时确定后冻结，合并只重编码被搬动的行且带邻接门（§5.4）；`cosine` 在索引内部归一化，`ip/cosine` 使用 metric-aware 的质心排序与 Cauchy-Schwarz 下界（§5.3）。

6. **生产上仍属路线图的项**：对象存储（S3）后端与随之而来的分节懒校验/按段懒加载、按段并行查询的调度、更强的过滤下推（按分区行号范围/二级索引剪枝）、`encode = none` 的落盘格式、跨版本格式迁移工具。见 §12。

---

## 1. 需求与约束

### 1.1 硬约束

| # | 约束 | 对设计的直接后果 |
|---|---|---|
| C1 | **segment 是独立单元**：未来支持 S3，多 segment 可并行搜索 | 一行只属于一个 segment；chunk 头带头 segment 号，槽位只存段内 `u32` 偏移；树不跨段；每个 segment 自己一棵树 |
| C2 | **只有 1 个 segment 可被修改**；达到上限后封存不变 | 封存段的树/质心/chunk 不再变化（除 compaction 重建）；delta 写入只发生在活跃段（实现上任何段有 tail 行都能发 delta，但正常路径只有活跃段有） |
| C3 | 与 HNSW 查询能力等价：`l2/ip/cosine`、top-n、多 chunk 合并、`WITH` 参数、filter 下推、`USING INDEX`、多向量列 | 查询接口与执行层保持一致（§8）；filter 不绕过索引（§8.6） |
| C4 | 大规模数据 > RAM 时仍可服务 | 文件态优先 mmap/按需读；查询缓冲有上限；delta 写有页缓存/脏字节预算；行号与槽位不常驻堆 |
| C5 | 召回可度量、可回归 | 误差界剪枝（无损）+ 宽度由叶子规模与监控决定（§8.4）+ 现有单测与 bench 门禁（§11） |
| C6 | 崩溃一致性：不丢已提交行，不把损坏/不完整索引当正确答案 | catalog 提交点、不可变 chunk、加载/发布校验、覆盖缺口回退精确扫（§7、§9） |

### 1.2 非目标（当前版本）

- 跨 segment 单树（已被 C1 否掉；旧草案 §6.5 的 DFS 连续区间随之废弃）。
- 把全精度向量存进索引（D1：执行层回表精确重打分）。
- 多副本/分布式分区事务/CAS 接管：单写者（`Arc<Mutex<...>>`/checkpoint 串行化），没有 Cockroach 的 13 态分区状态机。
- `encode = none` 落盘：目前只支持内存/单测对照，chunk writer 只接受 `Rabitq`。

---

## 2. 参考实现与取舍

### 2.1 Cockroach C-SPANN（算法权威）

直接采用：

| 机制 | 位置 | 本实现落点 |
|---|---|---|
| 质心**创建后冻结** | `partition_metadata.go` 注释；`fixup_split.go:806` 计算一次后不再重算 | 分区/节点 `centroid` 稳定（I1）；分裂时原节点保留质心并晋升为父节点，子节点用新均值 |
| **平衡 k-means(k=2) + pinLeftCentroid** | `kmeans.go`、`fixup_split.go:806` | `index/src/spann/kmeans.rs`、`incr.rs::bisect`、`page_tree.rs::split`：可 pinned 左中心（用原节点质心钉住一侧区域），带 1/3 平衡约束 |
| **SearchSet**（按 `(dist, err, key)` 排序、攒批剪枝、去重、MaybeCloser） | `search_set.go` | `index/src/spann/search.rs` |
| **误差界驱动的 best-first 搜索** | `searcher.go`、`quantize/rabitq.go` | `search.rs::Candidate`（按质心距离排序、`lower` 只用于剪枝）、`quantize.rs` |
| **重打分候选池公式** `IncreaseRerankResults` | `index.go:40-66` | `spann_mem.rs::candidate_budget`（`max(ceil(1.2·topn),10) + floor(log2(beam)·log2(topn))·multiplier`，默认 multiplier=50，池上限 1024；`k≈100` 时下限放宽） |
| **合并目标选同层有空位分区、逐向量重插/重分配** | `fixup_merge.go:46-146` | `incr.rs::merge` / `page_tree.rs::merge`：只考虑同父**叶子**兄弟、逐行选最近且有空位者、带 I9 邻接门 |
| **fixup 异步队列 + 令牌桶 pace** | `fixup_processor.go`、`pacer.go` | `IncIndex::fixups` + `spann_mem.rs` 的 `INSERT_FIXUP_BUDGET=2`；后台 tick `spann_drain_fixups(64)`；checkpoint flush 时 drain 完 |
| **filter 在 store 层按 slot 命中** | `store.go::SearchPartitions` 的 `MatchKey`/`ExcludedPartitions` | `Partition::search_into`、`FileIndex::scan_leaf` 逐槽 `RowMask::contains`（§8.6） |
| **根分区保留原始向量** | `cspann` 根分区用 `UnQuantizer` | `IncIndex` 未分裂的 root 保留 `raw` 向量并精确扫描 |

不采用：

- 每分区状态机/CAS/事务接管（`PartitionStateDetails` 多态、`TryStartMerge` 等）：我们的不可变 chunk + catalog 单点提交消除了"半完成分区"这个状态来源。
- 每分区事务内的 KV 读写：我们的 chunk 一次映射整段，槽位零拷贝读取。
- 树状 key 空间（Cockroach 的 row-id/key 语义与索引前缀）：我们用稠密稳定 `u32` key，与 segment 解耦。

### 2.2 SPFresh / SPTAG

直接采用：

- **质心空间先建、行后分发**：`Index::SelectHead`（`SPANNIndex.cpp:650+`）先在有界样本上建 head 空间，`BuildIndex`/`AddIndex` 只做 `assign`；本实现 `IncIndex::bootstrap`（`BOOTSTRAP_SAMPLE_ROWS=8192`，stride 采样、kmeans_k 多路、每子节点 ≥32 样本、深度封顶 `MAX_DEPTH=9`）以及建树后的插入只走一次下降。
- **追加到最近 posting 即返回；split/merge 异步**：`ExtraDynamicSearcher::Append`（`:1495-1514`）与 `SplitAsync`/`MergeAsync`；本实现 `SpannTail::insert` 只包锁做下降 + 追加 + 极少 fixup，后台 tick 排空。
- **split 时把过远向量重分配到邻居（LIRE）**：`CollectReAssign`/`CheckIsNeedReassign`；我们以合并邻接门 + 同层兄弟逐行分派覆盖主要收益，按需在 `optimize` 整段重建时重排。
- **版本/删除标记随行携带**：SPFresh 的 `versionMap` + posting 内 version 字节；我们把它收敛到引擎行 tombstone + 查询掩码，索引本身不写删除位。

不采用 / 修正：

- 单层 BKT head + 每 head 一个变长 posting 存 KV：SPFresh 依赖 KV 的 append/merge（LSM），且 split 后 head 与 posting 体积易失衡；我们用多层树 + 分页（每叶固定槽列、4 KB 对齐）以获得 mmap 随机读与 best-first 树下降。
- posting 原样拼接的 merge：SPFresh 的 PQ 码与质心无关，搬运不改码；我们的 RaBitQ 码是**相对质心**的，所以 merge 必须重编码被搬的行，并因此额外加 I9(c) 邻接门（否则合并会无界放大码误差）。
- 多副本/多 head 副本与 per-head 锁体系。

### 2.3 turbopuffer（生产规模经验）

借鉴并印证了以下选择：

- **层级质心树，查询探测约固定数量簇**（其 `ann-v3` 实测约 500 簇 × 每簇约 100 向量；分支因子约 100）。我们的 `max_partition_size` 默认 128，`root_fanout`/bootstrap fanout 最高 64；查询宽度按叶子数比例 + 上限（§8.4），不随行数线性增长到失控。
- **1-bit RaBitQ + 误差界 + 精确重打分**：同一路线；重打分候选池大小用 Cockroach 的公式并可由语句覆盖。turbopuffer `dynamic-vector-rescoring` 进一步**按查询误差区间决定重打分集合**（粗排的 best-case ≤ top-k 的 worst-case 才重打分）。我们的 `SearchSet` 已保存每候选 `(score, err)`，路线图可把重打分池从"固定预算"改为按区间剪枝（§12）。
- **对象存储作为事实源、计算贴近热数据**：本设计的 chunk 是不可变对象、catalog 记录是 manifest；每 segment 独立意味着未来可按 segment 整体上传/预热/并行查询。与 turbopuffer 随机分片不同，Infinity 以 segment 为分片与生命周期边界。
- **原生过滤**：我们不把 filter 变回全表扫：位图在槽位扫描时测试；极低选择性时直接精确计算被允许行（§8.6），比重走整棵树便宜。

### 2.4 旧草案（ver = 3）为何废弃

旧版 §0.1/§6.5 设想"一个索引一棵树、chunk 覆盖 DFS 连续区间、manifest + CURRENT 对象、`ObjectStore` trait 先行"。结合本仓库约束与现实后废弃：

| 旧草案 | 现在 | 原因 |
|---|---|---|
| 树跨整个索引、跨 segment | **每 segment 一棵树** | C1/C2：segment 独立、封存不可变、S3 按段独立；跨段树会让一个段的封存/搬迁牵动全树 |
| key = DFS 路径/序位，子树是连续区间 | **稳定稠密 key（创建序）** | 分裂不重编号任何已有节点；delta 页按 key 覆盖旧层，dirty set 是集合不是区间 |
| manifest + CURRENT 对象 + 对象存储提交协议 | **catalog chunk 记录即 manifest**；文件先落盘再写记录 | 引擎已有事务性 catalog、chunk 清理/废弃机制；少一层需要与 catalog 保持一致的对象 |
| `SpannStore`/`ObjectStore` trait 抽象先行 | 存储后端直接封装在 `storage::knn_index::spann`（`MappedFile`/`chunk_store`），S3 作为路线图 | 先让单机/本地文件路径生产可用；S3 适配面已经收敛在 `FileIndex`/chunk_store |
| `u64` 行号 212 B/行 | **段内 `u32` 偏移 + 头部 segment，槽位 212 B@1536d** | 一行属于一个 segment；跨段由多棵树合并，不在槽里存全局序 |
| subtree chunk 切分 128 MB 目标 | **不按大小切分**：chunk = 一次发布的全量或 delta 页集合 | 无 manifest 区间寻址需求；每段树的分区数由 `max_partition_size` 与 segment 上限决定（8.4M 行 ≈ 6.6 万分区） |
| `PendingTail` trait 统一 | **SPANN 专用 `SpannTail`（IncIndex）+ 引擎 tombstone** | SPANN 的 tail 是有结构树，语义与 HNSW/全文不同；公共记账复用 `IndexMaintainer`/水位 |

---

## 3. 架构与 crate 布局

```
crates/index/src/spann/                纯算法，无 I/O、无 unsafe
  mod.rs        Options/Encode/SpannError/SpannIndex（bulk 建树 + 内存 store 查询）
  build.rs      bulk 建树：并行二分平衡 k-means + collapse_top（顶部折叠成宽根）
  kmeans.rs     balanced_kmeans_2（pinned/采样/分块 SIMD 赋值）
  quantize.rs   RaBitQ：RHT 旋转（seed 派生）、1-bit 编码、QueryCode 255 桶、距离估计与误差界
  partition.rs  Partition/Member、metric_score、按槽 mask 打分
  search.rs     SearchSet、Candidate（best-first）、radius_lower/l2_can_beat
  incr.rs       增量树 IncIndex/IncPartition：稳定 key、mutable root、bootstrap、
                 insert/split/split_sideways/merge、fixup 队列、search(_masked)
  page_tree.rs  基于 PageSource 的页化写入树：LRU 页缓存 + 脏页预算、split/merge 写回、
                to_spann_delta（只导出脏页，radius 重算）
  source.rs     VectorSource trait（内存/映射列）；spool.rs（超出样本的大块临时区）
  store.rs      SpannStore trait + MemStore

crates/storage/src/knn_index/spann/    字节格式与只读映射
  mod.rs        MAGIC="SPANN\0\0\1"、VERSION=1（L2/IP）、COSINE_UNIT_VERSION=2（归一化 cosine）、HEADER_LEN=160、Layout/Chunk/FileIndex、
                槽位列视图 SlotView、CRC32C（slicing-by-4）、read_header
  writer.rs     write/write_to（整 chunk 流式）/write_keys（指定 key 集）/
                write_dirty(_to)（delta：允许悬空子边）
  chain.rs      ChunkChain：多层 newest-wins 解析 owner 表、meta/centroid/children/
                slot_members/slot_row_ids、coverage/dangling/covers、
                search/search_filtered/search_admitted_exact（best-first + 槽 mask）

crates/executor/src/
  spann_mem.rs  SpannTail（IncIndex + 死行位图）、SpannHandle{Memory, File(Vec<Arc<FileChain>>)}、
                FileChain{chain, covered}、选项解析、candidate_budget、SpannStats、
                spann_build/write_chunk、telemetry
  knn_scan.rs   KnnCandidateScan/KnnProbe：SPANN 探针、宽度、重打分池、选择性过滤捷径、
                未覆盖区间精确扫
  blocks/engine.rs  publish_index_chunks 的 SPANN 分支（全量/复用/delta/重建）、
                walk_visible_rows_in_ranges / live_row_ids_in_ranges、
                spann_chunk/spann_write_memory_tree、spann_install
  engine/index_build.rs  load_spann_index（链校验 + 覆盖前缀）、spann_lazy_load、
                rebuild_spann_in / rebuild_compacted_spann、chunk_prefix
  engine/admin.rs  optimize_spann_indexes（覆盖/死行/链层上限）、publish_spann_chunks
  engine/tasks.rs  周期 tick：spann_drain_fixups(64)
  engine/statements.rs  DDL 校验、query probe 构造、allowed 掩码、统计
```

设计边界：

- `crates/index/src/spann` **不接触存储**：因此所有算法（含增量、合并门、PageTree）都能在内存 store/测试里跑。
- `storage` 只认识 chunk 字节与只读映射，不理解写入生命周期与行可见性。
- `executor` 是把三者接起来、拥有锁/预算/事务/可见性的唯一位置。

---

## 4. 数据模型与不变式

### 4.1 节点

```rust
// index/src/spann/incr.rs（内存增量树节点）
pub struct IncPartition {
    pub key: u64,               // 稳定标识（落盘为 u32；创建序分配；root = 0）
    pub depth: u32,             // 0 = root
    pub parent: Option<u64>,
    pub centroid: Vec<f32>,     // 原始空间均值（分裂时冻结）
    rot_centroid: OnceLock<Vec<f32>>, // rot(centroid)，首次需要时计算
    pub radius: f32,            // 子树/成员到该节点质心的最大距离（剪枝下界）
    pub children: Vec<u64>,     // 枝节点：子 key；叶为空
    pub members: Vec<Member>,   // 叶：已发布码 (row_id u64, Code)
    pub pending: Vec<Member>,   // 尚未 fold 进 members 的新码（flush 时一起发布）
    mutable: bool,              // 仅未分裂的 root：保留 raw 原始向量，精确扫描
    raw: Option<Vec<f32>>, raw_ids: Vec<u64>, dim: usize,
}
```

- **叶**（`children.is_empty()`）：`members + pending` 是 `(row_id, RaBitQ code)`；`centroid/radius` 相对它们；slot 列精确存这些码。
- **枝**（`!children.is_empty()`）：只持有 `children` 与质心/半径；不存成员行。`radius = max_child(|c - c_child| + r_child)`，每次成员增长/分裂/合并后由 `widen_upwards` 向上传播。
- **未分裂的 root**：`mutable = true`，原始向量在 `raw`，`scan_leaf` 直接精确计算（因为只有 root 的质心尚未由真实数据切分决定）；一旦首次分裂，root 变成普通枝/叶。

### 4.2 键空间

- key 是**稠密创建序的稳定 `u32`** 标识（内存里用 `u64` 传递，落盘 `u32`）：`0 = root`，每次新建节点 `next_key += 1`；**永不复用**，分裂**不重编号**. 目录按 key 升序存储（`writer` 排序、`Chunk::slot_of` 先尝试位置快路径再二分）。
- `next_key` 不落盘：从当前链所有层的最大 key 推得（`ChunkChain::max_key()+1`）；旧层即使已经不可达但还列着被合并删除的 key，也不会复用它们。
- 与 bulk 建树的关系：`build.rs` 的二分建树用 DFS 先序编号（`key ∈ [0, partitions)`），这是合法的稳定 key 初值；后续 delta 从 `max_key()+1` 继续分配即可。两种编号在读取端无差别（`slot_of` 二分）。

### 4.3 不变式（生产约束）

| # | 不变式 | 强制点 |
|---|---|---|
| I1 | **质心冻结**：节点创建/由叶晋升为枝时确定质心，此后不变；分裂出的子节点用各自簇均值。例外：`MAX_DEPTH` 的 sideways split 为两个分片重算 c(§5.3)。 | `IncPartition`/`Page` 结构；`split` 清空原节点成员并保留质心；`widen_upwards` 只改 radius |
| I2 | 每行只属于一个叶（正常路径）；`coverage()` 的 duplicates 为空是发布与测试门禁 | 合并删除源叶、delta 同页覆盖；`Append`/`PageTree` 不产生跨叶复制；测试 `a_delta_over_a_published_tree_keeps_every_row` |
| I3 | 叶 `level=1`、枝 `level>1`；读端只按 `level<=1` 判叶、其余按 `children` 下降。总高度上限 `MAX_DEPTH=9`；到达叶子深度上限后由 `split_sideways` 增兄弟不增层。`PageTree::split_or_sideways` 同时用 `leaf_depth(key)`（沿 `parents` 父链到 root 的真实深度）与根 `level` 判定上限，因此未回溯改写祖先 `level` 的 delta 链也不能隐藏真实深度；bulk/`IncIndex::to_spann` 用 `levels_for` 重算 level。PageTree delta 分裂页写 `level=2`、不回溯改写未变更祖先页的 level，delta 链父子 level 仍不保证严格差 1（读端不依赖；仅展示/高度字段精度欠账，见 §12.2） | `incr.rs::split/split_sideways`、`page_tree.rs`、`chain.rs` |
| I4 | 分区槽位连续存放且 4 KB 对齐；每槽 `row_off u32 + norm/raw_norm/sum/error f32 + codes`（1536d = 212 B） | `writer.rs`、`storage tests::slot_pages_are_page_aligned_and_complete` |
| I5 | chunk 自包含：魔数/版本/dims/metric/encode/seed/segment/分节表/每节 CRC32C；单文件可搬迁 | `Layout::open`、`SPANN_FORMAT.md` |
| I6 | **每 segment 一棵树**，树内行号只寻址本段（`segment << 32 \| offset`）；跨段查询 = 各自下降后合并候选 | `FileIndex::open` 校验 segment 元数据、writer 拒绝跨段 id、`SpannHandle::File` |
| I7 | 删除不动树：引擎行 tombstone → `RowMask.exclude` 在索引扫描/精确重打分过滤；死行比例 ≥ 20% 或链路超限由 `optimize` 整段重建回收 | `statements.rs` allowed 构造、`admin.rs::optimize_spann_indexes`、`SPANN_DEAD_REBUILD_PERCENT=20` |
| I8 | 多 segment 独立下降，候选池在**合并后**才截断；不允许逐段提前截断 | `SpannHandle::search(_filtered)`、`merge_chunks` |
| I9 | merge 质量门：(a) 只搬进同父叶子兄弟；(b) 逐行选最近且有空位者；(c) 最近候选须满足 `d(c_s,c_t) ≤ r_s + r_t`（覆盖球相交），否则拒绝 merge。目标半径取搬入行实际距离上界更新 | `incr.rs::merge`、`page_tree.rs::merge` + `a_merge_*` 测试 |
| I10 | 链解析 = **newest-wins per key**；delta chunk 允许悬空子边，由更老层补全；加载/发布要求整链完整（root 存在、无 dangling、所有记录可打开） | `chain.rs`、`load_spann_index`、`publish_index_chunks` 的 `chain_after.dangling().is_empty()` |
| I11 | **覆盖前缀契约**：catalog 中该 segment 所有 live chunk 记录的 `[base_row_id, base_row_id+row_count)` 必须首尾相接从段基址 0 起连续；其并 = `FileChain::covered`（段内前缀 `[0, covered)`）。该前缀内的槽位都曾由 writer 从列中复制/编码（NULL 与删除行也在前缀内）。前缀外（其余段 extent、未列出的段）的存活行 + tail 未被回答的行 = `uncovered`，由执行层精确扫 | `chunk_prefix`、`load_spann_index`、`knn_scan` 覆盖计算、`writer` 的段检查 |
| I12 | `radius` 是子树所有行到本节点质心距离的上界（`widen_upwards` 单调传播；`to_spann_delta` 写前按目录重算）。所有 metric 都有合法**分数下界**：L2 `max(0,d-R)²`；IP `-q·c - ‖q‖R`；cosine（归一化后）`-q̂·c - R`，剪枝统一比较 `lower ≤ kth_upper` | `incr.rs`/`page_tree.rs`、`search.rs::partition_score_lower` + 相关单测 |

### 4.4 构建/分裂/合并规则（现实现）

**bootstrap（导入前空间，`IncIndex::bootstrap`）**：从列源按等距 stride 取最多 8192 行（`BOOTSTRAP_SAMPLE_ROWS`），在样本上递归 `kmeans_k`（k 由目标分区数/子样本量决定，fanout 上限 64、每子节点 ≥32 样本、深度上限 9）建上部结构；之后每行只做 assign。实际 `CREATE INDEX` 当前走的是按 segment 的批量建树（`SpannIndex::build_from_source` → `build_tree` + `collapse_top`），bootstrap 用于增量/流式入口（`index/examples/spann_scale.rs` 及测试）。

**bulk 建树（`build.rs`）**：按行数二分递归（`balanced_kmeans_2_by`，左右各 ≤1 差，两子树可并行），`collapse_top` 把顶部若干层折叠成一个宽根（`root_fanout`，默认 64），使 best-first 探测的是广叶层而非二叉树窄层。

**split（`incr.rs::split` / `page_tree.rs::split`）**：
- 触发：叶成员数 > `max_partition_size`（插入入队 fixup，批边界/后台排空时执行）；
- 拒绝：成员数 ≤ `(max + min)/2`（已被并发合并/删除消化）；
- 切割：通常走 `balanced_kmeans_2_pinned`（左中心 pin 到原节点质心，保持原区域一侧；带平衡约束）；成员数远超 `2×max` 时走 `kmeans_k` 多路（`groups = ceil(len / (max/2))`，≤64），一组内达到目标填充；
- 结果：**原节点保留 key 与质心，变成父节点**，其成员清空；为每个簇分配新 key 并建新叶（质心=簇均值、编码、半径）；原节点 `level` 提升，radius 重算为 `max(|c - c_k| + r_k)` 并 `widen_upwards`；
- 若原节点是 root（没有父节点），树增一层（根 level+1）。

**sideways split（`split_sideways`，达到 `MAX_DEPTH=9` 后）**：
- 为防"深度封顶后叶子无限超额"（实测 50k×128d 时最大叶 476 行），在叶子到达深度上限时（`IncIndex` 判 `depth + 1 >= MAX_DEPTH`；`PageTree` 判 `height < MAX_DEPTH && leaf_depth(key) < MAX_DEPTH - 1`，其中 `leaf_depth` 沿 `parents` 父链计算真实深度，避免根 `level` 未随 delta 分裂更新时误判）让过满叶与一个新兄弟一起成为其父节点的子节点（同一深度，`parent.children` 追加新 key；父已满 `FANOUT=64` 时放弃）；
- 由于两片都有新质心（原 key 的质心被重算），本路径是 I1 的显式例外，但整页在同一 delta 中原子改写并重新编码所有成员，且向上 widen radius。

**merge（`incr.rs::merge` / `page_tree.rs::merge`）**：
- 触发：叶成员数 < `min_partition_size` 或 `remove_range` 后变薄；在 fixup 队列为空后的 underfull sweep（或队列中该 key 被再次检查）执行；
- 候选 = 同父**叶子**兄弟中 `len < max` 且有剩余容量者，按质心距离升序；
- 质量门 I9(c)：最近候选必须 `d(c_s, c_t) ≤ r_s + r_t`，否则保持 underfull 让父节点后续（或 optimize/rebuild）处理；
- 先规划每行的去向（按最近且有剩余容量的候选，扣减容量）再执行，**逐行**重编码到目标叶质心并更新目标 `radius`、`widen_upwards`；
- 清空源叶并从父 `children` 移除；源 key 不再可达（旧 chunk 中的旧页无所谓，链解析只跟父节点子列表可达性走）。merge 不删除父节点、不降层。

---

## 5. 量化与距离（RaBitQ）

### 5.1 旋转（RHT）

- `Rotation::new(dim, seed)`：用 seed 派生逐维符号翻转（±1）与按二进制块分解的 Walsh–Hadamard 变换（dim=1536 → 1024+512 两块）；正交且自逆等价（`apply_inverse`），**不持久化矩阵**（只存 seed 与 `rot_algo=1`），内存/header 只占常数。
- 作用：把残差方向打散到各维，使 1-bit 符号码的误差满足集中不等式，误差界成立。

### 5.2 码与槽位列（每行，1536d）

```
row_off  : u32   段内行号（配合 header.segment 还原全局 row_id = segment<<32 | row_off）
norm     : f32   ‖o - c‖（在旋转空间，旋转保持范数）
raw_norm : f32   ‖o‖²（原始空间，供 ip/cosine 的估计式）
sum      : f32   code 中 1 的个数（popcount）
error    : f32   ⟨u, û⟩（u=(o-c)/‖o-c‖, û=均匀符号向量的符号近似）
codes    : u64[ceil(dim/64)] 或 u8[ceil(dim/8)]（1 bit/维）
```

1536d：`4 + 16 + 192 = 212 B/行`；128d：`4 + 16 + 16 = 36 B/行`（仅内存矩阵测试用 code_bytes=16）。所有码都是**相对本分区质心**编码，因此换质心必须重编码（I9 门的原因）。

### 5.3 查询码与距离估计

- `make_query(rot, rot_centroid, q)`：旋转后减质心，L2 归一化成单位方向；把单位方向每维量化为 255 个桶（`u8`），同时把桶值展开成 `code_f32` 便于按字节掩码做 SIMD 乘加（`masked_code_sum` 用 `f32x8`）+ `lower_bound/sum/delta` 供恢复公式；
- `distance_estimate_parts`：由 masked sum 求 `ip = ⟨q̄, code⟩` 的 255 桶近似，再 `recover_l2 = ‖o-c‖² + ‖q-c‖² - 2‖o-c‖‖q-c‖·ip/error`，得到**平方 L2** 估计；
- `error_bound_parts = 2·norm·q.norm·(sqrt(1/error² - 1) + delta·sqrt(dim)/2)` 是 `|估计 - 真值|` 的上界（旋转误差 + 查询量化误差）；
- `metric_score(metric, squared_est, err, q_raw_norm, o_raw_norm)` 把平方 L2 估计转成统一"越小越好"的分数：
  - L2：`(squared, err)`；
  - Ip：`(-(q_raw + o_raw - squared)/2, err/2)`；
  - Cos：`(-ip / sqrt(q_raw·o_raw), err/2 / sqrt(q_raw·o_raw))`（clamp 到合法范围由调用者/精确重打分兜底）。
- **Metric-aware 路由与下界**（`search::partition_priority` / `partition_score_lower`）：
  - **cosine**：所有进入索引的向量（`build_from_source`、`IncIndex::insert/bootstrap`、`PageTree::insert/gather`、查询）先归一化到单位向量（`vector::cosine_unit`）；路由 `-q̂·c`，下界 `-q̂·c - R`（因 `‖q̂‖=1`、`‖ô-c‖≤R`），显著改善模长差异大时的召回；零向量保持为零、由精确重打分决定结果。精确重打分仍用原始向量，语义与 SQL `cosine` 一致。
  - **IP**：不归一化（保留内积量级）；路由 `-q·c`，下界 `-q·c - ‖q‖·R`（Cauchy-Schwarz）。
  - **L2**：路由 `‖q-c‖`，下界 `max(0, ‖q-c‖ - R)²`（平方距离，与 `metric_score` 同单位）。
  - 统一剪枝判据 `score_can_beat(lower, kth_upper) = lower ≤ kth_upper`（`kth_upper` 是不同 row id 的 incumbent 中第 `k` 小的 `score+err` 上界，由双 BTreeSet 维护，不是 score 堆顶的 upper），不再只对 L2 生效；`Candidate.bound` 用对应 metric 的路由分数做 best-first 排序。精确重打分永远使用执行层 `f64` 计算（D1），所以最终排序正确性不依赖近似分数精度。

### 5.4 反向编码/分裂时的码误差

当分裂或合并需要把已发布叶的行读出重编码，而调用方没有提供原始向量（`RowSource = None`）时，会退化为对码 `dequantize` 再编码。该重构向量与原行最多相差 `direction_slack = norm·√(2(1-error))`；新叶半径会把 slack 加进去（`make_leaf` 的 `slack` 参数），否则该行会被 `|q-c|-radius` 剪掉。调用方（tail 插入与 checkpoint delta 用 `BlockCursor::vectors` 提供原始行）应优先给 `RowSource`，只有无法回表时才走退化路径。

---

## 6. 磁盘格式（chunk，version 1）

> 字节级细节与字段偏移见 [`SPANN_FORMAT.md`](SPANN_FORMAT.md)（以代码 `storage::knn_index::spann` 为准；该文若与本设计冲突，以本设计和代码为准）。

### 6.1 总体布局

```text
[Header 160 B]
  magic "SPANN\0\0\1"(8) | version u16=1 | header_len u16=160 | dims u32 |
  metric u8 | encode u8 | rot_algo u8 | pad |
  seed u64 | partitions u32 | segment u32 |
  reserved/pad... | first_key u32 (偏移 136..140；chunk 内最小 key，便于诊断/兼容) |
  section_table 6 × (offset u64, len u64) 从偏移 40 开始
[Sec A Meta     ] 32 B/分区：key u32, level u16, count u16, radius f32,
                 centroid_off u32, slots_off u32, children_off u32,
                 children_len u16, pad 6 B
[Sec B Centroids] dims×f32/分区（原始空间）
[Sec C Children ] u32/子边（按父连续）
[Sec D Slots    ] 每分区起点 4 KB 对齐；列式：row_off u32[count] |
                 norm f32[count] | raw_norm f32[count] | sum f32[count] |
                 error f32[count] | codes u8[count][code_bytes]
[Sec E Vectors  ] 预留空节（encode=none 未落盘；writer 拒绝非 Rabitq）
[Sec F RowIds   ] u32[row_count]（独立 chunk 才有意义；delta 时是该 chunk 改写页的成员集合）
[Trailer 32 B   ] "SPEND\0\0\1" + 6×CRC32C（Sec A..F，各节内容）
```

### 6.2 关键语义

- **key 有序**：Sec A 按 `key` 升序写；读取端 `Chunk::slot_of` 对常见位置命中的 key 走 O(1) 快路径，否则二分。key 可以是稀疏的创建序编号，不要求 `[0,partitions)`。
- **行号**：槽位只存 `u32 row_off`；chunk header 带 `segment`；读取端拼成 `segment << 32 | offset`。writer 拒绝不属于本 segment 的行号。
- **分区容量**：Sec A 的 `count`/`children_len` 是 `u16`；`max_partition_size` 校验 ≤ `u16::MAX`。
- **chunk 两种形态**：
  1. **整树 chunk**（`writer::write_to`/`write`）：包含一棵树的全部可达节点（`closed=true`），用于 `CREATE INDEX`、整段重建/compaction 后重建；记录 `base_row_id/row_count` 覆盖该 segment 的物理范围；
  2. **delta chunk**（`writer::write_dirty(_to)`）：只包含本次改写的节点页（可能是若干叶 + 它们的父节点，含因分裂新增的叶与晋升为枝的旧节点）。子边允许悬空（指向老层），由 `ChunkChain` 通过 owner 表解析；记录 `base_row_id = 段基址 + prefix`、`row_count = end-prefix`，正好是它从列里新覆盖的连续行区间。
- **`FileIndex`**：映射 chunk、校验 CRCs 后保留 `Layout` 与旋转；槽位读取零拷贝按需触碰页（`SlotView` 直接切分映射字节，列式读取避免把整页解码成 `Code` 分配）。`release_pages()` 用 `madvise(DONTNEED)`/等价把空闲段页归还内核（S3 场景将替换为缓存淘汰）。
- **CRC 校验策略**：打开时校验所有节的 CRC（现状：一次读全文件）；这是本地文件简单可靠的做法，S3 大对象上应按节/按需校验（路线图 §12）。

### 6.3 catalog 记录即 manifest

- 每个 chunk 发布后，引擎把 `IndexChunk{chunk_id, base_row_id, row_count, index_size, ...}` 写入该 segment 的 catalog chunk 记录；`chunk_id` 单调递增不复用。
- 一个 segment 的 live 记录按 chunk_id 升序；`load_spann_index` 取**全部 live 记录**作为该段链的层（倒序 = newest-first）。没有单独的 manifest/CURRENT 对象。
- **记录连续性校验**（`chunk_prefix`）：记录的 `(base_row_id,row_count)` 必须按 base 排序后从 `segment_base | 0` 开始首尾相接、不越过当前段 extent；`row_count > 0`。校验通过则其并的末端 offset 就是该段树的**覆盖前缀** `covered`。
- **链完整性校验**（`load_spann_index`）：任何一层 chunk 打不开/segment 不匹配/头部选项不一致 → **拒绝整条链**（该段回到未覆盖，精确扫），而不是跳过着成坏层留下半棵树；此外要求 root key 0 存在且 `dangling().is_empty()`。发布时（`publish_index_chunks`）同样在安装链前检查 `dangling` 与成员数增量一致（`chain_after.len() == old_len + moved`），不通过就不记录该 delta，旧链继续回答。

### 6.4 崩溃与恢复协议

- 写入顺序：`write_to`/`write_dirty_to` 经 `chunk_store` 先写临时文件/对象并 fsync/rename 成正式 `chunk_{id}.idx` → 再由 checkpoint 事务把记录写进 catalog（`append_index_chunk`）→ 事务提交后才更新内存句柄（`spann_install`）/ 清 tail（`retire_range`）。
- 崩溃窗口：
  - **文件写了、记录没写**：孤儿文件，`cleanup_index_chunks` 回收（`spann_orphan_chunks`）；旧链仍完好，行仍在列里，下次 checkpoint 重发 delta（或未覆盖精确扫兜底）。
  - **记录写了、句柄没换**：重启后首次查询 `spann_lazy_load` 从 catalog 重建链；或进程内下一次查询不用旧句柄（当前进程仍在 checkpoint 内提交前切换，失败则回退旧链）。
  - **重建发布**：先记录新整树 chunk，再 `deprecate_chunks` 旧记录（`Cleanup` 回收旧文件），保证旧读者映射有效、新查询看到新树；中途崩溃最坏留下多余旧 chunk 记录（`optimize` 折叠）。
  - **delta 记录**：旧记录保留不删（链需要它们）；旧 chunk 文件不可提前回收；只有重建/compaction 替换整条链时才废弃旧记录。
- 版本不符（`VERSION` bump）→ `SpannError::NeedsRebuild`，不猜旧布局；重建段树。cosine 的单位球归一化使用独立版本 `COSINE_UNIT_VERSION=2`（L2/IP 仍 `VERSION=1`）：旧 `VERSION=1` cosine chunk 的质心/半径/码未归一化，加载时拒绝并整段重建，不能套用单位空间 cosine 下界，也不能与新 cosine delta 混链。

---

## 7. 写入、维护与生命周期

### 7.1 入口与数据流

```
INSERT/COPY/UPDATE(delete+insert)/WAL replay
    → 引擎行写入（block/append buffer）+ tombstone/可见性
    → 写钩子：该索引的 SpannTail.insert(row_id, vector)   [O(一次下降 + 编码)]
    → （批边界/后台 tick） SpannTail.drain_fixups / run_fixups
    → checkpoint:
         tail 非空 && 已有链 && 链可用 && 未超层上限 → delta 路径（PageTree）
        否则 / 强制 / 首次 / 超层 / 死行超标 / compaction 重编号 → 整段重建写 chunk
    → 发布 chunk 记录 → 安装 FileChain/重新 lazy load → retire tail 对应范围
```

### 7.2 `SpannTail`（未发布行的内存树）

- 每 index 一个（`TableEntry::spann_mem: HashMap<index_id, Arc<SpannTail>>`），结构是 `RwLock<IncIndex>` + `Mutex<RowBitmap>` 死行位图。
- `insert`：写锁内一次下降 + 追加 `pending` 码；若队列非空则 **最多做 `INSERT_FIXUP_BUDGET=2` 步** split/merge（把 k-means 从请求路径拿掉大部分）；其余由后台 tick（`tasks.rs` 检查 `has_spann_fixups()` 后 `spann_drain_fixups(64)`）排空。
- 查询：读锁内 `search/search_masked` 排除死行；当 tail 行数 ≤ `max_partition_size × 64` 时默认不限制扫描叶数（保证刚写入的行立即可见），超过则用 `base_beam` 兜底；查询路径把 tail 命中去重后并入候选，并把 tail 中**未被命中的行**（通常为 0，窄 beam/显式 beam 时可能非零）加入 `uncovered` 交给精确扫。
- 删除：`forget(ids)` 把行记入死行位图；`remove_range(range)` 在发布成功后原子移除已被 chunk 覆盖的 tail 行（不重置整个 tail，避免丢并发插入），若全死/全退休则重置为空树。
- 有界性：`dump_spann_over_capacity` 在 tail 行数 ≥ `mem_dump_threshold = max_partition_size × 64` 时触发该索引的 `dump_index_transaction`（独立写检查点），防止导入跑赢 checkpoint 时查询被大量未发布行拖慢。

### 7.3 checkpoint 发布（`publish_index_chunks` 的 SPANN 分支）

逐 segment 判断：

1. **复用**：段已有 live chunk 链、选项头一致、`covered >= seg_rows`、tail 在该段无 live 行、非强制重建 → 不写。
2. **重建模式**（`rebuild = force_rebuild || chain.is_none() || pending_rows == 0 || over_cap`）：
   - 首选 `spann_write_memory_tree`：若内存 handle 是 `Memory` 且其 `len == rows`（单段、正好覆盖），直接序列化已建好的树；
   - 否则 `spann_write_chunk`：按该 segment 的列源建树并流式写文件（`SpannIndex::build_from_source` → `write_to`）。段行数 < `min_rows` 时不建树（`spann_flat`，精确扫）。**覆盖行数取源快照实际连续前缀** `VectorColumn::contiguous_prefix(segment)`（`ids == 0..n`），而不是 `segment_row_counts` 的分配器高水位：并发写入会在提交可见前预留 row id，若把高水位写进 catalog，查询会相信尚未入树的在途行已被覆盖；快照有中间空洞时本 checkpoint 放弃发布，待下一次快照补齐，未覆盖行由区间精确扫兜底。
   - 新记录的 `base_row_id = segment_base`，`row_count = covered_rows`（源快照连续前缀，可能小于分配器高水位）；旧的该段记录在事务中标记废弃（`deprecate_chunks`），`spann_ready` 让句柄 lazy reload。
3. **delta 模式**：`chain` 存在、`pending_rows > 0`、非重建、且链层数 < `max_open_chunks_per_index().max(2)`、且 `prefix = chunk_prefix(...) < seg_rows`：
   - 打开 `PageTree`：`dim/opts/rotation`，`PageSource = ChunkChain`（只读链），`root = chain.root()`，`next_key = chain.max_key()+1`，`page_budget = SPANN_PAGE_BUDGET(64 MiB)`，`dirty_budget = SPANN_DIRTY_BUDGET(512 MiB)`；
   - 对本段待发布的 tail 行（`prefix..seg_rows` 内、非死行）分批（2048）取原始向量（`BlockCursor::vectors`，覆盖 append buffer 与块文件）并 `PageTree::insert`；每批后 `run_fixups(Some(lookup), 8)`；结尾 `run_fixups(..., usize::MAX)`；
   - `to_spann_delta()`：把 dirty 页的槽列 **move** 成一个小的 `SpannIndex`（每页为完整叶/枝页；radius 按实际目录重算；被合并删除的 key 跳过），`write_dirty_to(path, segment, dirty_keys)` 写文件；
   - 若 `INFINITY_CRASH_SPANN_DELTA` 环境变量存在则在写文件后、写记录前 `abort`（soak 的崩溃注入点）；
   - 用新层与旧链构造 `chain_after = old.with_newest(new_layer)`，校验 `dangling` 为空且 `chain_after.len() == covered + moved`；通过后记录 chunk（`base_row_id = segment_base|prefix`，`row_count = end_offset - prefix`），安装 `FileChain{chain_after, covered: end_offset}`；否则 `record_refused` 并放弃本次 delta（旧链照常回答，行留在列里待下次）。
4. 若 `over_cap`（链层数达到上限）或 `stale`（头选项不符）且无缺口，优先 `submit_spann_rebuild` 投后台重建任务（`SpannRebuildTask`），当前检查点不阻塞；后台任务完成后发布新 chunk 替换整链。异步构建开关 `spann_async_build` 默认 false（`CREATE INDEX` 首建可配置异步）。
5. 发布完成后：退休 tail 对应范围；安装新链/重载句柄；更新指标（`spann_rebuilds/spann_deltas/spann_refused/spann_chain_layers` 等）。

**PageTree 的预算语义**（`page_tree.rs`）：
- `budget` 限制缓存的页字节（LRU 淘汰 clean 页，**绝不淘汰 dirty 页**，否则会改写丢失）；
- `max_dirty` 限制脏页总字节：插入前检查 `dirty_bytes + per_member + 128 > max_dirty` 返回 `PageTreeError::Full`，调用方把该批剩余行留给下次 checkpoint（旧链继续回答）；`insert` 内若随后 `mark_dirty`/`widen_upwards` 超限会把刚追加的行回滚，保证"返回成功的行一定在树里"；
- `to_spann_delta` 之后所有页释放。

### 7.4 维护：optimize / 死行回收 / layer 折叠

- 死行：引擎 tombstone 使查询过滤，但 published 树仍持有成员。`optimize_spann_indexes` 从 `tombstone_set` 按 row-id 高 32 位统计**每 segment** 死行数，逐段用 `spann_segment_needs_rebuild(rows, prefix, live_chunks, dead, max_open, 20)` 判定缺口/层数超限/死行比例 ≥ `20%`（相对段内存活行），只对受影响 segment 调用新的 `publish_index_chunks_for_segments` 重建（不再一个段有垃圾就重建全表所有段）；default `max_open_chunks_per_index=8`。
- 链路层数：每次 delta +1；达到上限后由 checkpoint 触发重建/optimize 折叠成 1 层。默认 `max_open_chunks_per_index = 8`（测试可调小）。
- compaction：`compact_segments` 重编号存活行 → `TableEntry::spann` / `spann_mem` 清空被合并段（admin.rs），重建合并后的新段树（`rebuild_compacted_spann` / `rebuild_spann_in`），未参与合并的段原样保留句柄；新 chunk 记录/旧记录废弃交由清理。

### 7.5 内存与资源账

| 资源 | 限制/默认 | 说明 |
|---|---|---|
| PageTree 页缓存 | `SPANN_PAGE_BUDGET = 64 MiB` | 只算页结构 + 列，不含 mmap 槽位页 |
| PageTree 脏页 | `SPANN_DIRTY_BUDGET = 512 MiB` | 单次 delta 写放大上限；超限返回 Full 留给下次 |
| Tail 行数 | `max_partition_size × 64`（默认 8192 行） | 超过由 `dump_spann_over_capacity` 自主 dump |
| Tail 内存 | 码 `record_bytes` + 每成员约 24 B + 节点质心 | `IncIndex::mem_usage`，计入 `MemoryContext` 字节账；`SHOW INDEX` 的 `spann_mem_bytes` |
| 文件 handle 常驻 | 每层 `FileIndex`：header + `owner:(key,layer)` 4+4 B/分区 + rotation 常量 | `spann_directory_bytes`；槽位/质心/子表都在 mmap 页 |
| 空闲页归还 | `spann_release_pages`（cleanup tick 对 idle 索引）/ `spann_release_pages_forced`（内存压力） | 映射 reopen 即恢复 |
| 后台构建 | 每 index 同时至多一个 `SpannRebuildTask`（`spann_builds_inflight`），可 `cancel_spann_build` | 构建进度 `spann_build_progress` |

查询侧临时内存：`budget`（重打分池上限 ≤1024 行）与 `Batch=64` 行的流式重打分，峰值 `O(batch · dim)`，不随表大小增长。

---

## 8. 查询路径

### 8.1 查询入口与结果契约

- `KnnCandidateScan` → `Engine::knn_candidates` 返回 `KnnProbe { candidates, uncovered, scored }`；
- SPANN 的 `candidates` 来自：所有 segment 链的 best-first 探针结果 + `SpannTail` 的探针结果；`uncovered` 来自覆盖契约（§8.5）；执行层对所有候选与未覆盖行用原始向量精确重打分（`f64`），过滤/阈值/排序由执行层完成；
- `SpannHandle::File` 每 segment 一条 `ChunkChain`；段数 >1 时用 `index::parallel::map_cpu_bound` 在 runtime 的阻塞池并行下降（串行回退 safe），各段结果按 `(id, lower, upper)` 区间保守归并（同 id 取 `min lower/max upper`），再由动态重打分统一选取，不在单段或单层提前截断（I8）。
- 搜索宽度来源优先级（`statements.rs` + `knn_scan.rs`）：
  1. 语句 `WITH (beam = N)` 或 SPANN 的 `WITH (nprobe = N)` → 硬覆盖（语句解析已校验正整数；`search_width` 对显式值不做上限截断）；
  2. SPANN 无硬覆盖时：`leaf_share = ceil(partitions × LEAF_SHARE / 100)`（`LEAF_SHARE=3`；`partitions = handle.shape().0` 为全索引分区总数，叶子约占一半，实际约为叶子数 1.5%），下限取 `base`（索引选项 `beam`，语句路径缺省 `DEFAULT_SEARCH_BEAM=32`），上限 `LEAF_SHARE_CAP=512`。默认宽度 = `leaf_share`；仅当目录选项显式写 `adaptive_beam = true` 时取 `max(monitor.beam(), leaf_share)`（`Options::adaptive_beam` 默认 false，`SHOW INDEX` 的显示同此）；
  3. 非 SPANN 索引不存在 SPANN handle（`partitions=0`，`leaf_share` 被 clamp 到 `base`），宽度仍取 `max(monitor.beam(), base)`，保持原有行为；
  4. 直接调用 `KnnCandidateScan` 未传 `beam` 时用 `search_width`：`leaves = max(partitions/2,1)`，`clamp(leaves/45, DEFAULT_SEARCH_BEAM=32, MAX_SEARCH_BEAM=256)`；
  5. 索引级 `Options::base_beam`（默认 8）只被直接 API 调用方与 tail 内部 fallback 使用（语句路径默认 32）。
- 旧固定重打分池公式 `candidate_budget(topn, width, multiplier)` 仍作为工作/截断上限：
  `results = max(ceil(1.2·topn), 10)`；`extra = floor(log2(width)·log2(topn)) · multiplier`（multiplier 默认 50，`WITH (rerank_multiplier)` 可在 0..=100 覆盖）；上限 `max(1024, results)`。当 `members > live`（表上有删除）时，宽度和池都按 `members/live` 放大（上界分别为分区数与 4×1024），保证主要是 tombstone 时仍能填满 top-k。
- **动态区间重打分（turbopuffer 式，已实现）**：查询探针返回所有保留候选的 `(id, lower=score-err, upper=score+err)`（每段/多段/ tail 先按 id 归并区间）；设 `U_k` 为第 `topn` 小的上界，所有 `lower > U_k` 的行不可能进入精确 top-n，跳过后只把 `lower ≤ U_k` 的候选交给执行层精确打分（`search::choose_rescore`；旧 `budget` 仅作为候选上限；当可重打分行超过 cap 时按区间中心估计分数 `(lower+upper)` 截断，保持与旧固定池一致的候选序，不能用 upper 截断，否则低估计但误差界宽的自查询行会被丢掉）。无错误界的 `uncovered` 行始终精确打分。

### 8.2 best-first 下降

```
queue <- heap of Candidate{bound, lower, key}，按 bound 最小优先
push(root, bound=0, lower=-inf)   // lower 均为该 metric 的合法分数下界
while let Some(node) = pop():
    if set.kth_upper() exists && !score_can_beat(node.lower, kth_upper): continue
    if node is leaf:
        if scanned >= budget: break
        admitted = scan all slots (apply RowMask if Some), add(score, err, row_id)
        if admitted > 0 || mask is None: scanned += 1
    else:
        for child in children(node):
            priority = partition_priority(q, centroid, metric)   // L2: ||q-c||; IP/Cos: -q·c
            lower    = partition_score_lower(q, q_norm, centroid, radius, metric)
            push(child, bound = priority, lower)
return set.into_intervals()   // (id, score-err, score+err); duplicate copies of one id intersect their intervals
```

- **排序键必须是质心优先级的 metric 版本**，不能只用 `d - radius` 当排序键：半径大于距离的稀疏分区会全部并列 0，堆退化成按 key 顺序（实测 recall 从 1.0 跌到 0.85）；IP/Cos 必须用 `-q·c` 而不是 L2 距离，否则模长差异会错误排序叶子。
- `lower` 对三个 metric 都是最终分数单位的安全下界；剪枝统一用 `lower > kth_upper`（**不 break 只 continue**，后面弹出节点仍可能 lower 更小）。
- `SearchSet` 与 Cockroach `search_set.go` 同构：容量 `k + extra`（默认 `k + max(k,1024)` 触发剪枝阈值）；每 row id 仅保留一个 active incumbent（heap 懒清理旧副本）；同一 row id 的第二份 copy 与 incumbent 区间取交集（两份界都包含真实分数，保留更紧的 lower/upper，不能因 lower 更优而丢掉 tighter upper；区间不相交时回退到比较 lower）；`kth_upper` 仅在至少 `k` 个不同 row id 时启用，返回这 `k` 个中最大的 upper（即第 `k` 小 `score+err`），不是 score 堆顶 upper；`into_intervals`/`into_sorted` 从 incumbent map 输出；`maybe_closer(score,err)` 保留旧兼容接口。

### 8.3 槽位扫描

`FileIndex::scan_leaf`（以及内存路径 `Partition::search_into`）逐槽：
1. 取 `row_id` 与列 `(norm, raw_norm, sum, error, bits)`（`SlotView` 零拷贝字节切片，查询端 `QueryCode.code_f32` 预展开）；
2. 若 `allowed` 存在且 `!allowed.contains(row_id)` → 跳过（**filter 在打分前执行**，避免被过滤行浪费精确重打分与候选池；`admitted` 计数用于 beam 记账，只有真正有行被允许的叶才消耗 beam）；
3. 否则 `masked_code_sum` 计算估计内积（`f32x8` 按字节掩码表累加）→ `distance_estimate_parts` → `metric_score` → `set.add(score, bound, row_id)`。

### 8.4 精度与重打分

- 1-bit 码只用于粗排和区间候选；最终 `#_distance/#_similarity` 与 top-k 顺序由执行层用原始 `f32` 向量精确重算（`BlockCursor::vectors` / `PhysicalKnnScan`）。
- **动态重打分**：`KnnProbe` 的 SPANN 分支把各段/`SpannTail` 的 `(id, lower, upper)` 归并后调用 `choose_rescore(intervals, topn, budget)`，只把 `lower ≤ 第 topn 小 upper` 的行放入 `candidates`；当可入选行超过 `budget` 时按区间中心估计分数排序截断（与旧 `into_sorted` 的 score 序一致，避免 `upper` 截断丢掉宽误差界的低估计自查询行）。新增 `SpannStats::rerank_rows` / `spann_rerank_rows` 记录实际精确重打分行数。当前 64d 聚类测试（3000 行、topn=10）实测：旧固定池 exact=812 行/查询 → 动态选择 133 行/查询（区间候选 1836 条），召回测试仍命中自身 top-1；随机均匀高维数据上误差界较松，动态集合会被 `budget` 截断回旧上限（等价成本）。
- 重打分按 64 行一批流式解码，只保留每批 top-n，最终合并；内存峰值与候选池解耦。
- 单测与基准覆盖：`search::*`、`quantize::*`、`index::spann`（`encode_none_reproduces_the_exact_top_k`、`rabitq_keeps_recall_high`、`tight_cluster_reproduces_the_exact_top_k`）、`storage` 的 `MemStore↔MmapStore` 一致性矩阵（3 metric × k/beam/filter），以及 executor 端到端 `spann_*` 测试；基准见 `SPANN_BENCH.md`。

### 8.5 覆盖契约与 `uncovered`（生产关键）

**旧问题**：早期实现在计数不一致（有删除/tail 未覆盖）时调用 `handle.row_ids()` 遍历所有叶读取 row_id 列（`O(rows)` 次页访问）再与 `live_row_ids` 做差；另外 `SpannHandle::search` 完成判断里也调用 `row_ids()`，导致每次带 `beam` 的查询都全量读一遍 row_id 列。

**现实现**：

1. `FileChain.covered` = 该段在 catalog 中的连续覆盖前缀（I11），持久保存在句柄上；安装 delta 时更新为 `end_offset`；加载时由 `chunk_prefix` 计算并校验链完整（§6.3）。
2. 查询时用 `segment_row_counts(table)` 得到各段当前 extent；`SpannHandle::uncovered_ranges` 计算每段 `[covered, extent)` 为未覆盖区间（没有链的段整段未覆盖），排序合并。
3. 用 `Engine::live_row_ids_in_ranges(table, ranges)` 只遍历与区间相交的 block（`walk_visible_rows_in` 先按块范围过滤，再过滤 pending、tombstone、时间戳可见性），得到未覆盖区间里的存活行；**不触碰被覆盖区域、不读树内 row_id 列**。
4. tail 中未被 tail 探针命中的存活行也并入 `uncovered`（有界，见 §7.2），去掉已在 `candidates` 的行。
5. `SpannHandle::Memory`：建树时覆盖当时的全部存活行；删除不会制造未覆盖行；新行都在 tail → 只需第 4 步，无需区间/row_ids。
6. `File` 若拿不到段 extent（`segments` 为空且表有存活行）→ 回退旧逻辑（`row_ids` 差集）以保证正确性；`None` 返回无句柄则走精确扫。

**性质**：
- 删除不再触发 `O(rows)` 遍历；只有真实缺口（崩溃窗口、未建/被拒的段、tail 未回答行）才走精确扫，代价与缺口行数成正比；
- 覆盖正确性来自"链校验 + catalog 连续前缀 + tail 叠加"；链任何一层损坏/缺失都会使该段整段落到未覆盖（§6.3 + 新测试 `a_missing_spann_chain_layer_falls_back_to_the_exact_scan`），绝不带着不完整树回答。

### 8.6 过滤下推与选择性策略

`RowMask`（`common::bitmask`）= `admit: Option<RowBitmap>`（谓词允许集合，None=全部）+ `exclude: Option<RowBitmap>`（tombstone 集合，None=无删除）；`contains/admit.len()/iter()/rows()` 分别回答成员、计数、枚举；执行层在 `statements.rs` 用列式谓词求 admit 并 `with_excluded(tombstones)`。

三条路径（`knn_candidates` SPANN 分支）：

1. **成本模型驱动的被允许行精确路径**：当 `allowed` 有显式 admit 集合时，比较精确扫被允许行与掩码树查询的字节成本（`exact_admitted_cheaper`）：
   `exact = admitted × 4·dim`；`tree = live × (20 + ceil(dim/8)) + budget × 4·dim`；`exact ≤ tree` 时直接把 `allowed.iter()` 交给精确打分（不进树），不再使用固定 4096 行/1/32 阈值。阈值随维度变化：1536d ≈3.5%、128d ≈7%、4d 几乎任何“真子集”都走精确扫；测试覆盖 `spann_filter_cost_model_is_dimension_aware`，4d 极低选择性测试断言只 fetch/rescore 30 行。
2. **中等/高选择性（位图下沉 + 动态重打分）**：`search_filtered_intervals` 把 `allowed` 传进 `ChunkChain/SpannIndex` 逐槽测试，只有命中 ≥1 的叶消耗 beam；宽度最多 ×2 重试 3 次，且完成条件改为保留 **`topn` 个候选**（非旧 rerank pool `budget`，因此不再因凑不满 `budget` 触发全树扫描）；随后多段与 `SpannTail` 的区间归并、`choose_rescore` 只精确打分可能进入 top-n 的行。仅当区间候选少于 `topn` 且成本模型判定全树掩码扫描比 admitted-row 精确扫更便宜时才 `search_admitted_exact_intervals` 全树掩码扫描（仍按槽过滤，不退回全表向量精确扫）。测试 `spann_medium_selective_filter_uses_tree_intervals` 覆盖 64d 50% filter 的树区间路径并与精确扫逐行一致。
3. **tombstone-only 掩码**（无谓词但有删除）：`allowed` 是 `all_true.with_excluded`；每槽过滤掉墓碑行，并按 `members/live` 放大宽度/池（§8.1）；`allowed.len()` 为 `None` 不走显式 admit 成本捷径。
4. **非列式谓词**仍由上层回退全表精确扫（二级索引/谓词位图构造优化在 §12 路线图）。

### 8.7 召回监控与遥测

- `RecallMonitor`（`engine/recall.rs`）：对采样查询（默认每 100 条第 1 条）做精确重排估计 recall，7 天窗口（按小时桶，最多 168 桶）；低于 target（默认 0.95）时把监控 beam ×1.5（≤4× base）并置 `rebuild_suggested`；高于 target+0.03 且 p99 超预算时 ×0.9（不低于 base）。SPANN 只有在 DDL 显式 `adaptive_beam = true` 时才会把监控 beam 并入查询宽度（且不小于 `leaf_share`）；`adaptive_beam = false`（默认）时仍采样供 `SHOW INDEX` 的 `spann_recall_estimate`，但不自动改宽度。
- 指标经 `SHOW INDEX` 的 `other_parameters` 输出（`spann_telemetry_text`）：`spann_partitions / spann_height / spann_rows / spann_mem_rows / spann_mem_bytes / spann_file_backed / spann_chunks / spann_chain_layers / spann_max_open_chunks / spann_degraded / spann_compaction_backlog / spann_directory_bytes / spann_mapped_bytes / spann_pages_released / spann_rebuilds / spann_deltas / spann_refused / spann_orphan_chunks / spann_fixup_steps / spann_dead_rows / spann_build_progress / spann_candidates_per_query / spann_beam_actual / spann_early_stop_ratio / spann_recall_estimate`。计数器在引擎侧按 index id 持有，不随 dump 重置。

---

## 9. 失败语义总表

| 情形 | 行为 | 正确性 |
|---|---|---|
| 无 chunk / 段行数 < `min_rows` | `degraded = flat`，索引不参与，精确扫该表/段 | 正确 |
| chunk 文件缺失/损坏/版本不符/头选项不符 | 记日志；加载拒绝该段（若记录仍在但文件缺失，`readable_chunks` 也会判为 gap）；该段行进 `uncovered` 精确扫 | 正确（新测试覆盖缺 base 层） |
| 链有 dangling 边或 root 缺失 | 整段拒绝加载；发布时 delta 被拒绝、旧链继续 | 正确 |
| delta 过程中 PageTree Full / 写文件失败 / 校验不通过 | 不写记录或写完不记录（孤儿由 cleanup 回收）；tail 行保留，旧链回答，缺口行进 `uncovered` | 正确 |
| 重启时 tail 丢失（块已落盘、chunk 未发） | 行在列里、覆盖前缀之外 → `uncovered` 区间枚举并精确扫 | 正确（`a_restart_feeds_the_spann_gap_into_the_segment_tail`） |
| 插入后未 dump 前查询 | tail 树回答；未被命中的 tail 行进 `uncovered` | 正确（`an_insert_is_visible_before_the_next_dump`） |
| 删除/UPDATE | tombstone 掩码过滤；树不改；死行 ≥20% 由 optimize 重建回收 | 正确（新删除测试 + `a_mostly_deleted_*` 系列） |
| 显式 `beam` 很窄导致候选不足 | `SpannHandle::search` 若候选 < k 且树持有的行 ≥ k，用 `beam=usize::MAX` 重跑一次；`search_filtered` 先加宽再全树重试 | 完整（只是成本上升） |
| 并发读/写 | tail 用读写锁；句柄/链不可变，Arc 快照；后台构建持有 `spann_builds_inflight` 去重；`spann_install` 原子替换 TableEntry 句柄 | 安全（`concurrent_inserts_and_queries_keep_every_row`） |
| 进程 panic 毒化 tail 锁 | `recover_poisoned` 记一次告警并继续（树在 fixup 间仍是精确的） | 退化但可服务 |

---

## 10. 参数与 DDL

```sql
CREATE INDEX idx ON t (vec) USING SPANN WITH (
  metric = 'l2' | 'ip' | 'cosine',   -- 默认 l2
  max_partition_size = 128,          -- 4..=65535；叶上限
  min_partition_size = 32,           -- 2..=max；低于则 merge sweep
  fill_factor = 0.9,                 -- 0.3..=1.0（build/num_centroids 推导用）
  encode = 'rabitq' | 'none',        -- 仅 rabitq 可落盘；none 仅内存/单测
  num_centroids = 64,                -- root_fanout（2..=4096），build 折叠顶部宽根
  kmeans_iterations = 8,             -- 1..=64
  seed = 0x5EED1234ABCD0001,         -- 旋转/分裂确定性种子
  beam = 8,                          -- Options::base_beam（直接 API 默认；语句默认 32）
  min_rows = 1024,                   -- 以下保持 flat，不建树
  adaptive_beam = false              -- 默认关闭；开启后 RecallMonitor 可调宽度
);
```

- 校验：未知键报 `InvalidIndexParam`；`max_partition_size` 受 `u16` 槽计数限制；若只写 `max_partition_size` 导致默认 `min_partition_size(32) > max`，解析器自动收敛为 `max/2`（≥2）。
- 查询期：`WITH (beam = N)` / `WITH (nprobe = N)`（SPANN 中 `nprobe` 等同 beam）/ `WITH (rerank_multiplier = 0..100)` / `WITH (recall_target = …)` / `WITH (latency_budget_ms = …)`。
- `seed`/metric/encode/dims/segment 是 chunk 头不变量；更改它们会导致头不匹配 → 重建段树（delta 不兼容）。

---

## 11. 测试与验收

- **算法层**（`cargo test -p index spann --lib`，69 passed / 2 ignored）：旋转正交/可重现、误差界、kmeans 平衡/确定性/pinned、IncrIndex 键稳定/不丢行/召回/合并门/横向分裂、memory 与码宽、PageTree 预算与 delta 页完整性；新增 `choose_rescore` 区间保证、三 metric 下界合法性、metric-aware 路由优先级、cosine 模长差异与 IP 保范数精确对照、stale root level 下的真实深度 cap 测试。
- **格式层**（`cargo test -p storage spann --lib`，21 passed）：往返、槽页对齐、1 字节翻转 CRC 拒绝、截断/魔数/版本/选项不匹配拒绝、关键 chunk 保 key 不重编号、增量树经 chunk 往返、MemStore↔MmapStore 操作等价、链 delta 覆盖所有行、coverage 缺口检测（cosine 归一化后三 metric 等价矩阵继续通过）。
- **执行层端到端**（`cargo test -p executor spann --lib`，41 passed / 4 ignored bench）：DDL 校验、自查询、重启后从 chunk 加载并确认走索引、插入在 dump 前可见、删除剪 tail、根/段上限 dump、telemetry（新增 `spann_rerank_rows`）、filter 下推与未覆盖合并、单一/多段合并、`CREATE INDEX` 复用内存树、flat 降级、链层缺失回退精确扫、delta 层发布并跨重启恢复、封存段删除后仍可查且与精确扫一致、极低选择性 filter 精确打分、`spann_cosine_handles_varying_norms` 端到端 cosine、`spann_medium_selective_filter_uses_tree_intervals` 50% 64d filter 树区间路径、维度感知成本模型单测、按段 optimize 决策单测、动态重打分 1836 区间→133 精确重打分（旧固定池 812）验证。
- **崩溃/soak**：`rust_engine/scripts/soak_kill9.sh` 含 `INFINITY_CRASH_SPANN_DELTA` 注入点，验证写 delta 后、写记录前 abort → 重启旧链仍可回答、孤儿文件被清理。
- **基准**：`docs/SPANN_BENCH.md`（20k/200k×1536d、构建/查询/等延迟对比；注意其中数字早于本次改动，重跑后以新基准为准）；规模与选型对照见 §13 与 `HNSW_BENCH.md`。
- **未完成的验收**：50M×1536d / 8GB RAM 口径、cold-cache p99、S3 后端、多段并行调度下的等延迟回收曲线（§12）。

---

## 12. 实施状态与路线图

### 12.1 已完成（生产可用基线）

- 每 segment 独立树 + 稳定 key 增量树（`IncIndex`）+ 页化 delta 写（`PageTree`）+ 只读 mmap `ChunkChain` + catalog 记录链。
- 质量：质心冻结、平衡 2-way split（pinned）、多路大分裂、深度上限横向分裂、合并邻接门/逐行分派、侧向半径传播、误差界剪枝与重打分。
- P0 已实现（2026-12-19）：①维度感知 filter 成本模型 + 过滤树下降按 `topn` 早停、不再因凑不满旧 pool 全树扫；②cosine 索引内归一化 + IP/cosine metric-aware 路由与 Cauchy-Schwarz 分数下界、统一 L2 平方剪枝；③`SearchSet::into_intervals` + `choose_rescore` 动态区间重打分 + `spann_rerank_rows` telemetry；④PageTree 用真实 `leaf_depth` 守 `MAX_DEPTH` + optimize 按段死行统计只重建受影响 segment。
- 资源：PageTree 页/脏字节预算、tail 行数上限与自主 dump、tail 内存记账、映射页释放、后台 drain tick、每索引单构建去重/可取消。
- 正确性：chunk CRC/版本/选项校验、链完整性校验（新增）、覆盖前缀契约（新增）、filter 下推 + 成本模型驱动的被允许行精确路径（新增）、删除不触发 O(n) 行号遍历（新增）、崩溃窗口回退与孤儿回收。
- 运维：DDL 参数白名单与校验、`SHOW INDEX` telemetry（含 `spann_rerank_rows`）、`RecallMonitor`、optimize（按段死行 ≥20% / 层数超限 / 缺口，只重建受影响 segment）与 compaction 重建。

### 12.2 路线图（按优先级）

1. **对象存储（S3）与增量校验**：抽象 `ObjectStore`（put/get_range/head/delete，不提供 list；manifest 仍由 catalog 记录承担，或在纯对象存储下引入按段的 manifest 对象）；`FileIndex` 支持按节范围取字节、按需 CRC（不在打开时读全对象）；chunk 上传按段整体上传/卸载；缓存层（页缓存 LRU）替代 mmap 假设。
2. **按段懒加载与并行查询调度**：当前第一次查询把整个索引（所有段所有层）一次映射+CRC；改为按段加载（`spann_lazy_load` 复用已加载段，新段只加载自己），查询调度把 segment 维度真正并行起来（目前仅 `map_cpu_bound` 每段一个任务，多段大索引需要任务池/预算）。加载失败（无链/链被拒）目前每次查询都会重试 `spann_lazy_load`（catalog 读取 + 打开 chunk + 告警日志），应缓存降级态到下次发布/cleanup，避免损坏索引成为查询放大源。
3. **过滤更强下推**：中等选择性区间路径已去掉“凑不满旧 budget 全树扫”的悬崖，但大表（如 50M 行 × 1536d）的 5–20% 过滤仍缺分区剪枝；下一步为 per-leaf row-id 范围/二级索引命中集合决定探针，并扩展非列式谓词到二级索引位图。
4. **更省内存的增量树**：tail `IncIndex` 的 `members/pending` 两段 Vec 与每节点 `OnceLock<Vec<f32>>` 旋转质心在分区多时仍是常数倍行内存；可按需缓存/分配器；右侧 `Vec` 收缩。
5. **删除/合并质量**：端到端持续删除→merge→optimize 的 recall 稳定性门禁与死行阈值自调（当前固定 20%，按段统计已做，还没有叶级死行回收）；低层稀疏叶的 collapse 策略。
6. **格式与增量树演进**：`encode=none` 落盘（§4 预留 Sec E）；`VERSION` bump 与跨版本重建工具；按需分节 CRC；compact 后的段树复用/增量重建（减少 `rebuild_compacted_spann` 的全量重训）；PageTree 在 delta split 后回溯维护祖先 `level`/根高度字段（深度上限判断已改为真实 `leaf_depth` + 根 level 双保险，但 `FileIndex::height()` 的 `meta(root).level` 在纯 delta 生长链上仍可能滞后，仅影响展示/高度精度，读端搜索不依赖）。
7. **指标与告警**：把 `spann_early_stop_ratio`、`spann_refused`、`spann_build_progress`、`spann_fixup_steps`、`spann_rerank_rows` 接入更细的延迟直方图/告警；为 `optimize` 增加限流/预算。

---

## 13. 与 HNSW 的选型（简要）

SPANN 的价值前提不是"比 HNSW 更快"，而是**高维 + 数据超过内存 + 多租户大量索引**下的可服务性：

| 场景 | 建议 | 依据 |
|---|---|---|
| dim ≤ 256 且 `rows × 每行字节` 远小于 RAM | HNSW | 图常驻、无量化损失、延迟低（HNSW_BENCH.md） |
| dim ≥ 512（1536d）或索引 > RAM | SPANN | 槽位 212 B/行可落盘；图 + plain 向量常驻成本高 |
| 写入后立刻高召回可见 | HNSW 略优 / SPANN 靠 tail | SPANN tail 有界（`max_partition_size×64`），超出转后台 dump |
| 带 filter | 两者都走索引掩码 | SPANN 极低选择性直扫 admit 集合；位图树下降对中高选择性有效 |
| 1000+ 多租户索引 | SPANN | 文件态常驻仅 directory header/owner 表 + rotation；HNSW 按索引均分内存预算 |

最新基准数字请以重跑后的 `SPANN_BENCH.md` 与 [`HNSW_BENCH.md`](HNSW_BENCH.md) 为准（旧值见本文件历史版本/仓库文档）。

---

## 14. 变更记录

| 日期 | 内容 |
|---|---|
| 2026-11-16 ~ 2026-11-18 | 初版与多轮修订：确定 D1–D6、自适应参数、out-of-core、区间覆盖回退、filter 下沉、多租户资源模型；`§0.1/§6.5` 提出 `ver = 3` 跨段子树 chunk + manifest/CURRENT + `ObjectStore` 目标形态 |
| 2026-11-19 ~ 2026-11-21 | 实现侧收敛为：**每 segment 独立树 + 稳定创建序 key + chunk delta 链（catalog 记录即 manifest）+ PageTree 页化写 + IncIndex tail**；实现 pinned kmeans、分块 SIMD 赋值、采样估中心、删除/优化/telemetry、spann_chain 等 |
| 2026-12-19 | **按生产版重写本文**：废弃跨段 `ver=3` 草案并说明原因；对齐实际 `VERSION=1` 格式与每段链；固化质量不变式 I1–I12 与 merge 门；新增/修正覆盖契约（catalog 连续前缀 + 范围枚举，删除不再 O(n) 遍历 row_ids，加载/发布整链校验）；`SpannHandle::search` 用 `len()` 替代 `row_ids()`；新增极低选择性 filter 精确直扫；补充失败语义、资源账、参数、测试与路线图 |
| 2026-12-19（P0） | 在 64d 聚类 3000 行 topn10 实测：动态区间重打分把旧固定池 812 行/查询降为 133 行/查询（区间候选 1836）；实现维度感知 filter 成本模型（1536d≈3.5%、128d≈7%、4d≈全子集）与 `topn` 早停；实现 cosine 索引内归一化 + IP/cosine metric-aware 路由/Cauchy 下界；PageTree `leaf_depth` 真实深度守 `MAX_DEPTH`；optimize 按段死行统计只重建受影响 segment；修复 `query_metric_norm`/`scan_leaf` 用 `l2_sq(v,v)` 误当范数平方的 bug（改用 `dot(v,v)`） |
| 2026-12-19（review） | `SearchSet` 改为每个 row id 仅保留一个 active incumbent（heap 懒清理旧副本），重复 copy 与 incumbent 区间取交集以保留 tighter upper（不相交时回退比较 lower），`add`/`kth_upper` 在不足 `k` 个不同 row id 时不启用剪枝/容量截断，避免重复行导致 `into_intervals` 少于 `k`；`kth_upper` 改为不同 incumbent 的第 `k` 小 `score+err` 上界（双 BTreeSet 维护 low-k），修复 score 堆顶 upper 偏小导致 `run_search` 误剪枝；cosine 归一化使用 `COSINE_UNIT_VERSION=2`，旧 `VERSION=1` cosine chunk 返回 `NeedsRebuild` 整段重建（含链拒绝，不混新 delta），L2/IP 保持 `VERSION=1`；新增 legacy cosine、重复行 cutoff 与 U_k 回归测试；`SpannTail` 的 split/merge 使用调用方传入的原始列向量作为 `RowSource`（`require_raw_source`：源缺失时拒绝 fixup 而不是重编码 dequantized code，避免新 code 的误差界不包含真实行导致自查询被剪掉），新增 strict raw-source 单测与 tail 自查询全量回归 |
