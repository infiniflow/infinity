# MULTIVECTOR 列存储、索引与检索选项（rust_engine）

本文描述 `rust_engine` 中 `MULTIVECTOR` 列的完整能力：列级紧凑存储 codec（含 `PQ`/`IVFPQ`）、codebook 生命周期与增量写入语义、多向量索引（EMVB / PLAID / SMVE）、`SEARCH MATCH TENSOR` 的 PLAID 查询选项（含 Gather），以及 `FUSION('match_tensor', …)` 的预算重排（budget rerank）。

`MULTIVECTOR` 一行保存一个 token 列表（例如一张图片/一段文本的多条 ColBERT token 向量），检索按 MaxSim 打分：对每个查询 token 取它与文档所有 token 的最大相似度，再求和。

---

## 1. DDL 语法

紧凑 codec 是列类型声明上的 `WITH (…)` 后缀，随列定义持久化到 catalog/snapshot，重新打开表后仍在：

```sql
CREATE TABLE docs (
    id   INT,
    emb  MULTIVECTOR(FLOAT, 2560) WITH (
        STORAGE = 'IVFPQ',
        SUBSPACES = 16,
        BITS = 8,
        COARSE_CENTROIDS = 64,
        NORMS = TRUE,
        TRAIN_TOKENS = 65536
    )
);
```

- 不写 `WITH` 等价于 `STORAGE = 'RAW'`（与 C++ 参考版 `MULTIVECTOR` 布局逐字节兼容）。
- 值可以带引号或不带引号；`STORAGE` 大小写不敏感，可写别名：
  `F16`/`FP16`/`FLOAT16`、`BF16`/`BFLOAT16`、`SCALAR_U8`/`U8`/`INT8`、
  `SCALAR_U16`/`U16`/`INT16`、`PQ`/`PRODUCT`/`PRODUCT_QUANTIZATION`、`IVFPQ`/`IVF_PQ`。
- 紧凑 codec 只接受浮点元素类型；`MULTIVECTOR(BIT, …)` 等非浮点列只能使用 `RAW`。

### 1.1 选项表

| 选项 | 适用 | 默认值 | 约束与含义 |
|---|---|---|---|
| `STORAGE` | 全部 | `RAW` | `RAW` / `F16` / `BF16` / `SCALAR_U8` / `SCALAR_U16` / `PQ` / `IVFPQ` |
| `MIN` / `MAX` | `SCALAR_U8` / `SCALAR_U16` | `-1` / `1` | 必须有限且 `MIN < MAX`；量化范围外的元素被截断。其他 codec 禁止设置 |
| `SUBSPACES` | `PQ` / `IVFPQ` | `8` | 必须整除 token 维度 `dim`；`dim % SUBSPACES == 0` |
| `BITS` | `PQ` / `IVFPQ` | `8` | 仅允许 `4` 或 `8`（每子空间一个码字） |
| `COARSE_CENTROIDS` | `IVFPQ` | `64` | 必须 `> 0`；`PQ` 禁止设置。实际训练出的粗中心数不超过训练样本数：`min(COARSE_CENTROIDS, n)` |
| `NORMS` | `PQ` / `IVFPQ` | `FALSE` | `TRUE` 时每 token 先归一化再量化，额外存 2 字节 `f16` 范数，解码时乘回 |
| `TRAIN_TOKENS` | `PQ` / `IVFPQ` | `65536` | 必须 `> 0`；训练样本上限 = `min(TRAIN_TOKENS, 64 MiB / (dim * 4))` |

- `SUBSPACES/BITS/COARSE_CENTROIDS/NORMS/TRAIN_TOKENS` 只能与 `PQ`/`IVFPQ` 一起出现。
- **维度校验在 `CREATE TABLE` 和 `ALTER TABLE ADD COLUMN` 上一致**：声明了 `MULTIVECTOR(...)` 等向量维度的列，维度必须 `> 0`（`EMBEDDING`/`VECTOR` 还要求 `<= 16384`）。`MULTIVECTOR(FLOAT,0)` 在 `ALTER TABLE ADD COLUMN` 中同样被拒绝，不会提交成“每次读取都报错”的列。
- 列类型以规范串持久化，例如：
  `MULTIVECTOR(float,8) WITH (STORAGE=IVFPQ, SUBSPACES=4, BITS=8, COARSE_CENTROIDS=4, NORMS=TRUE, TRAIN_TOKENS=256)`；
  `RAW` 列的规范串仍是裸的 `MULTIVECTOR(float,8)`。

