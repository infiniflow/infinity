use super::*;

/// A missing resource directory is a hard failure rather than a skip,
/// matching the reference: CI always mounts it, so skipping would turn a
/// broken resource setup into a green run.
///
/// `INFINITY_RESOURCE_PATH` names a resource checkout
/// (`~/codebase/workspace/resource` on a dev box); the shipped
/// `/usr/share/infinity/resource` otherwise.
fn resource_dir() -> std::path::PathBuf {
    super::resource_path()
}

/// Coarse tokenization keeps this as one token, fine-grained tokenization
/// splits it into "中华" + "人民共和国".
const GRAIN_PROBE: &str = "中华人民共和国";

fn resource_available() -> bool {
    resource_dir().is_dir()
}

/// C++: `AnalyzerPoolTest::GetRAGAnalyzer`.
fn get_rag_analyzer(name: &str) -> Option<RAGAnalyzer> {
    match AnalyzerPool::instance().get_analyzer(name) {
        Ok(Analyzer::Rag(analyzer)) => Some(analyzer),
        Ok(_) => panic!("GetAnalyzer(\"{name}\") did not return a RAGAnalyzer"),
        Err(status) => panic!("GetAnalyzer(\"{name}\") failed: {status}"),
    }
}

/// A missing resource is reported by its path, before anything is loaded;
/// one that does not load carries the text C++ `RAGAnalyzer::Load` has for
/// it (`rag_analyzer_impl.cpp:823-892`).
#[test]
fn a_rag_load_failure_names_the_resource_that_failed() {
    let root = std::env::temp_dir().join(format!("rag-load-failure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let failure = || match RAGAnalyzer::load(&root) {
        Ok(_) => "loaded".to_string(),
        Err(RagError::MissingFile(path)) => format!(
            "missing {}",
            path.strip_prefix(&root).expect("under the root").display()
        ),
        Err(RagError::Load { reference, .. }) => reference.to_string(),
        Err(RagError::Poisoned) => "poisoned".to_string(),
    };
    let dict = root.join("rag/huqie.txt");
    let pos_def = root.join("rag/pos-id.def");

    std::fs::create_dir_all(root.join("rag")).unwrap();
    assert_eq!(failure(), "missing rag/huqie.txt");
    std::fs::write(&dict, "two fields\n").unwrap();
    assert_eq!(failure(), "missing rag/pos-id.def");
    // Present, but not a file that can be read: the lookups still come
    // first.
    std::fs::create_dir(&pos_def).unwrap();
    assert_eq!(failure(), "missing wordnet");
    std::fs::create_dir(root.join("wordnet")).unwrap();
    assert_eq!(failure(), "missing opencc");
    std::fs::create_dir(root.join("opencc")).unwrap();
    assert_eq!(failure(), "Failed to load RAGAnalyzer POS definition");
    std::fs::remove_dir(&pos_def).unwrap();
    std::fs::write(&pos_def, "u\n").unwrap();
    assert_eq!(failure(), "Failed to load RAGAnalyzer analyzer");
    // The dictionary is good now; `opencc/` is still empty.
    std::fs::write(&dict, "的 1000 u\n").unwrap();
    assert_eq!(failure(), "Failed to load OpenCC");

    std::fs::remove_dir_all(&root).unwrap();
}

/// C++: `AnalyzerPoolTest::AnalyzeToTokens` — `Analyze()` is the only place
/// fine-grained tokenization is observable; `Tokenize()` is always coarse.
fn analyze_to_tokens(analyzer: &RAGAnalyzer, text: &str) -> Vec<String> {
    analyzer
        .analyze(text)
        .into_iter()
        .map(|term| term.text)
        .collect()
}

/// The port's build has to reproduce the reference's file, not merely an
/// equivalent trie: the reference ships huqie.trie because building it takes
/// a while, and a directory without it must end up with the same bytes. The
/// reference's own build is byte-reproducible (verified against
/// third_party/darts/darts.h), so this pins the port to it.
#[test]
fn test_rag_trie_rebuild_matches_the_shipped_file() {
    let root = resource_dir();
    if !root.is_dir() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let built = build_trie(&root).expect("build the trie");
    let shipped_path = root.join("rag/huqie.trie");
    let shipped = std::fs::read(&shipped_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", shipped_path.display()));
    assert_eq!(built.len(), shipped.len(), "unit count differs");
    assert!(
        built == shipped,
        "rebuilt trie differs from the shipped file"
    );
}

/// The RAG analyzer converts traditional to simplified before it segments
/// (rag_analyzer_impl.cpp:1834). Without the OpenCC stage the tokens keep
/// the source script, so this only passes once the stage is wired in.
#[test]
fn test_rag_converts_traditional_before_segmenting() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let traditional = get_rag_analyzer("rag").expect("rag analyzer");
    let simplified = get_rag_analyzer("rag").expect("rag analyzer");
    // Traditional input and its simplified twin segment identically.
    assert_eq!(
        analyze_to_tokens(&traditional, "臺灣大學的學生"),
        analyze_to_tokens(&simplified, "台湾大学的学生")
    );
    let tokens = analyze_to_tokens(&traditional, "漢字測試");
    assert_eq!(tokens, analyze_to_tokens(&simplified, "汉字测试"));
    // And the stage really runs: without it the tokens would keep the
    // traditional characters (the assertion above would still pass only if
    // both sides skipped it, so the flag checks the wiring itself).
    RAG_CONVERTED.with(|converted| converted.set(false));
    let _ = analyze_to_tokens(&traditional, "漢字測試");
    assert!(
        RAG_CONVERTED.with(|converted| converted.get()),
        "the RAG analyzer did not run the OpenCC stage"
    );
    // The offsets still point into the original input.
    let terms = traditional.analyze("漢字 測試");
    assert!(!terms.is_empty());
    assert_eq!(terms[0].word_offset, 0);
}

#[test]
fn test_rag_default_is_english_and_coarse() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = get_rag_analyzer("rag").expect("rag analyzer");

    // English stemming is on by default.
    assert_eq!(analyzer.tokenize("running"), "run");
    // Diacritics are not folded for the default language.
    assert!(analyzer.tokenize("škola").contains("kola"));
    assert!(!analyzer.tokenize("škola").contains("skola"));
    // Coarse grain.
    assert_eq!(
        analyze_to_tokens(&analyzer, GRAIN_PROBE),
        vec!["中华人民共和国".to_string()]
    );
}

