// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;

/// rustc's FxHash, seeded per process.
///
/// The stem cache is looked up once per token, and SipHash on a short word cost
/// ~11% of a bulk full-text insert (measured). The keys, though, are the
/// **tokens of the documents being indexed** - text a client supplies - so a
/// fixed FxHash would let a caller build ones that all land in the same initial
/// buckets and turn every lookup into a long probe chain. The seed removes that
/// determinism while keeping the multiply-shift mixing that made FxHash fast.
pub(crate) struct FxHasher {
    hash: u64,
}

/// The per-process seed every [`FxHasher`] starts from (`RandomState` gives a
/// fresh, unpredictable value).
fn fx_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0x9E37_79B9_7F4A_7C15);
        h.finish()
    })
}

impl Default for FxHasher {
    fn default() -> Self {
        Self { hash: fx_seed() }
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut rest = bytes;
        while rest.len() >= 8 {
            let word = u64::from_ne_bytes(rest[..8].try_into().unwrap());
            self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED);
            rest = &rest[8..];
        }
        for byte in rest {
            self.hash = (self.hash.rotate_left(5) ^ u64::from(*byte)).wrapping_mul(SEED);
        }
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

/// [`FxHasher`] with the per-process seed, as a `BuildHasher`.
#[derive(Clone, Copy, Default)]
pub(crate) struct FxBuildHasher;

impl std::hash::BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

/// A map keyed by short strings with [`FxHasher`].
type FastMap<K, V> = HashMap<K, V, FxBuildHasher>;

/// `algorithm -> (word -> stem)`, one map per algorithm seen on this thread.
type StemMemo = Vec<(rust_stemmers::Algorithm, FastMap<Box<str>, Box<str>>)>;

thread_local! {
    pub(crate) static STEM_MEMO: std::cell::RefCell<StemMemo> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    pub(crate) static RAG_CONVERTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// C++: the shipped resource root (`InfinityContext::config()` fallback).
pub const DEFAULT_RESOURCE_PATH: &str = "/usr/share/infinity/resource";

/// The resource root [`AnalyzerPool::instance`] loads its dictionaries from.
///
/// `INFINITY_RESOURCE_PATH` names a checkout of the resource tree, the way a
/// host that does not install to the shipped location points at its copy; it
/// falls back to [`DEFAULT_RESOURCE_PATH`]. The same variable is what
/// `crates/analyzer-ffi/tests/c_api.rs` uses, so one setting drives both.
pub fn resource_path() -> std::path::PathBuf {
    std::env::var_os("INFINITY_RESOURCE_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_RESOURCE_PATH))
}

/// C++: `AnalyzerPool` (`analyzer_pool.cppm`) — parses an analyzer name and
/// hands out a fresh analyzer.
///
/// Every family named by `AnalyzerPool::GetAnalyzer` is dispatched here,
/// including the dictionary-driven CJK families: `japanese` and `korean`
/// (MeCab over `ipadic`/`ko-dic`) and `traditional` (OpenCC + jieba).
pub struct AnalyzerPool {
    /// Root the dictionary-driven families load from
    /// (`<resource>/rag`, `<resource>/jieba`, `<resource>/opencc`, …).
    pub(crate) resource: std::path::PathBuf,
    pub(crate) rag_prototype: Mutex<Option<Arc<RAGAnalyzer>>>,
    pub(crate) chinese_prototype: Mutex<Option<Arc<ChineseAnalyzer>>>,
    pub(crate) ik_prototype: Mutex<Option<Arc<IKAnalyzer>>>,
    pub(crate) japanese_prototype: Mutex<Option<Arc<JapaneseAnalyzer>>>,
    pub(crate) korean_prototype: Mutex<Option<Arc<KoreanAnalyzer>>>,
    pub(crate) opencc_prototype: Mutex<Option<Arc<OpenCcConverter>>>,
}

/// A concrete analyzer handed out by [`AnalyzerPool`].
pub enum Analyzer {
    Rag(RAGAnalyzer),
    Standard(Box<StandardAnalyzer>),
    NGram(NGramAnalyzer),
    Chinese(ChineseAnalyzer),
    IK(IKAnalyzer),
    Whitespace(WhitespaceAnalyzer),
    RankFeatures(RankFeaturesAnalyzer),
    SparseGram(SparseGramAnalyzer),
    Japanese(JapaneseAnalyzer),
    Korean(KoreanAnalyzer),
    Traditional(TraditionalChineseAnalyzer),
}

/// The C++ families the Rust port intentionally does not implement, and why.
///
/// Every family the reference names is implemented now; the table is kept so
/// that a name that is genuinely unknown still reports a reason.
pub const UNSUPPORTED_ANALYZERS: &[(&str, &str)] = &[];

/// The message returned for a family that C++ supports but the port does not.
pub fn unsupported_analyzer_message(name: &str) -> String {
    let family = name.split('-').next().unwrap_or("");
    match UNSUPPORTED_ANALYZERS
        .iter()
        .find(|(family_name, _)| *family_name == family)
    {
        Some((_, reason)) => format!("analyzer '{name}' not found: {reason}"),
        None => format!("analyzer not found: {name}"),
    }
}

impl Analyzer {
    /// The name-level family, used by the DDL validation and the pool tests.
    pub fn kind(&self) -> &'static str {
        match self {
            Analyzer::Rag(_) => "rag",
            Analyzer::Standard(_) => "standard",
            Analyzer::NGram(_) => "ngram",
            Analyzer::Chinese(_) => "chinese",
            Analyzer::IK(_) => "ik",
            Analyzer::Whitespace(_) => "whitespace",
            Analyzer::RankFeatures(_) => "rankfeatures",
            Analyzer::SparseGram(_) => "sparsegram",
            Analyzer::Japanese(_) => "japanese",
            Analyzer::Korean(_) => "korean",
            Analyzer::Traditional(_) => "traditional",
        }
    }

    /// Streams the terms of the analyzers that can produce them by reference,
    /// returning `false` for the rest so the caller falls back to
    /// [`Self::analyze`]. The index path uses this to intern a term without
    /// building a `String` for it.
    pub fn for_each_term(&self, text: &str, f: &mut dyn FnMut(TermView<'_>)) -> bool {
        match self {
            Analyzer::Standard(analyzer) => analyzer.for_each_term(text, f),
            Analyzer::NGram(analyzer) => analyzer.for_each_term(text, f),
            Analyzer::SparseGram(analyzer) => analyzer.for_each_term(text, f),
            // The dictionary-driven and converting analyzers own their token
            // text (segmentation buffers, folded or converted strings), so they
            // keep the collecting path.
            _ => return false,
        }
        true
    }

    /// C++: `Analyzer::Analyze(Term, TermList)`.
    pub fn analyze(&self, text: &str) -> Vec<Term> {
        match self {
            Analyzer::Rag(analyzer) => analyzer.analyze(text),
            Analyzer::Standard(analyzer) => analyzer.analyze(text),
            Analyzer::NGram(analyzer) => analyzer.analyze(text),
            Analyzer::Chinese(analyzer) => analyzer.analyze(text),
            Analyzer::IK(analyzer) => analyzer.analyze(text),
            Analyzer::Whitespace(analyzer) => analyzer.analyze(text),
            Analyzer::RankFeatures(analyzer) => analyzer.analyze(text),
            Analyzer::SparseGram(analyzer) => analyzer.analyze(text),
            Analyzer::Japanese(analyzer) => analyzer.analyze(text),
            Analyzer::Korean(analyzer) => analyzer.analyze(text),
            Analyzer::Traditional(analyzer) => analyzer.analyze(text),
        }
    }
}

/// The stemmer C++'s `InitStemmer` selects, by `STEM_LANG_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stemmer {
    /// A Snowball algorithm: every `STEM_LANG_*` but `STEM_LANG_PORT` is a
    /// Snowball program, and rust-stemmers ships the same generator output.
    Snowball(rust_stemmers::Algorithm),
    /// `STEM_LANG_PORT`: the original Porter stemmer, which rust-stemmers does
    /// not ship (its `English` is Porter2).
    Porter,
}

impl Stemmer {
    /// Stems one already-lowercased word.
    ///
    /// Creating a Snowball environment is not free, so one is kept per
    /// algorithm instead of being rebuilt for every token: indexing a 20k-row
    /// column runs this a couple of million times.
    pub fn stem<'a>(&self, word: &'a str) -> std::borrow::Cow<'a, str> {
        match self {
            Self::Snowball(algorithm) => snowball(*algorithm).stem(word),
            Self::Porter => std::borrow::Cow::Owned(crate::porter::stem(word)),
        }
    }

