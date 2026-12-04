# RAGFlow C++ RAG tokenizer：上游 PR 台账

RAGFlow 的 C++ rag tokenizer（`internal/binding/cpp/`，2026-07-03 的
`1880e65e9 Go: refactor` 之前位于 `internal/cpp/`）是 Infinity 的
`src/common/analyzer/` 与 `rust_engine/crates/analyzer/` 的上游。本文件记录
**该目录在 `upstream/main` 上的全部提交**，以及每条改动在 Infinity 两侧的
落地状态，用于回答"哪些上游修复还没同步过来"。

- 采集口径：`git log --format='%h|%ad|%s' --date=short upstream/main -- internal/cpp internal/binding/cpp`
- 采集时间：2026-12-04（`upstream/main` = `d72305f86`）
- 范围：共 **31** 个提交。只碰 `thinc_ner.cpp`/`thinc_parser.cpp`
  （NER，不属于分词）与只改构建脚本的提交也列在表内，但状态标为「不适用」。
- 状态列的三个取值：
  - **已同步**：Infinity 侧有等价改动（给出位置）。
  - **未同步**：Infinity 侧仍是被修复前的形态。
  - **不适用**：改动不涉及分词行为，或对应模块 Infinity 没有。
- 提交哈希以 RAGFlow 仓库为准，`#NNNNN` 是该提交的 PR 号。

阅读顺序：§2 是缺口清单，**§5 是据此得出的移植计划**（P1–P10），
两者用同一套编号互相引用。

## 表 1：2026 年 10 月以后的提交（近期改动，按时间倒序）

| # | 提交 | 日期 | 作者 | PR / 标题 | 改了什么（只列 tokenizer 相关） | Infinity 现状 |
|---:|---|---|---|---|---|---|
| 1 | `3a604b888` | 2026-12-02 | Thuat Nguyen | #23057 fix(tokenizer): keep accented Latin letters inside words | 对齐 Infinity #3575：`regex_split_pattern_` 加入带变音符的拉丁字母区间；新增 `LATIN_UPPER/LATIN_LOWER` 表与 `ToLowerLatin`/`ToLowerUTF8` 折叠；抽出 `StemWord`，非 ASCII 词不走 WordNet/Snowball；`SetLanguage` 遇到无 stemmer 的语言时**重置为英文默认**（原先保留上一个调用者的语言） | **部分 / 有意不做**。拉丁字母与 `regex_split_pattern_` 已在 `07c5af63f` 同步；`SetLanguage` 的"重置为英文"与 `StemWord` 的英文短路：短路已随 P1 落地（commit `7c85e9f6e`/`a6f138497`），但"重置"**有意不同步**——Python 参照不重置，照搬会偏离 Gate A 真值（见 §5.0-A） |
| 2 | `2c15dfcda` | 2026-11-26 | Yingfeng | #22697 Feat: RAGFlow desktop | 为 Windows 加 `StripLongPathPrefix`/`JoinPath`，去掉 `\\?\` 前缀并按平台拼分隔符；`wordnet_lemmatizer.h` 补 include | **不适用**。Infinity 用 `std::filesystem` 拼接，无 Windows 目标 |
| 3 | `f1ce9e28e` | 2026-11-25 | Martin Civáň | #21255 test(tokenizer): cover tokens longer than 12 KB and a truncated UTF-8 tail | 新增 `test_long_tokens`：20000 字节单 token、6000 组 `ŠÔ`、以 `0xC3` 结尾的截断 UTF-8 | **已同步**（测试）。C++ `test_large_token_tokenize` 现覆盖 20000 字节 ASCII、6000 组 `ŠÔ`、以及 6 种截断 UTF-8（`test_truncated_utf8_tail_does_not_crash`）；Rust `test_large_token_tokenize` 同形，FFI 用例拒绝非 UTF-8。commit `0e2a1b715`、`d05d4e7ab`（C++）、`cc72dde42`（Rust）；ASan 下通过 |
| 4 | `d3f0cb924` | 2026-11-19 | Yingfeng | #22554 fix: reduce memory overhead for bpe tokenizer | 新增 `spm_unigram.{h,cpp}`（Darts 双数组实现的 SentencePiece Unigram Viterbi）与 5 个 C API；`internal/tokenizer/spm.go` 改为调用它，省 ~90MB | **不适用**。这是给 embedding 限长用的另一套 tokenizer（XLM-R 词表），Infinity 两个引擎都没有 |
| 5 | `655b9d0ee` | 2026-11-16 | Yingfeng | #22408 fix build on macos arm64 | `CMakeLists.txt` 找 Homebrew 前缀；`build.sh` 丢弃失效工具链环境变量 | **不适用**（构建脚本） |
| 6 | `58c78b9aa` | 2026-11-06 | buua436 | #22070 fix: harden native analyzer conversions and JSON output | `StrQ2B` 换成 `FullWidthToHalfWidth`（严格 UTF-8 校验、截断序列不越界读）；`ToLower(out,limit)` 加空指针/0 上限检查；OpenCC 加载失败改为抛异常；`openccxx` 去掉 `config_file` 成员 | **已同步**（`StrQ2B` 部分）。三字节分支加 `i + 2 < input.size()`、二字节加 `i + 1`，commit `77a3f3e08`；`ToLower` 的边界 Infinity 本就更严格（先夹 `out_limit-1` 再退回 UTF-8 边界），无需改。OpenCC 失败处理**有意相反**：Infinity 在 `b53d40ce3` 里改成回退原文而不是抛出 |
| 7 | `1ed2737ff` | 2026-10-29 | buua436 | #21583 fix: isolate analyzer and benchmark worker state | 拷贝构造每个实例独占一个 `OpenCC`（`unique_ptr`），因为 OpenCC 有可变转换缓冲 | **不适用（路线不同）**。`b53d40ce3` 的"共享 converter + 可重入 OpenCC"是 Infinity 的选择；注意该修复后来被 `e02e0d7e3` 整段回退，那是本仓库的独立回归，见 §5.5 |
| 8 | `f9ff41ebd` | 2026-10-28 | CCLUCKY | #21436 fix(tokenizer): let the SSE2 loops in ToLower run | `ToLowerString` 的 SSE2 循环条件 `p > sse2_end` 改成 `p < sse2_end`（原条件使循环一次都不执行） | **已同步**。`string_utils.h:71`、`:98` 的 `p > sse2_end` 已改 `p <`，两个重载都改。commit `a6774ade2`；改前改后输出逐字节一致 |
| 9 | `f7de7669a` | 2026-10-28 | CCLUCKY | #21433 fix(tokenizer): fold Cyrillic before stemming so Russian keywords match | 新增 `ToLowerCyrillic`/`ToLowerUTF8`；`Tokenize` 与 `TokenizeWithPosition` 里索引侧的低改写为 UTF-8 感知 | **已同步**。`ToLowerCyrillic` + `LowerLatinLetters` 的西里尔分支、`StemWord`（英文非 ASCII 短路）、去掉 `Tokenize`/`TokenizeWithPosition` 的 `pattern1_` 闸门。commit `7c85e9f6e`（C++）、`a6f138497`（Rust）；`rag-russian` 下四种俄语形态同命中，两侧一致 |
| 10 | `752dc0215` | 2026-10-28 | buua436 | #21568 fix: prevent concurrent state crashes | `wordnet_lemmatizer` 的 `.at()` 全改 `find()`（缺 `.exc` 文件时不再抛）；C API 全部包 `try/catch` | **已同步**。`exceptions_[pos]={}` 前移到 `is_open()` 之前，3 处 `.at()` 改 `find()`。commit `80a7e2ae7`（+ `17f184ba0` 的 `test_missing_exception_file_does_not_throw`，撤销修复后该用例以 `unordered_map::at` 失败，双重验证过） |
| 11 | `56582a992` | 2026-10-28 | buua436 | #21558 fix: harden SMTP, SQL, and tokenizer boundaries | `ToLower(out,limit)` 先 `std::min(len, out_limit-1)` 再 `memcpy`；4 处调用点先 `lowercase_string_buffer_.resize(term.size()+1)`；SSE2 条件同样改 `<` | **已同步**。`string_utils.h:55-60` 先把 `len` 夹到 `out_limit-1` 再退回 UTF-8 边界，比 ragflow 的 `std::min` 更保守；SSE2 条件同 P6（commit `a6774ade2`）。`common_analyzer_impl.cpp:70` 另有 `len_ < 1024` 兜底 |
| 12 | `0ee758067` | 2026-10-15 | Martin Civáň | #19013 Add Slovak & Czech language dataset support | `SetLanguage` 对 `slovak`/`czech` 置 `fold_diacritics_=true`、关词干/词形；新增 `DIACRITICS_FOLD_TABLE`（U+00C0–U+017F）与 `FoldDiacritics`；`InitStemmer` 重置三个标志 | **已同步**。对应 Infinity `eca726625`（#3436），`rag_analyzer_impl.cpp:819-825` 与 `:1005` 的 `DIACRITICS_FOLD_TABLE` 等价；Rust `rag.rs:1347` |
| 13 | `6ce25fbd6` | 2026-10-12 | Anupam Mediratta | #20803 fix: add buffer-length check in text.c (CWE-120) | `parse_entry` 在写 NUL 前保证 `value_i < value_count`，否则扩容 | **已同步（形态不同）**。`third_party/opencc/dictionary/text.c:84` 的 `realloc` 前没有 ragflow 那段显式 guard，但循环体 `:60` 已有 `value_i >= value_count` 扩容，`value_i == value_count` 在循环结束时不可能出现——需要真跑一遍 2 的幂次值才能确认，见 §3 |