#[test]
fn test_rag_fine_keeps_english_stemming() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = get_rag_analyzer("rag-fine").expect("rag-fine analyzer");

    assert_eq!(analyzer.tokenize("running"), "run");
    assert_eq!(
        analyze_to_tokens(&analyzer, GRAIN_PROBE),
        vec!["中华".to_string(), "人民共和国".to_string()]
    );
}

#[test]
fn test_rag_slovak_folds_and_disables_stemming() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = get_rag_analyzer("rag-slovak").expect("rag-slovak analyzer");

    assert_eq!(analyzer.tokenize("škola"), "skola");
    assert_eq!(analyzer.tokenize("daňové priznanie"), "danove priznanie");
    // No stemming for Slovak.
    assert_eq!(analyzer.tokenize("running"), "running");
    // Still coarse without a "fine" segment.
    assert_eq!(
        analyze_to_tokens(&analyzer, GRAIN_PROBE),
        vec!["中华人民共和国".to_string()]
    );
}

#[test]
fn test_rag_czech_folds_and_disables_stemming() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = get_rag_analyzer("rag-czech").expect("rag-czech analyzer");

    assert_eq!(analyzer.tokenize("škola"), "skola");
    assert_eq!(
        analyzer.tokenize("příliš žluťoučký kůň"),
        "prilis zlutoucky kun"
    );
    assert_eq!(analyzer.tokenize("running"), "running");
    assert_eq!(
        analyze_to_tokens(&analyzer, GRAIN_PROBE),
        vec!["中华人民共和国".to_string()]
    );
}