### 1.2 每 token 字节数

| codec | 每 token 字节数 |
|---|---|
| `RAW` | `dim * element_width`（`FLOAT` 为 `dim * 4`） |
| `F16` / `BF16` / `SCALAR_U16` | `dim * 2` |
| `SCALAR_U8` | `dim` |
| `PQ` | `ceil(SUBSPACES * BITS / 8)` |
| `IVFPQ` | `4 + ceil(SUBSPACES * BITS / 8)`（前 4 字节为粗中心 id） |
| 以上 `PQ`/`IVFPQ` 且 `NORMS=TRUE` | 再加 `2` 字节 |

`4-bit` 编码按两个子空间打包进一个字节。槽位中的 token 数量不变，变长 outline 载荷按 `token_count * token_width` 计。

---

## 2. 物理布局与 codebook 生命周期

### 2.1 列布局

- 表数据位于 `data/db_{db_id}/tbl_{table_id}/seg_{segment_id}/blk_{block_id}/`，每 block 最多 `DEFAULT_BLOCK_CAPACITY = 8192` 行。
- 每列是 `col_{col_id}.col`（slot/bitmap）加 `col_{col_id}_out`（变长 outline）。`MULTIVECTOR` 的 token 数据就在该列 outline 中，紧凑 codec 只改变 outline 里的载荷编码。
- codec 与 codebook 都是**列级**的：不按 segment 区分，所有 segment/block 共用同一套参数与码本。
- `PQ`/`IVFPQ` 的 codebook 保存在 sidecar 文件：
  `data/db_{db_id}/tbl_{table_id}/multivector_col_{column_id}.codebook`
  （魔数 `IMVPQCB1`，版本 1）。引擎进程内按 `(db_id, table_id, column_id)` 缓存并 read-through 加载；文件头的 codec 参数必须与列 DDL 一致，否则报错而不是静默回退。
- 解码统一得到 `f32` 向量，因此查询评分、索引构建与重排都不需要把整行渲染为文本再解析。

### 2.2 codebook 训练时机与不重训

- codebook 在**该列第一个 block 被编码**（INSERT 提交写 block，或 checkpoint/快照写出）时训练，并立即写入 sidecar；此后所有 block 的编码与查询、重开都复用同一个 codebook。
- **按列串行初始化**：两个写者（例如同一表的 checkpoint 与 `COPY`）可能同时首次编码同一 `PQ`/`IVFPQ` 列。引擎对每个 `(db_id, table_id, column_id)` 持有互斥，覆盖“查缓存/读 sidecar → 采样训练 → 写 sidecar”的全过程，拿到互斥后会重新检查缓存与 sidecar；后到的写者直接复用先到者训练出的同一份 codebook，不会用另一份样本训练并覆盖 sidecar。训练与编码属于 CPU 重活，整体在 blocking pool 上执行，不占用 async worker。
- 训练样本来自**当时这个 block 内待编码的行文本**：跳过 NULL 行与已有 slot 的行，按 token 展开，截断到 `min(TRAIN_TOKENS, 64 MiB / (dim*4))`。若这个 block 没有任何可用 token（例如首次写全是 NULL），不保存 codebook，等下一个含数据的 block 再训练。
- 训练使用确定性最远点初始化 + 6 轮 Lloyd 迭代（`KMEANS_ITERATIONS = 6`）；`IVFPQ` 先对全向量做粗 k-means，再对每个样本减去最近粗中心后的残差做逐子空间 PQ。
- **没有自动重训**：写入新数据、数据分布漂移、小样本训练出较差码本，都不会触发重新训练或替换 sidecar。要换码本只能重建列/表。
- **缺失 codebook 的错误语义**：读取/解码/重排/索引构建会传播 sidecar 加载错误，不再把加载失败静默成“无 codebook”。当 `PQ`/`IVFPQ` 列缺少可用 codebook 时：
  - 非空 token 行（`token_count > 0`）在解码/投影/`MATCH TENSOR`/重排等所有路径上报错；
  - `NULL` 单元和空 tensor（`[]`，`token_count == 0`）不需要 codebook，仍可正常读取（因此只含 NULL/空 tensor 的列可以不训练 codebook）。