## 表 2：2026 年 9 月及更早（历史，含 Infinity → RAGFlow 的反向同步）

| # | 提交 | 日期 | 作者 | PR / 标题 | 改了什么 | Infinity 现状 |
|---:|---|---|---|---|---|---|
| 14 | `44b726c00` | 2026-09-23 | qinling0210 | #20083 align with PR3503 in Infinity | `PCRE2GlobalReplaceWithPosition` 首次匹配后对未变 subject 用 `PCRE2_NO_UTF_CHECK`，避免逐匹配重验 UTF-8 的二次复杂度 | **已同步**。`rag_analyzer_impl.cpp:1853-1878` 的 `subject_validated`/`at_character_boundary` 与之一致 |
| 15 | `4ec5bdd24` | 2026-09-20 | buua436 | #19935 fix: release reused stemmer environments | `Stemmer::Init` 语言不变时直接返回、切换语言前 `DeInit`；新增 `language_` 成员 | **已同步**。`language_` 成员 + 幂等 `Init` + 先 `DeInit`，commit `74fb9c00c`；`test_stemmer_reuses_its_env`（`f35aad1a8`）覆盖 1000 次重复 `Init`、语言切换与拒绝非法语言，撤销修复后该用例 core dump |
| 16 | `0189ca370` | 2026-07-21 | qinling0210 | #17102 Port PR14140 and PR16881 to GO | 引入 `SNOWBALL_LANGUAGE_MAP`、`SetLanguage`；`NLTKWordTokenizer` 单例由 `unique_ptr`+`call_once` 改函数内 `static` | **已同步**（部分）。`SNOWBALL_LANGUAGE_MAP` 在 `rag_analyzer_impl.cpp:54`；`NLTKWordTokenizer::GetInstance` 已是函数内静态 |
| 17 | `bd7a3bb87` | 2026-07-14 | Lynn | #16867 Fix: align go provider apis with python apis | 建 trie 时 POS 查不到（如 `eng`）则 `pos_idx = 0`，否则负值被 Darts 拒绝 | **已同步（方案 2）**。两侧都改成 `Encode` 后 `value < 0` 报错并列出 tag/index/word，不再交给 Darts 的 `negative value` / Rust 的 `assert!`。commit `3c3772853`、`1919a8db2`（C++）、`751b690f9`（Rust） |
| 18 | `0aa2993d5` | 2026-07-10 | Jin Hai | #16813 Go: format code | 纯格式化 | **不适用** |
| 19 | `1880e65e9` | 2026-07-03 | Jin Hai | #16602 Go: refactor | `internal/cpp` 整体移到 `internal/binding/cpp`，内容不变 | **不适用**（路径变更） |
| 20 | `6648fe415` | 2026-07-01 | Yingfeng | #16512 Fix g++ 11 incompatibility | `thinc_ner.cpp`/`thinc_parser.cpp` 的 g++11 兼容 | **不适用**（NER） |
| 21 | `5af361ed6` | 2026-06-30 | Yingfeng | #16456 Add spacy based ner ... | 新增 `thinc_ner`/`thinc_parser`（+1263 行） | **不适用**（NER） |
| 22 | `195bfffb5` | 2026-06-27 | Zhichang Yu | #16407 fix(security): CodeQL 93 alerts | `re2/onepass.cc` 一处越界 | **不适用**。Infinity 用系统 `find_package(re2)`，不 vendor 该文件 |
| 23 | `fad82fd1c` | 2026-06-16 | Jin Hai | #16058 Go: fix register user | `Load()` 的返回值从 `-1` 细化到 `-1..-4` 并补 `printf` | **不适用**。Infinity 返回 `Status`，语义更细 |
| 24 | `c960dc2a4` | 2026-06-08 | qinling0210 | #15583 Refine POST /api/v1/datasets/search | `POSTable::Load` 补 `table_size_ = pos_vec_.size()` | **未同步（同一缺陷仍在）**。`darts_trie_impl.cpp:27` 的 `Load` 没设置 `table_size_`，而 `:52` 的 `GetPOS` 用它做边界判断，`table_size_` 恒为 0 → `GetPOS` 永远返回 `""` |
| 25 | `9d3723495` | 2026-05-21 | sapienza yoan | #15009 make build.sh work on macOS arm64 | macOS 下 `-Isimde`、显式 `<sstream>`、`Join` 的 `size_t→int` 显式转换 | **未同步（部分）**。`rag_analyzer_impl.cpp:252` 的 `Join` 仍隐式 `tokens.size()` → `int`，在 libc++/C++23 严格重载下会有歧义；Infinity 只有 Linux 目标 |
| 26 | `f17a66d4f` | 2026-05-19 | OrbisAI Security | #13970 opencc fgets / sprintf 越界（CWE-120） | `text.c` 去掉 `static`、检测行截断并丢弃、`config_reader.c` 的 `sprintf` 改带长度校验 | **已同步（`config_reader` 部分）**。`static char buff` 改栈上、`sprintf` 改 `snprintf`，commit `782da37c8`；`text.c` 的同类问题属 TEXT 字典死路径（当前配置只走 `.ocd`），未动，见 §5.1-P5 |
| 27 | `ac542da50` | 2026-03-23 | qinling0210 | #13735 Fix tokenizer in cpp | 对齐 Infinity #3330：先小写再 lemmatize（原先先 lemma 再小写）；`lowercase_string_buffer_` 成为成员 | **已同步**。`rag_analyzer_impl.cpp:1967` 先 `LowercaseTerm` 再 `Lemmatize` |
| 28 | `73bc9b91d` | 2026-03-16 | Yingfeng | #13637 Limit max recursion depth for rag analyzer | `DFS` 加 `depth` 参数与 `MAX_DFS_DEPTH = 10`，超限时把剩余串作为一个 token 收尾 | **已同步**。`rag_analyzer_impl.cpp:1171`、`:1185`；Rust `rag.rs:1077` |
| 29 | `52bcd98d2` | 2026-03-09 | Jin Hai | #13470 Add scheduled tasks | `Makefile` 一行 | **不适用** |
| 30 | `c732a1c8e` | 2026-03-09 | Jin Hai | #13469 Refactor the go_binding to binding | `Makefile` 路径 | **不适用** |
| 31 | `70e9743ef` | 2026-03-04 | Jin Hai | #13240 RAGFlow go API server | 首次引入 `internal/cpp`（含 `rag_analyzer`、`opencc`、`re2`、`stemmer`、`darts`） | **不适用**（起点） |

## 2 未同步项汇总（按影响排序）

只列 **未同步 / 部分** 且影响分词结果或内存安全的条目。优先级按"能否改变分词结果或
造成内存错误"判定，不按提交大小。