#[test]
fn test_rag_language_and_fine_in_both_orders() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    let expected = vec![
        "skola".to_string(),
        "中华".to_string(),
        "人民共和国".to_string(),
    ];
    for name in [
        "rag-czech-fine",
        "rag-fine-czech",
        "rag-slovak-fine",
        "rag-fine-slovak",
    ] {
        let analyzer = get_rag_analyzer(name).expect(name);
        assert_eq!(analyzer.tokenize("škola"), "skola", "{name}");
        assert_eq!(analyzer.tokenize("running"), "running", "{name}");
        assert_eq!(
            analyze_to_tokens(&analyzer, &format!("škola {GRAIN_PROBE}")),
            expected,
            "{name}"
        );
    }
}

#[test]
fn test_rag_unknown_segment_falls_back_to_legacy() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    // Unknown languages, an empty segment and a stray trailing '-' must not
    // crash and must leave the legacy English/coarse behaviour in place.
    for name in [
        "rag-",
        "rag--",
        "rag-slovakk",
        "rag-klingon",
        "rag-nosuchlang",
    ] {
        let analyzer = get_rag_analyzer(name).expect(name);
        assert_eq!(analyzer.tokenize("running"), "run", "{name}");
        assert!(!analyzer.tokenize("škola").contains("skola"), "{name}");
        assert_eq!(
            analyze_to_tokens(&analyzer, GRAIN_PROBE),
            vec!["中华人民共和国".to_string()],
            "{name}"
        );
    }

    // An unknown segment next to "fine" still selects fine-grained.
    let analyzer = get_rag_analyzer("rag-klingon-fine").expect("rag-klingon-fine");
    assert_eq!(analyzer.tokenize("running"), "run");
    assert_eq!(
        analyze_to_tokens(&analyzer, GRAIN_PROBE),
        vec!["中华".to_string(), "人民共和国".to_string()]
    );
}

#[test]
fn test_rag_analyzers_are_independent() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            resource_dir().display()
        );
    }
    // Every GetAnalyzer() call copies the cached prototype; a
    // language-specific instance must not leak its settings into the next
    // one handed out.
    let slovak = get_rag_analyzer("rag-slovak").expect("rag-slovak analyzer");
    assert_eq!(slovak.tokenize("škola"), "skola");

    let english = get_rag_analyzer("rag").expect("rag analyzer");
    assert_eq!(english.tokenize("running"), "run");
    assert!(!english.tokenize("škola").contains("skola"));

    // The Slovak instance is unaffected by the later English one.
    assert_eq!(slovak.tokenize("daňové"), "danove");
}

/// `standard-porter` runs the reference's `STEM_LANG_PORT`, the 1980
/// Porter stemmer - not rust-stemmers' `English`, which is Porter2. The
/// two disagree exactly where Porter2 revised the rules, so these words
/// pin the choice: Porter2 answers `sky`/`tie`, the reference `ski`/`ti`.
#[test]
fn standard_porter_stems_with_the_original_porter() {
    assert_eq!(standard_stemmer("porter"), Stemmer::Porter);
    assert_eq!(standard_stemmer("PORTER"), Stemmer::Porter);
    assert_eq!(
        standard_stemmer("english"),
        Stemmer::Snowball(rust_stemmers::Algorithm::English)
    );
    let mut analyzer = StandardAnalyzer::new();
    analyzer.init_stemmer(Stemmer::Porter);
    let texts: Vec<String> = analyzer
        .analyze("skies ties ability")
        .into_iter()
        .map(|term| term.text)
        .collect();
    // A differing stem is emitted next to the lowercased word.
    assert_eq!(texts, vec!["skies", "ski", "ties", "ti", "ability", "abil"]);
}