- 查询内解码 `PQ`/`IVFPQ` 行的 scratch 缓冲会跨行 clear 后复用；物化内存预算只在该缓冲容量增长时按新增容量计费，而不是每行都按整行大小重复计费。

---

## 3. 增量写入语义（逐行插入是否有影响）

结论：**写入路径是增量的，`PQ`/`IVFPQ` 列支持逐行插入；但 codebook 只在首次编码时训练一次，且重写已有 block 会对旧行重新编解码，所以逐行/小批量插入有两个需要知道的副作用。**

### 3.1 引擎侧写入

1. `INSERT` 先写 WAL 与 append buffer；提交时（或 checkpoint）只重写本次行/删除所落到的 block（`write_blocks_mode` 的 partial 路径），而不是整表。
2. 落到已有 block 的行会触发该 block 重写：先 `decode_rows_of_values` 把块内已有行解码，再与新行一起重新编码（`mirror_block_rows` → `encode_block_columns_rows`）。
3. 新 block（行号超过 8192 边界的新段）只需编码新行；而已训练列的 codebook 从缓存/sidecar 复用，不会重训。

### 3.2 对 `PQ`/`IVFPQ` 列的具体影响

- **首块样本决定码本质量**：如果第一次提交只有 1 行、几个 token，码本就用这几个 token 训练：
  - `IVFPQ` 的实际粗中心数为 `min(COARSE_CENTROIDS, n_samples)`；
  - 每个 PQ 子空间的码字数为 `min(2^BITS, n_samples)`，未用到的码字保持零向量；
  - 后续所有数据都被这套码本量化，精度无法通过后续插入提高。
  逐行流式导入应在表为空时先批量写入有代表性的数据（足够覆盖粗中心与各子空间码字，通常至少数千 token，且不超过 `TRAIN_TOKENS` 上限），或先做一次有代表性的初始化写入。
- **块重写的非幂等漂移**：`PQ`/`IVFPQ` 解码得到近似 `f32`，再次编码时会重新做最近中心/最近码字判定。已实测重复 decode→encode 时平均误差逐轮略有变化（`PQ` 0.0593 → 0.0599，`IVFPQ` 0.0558 → 0.0664，多轮后仍在缓慢漂移）。因此同一 block 被逐行提交反复重写时，块内旧行的量化值会慢慢偏离原始向量。
  - 建议尽量批量提交（例如几百到几千行一批），减少同一 block 的重写次数；
  - 已经写入的旧 block 不会因为后续 block 写入而被重写，只有落在同一 block 的更新/删除/插入才会触发它。
- **分布漂移**：码本固定后，之后写入的 block 若与首块分布差异很大，量化误差会明显变大。这类场景适合用 `F16`/`BF16`/`SCALAR_U8`（无码本、无训练）或在确定分布稳定后用 `PQ`/`IVFPQ`；必要时重建表重新训练。
- **NULL / 空行**：NULL 行与空 tensor（`[]`）不参与训练，也不占 outline token 数据，且不需要已训练 codebook 即可读取；不会因为 NULL/空行触发训练。
- **UPDATE / DELETE**：
  - `UPDATE` 是删除旧行 + 追加新行 id；旧行在 append-only block 中留下 tombstone（`version` 删除标记），删除/更新后的索引按 row id 的新旧处理；被删除的 slot 在块被重写前仍占 outline 空间。
  - 写入路径对同一 row id 的替换按新行处理（新 id），不会在块文件里“原地改旧向量”。

### 3.3 索引侧的增量行为