| 优先级 | 提交 | 影响 | Infinity 位置 |
|---|---|---|---|
| **已落地** | （全部 P1–P10） | **§5 的计划已实施完毕并逐条提交**。验证：C++ Debug `RAGAnalyzerTest.*`+`AnalyzerPoolTest.*` 43/43；**C++ ASan（`-DENABLE_SANITIZER_ADDRESS=ON`）`RAGAnalyzerTest.*` 34/34 + `AnalyzerPoolTest.*` 7/7，零 AddressSanitizer 报告**；Rust `analyzer` 93/93、`analyzer-ffi` 12/12；Gate A `208 file(s), 0 failed`；P1 经 `rag-russian` 端到端验证（C++ 与 Rust 对四种俄语形态均命中同一组行）。commit 见下方各行的"Infinity commit"列。 | — |
| 高 | `f7de7669a` #21433 | 非 ASCII 词不折叠也不 stem：`ДОГОВОР` / `ДОГОВОРАМИ` / `договор` 落成三个不同 posting。**已决定按 ragflow 的期望修**（整行 Unicode 小写 + 去掉 `Tokenize` 路径上的 `pattern1_` 闸门），代价是法语/德语/西语等语言的带变音符词也会被 stem，详见 §5.1-P1 | `rag_analyzer_impl.cpp:1969`、`:2133` 两处闸门；Rust `rag.rs:700` 的 `normalize_token` |
| 高 | `58c78b9aa` #22070 的 `StrQ2B` 部分 | 输入以截断的 3 字节序列结尾时，`input[i+2]` 读到字符串末尾之后一格。已用 ASan 复现（见 §5.0-B） | `rag_analyzer_impl.cpp:951` 的三字节分支 |
| 中/低 | `f17a66d4f` #13970 | 拆两半：`config_reader.c` 的 `static char buff` 在多线程加载下会被并发写（**中，始终可达**）；`text.c` 的行截断与 `sprintf`（**低，当前配置只走 `.ocd`，TEXT 路径不可达**，且 `sprintf` 的缓冲本已精确分配，不溢出）。详见 §5.1-P5 | `config_reader.c:173`、`:188`；`dictionary/text.c:98` |
| 中 | `bd7a3bb87` #16867 | 未知 POS tag 上 C++ 与 Rust 失败方式不同：C++ 的 `Encode(freq, -1)` 得负数，Darts 抛异常（已复现，见 §5.0-D）；Rust 是 `assert!` 直接 panic。两侧都不可读。**已决定方案 2：改为明确的错误**，详见 §5.1-P4 | `rag_analyzer_impl.cpp:888`；`rag.rs:1117` 的 `build_trie` |
| 低 | `752dc0215` #21568 | `.at()` 会抛 `std::out_of_range`，但**当前不可达**（`LoadLemmas` 先要求四个 `index.*`；`MORPHOLOGICAL_SUBSTITUTIONS` 在 `Load()` 里填满 5 个 key；且 `Lemmatize` 只查 `NOUN`）。只在将来给 `Lemmatize` 传非 `NOUN` 时才会踩到。约 5 行改动，顺手消除 | `wordnet_lemmatizer_impl.cpp:112`、`:133`、`:147`、`:176` |
| 低 | `f9ff41ebd` #21436 | SSE2 循环条件写反（`p > sse2_end`），循环从不执行；两处都要改（三参数 `ToLower` 与 `ToLowerString`）。修复后输出已实测逐字节不变，纯性能 | `string_utils.h:71`、`:98` |
| 低 | `4ec5bdd24` #19935 | 每次 `Init` 都 `new StemFunc` 且不释放旧 env | `stemmer_impl.cpp:87` |
| 低 | `9d3723495` #15009 | `Join` 的 `size_t→int` 隐式收窄。**Infinity 不适用**：只用 libstdc++，实测 g++ 16 / C++23 编译通过；建议不做，见 §5.1-P8 | `rag_analyzer_impl.cpp:252` |
| 低 | `f1ce9e28e` #21255 | 无 12KB+ 单 token / 截断 UTF-8 的回归测试。Infinity 的 `LowercaseTerm` **已**处理超长词（`large_term`），所以这条是固定既有性质 + 给 P1 换实现兜底，见 §5.1-P9 | `src/unit_test/common/analyzer/rag_analyzer_ut.cpp` |
| — | `3a604b888` #23057 的 `SetLanguage` 部分 | **不应同步**：ragflow 让它"重置为英文默认"，而 Python 参照实现不重置（`dutch` 之后 `chinese` 仍把 `huizen` 切成 `huiz`）。照搬会偏离 Gate A 的真值，详见 §5.0-A | `rag_analyzer_impl.cpp:837` |
| — | `c960dc2a4` #15583 | **不是缺陷**：`GetPOS` 全仓库零调用（`Tag()` 在 C++ 侧根本不存在），`table_size_` 恒为 0 无后果；且 shipped `huqie.txt` 的 555,627 条记录里没有一条 tag 不在 `pos-id.def` 中。要么补全要么删，见 §5.1-P10 | `darts_trie_impl.cpp:27`、`:51` |
| — | （非 ragflow PR） | **回归，另立项**：`b53d40ce3` 的 opencc 重入修复被 `e02e0d7e3` 整段回退，`AnalyzerPool::cache_` 也失去锁——并发索引时 `GetAnalyzer` 可导致 use-after-free。详见 §5.5 | `analyzer_pool.cppm:46-50`、`third_party/opencc/` |

## 3 待确认项

- `6ce25fbd6` #20803「已同步（形态不同）」这一条只做了静态推导：
  `parse_entry` 的循环体在 `value_i >= value_count` 时扩容，因此循环正常结束时
  `value_i <= value_count`；当且仅当一行恰好有 `2^k × 1024` 个值时
  `value_i == value_count`，此时 `entry_i->value[value_i] = NULL` 写越界一格。
  Infinity 的 `text.c` 是否真会读到这种行，取决于 `resource/` 下 opencc 字典的
  内容，需要跑一次 ASan 或写一个构造字典的用例才能确认。

## 4 复现命令

```bash
# 全量提交（含已合并与未合并分支）
git -C ~/github.com/infiniflow/ragflow3 log \
  --format='%h|%ad|%an|%s' --date=short upstream/main \
  -- internal/cpp internal/binding/cpp

# 单条改动的完整 diff
git -C ~/github.com/infiniflow/ragflow3 show <hash>

# 是否已进入 upstream/main
git -C ~/github.com/infiniflow/ragflow3 merge-base --is-ancestor <hash> upstream/main
```

未合并进 `upstream/main` 的分支提交（`f0034b4a1`、`e000e7b8b`、`a89d402d4`、
`086a3f22d`、`ddd1c8124`、`ada619168`，以及 `683234a03` 的删库提交）是
`f1ce9e28e`、`58c78b9aa`、`f9ff41ebd`、`f7de7669a`、`56582a992` 的 PR 内
展开版本，内容以表 1 的合并提交为准，因此不单列。

## 5 移植计划：把未同步项落到 C++ 与 Rust 两侧

目标：把 §2 里标为"高 / 中"的**行为**差异，以及 4 条低影响项，同步到
`src/common/analyzer/` 与 `rust_engine/crates/analyzer/`，并让 `bd7a3bb87` 涉及的
POS 编码在两侧一致。

任务共 10 条（P1–P10），其中真正改分词结果的是 **P1（非 ASCII 词折叠与 stem）**
与 **P4（POS 编码）**；其余是内存安全、健壮性、性能与测试覆盖。§2 里另外两条
（`3a604b888` 的 `SetLanguage`、`c960dc2a4` 的 `table_size_`）判定为**不应按
上游做法同步**，理由见 §5.0 与 P10。

**P1 的取舍已知会偏离 Gate A 的真值**：P1 选择 ragflow 的语义
（非 ASCII 词也 stem），而 Gate A 的真值来自 Python（不 stem 非 ASCII 词）。
两者的差异落在 Gate A 覆盖不到的位置：`tokenizer_input.txt` 里没有西里尔字符；
`enwiki_99.csv`（`highlight.slt` 用它跑 `rag-coarse`）虽有 16 个带变音符的
拉丁字母，但英文的 `StemWord` 对含非 ASCII 字节的词直接返回，实测那 98 个词
在 P1 前后**逐词相同**。所以 Gate A 仍会全绿，但 P1 之后的 C++/Rust 与
Python 参照在法语、德语、西语、俄语上**不再逐词一致**。这是本次明确接受的代价。

范围之外（本计划不做）：

- `d3f0cb924` 的 SPM/Unigram BPE —— Infinity 没有这套 tokenizer。
- `2c15dfcda` 的 Windows 路径处理 —— Infinity 只发 Linux。
- 任何 `3a604b888` 中"把 `SetLanguage` 重置为英文"的语义（理由见 §5.0-A）。
- `e02e0d7e3` 回退掉的 opencc 重入修复 —— 是本仓库自己的回归，
  不属于"同步上游"，见 §5.5。

### 5.0 先把五条前提钉住

这五条都是本次核对里**实测**出来的，会直接决定任务是否成立，写在最前面。

**A. `SetLanguage` 不要照抄 ragflow 的"重置"语义。**
ragflow 的 `3a604b888` 把 `if (stem_lang != UNKNOWN) InitStemmer(...)` 改成
`InitStemmer(stem_lang != UNKNOWN ? stem_lang : STEM_LANG_ENGLISH)`，理由是
"分析器是池化的，别继承上一个调用者的语言"。但 Python 参照实现**不重置**：

```text
$ RagTokenizer(); set_language('dutch'); tokenize('huizen')  -> huiz
$ RagTokenizer(); set_language('dutch'); set_language('chinese'); tokenize('huizen') -> huiz
```

`set_language` 的 `else` 分支只写日志。Gate A 的真值是 Python，照搬 ragflow
会让 C++ 与 Rust 同时偏离真值。**结论：保持现状，不列为任务。** 真正的池化污染
风险在别处（§5.5 的 prototype 拷贝），单独处理。

**B. `StrQ2B` 的越界是真的，但只在 3 字节分支。**
把 `rag_analyzer_impl.cpp:951` 的函数体原样抄出来，输入 `std::string(64,'a')`
尾字节改成 `0xE4` 再 `shrink_to_fit()`，ASan 报 `heap-buffer-overflow
READ of size 1 ... 0 bytes after 65-byte region`。前面已核实
`std::string::operator[](size())` 本身是合法的（返回 NUL），所以 `i+1 == size()`
安全，**只有 `i+2 == size()+1` 越界**。也就是说 2 字节分支不用改，3 字节分支要加
`i + 2 < input.size()`。

**C. 4 字节序列不会被"吃掉"成乱码。**
`StrQ2B` 的 `else` 分支走 `output += c; i += 1`，四字节逐字节透传，长度不变
（实测 `U+10400`、`U+1D400` 进出都是 4 字节）。所以这里不需要按码点重写，
只需要补边界检查。ragflow 的 `FullWidthToHalfWidth` 顺带做了严格 UTF-8 校验，
但那是为了**拒绝**非法输入；Infinity 的策略是透传，补边界即可，不引入拒绝。

**C2. Python 与 ragflow 对西里尔词的期望不一致；本计划选择 ragflow。**

先记一处分歧：ragflow 的 `ToLowerUTF8` 只折叠 ASCII、拉丁扩展与西里尔，
**不折叠希腊**——实测 `ΣΟΦΟΣ` 进出一致。P1 按 ragflow 实现，不自行扩大范围。
Python `tokenize('ДОГОВОР')` → `договор`（只小写），
`tokenize('договорами')` → `договорами`（**不 stem**，因为 `_normalize_token`
的闸门是 `[a-zA-Z_-]+$`）；ragflow `f7de7669a` 的 Go 测试则要求
`ДОГОВОРАМИ / Договора / договорами` 都归到 stem `договор`。