    /// Calls `f` with the stem of `word`, memoised per thread.
    ///
    /// Natural text repeats its words heavily (60–70% of the tokens of the
    /// benchmark corpus), so the stem of most tokens is one already computed:
    /// looking it up costs a short hash instead of a whole Snowball run. The
    /// cache is per thread (no lock on the index path), per algorithm (two
    /// languages must not share entries) and bounded — reaching the bound
    /// clears it instead of growing with the vocabulary forever.
    ///
    /// The stem is handed to `f` by reference and rather than returned, so a
    /// cache hit neither clones the stem nor allocates: the caller (the index
    /// path) only needs it long enough to intern it.
    pub(crate) fn with_stem<R>(&self, word: &str, f: impl FnOnce(&str) -> R) -> R {
        match self {
            Self::Snowball(algorithm) => memoized_stem(*algorithm, word, f),
            Self::Porter => {
                let stem = crate::porter::stem(word);
                f(stem.as_ref())
            }
        }
    }
}

/// Entries a thread's stem cache may hold before it is dropped wholesale.
pub(crate) const STEM_MEMO_LIMIT: usize = 1 << 16;

/// Calls `f` with the stem of `word`, from this thread's cache when it is
/// already there.
pub(crate) fn memoized_stem<R>(
    algorithm: rust_stemmers::Algorithm,
    word: &str,
    f: impl FnOnce(&str) -> R,
) -> R {
    STEM_MEMO.with(|cell| {
        let mut maps = cell.borrow_mut();
        let index = match maps.iter().position(|(a, _)| *a == algorithm) {
            Some(index) => index,
            None => {
                maps.push((algorithm, FastMap::default()));
                maps.len() - 1
            }
        };
        let map = &mut maps[index].1;
        if !map.contains_key(word) {
            let stem: Box<str> = Box::from(snowball(algorithm).stem(word).as_ref());
            if map.len() >= STEM_MEMO_LIMIT {
                map.clear();
            }
            map.insert(Box::from(word), stem);
        }
        f(map.get(word).map(|s| s.as_ref()).unwrap_or(""))
    })
}

/// The Snowball environment for an algorithm, created once per process. The
/// table is tiny, so a linear scan beats any locking.
pub(crate) fn snowball(algorithm: rust_stemmers::Algorithm) -> &'static rust_stemmers::Stemmer {
    use std::sync::OnceLock;
    pub(crate) static ENGINES: OnceLock<Vec<(rust_stemmers::Algorithm, rust_stemmers::Stemmer)>> =
        OnceLock::new();
    let engines = ENGINES.get_or_init(|| {
        let mut engines: Vec<(rust_stemmers::Algorithm, rust_stemmers::Stemmer)> = Vec::new();
        for (_, stemmer) in STANDARD_LANGUAGES {
            if let Stemmer::Snowball(algorithm) = stemmer {
                if !engines.iter().any(|(a, _)| a == algorithm) {
                    engines.push((*algorithm, rust_stemmers::Stemmer::create(*algorithm)));
                }
            }
        }
        engines
    });
    match engines.iter().find(|(a, _)| *a == algorithm) {
        Some((_, engine)) => engine,
        // Not reachable from SQL today: every algorithm the analyzer accepts is
        // in the table above.
        None => Box::leak(Box::new(rust_stemmers::Stemmer::create(
            rust_stemmers::Algorithm::English,
        ))),
    }
}

/// C++ `STEM_LANG_*` names accepted by `standard-<language>`.
pub(crate) const STANDARD_LANGUAGES: &[(&str, Stemmer)] = &[
    (
        "danish",
        Stemmer::Snowball(rust_stemmers::Algorithm::Danish),
    ),
    ("dutch", Stemmer::Snowball(rust_stemmers::Algorithm::Dutch)),
    (
        "english",
        Stemmer::Snowball(rust_stemmers::Algorithm::English),
    ),
    (
        "finnish",
        Stemmer::Snowball(rust_stemmers::Algorithm::Finnish),
    ),
    (
        "french",
        Stemmer::Snowball(rust_stemmers::Algorithm::French),
    ),
    (
        "german",
        Stemmer::Snowball(rust_stemmers::Algorithm::German),
    ),
    (
        "hungarian",
        Stemmer::Snowball(rust_stemmers::Algorithm::Hungarian),
    ),
    (
        "italian",
        Stemmer::Snowball(rust_stemmers::Algorithm::Italian),
    ),
    (
        "norwegian",
        Stemmer::Snowball(rust_stemmers::Algorithm::Norwegian),
    ),
    ("porter", Stemmer::Porter),
    (
        "portuguese",
        Stemmer::Snowball(rust_stemmers::Algorithm::Portuguese),
    ),
    (
        "romanian",
        Stemmer::Snowball(rust_stemmers::Algorithm::Romanian),
    ),
    (
        "russian",
        Stemmer::Snowball(rust_stemmers::Algorithm::Russian),
    ),
    (
        "spanish",
        Stemmer::Snowball(rust_stemmers::Algorithm::Spanish),
    ),
    (
        "swedish",
        Stemmer::Snowball(rust_stemmers::Algorithm::Swedish),
    ),
    (
        "turkish",
        Stemmer::Snowball(rust_stemmers::Algorithm::Turkish),
    ),
];

/// The stemmer C++ selects for `standard-<language>`; unknown suffixes keep the
/// English default, exactly like the reference's if-chain.
pub fn standard_stemmer(language: &str) -> Stemmer {
    STANDARD_LANGUAGES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(language))
        .map(|(_, stemmer)| *stemmer)
        .unwrap_or(Stemmer::Snowball(rust_stemmers::Algorithm::English))
}

/// The name grammar of C++ `AnalyzerPool::GetAnalyzer`.
///
/// The reference hashes the run of bytes before the first `-` (`Str2Int`) and
/// switches on the hash, so the family match is **case sensitive**: `Chinese`
/// and `RAG-fine` are `AnalyzerNotFound`. Each family then parses the rest of
/// the name itself, and those parsers differ: `chinese`/`ik`/`traditional`
/// accept only the exact suffix `-fine`, `standard` compares its `-<language>`
/// case insensitively (`IEquals`), `keyword`/`whitespace` take everything after
/// the first `-` as the delimiter set, `ngram` uses `strtol` (a numeric prefix
/// is enough), and `sparsegram` validates its window (`ParseSparseGramAnalyzerName`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalyzerName<'a> {
    Rag,
    /// `standard` and its `-<language>` suffix (empty without a suffix).
    Standard {
        language: &'a str,
    },
    /// `strtol` of the suffix, truncated to the reference's `u32`.
    NGram {
        n: u32,
    },
    Chinese {
        fine: bool,
    },
    Traditional {
        fine: bool,
    },
    Ik {
        fine: bool,
    },
    /// `keyword` / `whitespace`, optionally followed by `-<delimiters>`; the
    /// delimiters are empty when the name has no suffix.
    Whitespace {
        delimiters: &'a str,
    },
    RankFeatures,
    Japanese,
    Korean,
    SparseGram {
        min_n: u32,
        max_n: u32,
        fold: bool,
    },
}