- **PLAID**：行写入后会进入内存 tail（`MultiVectorIndex::tail`），已有已训练 PLAID 索引且覆盖所有文档时，新行直接按现有中心编码追加（`append_tail_to_plaid` / `insert`），不重新训练中心。未达到构建阈值（默认 `max(256, n_centroids * 32)` 个 token）时不做 IVF 构建，tail 行由精确评分直接参与结果合并。
  - 内存中的 PLAID 受 `INFINITY_PLAID_MAX_BYTES` 限制（默认 512 MiB）；超出容量的行留在 tail，等后续构建/查询处理。
  - PLAID 没有按文档删除：`DELETE` 通过 tombstone bitmask 过滤；`INSERT` 的行在已有索引缺失/编码失败或同 row id 重复时会丢弃内存中的 PLAID 索引并在下次查询重建。
  - 因此逐行插入对 PLAID 也是增量的，但大量小事务会让 tail 增大，查询会合并 tail 的精确评分；批量写入有助于更快形成已训练索引。
- **EMVB / SMVE**：行写入时增量更新内存索引；SMVE 在异常行序/重复 row id 时退化为精确扫描后重建，不保证任意乱序回填都能原地增量。

---

## 4. 存储与性能实测

测试条件：`dim = 256`，64 个文档 × 64 tokens（共 4096 tokens），release 构建，同机测量，编码/解码/MaxSim 均为该批数据耗时（单次测量，仅作量级对比；codebook 训练另计，本机约 80–90 ms 量级，随 `TRAIN_TOKENS` 与 `dim` 增长）。

| codec | 总字节 | 每 token | 相对 RAW | encode ms | decode ms | MaxSim ms |
|---|---:|---:|---:|---:|---:|---:|
| RAW | 4,194,304 | 1024 | 1.00× | 3.74 | 3.45 | 0.72 |
| F16 / BF16 | 2,097,152 | 512 | 2.00× | 2.48–3.88 | 2.44–3.39 | 1.74–3.05 |
| SCALAR_U8 | 1,048,576 | 256 | 4.00× | 2.90 | 1.83 | 1.48 |
| PQ（16 子空间 × 8 bit） | 65,536 | 16 | 64.00× | 66.92 | 1.73 | 1.40 |
| IVFPQ（16 子空间 × 8 bit，粗中心 16，`NORMS=TRUE`） | 90,112 | 22 | 46.55× | 71.55 | 1.83 | 1.52 |

- `dim = 2560` 时每 token 为：`RAW` 10240 B、`F16` 5120 B、`PQ(16×8)` 16 B（相对 f32 约 640×）、`IVFPQ(16×8)+NORMS` 22 B。
- `PQ`/`IVFPQ` 的 encode 耗时包含逐 token 最近中心/子空间搜索，显著高于 `F16`/`SCALAR`，但解码后查询与 `RAW` 同量级或更快（数据量小得多）。

---

## 5. 选择建议

### 5.1 列 codec 怎么选

| 需求 | 建议 |
|---|---|
| 与参考版互操作、小数据、或需要最大保真度 | `RAW`（默认，布局与 C++ 兼容） |
| 只要 2× 压缩、不想训练、几乎无损 | `F16`（或 `BF16`，与模型训练精度匹配时优先 `BF16`） |
| 元素范围固定且无重尾离群（如已归一化到 `[-1,1]`） | `SCALAR_U8`（4× 相对 f32，1 字节/元素）或 `SCALAR_U16`（2×）；按数据实际范围设置 `MIN/MAX`，注意范围外会被截断 |
| 存储是主要瓶颈，可接受有损近似 | `PQ`：`BITS=8` 精度更好，`BITS=4` 更省；`SUBSPACES` 取能整除 `dim` 的 8/16（如 2560 维常用 16），每 token 可压到 16 B 级别 |
| 高维、希望比 PQ 更低的残差误差 | `IVFPQ`（多 4 字节粗中心 id），配合 `NORMS=TRUE` 降低方向量化误差；`COARSE_CENTROIDS` 不要超过可获得的训练样本量 |
| 首块分布未知 / 会分阶段灌入多批不同分布数据 | 优先无训练的 `F16`/`BF16`/`SCALAR_*`，或保证首块有代表性样本后再用 `PQ`/`IVFPQ` |