两者无法同时满足。**已决定取 ragflow 那一侧**，代价是这张表上所有带变音符
的语言都会改结果（`café`→`caf`、`schön`→`schon`、`canción`→`cancion`）。
P1 因此包含两步：整行 Unicode 小写 **+** 去掉 `Tokenize` 路径上的
`pattern1_` 闸门。英文因为 ragflow 的 `StemWord` 有非 ASCII 短路，不受影响。
详见 P1。

这条与 Gate A 的关系要说清：Gate A 的真值来自 Python，但
`tokenizer_input.txt` 里西里尔/希腊字符数为 **0**，带变音符的拉丁词只有
5 个（且都在被 `\W+` 切开的位置），所以这处"偏离 Python"不会被 Gate A 检出。
P1 的验收因此不能只依赖 Gate A，必须自己写输入。

**D. `bd7a3bb87` 的两侧不是"差一个常数"，而是两侧都会失败。**
用 `Encode(-12, -1)` 得 `-8388596`，喂给 `third_party/darts/darts.h` 的
`build()`：

```text
THROW: darts.h:992: exception: failed to insert key: negative value
```

Rust 的 `darts_build.rs:225` 同样 `assert!(value >= 0)`。所以真正的缺陷是：
**只要 `huqie.txt` 里出现一条 `pos-id.def` 里没有的 tag，C++ 建 trie 就抛异常
→ `Load()` 返回 `InvalidAnalyzerFile`，Rust 则直接 panic。** ragflow 的修法是
`pos_idx < 0 → 0`，把这条记录降级成"无 POS"。附带核实：shipped `huqie.txt` 的
555,627 条记录里，tag 不在 `pos-id.def` 中的有 **0** 条，`resource/rag/huqie.trie`
也是随仓库发布的——所以这条路径只在**自建词表**（`add_user_dict` 之类）时才触发，
属于"用户输入能打挂加载"的健壮性问题，不是当前数据上的错误结果。

### 5.1 任务清单

编号沿用 §5.x，便于 commit message 引用。每项都给出两侧位置与验收方式。
"两侧"指 C++ 与 Rust 都要改；只有一侧标注时另一侧已合规。

#### P1 — 非 ASCII 词折叠与 stem（`f7de7669a` #21433）

**已决定：按 ragflow `f7de7669a` 的语义做，不按 Python 的现状。**

这条要同时改两件事，缺一件都达不到 ragflow 的期望：

1. **整行做 Unicode 小写**（Python 的 `strQ2B(...).lower()` 那一步）；
2. **去掉 `pattern1_` 这个 `[a-zA-Z_-]+` 闸门**，让非 ASCII 词也进
   lemmatize/stem。这是关键——只做第 1 步的话，`договорами` 还是只小写、
   不 stem，`ДОГОВОРАМИ / Договора / договорами` 仍归不到同一个 posting。

ragflow 的 `Tokenize` / `TokenizeWithPosition`（`upstream/main` 的
`internal/binding/cpp/rag_analyzer.cpp:1897`、`:2036`）里**没有**这道闸门：
它对每个 NLTK 词直接 `ToLowerUTF8` → `StemWord`，只靠 `use_lemmatizer_` /
`use_stemmer_` 两个开关控制。而 `EnglishNormalize`（`:1516`）与
`EnglishNormalizeWithPosition`（`:2353`）**保留了** `pattern1_`——
它在 Infinity 侧对应的是 `rag_analyzer_impl.cpp:1578` 与 `:2476`，
`Tokenize` / `TokenizeWithPosition` 对应的是 `:1969` 与 `:2133`。
**只有后两处要去掉闸门。**

##### 与 ragflow 的差异：`StemWord` 的英文短路要照抄

ragflow 在 `3a604b888` 里把四处重复代码抽成 `StemWord`，其中有一条
**只对英文生效**的短路：

```cpp
if (use_lemmatizer_) {
    // English only. WordNet and the English stemmer know ASCII words: on
    // others, the stemmer's y -> i step would turn Vietnamese "ngày" (day)
    // into "ngài" (sir).
    if (std::any_of(word.begin(), word.end(), [](unsigned char c) { return c >= 0x80; })) {
        return word;
    }
    lemma = wordnet_lemma_->Lemmatize(word);
}
```

照抄这条很关键：**默认分析器是英文**，有了它，英文库里混着的 `café`、
`naïve` 会原样保留（短路在 `ToLowerUTF8` 之后触发，所以只影响 stem/lemma，
不影响大小写折叠）。实测对照（左列是 Infinity 当前，右列是照 ragflow
`StemWord` 实现）：

| 语言 | 输入 | 当前 | 按 ragflow |
|---|---|---|---|
| english | `café`、`naïve`、`résumé` | `café`、`naïve`、`résumé` | **相同**（非 ASCII 短路） |
| english | `running` | `run` | `run` |
| french | `café` / `garçon` | `café` / `garçon` | `caf` / `garçon` |
| german | `schön` / `straße` | `schön` / `straße` | `schon` / `strass` |
| spanish | `canción` / `niño` | `canción` / `niño` | `cancion` / `niñ` |
| dutch | `huizen` / `café` | `huiz` / `café` | `huiz` / `caf` |
| russian | `договорами` / `Москва` | `договорами` / `москва` | `договор` / `москв` |
| slovak | `škola` | `skola`（整行折叠） | `skola`（同当前，`use_stemmer_=false`） |

三类输入需要特别注意：

- **英文的 `CAFÉ`**：`ToLowerUTF8` 先把 ASCII 大写折掉，`café` 里的 `é` 已在
  拉丁表内、折成 `é`（本身即小写）后仍是非 ASCII 字节，所以 `StemWord`
  走进短路返回 `café`。也就是说**大写拉丁字母仍然会被小写**，
  只有"含非 ASCII 字节的词不做 lemma/stem"这一点变了。这条与当前行为
  一致（当前因为是 `pattern1_` 不匹配而原样保留），不会引入回归。
- **希腊字母不折叠**：ragflow 的 `ToLowerUTF8` 没有希腊表（实测 `ΣΟΦΟΣ`
  原样返回），所以 `ΣΟΦΟΣ` 与 `σοφος` 在 P1 之后仍是两个 token。这看起来
  不完美，但**照抄上游**比自创一套更可控；要改就单独提，不混在 P1 里。
- **Slovak/Czech 不变**：ragflow 的 `fold_diacritics_` 仍做整行折叠
  （`1814`、`1898`），`use_stemmer_` 仍是 `false`，`škola` → `skola`，
  与 Infinity 当前一致。**这一条不属于 P1 的改动范围。**

##### 具体改法（两侧对称）

ragflow 在 `upstream/main` 上的实际形状（已核对）：`StemWord` 被四处调用，
但 `pattern1_` 只留在 `EnglishNormalize` 与 `EnglishNormalizeWithPosition`。
改动要对齐这个形状，**只动两处闸门**。

- **C++**：
  1. 在 `rag_analyzer_impl.cpp` 的 `EnglishNormalize`（`:1576`）之前抽出
     `std::string RAGAnalyzer::StemWord(const std::string &word) const`，
     逐字照抄 ragflow 的实现（含英文非 ASCII 短路），声明加到
     `rag_analyzer.cppm:140` 附近。
  2. `Tokenize`（`:1963-1990`）与 `TokenizeWithPosition`（`:2125-2160`）：
     - `LowercaseTerm(...)` 换成新的 UTF-8 感知小写（见第 4 点）；
     - **删掉** `if (!re2::RE2::FullMatch(lowercase_term, pattern1_))`
       这个分支，直接 `res.push_back(StemWord(lowercase_term))`。
  3. `EnglishNormalize`（`:1576-1600`）与
     `EnglishNormalizeWithPosition`（`:2468-2499`）：**只**把
     "lemmatize + stem" 换成 `StemWord`，`FullMatch(..., pattern1_)` 保留。
  4. 新增 `ToLowerUTF8` 到 `string_utils.h`，内容 = 现有 `LowerLatinLetters`
     （`rag_analyzer_impl.cpp:99-134` 的两张表）+ ASCII A-Z + 西里尔
     U+0400–U+04FF，**不含希腊**（ragflow 也没有），且**只折"小写后 UTF-8
     字节长度不变"的码点**（`TokenizeWithPosition` 的字节映射依赖这一点）。
     `İ`(U+0130, 2→3)、`ẞ`(U+1E9E, 3→2) 跳过。
     与两参数 `ToLower(char*, len)` 不同，它必须**不截断**。
     实现可**直接照搬** `upstream/main` 的 `string_utils.h` 那份
     （`ToLowerLatin` + `ToLowerCyrillic` + `ToLowerUTF8`），
     已实测其行为：拉丁扩展与西里尔折叠、希腊与全角不折叠。
- **Rust**：
  1. `rag.rs:700` 的 `normalize_token` 改成等价 `StemWord`：`use_lemmatizer`
     且含非 ASCII 字节 → 原样返回；否则 lemma → stem；`stem_algorithm` 为
     `None` 就不 stem。
  2. `rag.rs:276-287`（`tokenize`）与 `:445-450`
     （`tokenize_with_position_composed`）的 `for_each_nltk_word` 闭包
     不用改结构（闸门在 `normalize_token` 内部被去掉）。
  3. `rag.rs:685` 的 `english_normalize` **保留** `is_ascii_word` 判断
     （对应 C++ 保留 gate 的那两处）。
  4. 新增 `to_lower_utf8(input: &str) -> String`，与 `lowercase_latin_letter`
     （`rag.rs:1594`）同处；在 `opencc.convert` 之后、`split_by_lang` 之前调用
     （`rag.rs:276`、`:400`）。