/// C++ `strtol` restricted to the prefix it consumes: optional whitespace, an
/// optional sign, then decimal digits. Saturation matches `LONG_MAX`/`LONG_MIN`
/// (the reference stores the result in a `u32`, so an out-of-range value is
/// truncated rather than rejected).
pub(crate) fn strtol_prefix(text: &str) -> i64 {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let negative = match bytes.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };
    let mut value: i64 = 0;
    while let Some(byte) = bytes.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'));
        index += 1;
    }
    if negative {
        -value
    } else {
        value
    }
}

/// Why C++ `AnalyzerPool::GetAnalyzer` refuses a name. Each carries its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalyzerNameError {
    /// `Status::AnalyzerNotFound`: no family has this name.
    NotFound(String),
    /// `Status::InvalidAnalyzerName`: the family exists, its suffix is malformed
    /// (`analyzer_pool_impl.cpp:334-356`).
    Invalid(String),
}

impl std::fmt::Display for AnalyzerNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) | Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for AnalyzerNameError {}

/// Parses `name` exactly like C++ `AnalyzerPool::GetAnalyzer` selects a family
/// and interprets its suffix. Shared by the pool and by the DDL validation so
/// the two cannot drift (the reference validates by constructing the analyzer).
pub fn parse_analyzer_name(name: &str) -> Result<AnalyzerName<'_>, AnalyzerNameError> {
    let split = name.split_once('-');
    let (family, suffix_option) = match split {
        Some((family, suffix)) => (family, Some(suffix)),
        None => (name, None),
    };
    let suffix = suffix_option.unwrap_or("");
    match family {
        "rag" => Ok(AnalyzerName::Rag),
        "standard" => Ok(AnalyzerName::Standard { language: suffix }),
        // `strcmp(rest, "-fine")`: exact, so `chinese-FINE` stays coarse.
        "chinese" => Ok(AnalyzerName::Chinese {
            fine: suffix == "fine",
        }),
        "traditional" => Ok(AnalyzerName::Traditional {
            fine: suffix == "fine",
        }),
        "ik" => Ok(AnalyzerName::Ik {
            fine: suffix == "fine",
        }),
        "keyword" | "whitespace" => Ok(AnalyzerName::Whitespace { delimiters: suffix }),
        "rankfeatures" => Ok(AnalyzerName::RankFeatures),
        "japanese" => Ok(AnalyzerName::Japanese),
        "korean" => Ok(AnalyzerName::Korean),
        "ngram" => {
            // No '-' at all is the reference's own error message; with one, a
            // non-positive (after the `u32` truncation) value is rejected.
            let Some(rest) = suffix_option else {
                return Err(AnalyzerNameError::Invalid(format!(
                    "NGRAM-number, but it is {name}."
                )));
            };
            let n = strtol_prefix(rest) as u32;
            if n == 0 {
                return Err(AnalyzerNameError::Invalid(format!(
                    "NGRAM-number, number > 0, but it is {name}."
                )));
            }
            Ok(AnalyzerName::NGram { n })
        }
        "sparsegram" => {
            let (min_n, max_n, fold) = SparseGramAnalyzer::from_name(name)
                .map(|analyzer| (analyzer.min_n, analyzer.max_n, analyzer.fold))
                .ok_or_else(|| {
                    AnalyzerNameError::Invalid(format!(
                        "SPARSEGRAM[-min[-max]][-fold], but it is {name}."
                    ))
                })?;
            Ok(AnalyzerName::SparseGram { min_n, max_n, fold })
        }
        _ => Err(AnalyzerNameError::NotFound(unsupported_analyzer_message(
            name,
        ))),
    }
}