/// C++ `AnalyzerPool::GetAnalyzer`, name by name: the family is matched
/// case sensitively (the reference hashes the bytes before the first `-`),
/// `chinese`/`ik`/`traditional` take only the exact `-fine`, `standard`
/// compares its language case insensitively, `keyword`/`whitespace` keep
/// the delimiter bytes verbatim, `ngram` follows `strtol` (a numeric prefix
/// is enough, the value is truncated to `u32`) and `sparsegram` validates
/// its window like `ParseSparseGramAnalyzerName`. Nothing here touches the
/// resource files: only the name grammar is asserted.
#[test]
fn analyzer_name_grammar_matches_the_reference() {
    use AnalyzerName::*;
    let accepted: &[(&str, AnalyzerName<'_>)] = &[
        ("rag", Rag),
        ("rag-fine", Rag),
        ("rag-fine-czech", Rag),
        ("rag-", Rag),
        ("rag--", Rag),
        ("standard", Standard { language: "" }),
        ("standard-", Standard { language: "" }),
        (
            "standard-english",
            Standard {
                language: "english",
            },
        ),
        // `IEquals` is the one case-insensitive suffix comparison.
        ("standard-PORTER", Standard { language: "PORTER" }),
        (
            "standard-english-x",
            Standard {
                language: "english-x",
            },
        ),
        ("chinese", Chinese { fine: false }),
        ("chinese-fine", Chinese { fine: true }),
        // `strcmp(rest, "-fine")`: `chinese-FINE` stays coarse.
        ("chinese-FINE", Chinese { fine: false }),
        ("chinese-fine-x", Chinese { fine: false }),
        ("traditional", Traditional { fine: false }),
        ("traditional-fine", Traditional { fine: true }),
        ("ik", Ik { fine: false }),
        ("ik-fine", Ik { fine: true }),
        ("ik-FINE", Ik { fine: false }),
        ("keyword", Whitespace { delimiters: "" }),
        ("keyword-,", Whitespace { delimiters: "," }),
        ("keyword-@#$-", Whitespace { delimiters: "@#$-" }),
        ("whitespace", Whitespace { delimiters: "" }),
        ("whitespace-", Whitespace { delimiters: "" }),
        // Everything after the first '-' is the delimiter set, verbatim.
        ("whitespace--x", Whitespace { delimiters: "-x" }),
        ("whitespace-AB", Whitespace { delimiters: "AB" }),
        ("rankfeatures", RankFeatures),
        ("rankfeatures-x", RankFeatures),
        ("japanese", Japanese),
        ("japanese-fine", Japanese),
        ("korean", Korean),
        ("korean-anything", Korean),
        // `strtol`: leading spaces, sign, and a trailing non-digit are fine.
        ("ngram-3", NGram { n: 3 }),
        ("ngram-3x", NGram { n: 3 }),
        ("ngram- 3", NGram { n: 3 }),
        ("ngram-+3", NGram { n: 3 }),
        ("ngram-0003", NGram { n: 3 }),
        ("ngram-3-12", NGram { n: 3 }),
        // The reference stores `strtol`'s result in a `u32`, so a negative
        // value wraps; it is accepted, not rejected.
        ("ngram--1", NGram { n: u32::MAX }),
        (
            "sparsegram",
            SparseGram {
                min_n: 3,
                max_n: 12,
                fold: false,
            },
        ),
        (
            "sparsegram-fold",
            SparseGram {
                min_n: 3,
                max_n: 12,
                fold: true,
            },
        ),
        (
            "sparsegram-5",
            SparseGram {
                min_n: 5,
                max_n: 12,
                fold: false,
            },
        ),
        (
            "sparsegram-3-7-fold",
            SparseGram {
                min_n: 3,
                max_n: 7,
                fold: true,
            },
        ),
        (
            "sparsegram-fold-3-7",
            SparseGram {
                min_n: 3,
                max_n: 7,
                fold: true,
            },
        ),
        (
            "sparsegram-3-fold-fold",
            SparseGram {
                min_n: 3,
                max_n: 12,
                fold: true,
            },
        ),
        (
            "sparsegram-1024-1024",
            SparseGram {
                min_n: 1024,
                max_n: 1024,
                fold: false,
            },
        ),
    ];
    for (name, expected) in accepted {
        assert_eq!(parse_analyzer_name(name), Ok(expected.clone()), "{name}");
    }

    let rejected = [
        "",
        "-rag",
        // Case-sensitive family match.
        "Chinese",
        "RAG-fine",
        "Standard",
        "Sparsegram",
        "english",
        "traditionalchinese",
        "bogus",
        // `ngram` needs a '-' and a non-zero `strtol` result.
        "ngram",
        "ngram-",
        "ngram--",
        "ngram-0",
        "ngram-x",
        // `sparsegram`: empty segment, non-digit, third number, >1024, and
        // `min == 0` / `max < min` are all syntax errors.
        "sparsegram-0",
        "sparsegram-20",
        "sparsegram-1025",
        "sparsegram--3",
        "sparsegram-3-",
        "sparsegram-3x",
        "sparsegram-1-2-3",
        "sparsegram-3-FOLD",
    ];
    for name in rejected {
        assert!(
            parse_analyzer_name(name).is_err(),
            "{name} must be rejected"
        );
    }

    // The two `ngram` failures are distinct in the reference.
    assert_eq!(
        parse_analyzer_name("ngram").unwrap_err().to_string(),
        "NGRAM-number, but it is ngram."
    );
    assert_eq!(
        parse_analyzer_name("ngram-0").unwrap_err().to_string(),
        "NGRAM-number, number > 0, but it is ngram-0."
    );
    assert_eq!(
        parse_analyzer_name("sparsegram-0").unwrap_err().to_string(),
        "SPARSEGRAM[-min[-max]][-fold], but it is sparsegram-0."
    );
}

/// The suffix has to reach the analyzer, not just the parser: `ngram-3x`
/// tokenises like `ngram-3`, the delimiter bytes keep their case, `fine` is
/// exact, and `sparsegram`'s window is the one the name asked for.
#[test]
fn analyzer_suffixes_reach_the_constructed_analyzers() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzers cannot be loaded",
            resource_dir().display()
        );
    }
    let terms = |name: &str, text: &str| -> Vec<String> {
        AnalyzerPool::instance()
            .get_analyzer(name)
            .unwrap_or_else(|error| panic!("GetAnalyzer({name}) failed: {error}"))
            .analyze(text)
            .into_iter()
            .map(|term| term.text)
            .collect()
    };

    // `strtol` takes the numeric prefix, so both names build `NGramAnalyzer(3)`.
    assert_eq!(terms("ngram-3x", "abcdef"), terms("ngram-3", "abcdef"));
    assert_eq!(terms("ngram-3x", "abcdef"), ["abc", "bcd", "cde", "def"]);
    // ... and a zero prefix is rejected instead of yielding no terms.
    assert!(AnalyzerPool::instance().get_analyzer("ngram-0x").is_err());

    // C++ `WhitespaceAnalyzer(delimiters)`: byte-exact, so `AB` is not `ab`.
    assert_eq!(terms("whitespace-AB", "aAbB"), ["a", "b"]);
    // A bare `keyword` keeps the whole value; with delimiters it splits.
    assert_eq!(terms("keyword", "a,b"), ["a,b"]);
    assert_eq!(terms("keyword-,", "a,b"), ["a", "b"]);

    // `chinese-FINE` is coarse (`strcmp`), `chinese-fine` splits further.
    let coarse = terms("chinese-FINE", GRAIN_PROBE);
    let fine = terms("chinese-fine", GRAIN_PROBE);
    assert_eq!(coarse, [GRAIN_PROBE]);
    assert!(fine.len() > coarse.len(), "{fine:?}");

    match AnalyzerPool::instance()
        .get_analyzer("sparsegram-3-7-fold")
        .expect("sparsegram-3-7-fold")
    {
        Analyzer::SparseGram(analyzer) => {
            assert_eq!(
                (analyzer.min_n, analyzer.max_n, analyzer.fold),
                (3, 7, true)
            );
        }
        other => panic!("expected a sparsegram analyzer, got {}", other.kind()),
    }
}