- **必须保留"超长词不截断"**：`LowercaseTerm` 的 `large_term` 兜底是
  `f1ce9e28e` #21255 修的 12KB 缓冲问题（见 P9）。换成 `ToLowerUTF8` 时
  要么继续走 `large_term`，要么让新函数按 `term.size()` 分配，
  **不能**退回固定 12KB 缓冲。

##### 验收

- `ДОГОВОРАМИ / Договора / договорами / договор` **四者产出相同**，
  且等于 Snowball Russian 对 `договор` 的结果（已实测 `договор`）。
  ragflow 的 Go 测试用的就是这组词。
- `canción` → `cancion`；`schön` → `schon`；`café`（法语）→ `caf`。
- `ΣΟΦΟΣ` **保持原样**（ragflow 不折叠希腊）：验收断言"与 ragflow 一致"，
  不要断言成 `σοφος`。
- **英文回归**：`café`、`naïve`、`résumé`、`running` 的产出与改动前
  完全相同（非 ASCII 短路）；`CAFÉ` 仍为 `café`（`ToLowerUTF8` 折 ASCII
  大写后，`é` 仍是非 ASCII 字节，短路生效）。这是本项最容易引入回归的
  地方，必须单测。
- `škola`（slovak）仍为 `skola`。
- Gate A 全量必须重跑：1754/1754 + 129/129 + 1560/1560。这一项改变索引
  内容，若 `.slt` 里没有这类词则应当仍是满分；若出现差异，逐条确认是
  "变为正确"而不是回归。
- 跨引擎：`pytest python/restart_test -k cross_engine` 必须通过。

##### 落地顺序

1. 先做 C++（真值来源），用 `test_main` 的 analyzer 用例跑通；
2. 再改 Rust，用同一组输入做对照；
3. 最后跑 Gate A + 跨引擎。

这一项**单独一个 commit**，不与任何安全修复混在一起：它是本计划里唯一
会改变索引内容的改动，混进去会让 Gate A 的 diff 无法归因。

#### P2 — `StrQ2B` 的 3 字节分支边界（`58c78b9aa`）

- **C++**：`rag_analyzer_impl.cpp:951` 的三字节分支加
  `i + 2 < input.size()`；不满足则走 `else` 的逐字节透传。
- **Rust**：`rag.rs:1364` 的 `str_q2b` 按 `char` 迭代，本身无越界
  （`str_q2b_with_position` 同理）。Rust 的 `&str` 天然合法 UTF-8，
  真正需要的是**在 FFI 边界**拒绝非 UTF-8，这一点已经做了
  （`RAGAnalyzer_Tokenize` 检查 `from_utf8`）。故 Rust 侧只需加单测记录
  "非法输入在 FFI 被拒"，不改实现。
- **验收**：C++ 单测用 §5.0-B 的复现输入（64 字节 + 尾部 `0xE4`，即
  **三字节首字节在最后**，不是 `0xC3`），在 ASan 下跑 `test_main`。
  Rust 侧单测确认 `RAGAnalyzer_Tokenize` 对非 UTF-8 返回 null 并设错误。

#### P3 — WordNet 缺文件与 `.at()`（`752dc0215` #21568）

- **C++**：`wordnet_lemmatizer_impl.cpp`
  - `:112` 的 `exceptions_[pos_abbrev] = {}` 移到 `if (!file.is_open()) continue;`
    **之前**，让缺文件的 POS 也有空 map；
  - `:133`、`:147` 的 `MORPHOLOGICAL_SUBSTITUTIONS.at(pos)` 改 `find`；
  - `:176` 的 `exceptions_.at(pos)` 改 `find`。
  - `LoadLemmas` 保持严格（缺 `index.*` 仍报错）——这是**必需**资源，
    与 `.exc`（可选）不同。
- **Rust**：`rag.rs:1006` 的 `noun_exceptions` 缺文件时为空 map，
  已经等价；`:1025` 用 `get`，不会 panic。**无需改动**，加一条单测固定该行为即可。
- **验收**：C++ 单测：临时复制一份 `wordnet/`，删掉 `verb.exc`，
  `RAGAnalyzer::Load()` 仍成功，且 `wordnet_lemma_->Lemmatize("running")`
  仍返回 `run`（走 `NOUN`，不受 `verb.exc` 缺失影响）。

##### 这一项的实际影响比 ragflow 标题小

ragflow 的提交说"缺 `.exc` 时 `.at()` 会抛"，但在 Infinity 里这条路径
**当前不可达**，理由是三点（都已核实）：

1. `LoadLemmas()` 要求四个 `index.{adj,adv,noun,verb}` 全部存在，
   缺任何一个就在 `Load()` 阶段返回 `InvalidAnalyzerFile`——
   根本走不到 `LoadExceptions()`。而 `resource/wordnet/` 四个 `index.*`
   与四个 `.exc` 都是随仓库发布的。
2. `Morphy()` 是 **private**，唯一调用者是 `Lemmatize()`。
3. `Lemmatize(form)` 在 `pos` 为空时只查 `NOUN`（`wordnet_lemmatizer_impl.cpp:201`），
   而所有调用点（`rag_analyzer_impl.cpp:1584/1975/2139/2482`）都不传 `pos`。
   实测模拟：`adj/adv/noun` 有 map、`verb` 没有时，`at("n")` 正常、
   `at("v")` 才抛。

所以这一项**不是"现在会崩"，而是"公开 API `Lemmatize(form, pos)` 传非
`NOUN` 时会崩"**。仍然建议修——它是 5 行改动、消除一个潜在雷，
但优先级应从"中"降为"低"，也不需要 ASan 那样的验证强度。
真正的收益是：将来若有人给 `Lemmatize` 传 `"v"`，不会得到
`std::out_of_range` 穿透到语句层。

#### P4 — POS 编码在两侧一致（`bd7a3bb87` #16867）

**已决定：采用方案 2——不改编码，改成明确的错误。**

按 §5.0-D，真正的缺陷是"未知 tag 会让建 trie 失败"：C++ 把
`Encode(freq, -1)` 得到的负数交给 Darts，`Darts::DawgBuilder::insert` 抛
`failed to insert key: negative value`；Rust 的 `darts_build.rs:225` 是
`assert!(value >= 0)`，直接 panic。两侧的失败方式不同，且都不可读。

方案 2 的内容：

- **C++**（`rag_analyzer_impl.cpp:887-895` 的建 trie 循环）：
  ```cpp
  i32 pos_idx = pos_table_->GetPOSIndex(results[2]);
  int value = Encode(freq, pos_idx);
  if (value < 0) {
      throw std::runtime_error("unknown POS tag '" + results[2] +
                               "' (index " + std::to_string(pos_idx) +
                               ") for dictionary entry '" + results[0] + "'");
  }
  ```
- **Rust**（`rag.rs:1115-1118` 的 `build_trie`）：
  ```rust
  let pos = pos_tags.iter().position(|tag| tag == fields[2]).map_or(-1, |i| i as i32);
  let value = encode(freq, pos);
  if value < 0 {
      return Err(format!(
          "unknown POS tag '{}' (index {pos}) for dictionary entry '{}'",
          fields[2], fields[0]
      ));
  }
  ```
  同时删掉现在那句注释「An unknown tag keeps the reference's -1」——
  它描述的是被本次修掉的行为。

##### 判据用"编码后为负"，不要只判 `pos_idx < 0`

`Encode` 把 pos 放在 bits 24-31，而 bit 31 同时是符号位，所以**只有 7 位可用**：
index ≤ 127 时结果为正，index ≥ 128 时即便 tag 全部存在也会变负。实测：

| pos_idx | `Encode(-12, idx)` | 正数？ |
|---|---|---|
| 0 / 55 / 127 | 8388620 / 931135500 / 2139095052 | 是 |
| 128 | -2139095028 | 否 |
| 255 | —— | 否 |

shipped `pos-id.def` 有 56 个 tag（index 0–55），远低于 128，所以当前数据安全；
但用户自建 `pos-id.def` 超过 128 条会踩到同一处。判 `value < 0` 一次覆盖
两种情况（未知 tag → `pos_idx = -1`；表过大 → index ≥ 128），不必再单独
查表长度，也就不需要 `POSTable` 暴露 size（那会牵扯 P10）。

##### 两个实现陷阱

**陷阱 1：错误信息会被 catch 吞掉。**
C++ 的 `catch (const std::exception &e)` 现在返回固定串：

```cpp
} catch (const std::exception &e) {
    return Status::InvalidAnalyzerFile("Failed to load RAGAnalyzer analyzer");
}
```

`e` 绑定了却没用，`e.what()` 被丢弃。Rust 侧同理：
`rag.rs:198` 的 `.map_err(failed("Failed to load RAGAnalyzer analyzer"))?`
会把 `build_trie` 返回的字符串替换成固定串。**两处都要改成带上原因**，
否则验收要求的"从错误里读到 `zzz`"必然失败。