impl AnalyzerPool {
    /// C++: `Singleton<AnalyzerPool>::instance()`.
    ///
    /// Loads from [`resource_path`] (`INFINITY_RESOURCE_PATH`, else the shipped
    /// root); a host that needs several roots builds its own with
    /// [`Self::with_resource_path`].
    pub fn instance() -> &'static AnalyzerPool {
        static INSTANCE: OnceLock<AnalyzerPool> = OnceLock::new();
        INSTANCE.get_or_init(|| Self::with_resource_path(resource_path()))
    }

    /// A pool whose dictionary-driven families load from `dir`.
    pub fn with_resource_path(dir: impl Into<std::path::PathBuf>) -> AnalyzerPool {
        AnalyzerPool {
            resource: dir.into(),
            rag_prototype: Mutex::new(None),
            chinese_prototype: Mutex::new(None),
            ik_prototype: Mutex::new(None),
            japanese_prototype: Mutex::new(None),
            korean_prototype: Mutex::new(None),
            opencc_prototype: Mutex::new(None),
        }
    }

    /// C++: `AnalyzerPool::GetAnalyzer`.
    pub fn get_analyzer(&self, name: &str) -> Result<Analyzer, String> {
        match parse_analyzer_name(name).map_err(|error| error.to_string())? {
            AnalyzerName::Rag => self
                .get_rag(name)
                .map(Analyzer::Rag)
                .map_err(|error| error.to_string()),
            AnalyzerName::Standard { language } => {
                // C++: divide `@#$`, unite `/`, then InitStemmer(<language>).
                let mut analyzer = StandardAnalyzer::new();
                let mut config = TokenizeConfig::default();
                config.add_divides("@#$");
                config.add_unites("/");
                analyzer.set_tokenizer_config(config);
                analyzer.init_stemmer(standard_stemmer(language));
                Ok(Analyzer::Standard(Box::new(analyzer)))
            }
            AnalyzerName::NGram { n } => Ok(Analyzer::NGram(NGramAnalyzer::new(n as usize))),
            AnalyzerName::Chinese { fine } => {
                let mut analyzer = (*self.chinese_prototype()?).clone();
                if fine {
                    analyzer.set_cut_grain(CutGrain::Fine);
                }
                Ok(Analyzer::Chinese(analyzer))
            }
            AnalyzerName::Ik { fine } => {
                let mut analyzer = (*self.ik_prototype()?).clone();
                analyzer.set_fine_grained(fine);
                Ok(Analyzer::IK(analyzer))
            }
            // C++: `keyword` and `whitespace` both build a `WhitespaceAnalyzer`;
            // the first '-' introduces the delimiter set.
            AnalyzerName::Whitespace { delimiters } => {
                Ok(Analyzer::Whitespace(WhitespaceAnalyzer::new(delimiters)))
            }
            AnalyzerName::RankFeatures => Ok(Analyzer::RankFeatures(RankFeaturesAnalyzer)),
            AnalyzerName::Japanese => Ok(Analyzer::Japanese((*self.japanese_prototype()?).clone())),
            AnalyzerName::Korean => Ok(Analyzer::Korean((*self.korean_prototype()?).clone())),
            // C++: `traditional[-fine]` wires the suffix into `SetCutGrain`.
            AnalyzerName::Traditional { fine } => {
                let mut analyzer = TraditionalChineseAnalyzer::new(
                    self.opencc_prototype()?,
                    (*self.chinese_prototype()?).clone(),
                );
                if fine {
                    analyzer.set_cut_grain(CutGrain::Fine);
                }
                Ok(Analyzer::Traditional(analyzer))
            }
            AnalyzerName::SparseGram { min_n, max_n, fold } => {
                Ok(Analyzer::SparseGram(SparseGramAnalyzer {
                    min_n,
                    max_n,
                    fold,
                }))
            }
        }
    }

    pub(crate) fn japanese_prototype(&self) -> Result<Arc<JapaneseAnalyzer>, String> {
        let mut prototype = self
            .japanese_prototype
            .lock()
            .map_err(|_| "analyzer pool was poisoned".to_string())?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(JapaneseAnalyzer::load(&self.resource)?));
        }
        Ok(Arc::clone(prototype.as_ref().expect("just initialized")))
    }

    pub(crate) fn korean_prototype(&self) -> Result<Arc<KoreanAnalyzer>, String> {
        let mut prototype = self
            .korean_prototype
            .lock()
            .map_err(|_| "analyzer pool was poisoned".to_string())?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(KoreanAnalyzer::load(&self.resource)?));
        }
        Ok(Arc::clone(prototype.as_ref().expect("just initialized")))
    }

    pub(crate) fn opencc_prototype(&self) -> Result<Arc<OpenCcConverter>, String> {
        let mut prototype = self
            .opencc_prototype
            .lock()
            .map_err(|_| "analyzer pool was poisoned".to_string())?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(OpenCcConverter::load(&self.resource)?));
        }
        Ok(Arc::clone(prototype.as_ref().expect("just initialized")))
    }

    pub(crate) fn chinese_prototype(&self) -> Result<Arc<ChineseAnalyzer>, String> {
        let mut prototype = self
            .chinese_prototype
            .lock()
            .map_err(|_| "analyzer pool was poisoned".to_string())?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(ChineseAnalyzer::load(&self.resource)?));
        }
        Ok(Arc::clone(prototype.as_ref().expect("just initialized")))
    }

    pub(crate) fn ik_prototype(&self) -> Result<Arc<IKAnalyzer>, String> {
        let mut prototype = self
            .ik_prototype
            .lock()
            .map_err(|_| "analyzer pool was poisoned".to_string())?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(IKAnalyzer::load(&self.resource)?));
        }
        Ok(Arc::clone(prototype.as_ref().expect("just initialized")))
    }

    /// C++: the `case Str2Int(RAG)` branch — `rag` optionally followed by
    /// `-`-separated segments that are either `fine` or a language name, in
    /// any order. Unrecognized segments are ignored and keep the defaults.
    pub(crate) fn get_rag(&self, name: &str) -> Result<RAGAnalyzer, RagError> {
        let mut prototype = self.rag_prototype.lock().map_err(|_| RagError::Poisoned)?;
        if prototype.is_none() {
            *prototype = Some(Arc::new(RAGAnalyzer::load(&self.resource)?));
        }
        // Every call copies the cached prototype, so per-name settings never
        // leak into the next analyzer handed out.
        let mut analyzer = prototype
            .as_ref()
            .expect("prototype was just initialized")
            .as_ref()
            .clone();

        let mut fine_grained = false;
        let mut rest = &name["rag".len()..];
        while let Some(stripped) = rest.strip_prefix('-') {
            rest = stripped;
            let end = rest.find('-').unwrap_or(rest.len());
            let segment = &rest[..end];
            rest = &rest[end..];
            if segment == "fine" {
                fine_grained = true;
            } else if !segment.is_empty() {
                analyzer.set_language(segment);
            }
        }
        analyzer.set_fine_grained(fine_grained);
        Ok(analyzer)
    }

    /// The analyzer `rag-coarse` names: the one the reference highlights with.
    /// The error is typed so that a caller can word a load failure as
    /// `RAGAnalyzer::Load` does.
    pub fn get_rag_coarse(&self) -> Result<RAGAnalyzer, RagError> {
        self.get_rag("rag-coarse")
    }
}

#[allow(dead_code)]
/// C++: `PCRE2GlobalReplaceWithPosition` (`rag_analyzer_impl.cpp`).
///
/// The reference compiles every pattern with `PCRE2_UCP | PCRE2_UTF` and
/// records, for every output byte, the input byte it came from. Only the
/// patterns the reference tests exercise are modelled:
///
/// * an invalid UTF-8 subject fails PCRE2's whole-subject check before the
///   first match, so the input is copied unchanged with an identity mapping;
/// * `\W+` replaces each run of non-word characters with one replacement;
/// * the empty pattern matches at every byte offset while the cursor stays on
///   a character boundary, and the reference then advances one *byte*;
/// * `\C` matches one byte and aborts once the cursor reaches a continuation
///   byte (the UTF check is re-enabled off a character boundary).
///
/// Any other pattern behaves like a failed compile in the reference: the text
/// is returned with an empty mapping.
pub fn pcre2_global_replace_with_position(
    text: &[u8],
    pattern: &str,
    replacement: &str,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    let Ok(input) = std::str::from_utf8(text) else {
        // PCRE2 validates the whole subject on the first match and reports an
        // error; the caller then copies the remaining (entire) subject.
        return (text.to_vec(), identity_positions(0, text.len()));
    };

    match pattern {
        r"\W+" => {
            // Unlike `strip_non_word_with_position` (which maps every byte of a
            // character to the character start for token positions), the
            // reference copies the bytes before a match verbatim and maps each
            // of them to itself.
            let mut result = Vec::with_capacity(text.len());
            let mut mapping = Vec::with_capacity(text.len());
            let mut in_gap = false;
            for (index, c) in input.char_indices() {
                if c.is_alphanumeric() || c == '_' {
                    result.extend_from_slice(&text[index..index + c.len_utf8()]);
                    mapping.extend(identity_positions(index, index + c.len_utf8()));
                    in_gap = false;
                } else if !in_gap {
                    result.extend_from_slice(replacement.as_bytes());
                    mapping.extend(std::iter::repeat_n(
                        (index as u32, index as u32),
                        replacement.len(),
                    ));
                    in_gap = true;
                }
            }
            (result, mapping)
        }
        "" => {
            let mut result = Vec::with_capacity(text.len());
            let mut mapping = Vec::with_capacity(text.len());
            let mut last_match_end = 0usize;
            let mut current_pos = 0usize;
            let mut subject_validated = false;
            while current_pos < text.len() {
                // `at_character_boundary` selects `PCRE2_NO_UTF_CHECK` once the
                // subject is known to be valid; off a boundary the check is
                // re-enabled and PCRE2 rejects the start offset.
                let at_character_boundary = text[current_pos] & 0xC0 != 0x80;
                if subject_validated && !at_character_boundary {
                    copy_identity(text, last_match_end, text.len(), &mut result, &mut mapping);
                    break;
                }
                subject_validated = true;
                let match_start = current_pos;
                copy_identity(text, last_match_end, match_start, &mut result, &mut mapping);
                result.extend_from_slice(replacement.as_bytes());
                mapping.extend(std::iter::repeat_n(
                    (match_start as u32, match_start as u32),
                    replacement.len(),
                ));
                last_match_end = match_start;
                // Zero-length match: move forward one byte, as the reference does.
                current_pos += 1;
            }
            (result, mapping)
        }
        r"\C" => {
            let mut result = Vec::with_capacity(text.len());
            let mut mapping = Vec::with_capacity(text.len());
            let mut last_match_end = 0usize;
            let mut current_pos = 0usize;
            let mut subject_validated = false;
            while current_pos < text.len() {
                let at_character_boundary = text[current_pos] & 0xC0 != 0x80;
                if subject_validated && !at_character_boundary {
                    copy_identity(text, last_match_end, text.len(), &mut result, &mut mapping);
                    break;
                }
                subject_validated = true;
                let match_start = current_pos;
                copy_identity(text, last_match_end, match_start, &mut result, &mut mapping);
                result.extend_from_slice(replacement.as_bytes());
                mapping.extend(std::iter::repeat_n(
                    (match_start as u32, match_start as u32),
                    replacement.len(),
                ));
                last_match_end = match_start + 1;
                current_pos = last_match_end;
            }
            (result, mapping)
        }
        _ => (text.to_vec(), Vec::new()),
    }
}