/// C++ `AnalyzerPool::GetAnalyzer`: every name family resolves to the
/// analyzer the reference constructs, including the MeCab- and OpenCC-backed
/// CJK families.
#[test]
fn test_analyzer_families_construct() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; the analyzers cannot be loaded",
            resource_dir().display()
        );
    }
    let cases: &[(&str, Option<&str>)] = &[
        ("rag", Some("rag")),
        ("rag-fine", Some("rag")),
        ("rag-czech-fine", Some("rag")),
        ("rag-slovak", Some("rag")),
        ("standard", Some("standard")),
        ("standard-english", Some("standard")),
        ("standard-french", Some("standard")),
        ("standard-porter", Some("standard")),
        ("ngram-3", Some("ngram")),
        ("ngram-3x", Some("ngram")),
        ("chinese", Some("chinese")),
        ("chinese-fine", Some("chinese")),
        ("ik", Some("ik")),
        ("ik-fine", Some("ik")),
        ("keyword", Some("whitespace")),
        ("keyword-,", Some("whitespace")),
        ("whitespace", Some("whitespace")),
        ("whitespace-#@$", Some("whitespace")),
        ("rankfeatures", Some("rankfeatures")),
        ("sparsegram", Some("sparsegram")),
        ("sparsegram-fold", Some("sparsegram")),
        ("sparsegram-3-12", Some("sparsegram")),
        ("sparsegram-3-12-fold", Some("sparsegram")),
        ("japanese", Some("japanese")),
        ("korean", Some("korean")),
        ("traditional", Some("traditional")),
        ("traditional-fine", Some("traditional")),
        // Not a family on either side: C++ hashes only whole prefixes.
        ("traditionalchinese", None),
        ("english", None),
        ("userdefined", None),
        ("ngram", None),
        ("bogus", None),
        // The family match is case sensitive (`Str2Int` hashes the bytes).
        ("Chinese", None),
        ("RAG-fine", None),
        ("Standard", None),
        // Numeric suffixes the reference rejects.
        ("ngram-0", None),
        ("ngram-x", None),
        ("sparsegram-0", None),
        ("sparsegram-20", None),
        ("sparsegram-1025", None),
        ("sparsegram--3", None),
    ];
    for (name, expected) in cases {
        let constructible = parse_analyzer_name(name).is_ok();
        match expected {
            Some(kind) => {
                assert!(constructible, "{name} must be accepted by DDL validation");
                let analyzer = AnalyzerPool::instance()
                    .get_analyzer(name)
                    .unwrap_or_else(|error| panic!("GetAnalyzer({name}) failed: {error}"));
                assert_eq!(analyzer.kind(), *kind, "{name}");
            }
            None => {
                assert!(!constructible, "{name} must be rejected by DDL validation");
                let error = AnalyzerPool::instance()
                    .get_analyzer(name)
                    .err()
                    .unwrap_or_else(|| panic!("GetAnalyzer({name}) must fail"));
                assert!(!error.is_empty(), "{name} must report a reason");
            }
        }
    }
}