**陷阱 2：两侧检查资源的顺序不同，测试要分别构造。**
C++ 的 `Load()` 是"dict → pos-id → 建 trie → wordnet → opencc"，
所以只放 `rag/huqie.txt` + `rag/pos-id.def`（无 `huqie.trie`）就能走到建
trie 并触发本错误。Rust 的 `load()` 是**先把四个必需资源全部检查完**
（`rag/huqie.txt`、`rag/pos-id.def`、`wordnet`、`opencc`）再建 trie，
所以同样的最小目录会先报 `MissingFile`。Rust 侧的等价做法有两条：

- 直接测 `build_trie(&temp_root)`——它是 `pub(crate)`，同 crate 的测试
  模块可以调用，且只需 `rag/{huqie.txt,pos-id.def}`；
- 再补一个 `RAGAnalyzer::load` 级别的用例，资源目录用 `cp -a resource`
  复制后再覆盖 `rag/huqie.txt`、删掉 `rag/huqie.trie`，
  断言 `Err(RagError::Load { why, .. })` 且 `why` 含 `zzz`。

##### 验收

两侧各一条，输入相同：临时 `huqie.txt` 含一行 `测试 3 zzz`（`zzz` 不在
`pos-id.def`），且**不放 `huqie.trie`**（两侧都只在缺 trie 时才会去建）。

- C++：`RAGAnalyzer::Load()` 返回 `!ok()`，`status.message()`
  （`status.cppm:452`，返回 `const char *`）里能读到 `zzz`；
- Rust：`build_trie()` 返回 `Err`，字符串里能读到 `zzz`；
  `RAGAnalyzer::load()` 返回 `Err(RagError::Load { why, .. })`，`why` 同上。
- **不允许**的中间态：C++ 返回 Status 错误而 Rust panic，或反过来——
  这正是 §5.0-D 里两侧现状的差异，修完必须消失。
- 反向用例：同一临时目录，把 `pos-id.def` 补上 `zzz` 后，两侧都应**加载
  成功**，且 Rust 的 `tag("测试")` 为 `Some("zzz")`。这条防的是"校验写成
  一律拒绝"。
- 既有用例 `test_rag_trie_rebuild_matches_the_shipped_file`
  （`core.rs:2119`）必须仍通过——shipped 数据没有未知 tag，改动后
  重建的字节应与 `resource/rag/huqie.trie` 完全一致。

##### 与 P10 的关系

方案 2 只读 `GetPOSIndex`，**不需要** `POSTable` 暴露表大小，所以
P10（`GetPOS`/`table_size_` 那段死代码）仍可独立决定删或补。
若 P10 选择"补 `table_size_`"，也不要把它当成本项的判据——
本项的判据是编码后是否为正。

#### P5 — opencc 字典行截断与路径拼接（`f17a66d4f` #13970）

##### 先分清可达性：`text.c` 在当前配置下是死路径

`resource/opencc/zht2zhs.ini` 里两个 dict 都是 `OCD`：

```ini
dict0 = OCD trad_to_simp_phrases.ocd
dict0 = OCD trad_to_simp_characters.ocd
```

`dictionary_open`（`third_party/opencc/dictionary/abstract.c:29`）按类型分派，
`TEXT` 才走 `dictionary_text_open`。所以 **`text.c` 的两个缺陷
（`static char buff`、行截断）在当前 shipped 数据上不会触发**——
真正跑的是 `datrie.c`。

这不代表不用修（用户可以在自建 `.ini` 里写 `TEXT`，`config_reader.c:88`
明确支持），但优先级应从"中"降到"低"，且**不能**用"ASan 跑现有测试"
当验证——那条路径根本不执行。

`config_reader.c` 的两个问题（`sprintf`、`static char buff`）则**始终可达**，
因为它在解析 `.ini` 时就会跑，与字典类型无关。这一半保持"中"。

##### 改法

- **C++（`third_party/opencc`）**：
  - `config_reader.c:173-174` 的 `sprintf` 改 `snprintf`。**注意**：
    这里的缓冲本来就是按 `strlen(filename)+strlen(home_path)+2` 精确分配的，
    `sprintf` 不会越界——ragflow 的提交说明把它描述成溢出，是误报。
    改成 `snprintf` 只是防未来改动，**不是修 bug**。
  - `config_reader.c:188` 的 `static char buff[BUFFER_SIZE]` 改栈上
    （两个线程可并发加载配置）。这是**真问题**：`Load()` 在
    `AnalyzerPool` 的多线程路径上会被调用。
  - `dictionary/text.c:98` 的 `static char buff` 同样改栈上；
    `fgets` 循环加截断检测。**两条都属于"TEXT 字典"路径**，
    按上面的可达性分析，属于低优先级、可选。
- **Rust**：`opencc.rs` 自己解析 `.ocd` 二进制，不走这条 C 路径；
  但 `OpenCcDict::parse` 已经用 `bytes.get(..)` 做了越界检查。**无需改动**，
  加一条"字典被截断时返回 Err"的单测。
- **验收**：
  - `config_reader.c` 部分：ASan 下跑现有 analyzer 测试即可覆盖（它始终执行）。
  - `text.c` 部分：需要**自己构造**一个含 `TEXT` 字典的 `.ini` + 超长行字典，
    才能跑到。若决定不做这一半，在文档里写明"TEXT 字典路径已知未加固"，
    不要留一个"看起来修了"的假象。

#### P6 — SSE2 循环条件（`f9ff41ebd` #21436）

- **C++**：`string_utils.h` 里有**两处**同样的反向条件，都要改：
  - `:71`（三参数 `ToLower(data, len, out, out_limit)`）
  - `:98`（`ToLowerString`）
  两处都是 `for (; p > sse2_end; ...)`。`p` 从 `begin` 出发，
  `sse2_end >= begin`，所以条件首次即假、循环一次不跑。
  （二参数 `ToLower(char*, len)` 用的是 `while (len >= 16)`，**没有**这个问题。）
- **Rust**：无 SIMD 路径，不涉及。
- **验收**：
  - **先证等价**：已实测把 `p > sse2_end` 改成 `p < sse2_end` 后，
    `ToLower` 对 `""`、`"A"`、`"ABC"`、`"Hello World XYZ"`、
    31 个 `A`、`aBcD…z012345` 六种输入的输出**逐字节相同**。
    `_mm_maskmoveu_si128` 只对落在 `A..Z` 的字节生效，与标量尾巴的
    语义一致，所以这条纯粹是"让旧优化真正跑起来"。
  - 改前改后各跑一次 `test_tokenize_consistency_with_python` 与
    `test_latin_lowercase_table`，结果必须逐字节相同。
  - 微基准：`ToLowerString` 处理 1KB ASCII 的耗时。**不预设门限**——
    `ToLowerString` 只被 `RAGAnalyzer::Key` 调用，而 `Key` 在分词热路径上
    每次 `Get`/`HasKeysWithPrefix` 都会构造一个 `std::string`，真正的开销
    在分配上，SIMD 省下的那点未必可观。若测出来没有变化，就如实记录
    "修了但性能无感"，不要为了"证明有效"去改基准口径。

#### P7 — Stemmer env 复用（`4ec5bdd24` #19935）

- **C++**：`stemmer_impl.cpp:87` 照 ragflow 的写法：加 `language_` 成员，
  `Init` 语言不变直接返回、变化先 `DeInit`。
- **Rust**：`core.rs:293` 的 `snowball()` 用 `OnceLock` 每算法建一次，
  已经复用。**无需改动**。

##### 泄漏的实际触发条件

`Stemmer::Init` 每次 `new StemFunc` 并覆盖 `stem_function_`，
旧的那块（连同它的 `SN_env`）不释放。调用点确认为三处：

- `rag_analyzer_impl.cpp:783`、`:789`——构造函数与拷贝构造，**各一次**；
- `rag_analyzer_impl.cpp:838`——`SetLanguage` 走到 `InitStemmer`；
- `analyzer_pool_impl.cpp:320`——某个 Analyzer 变体的初始化。

所以"反复泄漏"只在**同一实例上多次 `SetLanguage`** 时发生。
而 `AnalyzerPool::GetAnalyzer` 每次新建一份拷贝（拷贝构造只 `Init` 一次），
`SetLanguage` 通常只被调用一次，因此**生产路径上的泄漏量是每实例一次**，
量很小。这一项真实的收益是"语言切换时先 `DeInit`，不残留旧 env"，
而不是"防止无限增长"——后者只有在有人反复切换语言时才成立。

优先级按此判断：**低**（§2 的表格里已标低），改动 10 行左右，
值得做但不阻塞任何事。

- **验收**：C++ 单测：同一个 `Stemmer` 上
  - `Init(DUTCH)` 后 `Stem("huizen") == "huiz"`；
  - 再 `Init(ENGLISH)` 后 `Stem("huizen") == "huizen"`（不残留 Dutch env）；
  - 循环 `Init(DUTCH)` 1000 次，用 ASan 的 leak detector
    或 `/proc/self/statm` 确认 RSS 不增长。

#### P8 — `Join` 的窄化（`9d3723495` #15009）

- **C++**：`rag_analyzer_impl.cpp:252` 的 `Join(tokens, start, tokens.size(), delim)`
  改 `static_cast<int>(tokens.size())`。
- **Rust**：无对应实现。
- **验收**：仅编译通过即可；不改行为。

##### 这一项在 Infinity 上不是问题，可做可不做

ragflow 的提交理由是"libc++ 在 C++23 下拒绝 `size_t → int` 的隐式收窄"。
但 Infinity：