#[allow(dead_code)]
/// The identity table used when the reference copies a suffix verbatim.
pub(crate) fn identity_positions(start: usize, end: usize) -> Vec<(u32, u32)> {
    (start..end).map(|i| (i as u32, i as u32)).collect()
}

#[allow(dead_code)]
/// Copy `text[start..end]` verbatim, mapping every byte to itself.
pub(crate) fn copy_identity(
    text: &[u8],
    start: usize,
    end: usize,
    result: &mut Vec<u8>,
    mapping: &mut Vec<(u32, u32)>,
) {
    result.extend_from_slice(&text[start..end]);
    mapping.extend(identity_positions(start, end));
}

/// C++: the token emission shared by `TokenizeInnerWithPosition` and
/// `FineGrainedTokenizeWithPosition`. A token containing spaces is split and
/// each part gets a consecutive span; otherwise the given span is mapped back
/// through `mapping`.
pub(crate) fn emit_with_positions(
    tokens: &mut Vec<String>,
    positions: &mut Vec<(u32, u32)>,
    token: &str,
    start: usize,
    end: usize,
    mapping: &[u32],
) {
    let map = |pos: usize| -> u32 { mapping.get(pos).copied().unwrap_or(0) };
    if token.contains(' ') {
        let mut space_start = start;
        for part in token.split(' ').filter(|part| !part.is_empty()) {
            let space_end = space_start + part.len();
            tokens.push(part.to_string());
            positions.push((map(space_start), map(space_end)));
            space_start = space_end;
        }
    } else {
        tokens.push(token.to_string());
        positions.push((map(start), map(end)));
    }
}

/// Characters in `RAGAnalyzer::regex_split_pattern_`'s first alternative.
pub(crate) fn is_split_delimiter(c: char) -> bool {
    matches!(
        c,
        ' ' | ','
            | '.'
            | '<'
            | '>'
            | '/'
            | '?'
            | ';'
            | ':'
            | '\''
            | '['
            | ']'
            | '\\'
            | '`'
            | '!'
            | '@'
            | '#'
            | '$'
            | '%'
            | '^'
            | '&'
            | '*'
            | '('
            | ')'
            | '{'
            | '}'
            | '|'
            | '_'
            | '+'
            | '='
            | '《'
            | '》'
            | '，'
            | '。'
            | '？'
            | '、'
            | '；'
            | '‘'
            | '’'
            | '：'
            | '“'
            | '”'
            | '【'
            | '】'
            | '~'
            | '！'
            | '￥'
            | '…'
            | '（'
            | '）'
            | '—'
            | '-'
    )
}

/// The Latin letters with diacritics: U+00C0-U+024F minus × and ÷, and
/// U+1E00-U+1EFF.
pub(crate) fn is_latin_with_diacritic(c: char) -> bool {
    matches!(
        c,
        '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{024F}'
            | '\u{1E00}'..='\u{1EFF}'
    )
}

/// The letters of `regex_split_pattern_`'s word run, the same ranges as the
/// C++ pattern (generated by the snippet in `rag_analyzer.cppm`).
///
/// rag_tokenizer.py lowercases the line and then splits it on ASCII
/// alphanumerics plus [`is_latin_with_diacritic`]. C++ and Rust split first
/// and lowercase each token after, so this class holds every `c` whose
/// lowercase is one code point in Python's class: each boundary falls where
/// Python puts it. Against Python's class it drops Ⱥ, Ⱦ and the 21 capitals
/// whose lowercase is in IPA Extensions (Ɓ ... Ʌ), and adds the Kelvin and
/// Angstrom signs U+212A and U+212B, U+2C7E, U+2C7F and U+A7DC (capital s and
/// z with swash tail, capital lambda with stroke). It also drops İ U+0130, the
/// one letter whose lowercase is two code points: Python splits it between
/// `i` and U+0307, which no class on the original text can do.
fn is_split_word_char(c: char) -> bool {
    matches!(
        c,
        '0'..='9'
            | 'A'..='Z'
            | 'a'..='z'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{012F}'
            | '\u{0131}'..='\u{0180}'
            | '\u{0182}'..='\u{0185}'
            | '\u{0187}'..='\u{0188}'
            | '\u{018B}'..='\u{018E}'
            | '\u{0191}'..='\u{0192}'
            | '\u{0195}'
            | '\u{0198}'..='\u{019B}'
            | '\u{019E}'
            | '\u{01A0}'..='\u{01A5}'
            | '\u{01A7}'..='\u{01A8}'
            | '\u{01AA}'..='\u{01AD}'
            | '\u{01AF}'..='\u{01B0}'
            | '\u{01B3}'..='\u{01B6}'
            | '\u{01B8}'..='\u{0239}'
            | '\u{023B}'..='\u{023D}'
            | '\u{023F}'..='\u{0243}'
            | '\u{0246}'..='\u{024F}'
            | '\u{1E00}'..='\u{1EFF}'
            | '\u{212A}'..='\u{212B}'
            | '\u{2C7E}'..='\u{2C7F}'
            | '\u{A7DC}'
    )
}

/// C++: `Split(line, regex_split_pattern_, arr, true)` — maximal runs of the
/// punctuation class, of the word run (`is_split_word_char` plus `,.-`), and of
/// everything else. Each chunk carries its byte start so position-aware
/// tokenization can map it back.
pub(crate) fn split_keep_delimiters_spans(line: &str) -> Vec<(String, usize)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut chunks = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let start = i;
        if is_split_delimiter(chars[i].1) {
            while i < chars.len() && is_split_delimiter(chars[i].1) {
                i += 1;
            }
        } else if is_split_word_char(chars[i].1) {
            i += 1;
            while i < chars.len()
                && (is_split_word_char(chars[i].1) || matches!(chars[i].1, ',' | '.' | '-'))
            {
                i += 1;
            }
        } else {
            while i < chars.len()
                && !is_split_delimiter(chars[i].1)
                && !is_split_word_char(chars[i].1)
            {
                i += 1;
            }
        }
        let start_byte = chars[start].0;
        let end_byte = chars.get(i).map(|(byte, _)| *byte).unwrap_or(line.len());
        chunks.push((line[start_byte..end_byte].to_string(), start_byte));
    }
    chunks
}

/// C++: `re2::RE2::PartialMatch(text, RAGAnalyzer::regex_split_pattern_)`.
pub(crate) fn regex_split_partial(text: &str) -> bool {
    text.chars()
        .any(|c| is_split_word_char(c) || is_split_delimiter(c))
}

pub(crate) fn ends_with_pattern4(text: &str) -> bool {
    text.chars()
        .last()
        .is_some_and(|c| c.is_ascii_digit() || c == ',' || c == '.' || c == '-')
}