/// `keyword`/`whitespace` split only on the listed bytes; the standard
/// analyzer keeps `@#$` as delimiters and `/` as a uniter.
#[test]
fn test_whitespace_analyzer_matches_reference() {
    let keyword = AnalyzerPool::instance().get_analyzer("keyword").unwrap();
    assert_eq!(
        keyword
            .analyze("2023-01-01  hello\tworld")
            .into_iter()
            .map(|term| term.text)
            .collect::<Vec<_>>(),
        vec!["2023-01-01", "hello", "world"]
    );

    let sharp = AnalyzerPool::instance()
        .get_analyzer("whitespace-#@$")
        .unwrap();
    // Only `#`, `@` and `$` split; the space does not.
    assert_eq!(
        sharp
            .analyze("a#b@c$d e")
            .into_iter()
            .map(|term| term.text)
            .collect::<Vec<_>>(),
        vec!["a", "b", "c", "d e"]
    );
}

/// C++ `RankFeaturesAnalyzer`: every object field becomes a weighted term.
#[test]
fn test_rankfeatures_analyzer_emits_weighted_terms() {
    let analyzer = AnalyzerPool::instance()
        .get_analyzer("rankfeatures")
        .unwrap();
    let terms = analyzer.analyze(r#"[{"Tag1":1},{"Tag2":2}]"#);
    assert_eq!(
        terms
            .iter()
            .map(|term| term.text.as_str())
            .collect::<Vec<_>>(),
        vec!["Tag1", "Tag2"]
    );
    assert_eq!(terms[0].word_offset, 0);
    assert_eq!(terms[1].word_offset, 1);
    // 1.0 and 2.0 round-trip through the 12-bit mantissa encoding.
    let smallfloat = (f32::to_bits(1.0f32) as i32) >> (23 - 12);
    assert_eq!(
        float122_to_uint16(1.0),
        (smallfloat - ((127 - 2) << 12)) as u16
    );
    assert!(terms[1].payload > terms[0].payload);
}

/// C++ `SparsegramAnalyzer`: dense scripts get one- and two-character
/// floor grams, and `-fold` adds the ASCII-lowercased copy.
#[test]
fn test_sparsegram_analyzer_emits_dense_floors_and_folds() {
    let analyzer = AnalyzerPool::instance()
        .get_analyzer("sparsegram-3-12")
        .unwrap();
    let grams: Vec<String> = analyzer
        .analyze("数据模型")
        .into_iter()
        .map(|term| term.text)
        .collect();
    assert!(grams.iter().any(|i| i == "数"), "{grams:?}");
    assert!(grams.iter().any(|i| i == "数据"), "{grams:?}");

    let folded = AnalyzerPool::instance()
        .get_analyzer("sparsegram-3-12-fold")
        .unwrap();
    // Selection is case-invariant (boundary bigrams are ASCII-folded
    // first), so every window selected for "ABCDEF" must also appear
    // lower-cased when `-fold` is on.
    let plain: Vec<String> = AnalyzerPool::instance()
        .get_analyzer("sparsegram-3-12")
        .unwrap()
        .analyze("ABCDEF")
        .into_iter()
        .map(|term| term.text)
        .collect();
    assert!(!plain.is_empty(), "expected selected windows");
    let grams: Vec<String> = folded
        .analyze("ABCDEF")
        .into_iter()
        .map(|term| term.text)
        .collect();
    for gram in &plain {
        assert!(
            grams.contains(&gram.to_ascii_lowercase()),
            "missing folded copy of {gram}: {grams:?}"
        );
    }
}

fn analyze_text(analyzer: &Analyzer, text: &str) -> Vec<String> {
    analyzer
        .analyze(text)
        .into_iter()
        .map(|term| term.text)
        .collect()
}

/// C++ `JapaneseAnalyzer` over `mecab/ipadic`: one-best MeCab segmentation
/// with the dictionary's own word boundaries. The expected tokens are the
/// reference engine's output for these sentences (ipadic + Viterbi).
#[test]
fn test_japanese_analyzer_segments_with_ipadic() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; ipadic cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = AnalyzerPool::instance().get_analyzer("japanese").unwrap();

    assert_eq!(
        analyze_text(&analyzer, "日本語の文章を解析する"),
        vec!["日本語", "の", "文章", "を", "解析", "する"]
    );
    assert_eq!(
        analyze_text(&analyzer, "東京都渋谷区に住んでいます"),
        vec!["東京", "都", "渋谷", "区", "に", "住ん", "で", "い", "ます"]
    );
    // The reference's classic longest/shortest-path discriminator.
    assert_eq!(
        analyze_text(&analyzer, "すもももももももものうち"),
        vec!["すもも", "も", "もも", "も", "もも", "の", "うち"]
    );
}