补充：

- `NORMS=TRUE` 适合 MaxSim/余弦方向敏感的场景（尤其是原始向量范数差异大时）：它把方向与长度分开，仅多 2 字节/token。
- `TRAIN_TOKENS` 默认 65536，但实际会受内存上限约束：`dim=256` 时约 65536 token，`dim=2560` 时约 6553 token。增大 `TRAIN_TOKENS` 提高码本代表性，但训练时间与内存上升。
- 紧凑 codec 是本仓库新增的列存储扩展；只有 `RAW` 是参考版兼容的物理布局。

### 5.2 是否需要索引、与索引如何搭配

`MULTIVECTOR` 列的存储 codec 与 ANN 索引是**独立的两层**：

- 列 codec 决定磁盘上的 token 编码方式；
- 索引（`CREATE INDEX … USING PLAID / EMVB / SMVE`）是另一份索引结构，建索引与查询时从列**解码**得到向量（对 `PQ`/`IVFPQ` 列就是近似 `f32`）。

因此“`PQ`/`IVFPQ` 列 + PLAID 索引”是可行的组合：列负责省存储，PLAID 负责缩小候选集，最后的结果由列数据精确重排。但要注意两点：

1. **两层量化误差叠加**：索引在近似向量上建/查，最终重排也从近似向量解码，因此总误差高于“`RAW`/`F16` 列 + PLAID”。精度敏感时给列用 `BITS=8`、更多 `SUBSPACES`、`NORMS=TRUE`，或列直接用 `F16`/`SCALAR_U16`。
2. **CPU 成本**：建索引、写入增量、每次精确重排都要解码列；`PQ`/`IVFPQ` 解码虽比 `RAW` 读的字节少，但仍有码本查表开销。重排候选多时应控制候选池大小（见 Gather 选项）。

索引种类速查（DDL）：

```sql
CREATE INDEX idx_plaid ON docs (emb) USING PLAID WITH (nbits = 4, n_centroids = 0);
CREATE INDEX idx_emvb  ON docs (emb) USING EMVB  WITH (pq_subspace_num = 8, pq_subspace_bits = 8);
CREATE INDEX idx_smve  ON docs (emb) USING SMVE  WITH (width = 2048, topk = 8);
```

- 索引 DDL 默认值：PLAID `nbits=4`（非 ColBERTSaR 模式时仅接受 2 或 4）、`n_centroids=0` 表示自动、`colbertsar_mode=false`；EMVB `pq_subspace_num=1`、`pq_subspace_bits=8`；SMVE `width=2048`、`topk=8`。
- 没有显式索引时，多向量查询走 EMVB 路径/精确列扫描；PLAID 在数据量不足阈值时也会回退到 tail 精确评分。
- 如果只是把 `MULTIVECTOR` 列当**重排原料**（先用全文/稀疏/标量过滤，再用 `FUSION('match_tensor', …)` 对候选重排），则不必在列上建 ANN 索引；紧凑列存储带来的收益（IO 小）可以直接体现在重排读取上。若要先做多向量召回，再考虑 PLAID/EMVB/SMVE。

### 5.3 组合速查

| 场景 | 推荐列 codec | 推荐索引/查询 |
|---|---|---|
| 小规模、精度优先、需要和参考版兼容 | `RAW` | 无索引或 EMVB，`MATCH TENSOR` 默认参数 |
| 大规模视觉/多向量召回，存储敏感 | `IVFPQ`（`NORMS=TRUE`、`BITS=8`）或 `PQ` | PLAID（`nbits=4`），查询开 `plaid_gather=true` |
| 大规模但要求高保真重排 | `F16` / `SCALAR_U16` | PLAID 或先过滤 + `FUSION('match_tensor', 'budget_rerank=true')` |
| 以文本/标量检索为主，多向量只做 rerank | `PQ`/`IVFPQ`（省 IO）或 `F16` | 不建多向量索引；`FUSION('match_tensor', …)` 预算重排 |
| 分阶段灌入且首块样本不可控 | `F16`/`BF16`/`SCALAR_U8` | 同上；避免首批只有 1 行就训练 PQ/IVFPQ 码本 |