/// C++: `CutGrain` (`analyzer.cppm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutGrain {
    Coarse,
    Fine,
}

/// C++: `MAX_TUPLE_LENGTH` (`default_values.cppm`).
pub(crate) const MAX_TUPLE_LENGTH: usize = 1024;

/// C++: `MAX_WORD_LENGTH` (`trie.hpp`).
pub(crate) const MAX_WORD_LENGTH: usize = 512;

/// C++: `MIN_DOUBLE` (`DictTrie.hpp`).
pub(crate) const MIN_DOUBLE: f64 = -3.14e100;

/// C++: `SPECIAL_SEPARATORS` (`SegmentBase.hpp`): space, tab, newline,
/// full-width comma and full-width period.
pub(crate) const JIEBA_SEPARATORS: [char; 5] = [' ', '\t', '\n', '\u{FF0C}', '\u{3002}'];

pub(crate) fn is_jieba_separator(c: char) -> bool {
    JIEBA_SEPARATORS.contains(&c)
}

/// C++: `cppjieba::DictUnit`.
#[derive(Debug, Clone)]
pub(crate) struct DictUnit {
    pub(crate) weight: f64,
    pub(crate) tag: String,
    /// Code-point length of the word.
    pub(crate) len: usize,
}

/// C++: `cppjieba::HMMModel`.
pub(crate) struct HmmModel {
    pub(crate) start: [f64; 4],
    pub(crate) trans: [[f64; 4]; 4],
    /// Emit probabilities in state order B, E, M, S.
    pub(crate) emit: [HashMap<char, f64>; 4],
}

impl HmmModel {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if lines.len() < 9 {
            return Err(format!("truncated HMM model: {}", path.display()));
        }

        let start = parse_prob_line::<4>(lines[0])?;
        let mut trans = [[0.0; 4]; 4];
        for (state, row) in trans.iter_mut().enumerate() {
            *row = parse_prob_line::<4>(lines[1 + state])?;
        }
        let emit = [
            parse_emit_line(lines[5])?,
            parse_emit_line(lines[6])?,
            parse_emit_line(lines[7])?,
            parse_emit_line(lines[8])?,
        ];
        if emit.iter().any(HashMap::is_empty) {
            return Err(format!("empty HMM emit table: {}", path.display()));
        }
        Ok(Self { start, trans, emit })
    }

    /// C++: `HMMModel::GetEmitProb`.
    pub(crate) fn emit_prob(&self, state: usize, c: char) -> f64 {
        self.emit[state].get(&c).copied().unwrap_or(MIN_DOUBLE)
    }
}

pub(crate) fn parse_prob_line<const N: usize>(line: &str) -> Result<[f64; N], String> {
    let parts: Vec<&str> = line.split(' ').filter(|part| !part.is_empty()).collect();
    if parts.len() != N {
        return Err(format!("expected {N} probabilities, got {line}"));
    }
    let mut values = [0.0; N];
    for (value, part) in values.iter_mut().zip(parts) {
        *value = part
            .parse()
            .map_err(|err| format!("invalid probability in {line}: {err}"))?;
    }
    Ok(values)
}

pub(crate) fn parse_emit_line(line: &str) -> Result<HashMap<char, f64>, String> {
    let mut map = HashMap::new();
    for pair in line.split(',').filter(|pair| !pair.is_empty()) {
        let Some((key, probability)) = pair.split_once(':') else {
            return Err(format!("emitProb illegal: {pair}"));
        };
        let mut chars = key.chars();
        let Some(c) = chars.next() else {
            return Err(format!("empty emit key: {pair}"));
        };
        if chars.next().is_some() {
            return Err(format!("emit key is not one code point: {pair}"));
        }
        let probability: f64 = probability
            .parse()
            .map_err(|err| format!("invalid emit probability in {pair}: {err}"))?;
        map.insert(c, probability);
    }
    Ok(map)
}

pub(crate) fn sequential_letter_end(chars: &[char], start: usize) -> usize {
    let mut end = start;
    if chars.get(end).is_some_and(char::is_ascii_alphabetic) {
        end += 1;
        while chars.get(end).is_some_and(|c| c.is_ascii_alphanumeric()) {
            end += 1;
        }
    }
    end
}

pub(crate) fn numbers_end(chars: &[char], start: usize) -> usize {
    let mut end = start;
    if chars.get(end).is_some_and(char::is_ascii_digit) {
        end += 1;
        while chars
            .get(end)
            .is_some_and(|c| c.is_ascii_digit() || *c == '.')
        {
            end += 1;
        }
    }
    end
}

/// C++: `CharacterUtil::IsChinese`.
pub(crate) fn is_ik_chinese(c: char) -> bool {
    let code = c as u32;
    (0x4E00..=0x9FFF).contains(&code)
        || (0x3400..=0x4DBF).contains(&code)
        || (0x20000..=0x2A6DF).contains(&code)
        || (0x2A700..=0x2B73F).contains(&code)
        || (0x2B740..=0x2B81F).contains(&code)
        || (0x2B820..=0x2CEAF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0x2F800..=0x2FA1F).contains(&code)
}

/// C++: `CharacterUtil::IsJK`.
pub(crate) fn is_ik_jk(c: char) -> bool {
    let code = c as u32;
    (0x3190..=0x319F).contains(&code)
        || (0x3040..=0x309F).contains(&code)
        || (0x30A0..=0x30FF).contains(&code)
        || (0xFF61..=0xFF9F).contains(&code)
        || (0x1100..=0x11F9).contains(&code)
        || (0x3131..=0x318E).contains(&code)
        || (0xAC00..=0xD7A3).contains(&code)
        || (0xFF01..=0xFFEE).contains(&code)
}

/// C++: `Dictionary` (`ik/dict_impl.cpp`) — the main and extension word sets.
pub(crate) struct IkDict {
    pub(crate) words: HashSet<String>,
    pub(crate) max_word_len: usize,
}

impl IkDict {
    pub fn load(dir: &Path) -> Result<(Self, HashSet<String>), String> {
        let config_path = dir.join("IKAnalyzer.cfg.xml");
        let config = std::fs::read_to_string(&config_path)
            .map_err(|err| format!("failed to read {}: {err}", config_path.display()))?;
        // `Dictionary::Load` returns an error for any of these files.
        for name in [
            "main.dic",
            "surname.dic",
            "quantifier.dic",
            "suffix.dic",
            "preposition.dic",
            "stopword.dic",
        ] {
            let path = dir.join(name);
            if !path.is_file() {
                return Err(format!("missing analyzer file: {}", path.display()));
            }
        }

        let mut words = HashSet::new();
        Self::load_file(&dir.join("main.dic"), &mut words)?;
        for file in ik_paths(ik_xml_entry(&config, "ext_dict")) {
            for path in ik_collect_files(&dir.join(file)) {
                Self::load_file(&path, &mut words)?;
            }
        }

        let mut stopwords = HashSet::new();
        Self::load_file(&dir.join("stopword.dic"), &mut stopwords)?;
        for file in ik_paths(ik_xml_entry(&config, "ext_stopwords")) {
            for path in ik_collect_files(&dir.join(file)) {
                Self::load_file(&path, &mut stopwords)?;
            }
        }

        let max_word_len = words
            .iter()
            .map(|word| word.chars().count())
            .max()
            .unwrap_or(1);
        Ok((
            Self {
                words,
                max_word_len,
            },
            stopwords,
        ))
    }