/// Alphabet runs are POS `S-A` (ipadic `記号,アルファベット`) and are
/// lower-cased by `CommonLanguageAnalyzer`; no stemmer is initialised for
/// this family, so "running" keeps its form.
#[test]
fn test_japanese_analyzer_lowercases_alphabet_runs() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; ipadic cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = AnalyzerPool::instance().get_analyzer("japanese").unwrap();
    assert_eq!(
        analyze_text(&analyzer, "I love Rust 2024年"),
        vec!["i", "love", "rust", "2024", "年"]
    );
    assert_eq!(
        analyze_text(&analyzer, "price: 3.14"),
        vec!["price", ":", "3.14"]
    );
}

/// C++ `KoreanAnalyzer` over `mecab/ko-dic`: morphemes come straight from
/// the MeCab lattice, with `SL` foreign-script tokens lower-cased.
#[test]
fn test_korean_analyzer_segments_with_ko_dic() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; ko-dic cannot be loaded",
            resource_dir().display()
        );
    }
    let analyzer = AnalyzerPool::instance().get_analyzer("korean").unwrap();

    assert_eq!(
        analyze_text(&analyzer, "안녕하세요"),
        vec!["안녕", "하", "세요"]
    );
    assert_eq!(
        analyze_text(&analyzer, "한국어 형태소 분석"),
        vec!["한국어", "형태소", "분석"]
    );
    assert_eq!(
        analyze_text(&analyzer, "서울에 갑니다"),
        vec!["서울", "에", "갑니다"]
    );
    // `Rust` is tagged `SL`, so it is lower-cased like the reference.
    assert_eq!(
        analyze_text(&analyzer, "Rust 언어를 배웁니다"),
        vec!["rust", "언어", "를", "배웁니다"]
    );
}