---

## 6. 检索语法：`SEARCH MATCH TENSOR`

```sql
SELECT id, ROUND(SCORE(), 4)
FROM docs
SEARCH MATCH TENSOR (
    emb,
    [[0.21, -0.17, 0.33, 0.09]],
    'float',
    'maxsim',
    'topn=10'
);
```

第 5 个参数是分号分隔的选项串。除通用选项（`topn`、`threshold`、`filter`、`emvb_threshold_first/final` 等）外，PLAID 相关选项如下。

### 6.1 PLAID 基础选项

| 选项 | 默认值 | 说明 |
|---|---|---|
| `plaid_n_ivf_probe` | `8`（Gather 模式下未显式指定时 `32`） | 每个查询探测的 IVF 中心数（必须 `> 0`） |
| `plaid_centroid_score_threshold` | `-0.1` | 中心分数阈值；阈值会把探测集清空时会回退到最近中心 |
| `plaid_n_doc_to_score` | `topn * 100` | 粗打分文档预算；小于 `topn` 的值被忽略并保留默认 |
| `plaid_n_full_scores` | `topn * 10` | 残差全打分候选数；需满足 `topn <= v <= n_doc_to_score`，否则保留默认 |
| `plaid_gather` | `false` | rust_engine 扩展：`true`/`1` 启用 Gather 粗打分 |
| `plaid_gather_pool` | `0`（自动） | Gather 交给精确重排的候选池大小；`0` 时为 `topn * 25` 截断到 `[500, 2000]` 且不超过 `n_doc_to_score`，并至少为 `topn` |
| `plaid_gather_alpha` | `0`（关闭） | Gather 相对粗分数剪枝：`score >= s_k - abs(s_k) * alpha`，`k = topn`；仅 `>= 0` 的值生效 |

说明：

- 默认关闭 Gather 时行为与 C++ 参考版一致；`plaid_gather*` 是 rust_engine 扩展选项。
- Gather 不做 per-doc 的 `approximate_score` 遍历，而是对每个查询 token 选 top `n_ivf_probe` 中心，沿着这些中心的 posting list 累加文档的粗分数（每个查询 token 取该文档在其探测中心上的最佳相似度，再跨 query token 求和），过滤 bitmask（删除/谓词过滤）在 posting 遍历内完成。
- 在 executor 查询中始终有列的 `ExactScorer`：Gather 只返回按粗分数排序的 top `pool` 候选，随后从列数据精确重排并按 `topn` 截断；`residual_rerank` 仅在无精确评分回调的纯索引调用中启用。
- 典型用法：大 `n_centroids` 下希望降低近似打分开销、同时保住 topn 召回时开启：

```sql
SELECT id, ROUND(SCORE(), 4)
FROM pgt
SEARCH MATCH TENSOR (
    t,
    [[0.21, -0.17, 0.33, 0.09]],
    'float',
    'maxsim',
    'topn=10;plaid_gather=true;plaid_n_ivf_probe=64;plaid_gather_pool=500'
);
```

---

## 7. `FUSION('match_tensor', …)` 与预算重排

用于把**上游检索阶段的候选行**（`MATCH TEXT`、`MATCH SPARSE`、或另一阶段）按某一 `TENSOR`/`MULTIVECTOR` 列重新打分排序，而不是重新做召回。

```sql
SELECT title, ROUND(SCORE(), 4)
FROM tf
SEARCH MATCH TEXT ('body', 'off', 'topn=100'),
       FUSION('match_tensor',
       'column_name=t;
        search_tensor=[[10.0, 0.0]];
        tensor_data_type=float;
        match_method=MaxSim;
        topn=2;
        budget_rerank=true;
        alpha=0.2;
        beta=32;
        k_candidates=0');
```