- 只面向 Linux，用 clang + **libstdc++**（`CMakeLists.txt` 里没有
  `-stdlib=libc++`，也没有 Apple 分支）；
- 实测 g++ 16 / `-std=c++23` 下这段代码**编译通过**（重载决议选中
  4 参数版本，`size_t` 隐式转 `int` 不报错）。

所以这条在当前的构建矩阵里不会触发。**决定：不做**，只在有人加 macOS
构建时再处理。若坚持做，改动本身无害（一处显式转换），
但要如实标注为"预防性"，不要写成"修了一个缺陷"。

顺带记一条真正的隐患：`tokens.size()` 若超过 `INT_MAX` 会截断成负数，
`Join` 的循环 `for (i = start; i < end; ++i)` 会直接不执行，返回空串。
这在分词场景不可达（单个文档的词数远小于 2^31），但与 libc++ 的
编译错误无关，属于另一个问题。

#### P9 — 长 token / 截断 UTF-8 回归测试（`f1ce9e28e` #21255）

- **C++**：在 `src/unit_test/common/analyzer/rag_analyzer_ut.cpp` 加
  `test_long_tokens`，照 ragflow 的三个用例（20000 字节 ASCII、6000 组 `ŠÔ`、
  以 `0xC3` 结尾）。前两个断言输出，第三个只断言"不崩"。
- **Rust**：在 `crates/analyzer/src/core.rs` 的 tests 里加等价用例。
  注意 Rust 的 `RAGAnalyzer::tokenize` 收 `&str`，截断输入要在 FFI 层构造。
- **验收**：C++ 侧在 ASan 下跑（这是该用例的主要价值）；Rust 侧普通
  `cargo test -p analyzer` 即可。

##### 这条用例真正的价值：给 P1 兜底

Infinity 当前的 `LowercaseTerm` **已经**处理了超长词：超过
`term_string_buffer_limit_`（`4096*3 = 12288`）时改用 `large_term`，
并按 `term.size()+1` 分配。所以 P9 本身**不是修 bug**，而是：

1. 把这个既有性质固定下来，防止将来有人把它改回定长缓冲；
2. **给 P1 兜底**——P1 要把 `LowercaseTerm` 换成 `ToLowerUTF8`，
   换实现时最容易丢的就是"不截断"这个性质。先有 P9 的用例，
   才能证明 P1 没退回到 ragflow 那种 12KB 截断。

因此 §5.2 的依赖图把 P9 排在 P1 之前。第三个用例（以 `0xC3` 结尾）
同时是 P2 的姊妹用例：它与 P2 的单测一起覆盖"截断的 UTF-8 输入"
这条线上两个不同的读越界点（P2 在 `StrQ2B` 的三字节分支，P9 在
小写函数的尾部）。

#### P10 — 删掉或补全 `POSTable::GetPOS`（§2 里"不是缺陷"的那条）

- 现状：`GetPOS` 零调用，`table_size_` 从不赋值，`Tag()` 在 C++ 侧不存在
  （Rust 有 `tag()` 并暴露给 FFI）。这是一段死代码，且带着一个假的边界检查。
- **选择**：要么删掉 `GetPOS`/`table_size_`（C++ 侧不需要），要么补齐
  `table_size_ = pos_vec_.size()`。**已按"删"实施**——Rust 的 `tag()` 用的是
  `pos_table.get(idx)`，不需要这张表。`GetPOS`、`table_size_` 及其在
  `darts_trie_impl.cpp` 的定义已移除，`src/` 下不再有调用点。
- **验收**：删除后 `cargo test --workspace` 与 `test_main` 全绿即可。
  若决定保留，必须同时补 `table_size_` 赋值，否则这个"防御性检查"是假的。

### 5.2 依赖与顺序

```text
P2 (StrQ2B 边界)  ──┐
P5 (opencc 边界)  ──┼─→ 先做，都属于"输入能打挂进程"，且都要 ASan 验证
P9 (回归测试)     ──┘

P1 (非 ASCII 词折叠 + stem) ──→ 会改变分词结果，必须单独一个 commit，
                                前后各跑一次 Gate A；且 P1 依赖 P9 的
                                长 token 用例（小写函数换实现时防截断回归）

P3 (WordNet)  ─┐
P7 (Stemmer)  ─┼─→ 互不依赖，可并行
P8 (Join)     ─┘

P4 (POS 编码) ──→ 已定方案 2（明确报错），不依赖其他项；但要先改掉
                  两侧吞掉 e.what()/why 的 catch，否则验收无从检查

P10 (死代码)  ──→ 独立，最后做
```

P1 单独成 commit 的理由：它是唯一会改变索引内容的改动，混在安全修复里会让
Gate A 的 diff 无法归因。

P1 与 P9 的顺序：**先做 P9**。P1 要把 `LowercaseTerm` 换成 UTF-8 感知的
小写函数，而 `LowercaseTerm` 的 `large_term` 兜底正是为了防超长词被截断
（`f1ce9e28e` #21255）。先有 P9 的用例，才能证明换实现后没退回去。

### 5.3 验证矩阵

| 级别 | 命令 | 覆盖 |
|---|---|---|
| 单文件 | `cargo test -p analyzer --lib` | Rust 侧全部分词用例 |
| 单文件 | `./cmake-build-debug/src/test_main --gtest_filter='RAGAnalyzerTest.*'` | C++ 侧分词用例（`src/unit_test/common/analyzer/rag_analyzer_ut.cpp` 现有 31 个 TEST） |
| ASan | 用 `cmake -DENABLE_SANITIZER_ADDRESS=ON` 另建目录，在其中跑 `test_main --gtest_filter='RAGAnalyzerTest.*'` | P2、P5、P9 |
| 一致性 | 新增的"未知 POS tag"用例：两侧各一条，外加反向用例（补上 tag 后都能加载） | P4 |
| 字节稳定 | `test_rag_trie_rebuild_matches_the_shipped_file`（`core.rs:2119`） | P4（shipped 数据无未知 tag，重建字节必须不变） |
| 行为门禁 | `rust_engine/scripts/run_gate_a.sh` | P1（注意：Gate A 覆盖不到非 ASCII 词，见下） |
| 跨引擎 | `pytest python/restart_test -k cross_engine` | P1 改完后 C++/Rust 写出的索引仍互通 |

P1 完成后必须跑**跨引擎**那一档：非 ASCII 折叠若两侧实现不同，
Rust 建索引、C++ 查询会得到不同 posting。

**Gate A 对 P1 只是必要条件，不是充分条件。** 实测
`python/infinity_sdk/infinity/tokenizer_input.txt` 的 71 行里，西里尔字符数为
**0**，带变音符的拉丁词只有 5 个且都在被 `\W+` 切开的位置；
`rag_tokenizer.py -f` 的输出里也没有任何 ASCII 大写字母。

`test/sql/dql/fulltext/highlight.slt` 走 `rag-coarse`（`enwiki_99.csv` 有 16 个
带变音符的拉丁字母、98 个词），但**英文**的 `StemWord` 对这些词直接返回，
逐词实测与 P1 前相同——所以它也不构成覆盖。P1 改的是 Gate A 看不到的地方，
它全绿并不能说明 P1 对，P1 自己的单测才是判据。

### 5.4 不建议做的事

- **不要**把 ragflow 的 `FullWidthToHalfWidth` 整体搬过来替换 `StrQ2B`。
  它拒绝非法 UTF-8，而 Infinity 的选择是透传；整体替换会改变现有行为，
  且 `BuildPositionMapping` 的映射链依赖"输出与输入等长"这个前提，
  一旦开始丢弃字节，位置映射要一起重写。
- **不要**为了 P1 直接调用 `std::towlower`。它依赖 `LC_CTYPE` 这个进程级
  locale，在服务里既不稳定也会跨线程互相影响。照现状用编译期表/`unicode`
  属性判断，与已有的 `LATIN_UPPER` 表同一种做法。
- **不要**在 P1 里顺手改 `EnglishNormalize` 的 `pattern1_`。
  ragflow 在 `Tokenize`/`TokenizeWithPosition` 去掉了闸门，但
  `EnglishNormalize`/`EnglishNormalizeWithPosition` **保留了**。两边不一致
  是上游的现状，照抄即可；在 Infinity 单方面扩大范围会让 C++ 与 Rust 的
  `EnglishNormalize` 行为同时偏离参照，且没有收益。
- **不要**顺手把 `rag_analyzer_impl.cpp` 的 4 处 `LowercaseTerm` 调用点合并。
  它们分别处理 `EnglishNormalize`、`Tokenize`、`TokenizeWithPosition`、
  `EnglishNormalizeWithPosition`，`large_term` 的作用域不同，
  合并会把栈上临时对象变成成员，引入新的并发问题。
- **不要**在 P1 里改 `Slovak`/`Czech` 的折叠路径。它们是整行 `FoldDiacritics`
  之后 `use_stemmer_ = false`，与 P1 无关；P1 的整行小写要放在
  `FoldDiacritics` **之后**，否则会把折叠出来的 ASCII 大写又绕回去。

### 5.5 顺带核实：池化污染的真实位置

`3a604b888` 担心"池化继承上一个调用者的语言"，但真正的问题是
**AnalyserPool 的 prototype 拷贝**：