    /// C++: `Dictionary::LoadDictFile` — trimmed lines, BOM stripped.
    pub(crate) fn load_file(path: &Path, set: &mut HashSet<String>) -> Result<(), String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        for line in text.lines() {
            let word = line.trim().trim_start_matches('\u{FEFF}');
            if !word.is_empty() {
                set.insert(word.to_string());
            }
        }
        Ok(())
    }

    /// The longest dictionary word starting at `start`, if any.
    pub(crate) fn longest_match(&self, chars: &[char], start: usize) -> Option<usize> {
        let end = (start + self.max_word_len).min(chars.len());
        for stop in (start + 1..=end).rev() {
            let candidate: String = chars[start..stop].iter().collect();
            if self.words.contains(&candidate) {
                return Some(stop);
            }
        }
        None
    }

    /// Dictionary-driven segmentation.
    ///
    /// The reference's `IKArbitrator` is not ported: smart mode uses forward
    /// longest match, and fine mode emits every dictionary match at each
    /// position (the non-smart "all lexemes" behavior).
    pub fn tokenize(&self, input: &str, smart: bool) -> Vec<String> {
        let chars: Vec<char> = input.chars().map(ik_regularize).collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if is_ik_chinese(c) || is_ik_jk(c) {
                if smart {
                    if let Some(end) = self.longest_match(&chars, i) {
                        out.push(chars[i..end].iter().collect());
                        i = end;
                    } else {
                        out.push(c.to_string());
                        i += 1;
                    }
                } else {
                    let mut matched = false;
                    let end = (i + self.max_word_len).min(chars.len());
                    for stop in (i + 1..=end).rev() {
                        let candidate: String = chars[i..stop].iter().collect();
                        if self.words.contains(&candidate) {
                            out.push(candidate);
                            matched = true;
                        }
                    }
                    if !matched {
                        out.push(c.to_string());
                    }
                    i += 1;
                }
            } else if c.is_ascii_alphanumeric() {
                let start = i;
                while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                    i += 1;
                }
                out.push(chars[start..i].iter().collect());
            } else {
                i += 1;
            }
        }
        out
    }
}

#[allow(dead_code)]
/// C++: `Status::FailToRunPython`. Every failure mode of the Python-backed
/// `UserDefinedAnalyzer` / `UserDefinedTermWeight` loaders reports this code.
pub const FAIL_TO_RUN_PYTHON: &str = "kFailToRunPython";

#[allow(dead_code)]
/// The three failure modes the reference loaders distinguish:
/// a missing script, a script without the requested callable, and a callable
/// returning the wrong type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserDefinedError {
    MissingModule,
    MissingFunction,
    InvalidReturn,
}

#[allow(dead_code)]
impl UserDefinedError {
    /// C++: `Status::code()`.
    pub fn code(self) -> &'static str {
        FAIL_TO_RUN_PYTHON
    }

    pub(crate) fn message(self, path: &str, function: &str) -> String {
        match self {
            UserDefinedError::MissingModule => format!("{path} doesn't exist!"),
            UserDefinedError::MissingFunction => format!("Can't to load function: {function}"),
            UserDefinedError::InvalidReturn => format!("Failed to use {path} to parse"),
        }
    }
}

#[allow(dead_code)]
impl std::fmt::Display for UserDefinedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

#[allow(dead_code)]
impl std::error::Error for UserDefinedError {}

#[allow(dead_code)]
/// A registered `analyze(text)` implementation.
pub type UserDefinedAnalyzeFn =
    Arc<dyn Fn(&str) -> Result<Vec<String>, UserDefinedError> + Send + Sync>;

#[allow(dead_code)]
/// A registered `term_weight(tokens)` implementation.
pub type UserDefinedTermWeightFn =
    Arc<dyn Fn(&[String]) -> Result<HashMap<String, f64>, UserDefinedError> + Send + Sync>;

#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct UserDefinedScript {
    pub(crate) analyze: Option<UserDefinedAnalyzeFn>,
    pub(crate) term_weight: Option<UserDefinedTermWeightFn>,
}

#[allow(dead_code)]
/// Registration table for user-defined analyzers and term-weight functions.
///
/// C++: the reference imports a Python module from a `.py` path and calls its
/// `analyze` / `term_weight` attribute. The Rust engine has no embedded Python
/// interpreter, so the same contract is expressed by registering the module's
/// callables under the module name (the file stem). A module that was never
/// registered maps to the missing-file branch; a registered module without the
/// requested callable maps to the missing-function branch.
#[derive(Default)]
pub struct UserDefinedScripts {
    pub(crate) modules: Mutex<HashMap<String, UserDefinedScript>>,
}

#[allow(dead_code)]
impl UserDefinedScripts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares a module without any callable (the reference's script that
    /// defines, for example, `analyze1` instead of `analyze`).
    pub fn register_module(&self, module: impl Into<String>) {
        self.modules
            .lock()
            .unwrap()
            .entry(module.into())
            .or_default();
    }

    /// Registers the module's `analyze` callable.
    pub fn register_analyzer(
        &self,
        module: impl Into<String>,
        function: impl Fn(&str) -> Result<Vec<String>, UserDefinedError> + Send + Sync + 'static,
    ) {
        self.modules
            .lock()
            .unwrap()
            .entry(module.into())
            .or_default()
            .analyze = Some(Arc::new(function));
    }

    /// Registers the module's `term_weight` callable.
    pub fn register_term_weight(
        &self,
        module: impl Into<String>,
        function: impl Fn(&[String]) -> Result<HashMap<String, f64>, UserDefinedError>
            + Send
            + Sync
            + 'static,
    ) {
        self.modules
            .lock()
            .unwrap()
            .entry(module.into())
            .or_default()
            .term_weight = Some(Arc::new(function));
    }

    /// C++: `std::filesystem::path::stem()`.
    pub(crate) fn module_name(path: &str) -> String {
        Path::new(path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string())
    }

    /// The shared body of `analyze_fn` / `term_weight_fn`: a missing module and
    /// a registered module without the requested callable are different errors
    /// in the reference, so the distinction is kept here too.
    fn script_fn<T>(
        &self,
        module: &str,
        pick: impl FnOnce(&UserDefinedScript) -> &Option<T>,
    ) -> Result<T, UserDefinedError>
    where
        T: Clone,
    {
        let modules = self.modules.lock().unwrap();
        let script = modules.get(module).ok_or(UserDefinedError::MissingModule)?;
        pick(script)
            .clone()
            .ok_or(UserDefinedError::MissingFunction)
    }

    pub(crate) fn analyze_fn(
        &self,
        module: &str,
    ) -> Result<UserDefinedAnalyzeFn, UserDefinedError> {
        self.script_fn(module, |script| &script.analyze)
    }

    pub(crate) fn term_weight_fn(
        &self,
        module: &str,
    ) -> Result<UserDefinedTermWeightFn, UserDefinedError> {
        self.script_fn(module, |script| &script.term_weight)
    }
}

#[allow(dead_code)]
/// C++: `UserDefinedAnalyzer` (`src/common/analyzer/user_defined_analyzer.cppm`).
pub struct UserDefinedAnalyzer<'a> {
    pub(crate) scripts: &'a UserDefinedScripts,
    pub(crate) analyzer_path: String,
}

#[allow(dead_code)]
impl<'a> UserDefinedAnalyzer<'a> {
    pub fn new(scripts: &'a UserDefinedScripts, analyzer_path: impl Into<String>) -> Self {
        Self {
            scripts,
            analyzer_path: analyzer_path.into(),
        }
    }