### 7.1 语法与规则

| 参数 | 默认值 | 说明 |
|---|---|---|
| `column_name` | 必填 | 必须是 `TENSOR` 或 `MULTIVECTOR` 列 |
| `search_tensor` | 必填 | 查询张量文本；维度须与列维度匹配 |
| `tensor_data_type` | `float` | 查询元素类型 |
| `match_method` | `MaxSim` | 只接受 `MaxSim` / `max_sim`（大小写不敏感），其他值报错；HTTP/PG 调用可省略 |
| `topn` | `10` | 输出行数（必须 `> 0`，否则回落默认） |
| `budget_rerank` | `false` | `true`/`1` 启用预算重排；`false`/`0` 关闭 |
| `alpha` | `0.2`（启用预算路径时） | 相对粗分数阈值，`<= 0` 关闭该剪枝 |
| `beta` | `max(topn, 32)` | 连续 `beta` 个候选未进入 topn 堆即早停；`0` 关闭早停 |
| `k_candidates` | `0`（不截断） | 按粗分数排序后硬截断候选池（`> 0` 时生效） |

行为要点：

- `FUSION('match_tensor', ...)` 只能作为**非首个** fusion 阶段（前面必须已有匹配阶段产生候选行；C++ parity）。候选按 row id 去重，保留首次出现那行的分数与列值。
- 多向量列/`TENSOR` 列的值从列数据读取；只使用上游候选的**行 id 集合**，不继承上游分数（上游分数被重算的 MaxSim 覆盖到 `SCORE()`）。
- `budget_rerank=false`：对所有去重候选精确打分（走 block 批量读取的 `tensor_scores`，避免逐行读），按得分降序、row id 升序取 `topn`。
- `budget_rerank=true`：先按上游粗分数降序排序 → 若 `k_candidates > 0` 截断 → `alpha` 剪枝 → 按 `beta` 早停精确重排；输出分数是重排后的精确分数。`alpha` 的参考分数是粗排序后的第 `topn` 名（`topn.min(len)-1` 索引）粗分数；L2/Hamming 等“越小越好”的子分数在上游用负数/取反表示，使粗排序始终按“越大越好”。
- 精确打分按批（最多 128 个候选，`topn+beta` 截断到 `[16,128]`）读取，早停按批内逐候选检查；`beta=0` 或候选数 `<= topn` 时退化为全量精确打分后取 `topn`。

典型用途：

- 全文/稀疏先召回 100–1000 行，再用多向量列重排：`FUSION('match_tensor', '…;budget_rerank=true;topn=10')`，用 `alpha`/`beta`/`k_candidates` 控制精确打分预算。
- 多路召回链：`MATCH TEXT …, FUSION('rrf', 'topn=50'), FUSION('match_tensor', 'column_name=t;search_tensor=…;topn=10')`；但**非首个 fusion 阶段只允许 `match_tensor`**，之后不能再接 `rrf`/`weighted_sum` 等（会被拒绝）。

---

## 8. 已知限制与运维注意

- **codebook 与列 DDL 绑定**：移动/备份表目录时必须同时保留 `multivector_col_{id}.codebook`；缺文件时已有非空 PQ/IVFPQ slot 的 block 无法解码并会报错（NULL 与空 tensor 行除外）。修改列 codec 参数不会自动改已有 codebook，必须重建数据。
- **不自动重训**：见 §2.2 / §3.2；`PQ`/`IVFPQ` 的精度由首次编码时该 block 的样本决定，无法在线修正。
- **逐行写入重写 block 的漂移与成本**：见 §3.2；大量单行事务还会反复解码/编码整块（最多 8192 行），建议批量写入。
- **紧凑 codec 的兼容性**：`RAW` 与参考版布局兼容；其他 codec 写入的列数据是 rust_engine 的紧凑存储，不应期望 C++ 参考版直接读取。
- **PLAID 内存上限**：`INFINITY_PLAID_MAX_BYTES` 默认 512 MiB；超限时未入索引的行留在精确评分 tail，查询结果仍完整但延迟会受 tail 大小影响。