- C++ `analyzer_pool_impl.cpp:183` 每个请求 `make_unique<RAGAnalyzer>(*prototype)`
  后调 `SetLanguage(segment)`。`RAGAnalyzer` 的拷贝构造
  （`rag_analyzer_impl.cpp:786`）调 `InitStemmer(STEM_LANG_ENGLISH)`，
  所以**每个新拷贝都从英文开始**，不会继承前一个。这一层是干净的。
- 但 `AnalyzerPool::cache_` 是进程级 `FlatHashMap`，**没有锁**
  （`analyzer_pool.cppm` 里 `cache_mtx_` 在 `e02e0d7e3` 被删掉了）。
  `GetAnalyzer` 从多个索引 worker 并发调用时，两个线程可能同时
  `cache_[RAG] == nullptr` 然后各自 `Load()`，第二次 `cache_[RAG] = ...`
  会析构第一个 prototype，而已经发出去的拷贝持有它的裸指针
  `trie_`/`pos_table_`/`wordnet_lemma_`/`opencc_` → use-after-free。

这是 `b53d40ce3`（#3554）修过、又被 `e02e0d7e3`（#3546）**整段回退**的同一个
问题：`b53d40ce3` 加了 `cache_mtx_`、把 opencc 的 `spseg_buffer` 与
`dictionary_text` 的 `word_buff` 改成 per-call、`errnum` 改
`OPENCC_THREAD_LOCAL`，并加了 `opencc_thread_safety_ut.cpp`；`e02e0d7e3`
把这些全部变回 `9fded40e3` 的样子（逐文件 diff 确认：`text.c`、`converter.c`、
`opencc.c`、`dictionary_group.c`、`config_reader.c`、`utils.h` 全部相同，
测试文件删除）。

Rust 侧不受影响：`core.rs:119` 的 prototype 在 `Mutex` 里，
`rag.rs` 的 `OpenCcConverter` 是 `&self` + 局部 `Vec`，无共享 scratch。

**结论：这是一个独立于 ragflow PR 的回归，严重程度高于本计划里多数条目**
（并发索引时 use-after-free / SIGSEGV），建议单独立项，不混在分词同步里。
如果要确认，最小验证是：两个线程同时 `AnalyzerPool::instance().GetAnalyzer("rag")`
并对返回的 analyzer 调 `Analyze`，在 TSan 下跑。

### 5.5.1 升级影响：已有全文索引需要重建

P1 改变了分词输出，**旧索引里存的词与新代码查的词可能不同**。一个已经用
旧分析器建好的全文索引，升级后不会自动重建：目录里只记录了 analyzer
**名字**，没有版本号，引擎只在名字变化时才重建。

具体受影响的 token 形态（两边都测过）：

- 带数字的词：`abc123s` → `abc123`、`win10s` → `win10`、`covid19s` →
  `covid19`、`utf8s` → `utf8`、`a1s` → `a1`。去掉闸门后这些词会进
  Snowball 词干器，尾部的 `s` 被去掉。
- 非 ASCII 词：西里尔、带变音符的拉丁（`café` → `caf`、`schön` → `schon`、
  `canción` → `cancion`）。旧索引若按原词建，新查询按词干查，会漏。

**本 PR 不做**按版本号自动重建（要改 catalog 记录格式与打开时的重建逻辑，
是独立立项）。因此发版说明里必须写明：**升级后需要重建所有全文索引**。
最小操作是逐表 `DROP INDEX` + `CREATE INDEX`，或重建整表；没有自动路径。

如果用户的表里没有这两类 token（纯 ASCII 且无数字、无变音符），旧索引与
新查询一致，可以不重建；但引擎无法替用户判断这一点。

### 5.6 完成标准

每条任务完成时都要满足：

1. 两侧（若任务涉及两侧）行为一致，并有同一个输入在两侧产出相同结果/相同错误的用例；
2. C++ 侧在 ASan 下无新报告；
3. `run_gate_a.sh` 不退化（P1、P4 必跑；其余改动不触碰结果，可只跑一次）。
   P1 另需它的自有单测全绿——Gate A 覆盖不到非 ASCII 词，见 §5.3；
4. commit message 里写清对应的 ragflow 提交哈希与本计划的编号（如 `P2, ragflow f17a66d4f`），
   便于下次核对时反查；
5. `docs/RAGFLOW_TOKENIZER_PR_LEDGER.md` 的状态列同步更新为"已同步"，
   并写上 Infinity 侧的 commit 哈希。

### 5.7 实施结果（2026-12-04）

| 任务 | C++ | Rust | Infinity commit | 验证 |
|---|---|---|---|---|
| P1 非 ASCII 词折叠与 stem | `LowerLatinLetters` 加西里尔分支（`ToLowerCyrillic`）、`StemWord`、去掉 `Tokenize`/`TokenizeWithPosition` 的 `pattern1_` 闸门 | `to_lower_cyrillic` / `lowercase_utf8_char`、`normalize_token` 去 ASCII 闸门 | `7c85e9f6e`（C++）、`a6f138497`（Rust） | `test_non_ascii_words_are_stemmed` 两侧；`rag-russian` 端到端四种形态同命中；ASan 34/34 |
| P2 `StrQ2B` 三字节边界 | 两分支加 `i + n < size()` | 无需（`&str` + FFI 拒绝） | `77a3f3e08` | `test_truncated_utf8_tail_does_not_crash`（修前触发 `operator[]` 断言 abort）；ASan 下通过 |
| P3 WordNet `.at()` | `exceptions_[pos]={}` 前移；3 处 `.at` → `find` | 已等价 | `80a7e2ae7`、`17f184ba0`（测试） | `RAGAnalyzerTest.*` 全绿 |
| P4 POS 编码方案 2 | `value < 0` 抛带 tag/index/word；catch 保留 `e.what()` | `build_trie` 同判据返回 Err | `3c3772853`、`1919a8db2`（C++）、`751b690f9`、`27c9b9d68`（Rust） | `test_unknown_pos_tag_is_reported`、`build_trie_reports_an_unknown_pos_tag`，含反向用例 |
| P5 opencc 并发缓冲 | `config_reader.c` 的 `static char buff` 改栈上、`sprintf`→`snprintf` | 已等价 | `782da37c8` | 现有 analyzer 测试（该路径始终执行）；ASan 下通过 |
| P6 SSE2 条件 | 两处 `p > sse2_end` → `p <`；弱序 `_mm_maskmoveu_si128` 换成 blend + `_mm_storeu_si128` | 无 SIMD | `a6774ade2`、`2db74a2b6`（弱序存储） | 改前改后输出逐字节一致（8 组输入实测） |
| P7 Stemmer env 复用 | `language_` 成员、幂等 `Init`、`DeInit` 重置 | `OnceLock` 已复用 | `74fb9c00c`、`f35aad1a8`（测试） | 语言切换后 `Stem` 结果正确 |
| P8 `Join` 窄化 | **不做**（libstdc++ 下编译通过） | — | — | — |
| P9 长 token 回归 | 20000 字节 ASCII、6000 组 `ŠÔ`、截断 UTF-8 六种 | 20000 / `ŠÔ`；FFI 拒绝非 UTF-8 | `0e2a1b715`、`d05d4e7ab`（C++）、`cc72dde42`（Rust） | 两侧通过；ASan 下通过 |
| P10 `GetPOS` 死代码 | 删除 `GetPOS`/`table_size_` | — | `6598fde3a` | 全绿 |

ASan 构建参数（§5.3 那一档的具体命令）：

```bash
cmake -G Ninja -DCMAKE_BUILD_TYPE=Debug -DENABLE_SANITIZER_ADDRESS=ON \
      -DENABLE_JEMALLOC=OFF ... -B cmake-build-asan
ASAN_OPTIONS=detect_leaks=0 ./cmake-build-asan/src/test_main \
      --gtest_filter='RAGAnalyzerTest.*:AnalyzerPoolTest.*'
# 43/43 PASSED, 无 AddressSanitizer 报告
```

`-DENABLE_JEMALLOC=OFF` 是必需的：`CMakeLists.txt` 默认打开 jemalloc，而
ASan 只在 `NOT ENABLE_JEMALLOC` 时才会加 `-fsanitize=address`，否则配置阶段
直接 `FATAL_ERROR`（THREAD 与 ADDRESS 同时开）或静默不插桩。

**一处与计划不同的发现**：去闸门不只影响非 ASCII 词。`abc123s`、`win10s`
这类带数字的词现在也进 stemmer（`abc123s` → `abc123`），因为 RAGFlow 的
`Tokenize` 本来就没有闸门。两个 parity 测试已按此更新，并在断言里把
"输入非 ASCII"与"输入含数字"列为两处**已记录**的偏离。

P1 完成后，§5 开头声明的那处"偏离 Python 参照"要写进
`docs/` 的 analyzer 说明里，并把 `tokenizer_input.txt` 补上西里尔与
带变音符拉丁的样例——否则下一次做 parity 检查的人会以为 Gate A 全绿
就等于与 Python 一致。

补夹具时要注意：**新加的行会让 Gate A 变为红灯**，因为这正是"P1 与 Python
不一致"的地方。两条路选一条，并在文档里写明：

- 把新行放进一个**不参与 Gate A** 的独立夹具，只给 P1 的自有用例读；
- 或让 Gate A 的比对对这几行做显式例外（需要改 `sqllogictest` 或
  `rag_tokenizer_ut` 的比对逻辑，代价更大）。

推荐前者：Gate A 保持"与 Python 一致"的语义不变，P1 的偏离单独记录。