/// C++ `OpenCC` with `zht2zhs.ini`: phrase table first, character table
/// second, converted along OpenCC's shortest-path segmentation.
#[test]
fn test_opencc_converts_traditional_to_simplified() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; opencc cannot be loaded",
            resource_dir().display()
        );
    }
    let converter = OpenCcConverter::load(resource_dir()).unwrap();
    assert_eq!(converter.convert("漢字測試"), "汉字测试");
    assert_eq!(converter.convert("臺灣大學的學生"), "台湾大学的学生");
    assert_eq!(converter.convert("這個問題很難解決"), "这个问题很难解决");
    assert_eq!(converter.convert("軟體開發"), "软体开发");
    assert_eq!(converter.convert("記憶體與網路"), "记忆体与网路");
    // Simplified input is already in the target script.
    assert_eq!(converter.convert("汉字测试"), "汉字测试");
    assert_eq!(converter.convert(""), "");
}

/// A dictionary entry converts to its whole first candidate, as C++
/// `converter.c` copies `match_rs[0]` up to its NUL: a phrase keeps all
/// of its characters, and an entry with several candidates adds no NUL.
#[test]
fn test_opencc_converts_to_the_whole_first_candidate() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; opencc cannot be loaded",
            resource_dir().display()
        );
    }
    let converter = OpenCcConverter::load(resource_dir()).unwrap();
    // Phrase table entries.
    assert_eq!(converter.convert("一目瞭然"), "一目了然");
    assert_eq!(converter.convert("乾乾淨淨"), "干干净净");
    // Character table entries with two candidates (`沈`, `沉`).
    assert_eq!(converter.convert("沈靜下來"), "沈静下来");
    assert_eq!(converter.convert("瀋陽"), "沈阳");
}

/// C++ `TraditionalChineseAnalyzer::Parse`: convert, then run the jieba
/// analyzer over the simplified text. `traditional-fine` switches the
/// jieba cut grain.
#[test]
fn test_traditional_analyzer_converts_then_segments() {
    if !resource_available() {
        panic!(
            "Resource directory {} not available; opencc cannot be loaded",
            resource_dir().display()
        );
    }
    let chinese = AnalyzerPool::instance().get_analyzer("chinese").unwrap();
    let traditional = AnalyzerPool::instance()
        .get_analyzer("traditional")
        .unwrap();
    let Analyzer::Traditional(traditional_analyzer) = &traditional else {
        panic!("GetAnalyzer(\"traditional\") did not return a TraditionalChineseAnalyzer");
    };

    for text in ["漢字測試", "臺灣大學的學生", "這個問題很難解決", "軟體開發"]
    {
        let converted = traditional_analyzer.convert(text);
        assert_eq!(
            analyze_text(&traditional, text),
            analyze_text(&chinese, &converted),
            "conversion of {text} produced {converted}"
        );
    }

    assert_eq!(analyze_text(&traditional, "漢字測試"), vec!["汉字", "测试"]);

    let fine = AnalyzerPool::instance()
        .get_analyzer("traditional-fine")
        .unwrap();
    let Analyzer::Traditional(fine_analyzer) = &fine else {
        panic!("GetAnalyzer(\"traditional-fine\") did not return a TraditionalChineseAnalyzer");
    };
    assert_eq!(fine_analyzer.convert("臺灣大學"), "台湾大学");
    // Fine-grained jieba splits the converted text the same way
    // `chinese-fine` does; only the script conversion is added.
    let chinese_fine = AnalyzerPool::instance()
        .get_analyzer("chinese-fine")
        .unwrap();
    assert_eq!(
        analyze_text(&fine, "臺灣大學"),
        analyze_text(&chinese_fine, "台湾大学")
    );
}