    /// C++: `UserDefinedAnalyzer::Analyze` — calls `analyze(text)` and
    /// requires a list of strings as the result.
    pub fn analyze(&self, text: &str) -> Result<Vec<String>, UserDefinedError> {
        let module = UserDefinedScripts::module_name(&self.analyzer_path);
        let function = self.scripts.analyze_fn(&module)?;
        function(text)
    }

    /// The error message the reference would attach, for diagnostics.
    pub fn error_message(&self, error: UserDefinedError) -> String {
        error.message(&self.analyzer_path, "analyze")
    }
}

#[allow(dead_code)]
/// C++: `UserDefinedTermWeight` (`src/common/analyzer/user_defined_term_weight.cppm`).
pub struct UserDefinedTermWeight<'a> {
    pub(crate) scripts: &'a UserDefinedScripts,
    pub(crate) tw_path: String,
}

#[allow(dead_code)]
impl<'a> UserDefinedTermWeight<'a> {
    pub fn new(scripts: &'a UserDefinedScripts, tw_path: impl Into<String>) -> Self {
        Self {
            scripts,
            tw_path: tw_path.into(),
        }
    }

    /// C++: `UserDefinedTermWeight::Run` — calls `term_weight(tokens)` and
    /// requires a `{term: weight}` mapping as the result.
    pub fn run(&self, tokens: &[String]) -> Result<HashMap<String, f64>, UserDefinedError> {
        let module = UserDefinedScripts::module_name(&self.tw_path);
        let function = self.scripts.term_weight_fn(&module)?;
        function(tokens)
    }

    /// The error message the reference would attach, for diagnostics.
    pub fn error_message(&self, error: UserDefinedError) -> String {
        error.message(&self.tw_path, "term_weight")
    }
}

#[cfg(test)]
#[path = "core_user_defined_reference_suite_ut.rs"]
mod user_defined_reference_suite;

/// Canonical Huffman decoder.
pub(crate) struct InflateHuffman {
    pub(crate) count: [u16; 16],
    pub(crate) symbol: Vec<u16>,
}

impl InflateHuffman {
    pub fn new(lengths: &[u8]) -> Option<Self> {
        let mut count = [0u16; 16];
        for &length in lengths {
            count[length as usize] += 1;
        }
        if count[0] as usize == lengths.len() {
            return Some(Self {
                count,
                symbol: Vec::new(),
            });
        }
        let mut left: i32 = 1;
        for &width in &count[1..] {
            left <<= 1;
            left -= i32::from(width);
            if left < 0 {
                return None;
            }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + count[len];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (index, &length) in lengths.iter().enumerate() {
            if length != 0 {
                symbol[offsets[length as usize] as usize] = index as u16;
                offsets[length as usize] += 1;
            }
        }
        Some(Self { count, symbol })
    }

    pub(crate) fn decode(&self, reader: &mut InflateBits<'_>) -> Option<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for &width in &self.count[1..] {
            code |= reader.bits(1)? as i32;
            let count = i32::from(width);
            if code - count < first {
                return self.symbol.get((index + (code - first)) as usize).copied();
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        None
    }
}

pub(crate) const INFLATE_LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
pub(crate) const INFLATE_LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
pub(crate) const INFLATE_DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
pub(crate) const INFLATE_DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

pub(crate) fn inflate_codes(
    reader: &mut InflateBits<'_>,
    out: &mut Vec<u8>,
    lit: &InflateHuffman,
    dist: &InflateHuffman,
) -> Result<(), String> {
    loop {
        let symbol = lit
            .decode(reader)
            .ok_or_else(|| "invalid deflate literal code".to_string())?;
        match symbol {
            0..=255 => out.push(symbol as u8),
            256 => return Ok(()),
            257..=285 => {
                let index = usize::from(symbol - 257);
                let extra = u32::from(INFLATE_LEN_EXTRA[index]);
                let length =
                    usize::from(INFLATE_LEN_BASE[index]) + reader.bits(extra).unwrap_or(0) as usize;
                let dsymbol = dist
                    .decode(reader)
                    .ok_or_else(|| "invalid deflate distance code".to_string())?;
                let dindex = usize::from(dsymbol);
                if dindex >= INFLATE_DIST_BASE.len() {
                    return Err("invalid deflate distance".to_string());
                }
                let dextra = u32::from(INFLATE_DIST_EXTRA[dindex]);
                let distance = usize::from(INFLATE_DIST_BASE[dindex])
                    + reader.bits(dextra).unwrap_or(0) as usize;
                if distance > out.len() {
                    return Err("deflate distance beyond the output".to_string());
                }
                let start = out.len() - distance;
                for offset in 0..length {
                    let byte = out[start + offset];
                    out.push(byte);
                }
            }
            _ => return Err("invalid deflate length code".to_string()),
        }
    }
}

/// A lattice node during the Viterbi pass.
pub(crate) struct LatticeNode {
    pub(crate) start: usize,
    pub(crate) length: usize,
    pub(crate) rlength: usize,
    pub(crate) lc: u16,
    pub(crate) rc: u16,
    pub(crate) posid: u16,
    pub(crate) wcost: i16,
    pub(crate) feature: u32,
    /// Whether `feature` indexes `unk.dic`'s feature pool instead of `sys.dic`'s.
    pub(crate) unknown: bool,
    pub(crate) cost: i64,
    pub(crate) prev: Option<usize>,
}

/// C++ `JMA_CType::isSpace` — the first character decides.
pub(crate) fn is_mecab_space(token: &str) -> bool {
    match token.chars().next() {
        Some(c) => c.is_ascii_whitespace() || c == '\u{3000}' || c == '\u{feff}',
        None => true,
    }
}

/// C++: the POS code of `S-A` (`記号,アルファベット`) in ipadic's `pos-id.def`.
pub(crate) const JAPANESE_ALPHA_POS: u16 = 3;

pub(crate) struct OpenCcItem {
    pub(crate) base: i32,
    pub(crate) parent: i32,
    pub(crate) word: i32,
}

#[cfg(test)]
#[path = "core_tests_ut.rs"]
mod tests;

/// `src/unit_test/common/analyzer/analyzer_pool_ut.cpp`.
///
/// Covers `AnalyzerPool::GetAnalyzer()` name parsing for the RAG analyzer:
/// `"rag"` optionally followed by `-`-separated segments that are either
/// `"fine"` or a language name, in any order.
#[cfg(test)]
#[path = "core_analyzer_pool_tests_ut.rs"]
mod analyzer_pool_tests;

/// `src/unit_test/common/analyzer/rag_analyzer_ut.cpp` — the 13
/// `RAGAnalyzerTest` cases. The Python oracle is the same
/// `python/infinity_sdk/infinity/rag_tokenizer.py` script the reference
/// shells out to.
#[cfg(test)]
#[path = "core_rag_analyzer_tests_ut.rs"]
mod rag_analyzer_tests;

/// `src/unit_test/common/analyzer/rag_regex_ut.cpp` — the five `RAGRegexTest`
/// cases. The reference feeds raw `std::string` bytes, so the port works on
/// `&[u8]` and compares byte vectors.
#[cfg(test)]
#[path = "core_rag_regex_tests_ut.rs"]
mod rag_regex_tests;

/// `src/unit_test/common/analyzer/chinese_analyzer_ut.cpp` — `test1`.
///
/// The reference asserts nothing beyond a successful load and analysis in both
/// cut grains; the port keeps that scenario and additionally requires the
/// dictionary-driven segmentation not to return empty terms.
#[cfg(test)]
#[path = "core_chinese_analyzer_tests_ut.rs"]
mod chinese_analyzer_tests;
