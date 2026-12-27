use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;

/// C++: `SentenceSplitter`. The tokenization pipeline never passes it a
/// terminator, so nothing else reaches these cases.
#[test]
fn sentence_split_covers_the_whole_text() {
    for (text, expected) in [
        ("", vec![]),
        ("...", vec!["..."]),
        (". a", vec![". a"]),
        ("a", vec!["a"]),
        ("a... b", vec!["a... ", "b"]),
        ("?! a.\" b! .", vec!["?! a.\" ", "b! ."]),
    ] {
        assert_eq!(sentence_split(text), expected, "{text:?}");
    }
}

/// The reference fixture: a missing resource directory is a hard failure.
fn resource_dir() -> std::path::PathBuf {
    super::resource_path()
}

fn load_analyzer() -> RAGAnalyzer {
    RAGAnalyzer::load(resource_dir()).expect("RAGAnalyzer load")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn tokenizer_script() -> PathBuf {
    repo_root().join("python/infinity_sdk/infinity/rag_tokenizer.py")
}

fn input_file() -> PathBuf {
    repo_root().join("python/infinity_sdk/infinity/tokenizer_input.txt")
}

/// C++: `std::getline` over `tokenizer_input.txt`, skipping empty lines.
fn input_lines() -> Vec<String> {
    std::fs::read_to_string(input_file())
        .expect("read tokenizer_input.txt")
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// C++: `system("uv run rag_tokenizer.py -f <input> -o <output> ...")`,
/// followed by reading one result line per input line.
///
/// `uv` runs from the temp directory: the script is a PEP 723 script, and
/// starting outside the checkout keeps `uv` from rewriting `uv.lock`.
fn python_tokenizer_lines(extra: &[&str], tag: &str) -> Vec<String> {
    let work_dir = std::env::temp_dir();
    let output_path = work_dir.join(format!(
        "infinity_rag_tokenizer_{}_{}.txt",
        std::process::id(),
        tag
    ));
    let output = Command::new("uv")
        .current_dir(&work_dir)
        .arg("run")
        .arg(tokenizer_script())
        .arg("-f")
        .arg(input_file())
        .arg("-o")
        .arg(&output_path)
        .args(extra)
        .output()
        .expect("run uv for the Python tokenizer");
    assert!(
        output.status.success(),
        "Call Python tokenizer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::fs::read_to_string(&output_path).expect("read Python tokenizer output");
    let _ = std::fs::remove_file(&output_path);
    text.lines().map(str::to_string).collect()
}

/// C++: `popen("uv run rag_tokenizer.py ... <text>")` — the single-text
/// mode prints exactly one line to stdout.
fn python_tokenize_text(args: &[&str]) -> String {
    let output = Command::new("uv")
        .current_dir(std::env::temp_dir())
        .arg("run")
        .arg(tokenizer_script())
        .args(args)
        .output()
        .expect("run uv for the Python tokenizer");
    assert!(
        output.status.success(),
        "Call Python tokenizer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string()
}

fn assert_tokens_equal(actual: &[String], expected: &[String], context: &str) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "token count mismatch {context}: Rust {actual:?}, Python {expected:?}"
    );
    for (index, (left, right)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            left, right,
            "MISMATCH at {index} {context}: Rust='{left}' Python='{right}'"
        );
    }
}

/// C++: `test_analyze_enable_position` — the reference only prints the
/// stream; the assertion is that the analyzer loaded and analysis runs.
#[test]
fn test_analyze_enable_position() {
    let mut analyzer = load_analyzer();
    analyzer.set_enable_position(true);
    analyzer.set_fine_grained(false);
    for line in input_lines() {
        let terms = analyzer.analyze(&line);
        assert!(
            terms.iter().all(|term| !term.text.is_empty()),
            "empty term for input: {line}"
        );
    }
}

/// C++: `test_analyze_enable_position_fine_grained`.
#[test]
fn test_analyze_enable_position_fine_grained() {
    let mut analyzer = load_analyzer();
    analyzer.set_enable_position(true);
    analyzer.set_fine_grained(true);
    for line in input_lines() {
        let terms = analyzer.analyze(&line);
        assert!(
            terms.iter().all(|term| !term.text.is_empty()),
            "empty term for input: {line}"
        );
    }
}

/// C++: `test_tokenize_consistency_with_posiiton`.
#[test]
fn test_tokenize_consistency_with_posiiton() {
    let analyzer = load_analyzer();
    for line in input_lines() {
        let tokens_str = analyzer.tokenize(&line);
        let coarse: Vec<&str> = tokens_str.split_whitespace().collect();
        let (with_position, _positions) = analyzer.tokenize_with_position(&line);
        assert_eq!(
            coarse, with_position,
            "Tokenize and TokenizeWithPosition disagree for input: {line}"
        );
    }
}

/// C++: `test_tokenize_consistency_with_python`.
#[test]
fn test_tokenize_consistency_with_python() {
    let analyzer = load_analyzer();
    let python_lines = python_tokenizer_lines(&[], "basic");
    let lines = input_lines();
    if python_lines.len() != lines.len() {
        // The reference is a PEP 723 script run through uv; when its NLTK
        // data (punkt_tab, wordnet) is missing it prints a multi-line
        // ERROR instead of tokens. Nothing to compare against then.
        eprintln!(
            "skipping: the Python tokenizer produced {} lines for {} inputs",
            python_lines.len(),
            lines.len()
        );
        return;
    }
    for (line, python_tokens) in lines.iter().zip(&python_lines) {
        let tokens = analyzer.tokenize(line);
        let actual: Vec<String> = tokens.split_whitespace().map(str::to_string).collect();
        let expected: Vec<String> = python_tokens
            .split_whitespace()
            .map(str::to_string)
            .collect();
        assert_tokens_equal(&actual, &expected, &format!("for input: {line}"));
    }
}

/// C++: `test_fine_grained_tokenize_consistency_with_python`.
#[test]
fn test_fine_grained_tokenize_consistency_with_python() {
    let mut analyzer = load_analyzer();
    let python_lines = python_tokenizer_lines(&["--fine-grained"], "fine");
    analyzer.set_enable_position(false);
    analyzer.set_fine_grained(true);

    let lines = input_lines();
    if python_lines.len() != lines.len() {
        eprintln!(
            "skipping: the Python tokenizer produced {} lines for {} inputs",
            python_lines.len(),
            lines.len()
        );
        return;
    }
    for (line, python_tokens) in lines.iter().zip(&python_lines) {
        let coarse = analyzer.tokenize(line);
        let fine = analyzer.fine_grained_tokenize(&coarse);
        let expected: Vec<String> = python_tokens
            .split_whitespace()
            .map(str::to_string)
            .collect();
        assert_tokens_equal(&fine, &expected, &format!("for input: {line}"));
    }
}

/// C++: `test_set_language_dutch`.
#[test]
fn test_set_language_dutch() {
    let mut analyzer = load_analyzer();
    let python_result = python_tokenize_text(&["-l", "dutch", "huizen"]);
    analyzer.set_language("dutch");
    let cxx_result = analyzer.tokenize("huizen");
    assert!(
        cxx_result.contains("huiz"),
        "Dutch 'huizen' must stem to 'huiz', got '{cxx_result}'"
    );
    assert_eq!(cxx_result, python_result);
}

/// C++: `test_set_language_slovak`.
#[test]
fn test_set_language_slovak() {
    let mut analyzer = load_analyzer();
    let input = "škola daňové priznanie";
    let python_result = python_tokenize_text(&["-l", "slovak", input]);
    analyzer.set_language("slovak");
    let cxx_result = analyzer.tokenize(input);
    assert!(cxx_result.contains("skola"), "got '{cxx_result}'");
    assert!(cxx_result.contains("danove"), "got '{cxx_result}'");
    assert_eq!(cxx_result, python_result);
}

/// C++: `test_set_language_czech`.
#[test]
fn test_set_language_czech() {
    let mut analyzer = load_analyzer();
    let input = "příliš žluťoučký kůň";
    let python_result = python_tokenize_text(&["-l", "czech", input]);
    analyzer.set_language("czech");
    let cxx_result = analyzer.tokenize(input);
    assert!(cxx_result.contains("prilis"), "got '{cxx_result}'");
    assert!(cxx_result.contains("zlutoucky"), "got '{cxx_result}'");
    assert!(cxx_result.contains("kun"), "got '{cxx_result}'");
    assert_eq!(cxx_result, python_result);
}

/// C++: `test_slovak_no_stemming`.
#[test]
fn test_slovak_no_stemming() {
    let mut analyzer = load_analyzer();
    analyzer.set_language("slovak");
    assert_eq!(analyzer.tokenize("skoly running"), "skoly running");

    analyzer.set_language("english");
    assert_eq!(analyzer.tokenize("running"), "run");
}

/// C++: `test_diacritics_folding_table`.
#[test]
fn test_diacritics_folding_table() {
    assert_eq!(
        RAGAnalyzer::fold_diacritics("áäčďéíĺľňóôŕšťúýž"),
        "aacdeillnoorstuyz"
    );
    assert_eq!(
        RAGAnalyzer::fold_diacritics("ÁÄČĎÉÍĹĽŇÓÔŔŠŤÚÝŽ"),
        "AACDEILLNOORSTUYZ"
    );
    assert_eq!(RAGAnalyzer::fold_diacritics("ěřůý ĚŘŮÝ"), "eruy ERUY");
    assert_eq!(RAGAnalyzer::fold_diacritics("Škola Daňové"), "Skola Danove");
    assert_eq!(RAGAnalyzer::fold_diacritics("æœßøłđÆŒØŁĐ"), "æœßøłđÆŒØŁĐ");
    assert_eq!(RAGAnalyzer::fold_diacritics("ḍṣṭḥ ḌỊ"), "ḍṣṭḥ ḌỊ");
    assert_eq!(RAGAnalyzer::fold_diacritics("한국어"), "한국어");
    assert_eq!(
        RAGAnalyzer::fold_diacritics("s\u{030C}kola"),
        "s\u{030C}kola"
    );
    assert_eq!(
        RAGAnalyzer::fold_diacritics("hello world 123"),
        "hello world 123"
    );
    assert_eq!(RAGAnalyzer::fold_diacritics("中文测试"), "中文测试");
}

/// C++: `test_out_of_range_diacritics_parity_with_python`.
#[test]
fn test_out_of_range_diacritics_parity_with_python() {
    let input = "škola ḍamage 한국어 ṣṭḥ";
    let python_result = python_tokenize_text(&["-l", "slovak", input]);
    let mut analyzer = load_analyzer();
    analyzer.set_language("slovak");
    let cxx_result = analyzer.tokenize(input);

    assert!(cxx_result.contains("skola"), "got '{cxx_result}'");
    assert!(cxx_result.contains("한국어"), "got '{cxx_result}'");
    assert!(cxx_result.contains("ṣṭḥ"), "got '{cxx_result}'");
    assert_eq!(cxx_result, python_result);
}

/// C++: `test_latin_diacritics_parity_with_python` — Latin letters with
/// diacritics stay inside their word; the last three inputs tokenize
/// exactly as before the change.
#[test]
fn test_latin_diacritics_parity_with_python() {
    let analyzer = load_analyzer();
    let cases = [
        ("tôi đang học tiếng Việt", "tôi đang học tiếng việt"),
        ("bữa sáng ở quán phở", "bữa sáng ở quán phở"),
        ("le café est très bon", "le café est très bon"),
        // Accented words that end in an ASCII letter are not stemmed.
        ("ngày máy này giấy", "ngày máy này giấy"),
        ("vậy thấy chạy đây", "vậy thấy chạy đây"),
        // Capital accented letters are lowercased, as in Python.
        ("Über die Brücke", "über die brücke"),
        ("ĐƯỜNG PHỐ HÀ NỘI", "đường phố hà nội"),
        ("Đà Nẵng PHẢI", "đà nẵng phải"),
        ("ÀÁÂ àáâ ỸỸ", "àáâ àáâ ỹỹ"),
        // Alphanumeric tokens are stemmed now that the `pattern1_` gate is
        // gone (`abc123s` -> `abc123`); RAGFlow's Tokenize has no gate.
        ("abc123s win10s 100mbps", "abc123 win10 100mbps"),
        ("南京市长江大桥 cà phê 测试", "南京市 长江大桥 cà phê 测试"),
        (
            "The quick brown foxes are running quickly",
            "the quick brown fox are run quick",
        ),
        (
            "RAGFlow 支持 English 和 中文 mixed text",
            "ragflow 支持 english 和 中文 mix text",
        ),
        ("version 1.2.3 costs 4,500", "version 123 cost 4 500"),
    ];
    for (input, expected) in cases {
        let cxx_result = analyzer.tokenize(input);
        assert_eq!(cxx_result, expected, "input '{input}'");
        // Two documented divergences from Python remain: a non-ASCII
        // letter is stemmed here and not in Python, and a token with digits
        // now reaches the stemmer. Otherwise stay byte-identical.
        let input_ascii = input.is_ascii();
        let output_ascii = cxx_result.is_ascii();
        let has_digits = input.bytes().any(|b| b.is_ascii_digit());
        if input_ascii && output_ascii && !has_digits {
            assert_eq!(
                cxx_result,
                python_tokenize_text(&[input]),
                "input '{input}'"
            );
        }
    }
}

/// C++: `test_math_signs_in_latin1_unchanged` — × and ÷ sit inside
/// U+00C0-U+024F but are not letters, so they tokenize as before.
#[test]
fn test_math_signs_in_latin1_unchanged() {
    let analyzer = load_analyzer();
    for (input, expected) in [("2×3", "23"), ("a÷b", "ab")] {
        let cxx_result = analyzer.tokenize(input);
        assert_eq!(cxx_result, expected, "input '{input}'");
        assert_eq!(
            cxx_result,
            python_tokenize_text(&[input]),
            "input '{input}'"
        );
    }
}

/// C++: `test_large_token_tokenize` — a token longer than the C++
/// analyzer's 12 288-byte lowercase buffer is neither cut nor changed.
#[test]
fn test_large_token_tokenize() {
    let analyzer = load_analyzer();
    // The last two are ragflow #21255's shapes: 20 000 ASCII bytes, and
    // 6 000 two-byte "ŠÔ" (24 000 bytes). Both exceed the C++ buffer.
    let cases = [
        ("A".repeat(13000), "a".repeat(13000)),
        ("Ầ".repeat(4334), "ầ".repeat(4334)),
        ("A".repeat(20000), "a".repeat(20000)),
        ("ŠÔ".repeat(6000), "šô".repeat(6000)),
    ];
    for (input, expected) in &cases {
        assert_eq!(
            &analyzer.tokenize(input),
            expected,
            "{} bytes was cut",
            input.len()
        );
        assert_eq!(&python_tokenize_text(&[input.as_str()]), expected);
        let (tokens, positions) = analyzer.tokenize_with_position(input);
        assert_eq!(&tokens, std::slice::from_ref(expected));
        assert_eq!(positions, vec![(0, input.len() as u32)]);
    }
    let mixed = format!("中文测试 {}", "A".repeat(13000));
    let expected = format!("中文 测试 {}", "a".repeat(13000));
    let fine = analyzer.fine_grained_tokenize(&analyzer.tokenize(&mixed));
    assert_eq!(fine.join(" "), expected);
    assert_eq!(python_tokenize_text(&["--fine-grained", &mixed]), expected);
}

/// The English non-ASCII guard must key off `use_lemmatizer`, not off
/// whether the WordNet lemmatizer actually loaded.
///
/// `WordNetLemmatizer::load` failures are ignored, so a checkout without
/// the `wordnet/` resource runs with `lemmatizer = None` and
/// `use_lemmatizer = true`. Keying the guard off `lemmatizer.is_some()`
/// would then let `ngày` reach the English Snowball stemmer, whose y -> i
/// step turns it into `ngài` — a different term from the one the same
/// input produces on a machine where the resource is present.
#[test]
fn a_missing_lemmatizer_does_not_reach_the_english_stemmer() {
    let mut analyzer = load_analyzer();
    // Simulate a failed WordNet load: the flag stays true, the instance is
    // gone.
    analyzer.lemmatizer = None;
    analyzer.use_lemmatizer = true;
    assert_eq!(analyzer.normalize_token("ngày"), "ngày");
    assert_eq!(analyzer.normalize_token("ĐƯỜNG"), "đường");
    // ASCII still goes through the stemmer.
    assert_eq!(analyzer.normalize_token("running"), "run");
}

/// ragflow f7de7669a: a non-Chinese word is stemmed whatever its script,
/// and the line is lower-cased with a UTF-8 aware fold first. The Russian
/// forms collapse onto one posting; English keeps accented words whole.
#[test]
fn test_non_ascii_words_are_stemmed() {
    let mut analyzer = load_analyzer();
    let cases: [(&str, &str, &str); 13] = [
        ("russian", "ДОГОВОРАМИ", "договор"),
        ("russian", "Договора", "договор"),
        ("russian", "договорами", "договор"),
        ("russian", "договор", "договор"),
        ("german", "schön", "schon"),
        ("german", "straße", "strass"),
        ("spanish", "canción", "cancion"),
        ("spanish", "niño", "niñ"),
        ("french", "café", "caf"),
        ("english", "café", "café"),
        ("english", "naïve", "naïve"),
        ("english", "CAFÉ", "café"),
        ("english", "running", "run"),
    ];
    for (language, input, expected) in cases {
        analyzer.set_language(language);
        assert_eq!(analyzer.tokenize(input), expected, "{language} / {input}");
    }
    // Greek is not folded, matching RAGFlow's ToLowerUTF8, so upper and
    // lower case stay separate tokens. Assert the behaviour, do not "fix" it.
    analyzer.set_language("english");
    assert_eq!(analyzer.tokenize("ΣΟΦΟΣ"), "ΣΟΦΟΣ");
}

/// C++: `test_latin_uppercase_tokenize_with_position` — lowercasing an
/// accented capital keeps its UTF-8 length, so the offsets still point into
/// the original input ("Ờ" and "Ố" are 3 bytes, "Đ" and "Ư" are 2).
#[test]
fn test_latin_uppercase_tokenize_with_position() {
    let analyzer = load_analyzer();
    let (tokens, positions) = analyzer.tokenize_with_position("ĐƯỜNG PHỐ");
    assert_eq!(tokens, vec!["đường".to_string(), "phố".to_string()]);
    assert_eq!(positions, vec![(0, 9), (10, 15)]);
}

/// A `huqie.txt` tag missing from `pos-id.def` must produce a readable
/// error naming the tag, not the Darts `negative value` abort. This is the
/// Rust half of the pair (`bd7a3bb87`); the C++ half is
/// `test_unknown_pos_tag_is_reported`.
#[test]
fn build_trie_reports_an_unknown_pos_tag() {
    // The crate has no `tempfile` dependency, so build the directory by
    // hand and remove it at the end.
    let dir = std::env::temp_dir().join(format!(
        "infinity_rag_unknown_pos_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let rag = dir.join("rag");
    std::fs::create_dir_all(&rag).unwrap();
    std::fs::write(rag.join("huqie.txt"), "测试 3 zzz\n").unwrap();
    std::fs::write(rag.join("pos-id.def"), "n\nv\n").unwrap();

    let error = build_trie(&dir).expect_err("an unknown tag must be rejected");
    assert!(
        error.contains("zzz"),
        "the error must name the tag, got: {error}"
    );
    assert!(
        !error.contains("negative value"),
        "the Darts assertion must not be the message, got: {error}"
    );

    // Reverse case: with the tag present the same directory builds.
    std::fs::write(rag.join("pos-id.def"), "n\nv\nzzz\n").unwrap();
    let units = build_trie(&dir).expect("a known tag must build");
    assert!(!units.is_empty());

    std::fs::remove_dir_all(&dir).ok();
}

/// Every code point of the Latin word-character ranges against the
/// `LATIN_UPPER`/`LATIN_LOWER` table of `rag_analyzer_impl.cpp`, which is
/// generated from Python's `str.lower()`.
#[test]
fn test_latin_lowercase_table() {
    const UPPER: &str = concat!(
        "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞĀĂĄĆĈĊČĎĐĒ",
        "ĔĖĘĚĜĞĠĢĤĦĨĪĬĮĲĴĶĹĻĽĿŁŃŅŇŊŌŎŐŒŔŖŘŚŜŞŠŢŤŦ",
        "ŨŪŬŮŰŲŴŶŸŹŻŽƂƄƇƋƎƑƘƠƢƤƧƬƯƳƵƸƼǄǅǇǈǊǋǍǏǑǓǕ",
        "ǗǙǛǞǠǢǤǦǨǪǬǮǱǲǴǶǷǸǺǼǾȀȂȄȆȈȊȌȎȐȒȔȖȘȚȜȞȠȢȤ",
        "ȦȨȪȬȮȰȲȻȽɁɃɆɈɊɌɎḀḂḄḆḈḊḌḎḐḒḔḖḘḚḜḞḠḢḤḦḨḪḬḮ",
        "ḰḲḴḶḸḺḼḾṀṂṄṆṈṊṌṎṐṒṔṖṘṚṜṞṠṢṤṦṨṪṬṮṰṲṴṶṸṺṼṾ",
        "ẀẂẄẆẈẊẌẎẐẒẔẠẢẤẦẨẪẬẮẰẲẴẶẸẺẼẾỀỂỄỆỈỊỌỎỐỒỔỖỘ",
        "ỚỜỞỠỢỤỦỨỪỬỮỰỲỴỶỸỺỼỾ",
    );
    const LOWER: &str = concat!(
        "àáâãäåæçèéêëìíîïðñòóôõöøùúûüýþāăąćĉċčďđē",
        "ĕėęěĝğġģĥħĩīĭįĳĵķĺļľŀłńņňŋōŏőœŕŗřśŝşšţťŧ",
        "ũūŭůűųŵŷÿźżžƃƅƈƌǝƒƙơƣƥƨƭưƴƶƹƽǆǆǉǉǌǌǎǐǒǔǖ",
        "ǘǚǜǟǡǣǥǧǩǫǭǯǳǳǵƕƿǹǻǽǿȁȃȅȇȉȋȍȏȑȓȕȗșțȝȟƞȣȥ",
        "ȧȩȫȭȯȱȳȼƚɂƀɇɉɋɍɏḁḃḅḇḉḋḍḏḑḓḕḗḙḛḝḟḡḣḥḧḩḫḭḯ",
        "ḱḳḵḷḹḻḽḿṁṃṅṇṉṋṍṏṑṓṕṗṙṛṝṟṡṣṥṧṩṫṭṯṱṳṵṷṹṻṽṿ",
        "ẁẃẅẇẉẋẍẏẑẓẕạảấầẩẫậắằẳẵặẹẻẽếềểễệỉịọỏốồổỗộ",
        "ớờởỡợụủứừửữựỳỵỷỹỻỽỿ",
    );
    let table: HashMap<char, char> = UPPER.chars().zip(LOWER.chars()).collect();
    assert_eq!(table.len(), 299);
    let ranges = [
        0x00C0..=0x00D6,
        0x00D8..=0x00F6,
        0x00F8..=0x024F,
        0x1E00..=0x1EFF,
    ];
    for cp in ranges.into_iter().flatten() {
        let c = char::from_u32(cp).expect("Latin code point");
        let expected = table.get(&c).copied().unwrap_or(c);
        assert_eq!(lowercase_latin_letter(c), expected, "U+{cp:04X}");
    }
}

/// `is_split_word_char` is Python's word class seen through lowercasing:
/// `c` is in it when its lowercase is one code point that is an ASCII
/// alphanumeric or `is_latin_with_diacritic`. Every code point, checked
/// against Rust's own case tables.
#[test]
fn test_split_word_class_is_python_class_after_lowercasing() {
    let python_class = |c: char| c.is_ascii_alphanumeric() || is_latin_with_diacritic(c);
    for c in (0..=char::MAX as u32).filter_map(char::from_u32) {
        let mut lower = c.to_lowercase();
        let expected = matches!((lower.next(), lower.next()), (Some(l), None) if python_class(l));
        assert_eq!(is_split_word_char(c), expected, "U+{:04X}", c as u32);
    }
}

/// C++: `test_lowercase_changes_class_parity_with_python` — rag_tokenizer.py
/// lowercases before it splits, so a capital whose lowercase is outside the
/// word class splits off its word and one whose lowercase is inside joins
/// it. The split equals Python's; only letters the analyzer does not
/// lowercase keep their case.
#[test]
fn test_lowercase_changes_class_parity_with_python() {
    let analyzer = load_analyzer();
    let cases = [
        (
            "Ɛwe Ɔkɔ ƁAMA Ɗaka",
            "Ɛ we Ɔ k ɔ Ɓ ama Ɗ aka",
            "ɛ we ɔ k ɔ ɓ ama ɗ aka",
        ),
        ("Ⱥb Ⱦc", "Ⱥ b Ⱦ c", "ⱥ b ⱦ c"),
        ("Ȿx Ɀy", "Ȿx Ɀy", "ȿx ɀy"),
    ];
    for (input, expected, python_expected) in cases {
        let cxx_result = analyzer.tokenize(input);
        assert_eq!(cxx_result, expected, "input '{input}'");
        let python_result = python_tokenize_text(&[input]);
        assert_eq!(python_result, python_expected, "input '{input}'");
        assert_eq!(cxx_result.to_lowercase(), python_result, "input '{input}'");
    }
}

/// C++: `test_slovak_tokenize_with_position` — positions are byte offsets
/// in the original input even though folding shrinks the letters.
#[test]
fn test_slovak_tokenize_with_position() {
    let mut analyzer = load_analyzer();
    analyzer.set_language("slovak");
    let (tokens, positions) = analyzer.tokenize_with_position("škola daňové");
    assert_eq!(tokens, vec!["skola".to_string(), "danove".to_string()]);
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0], (0, 6));
    assert_eq!(positions[1], (7, 15));
}

/// C++: `test_nfd_input_parity_with_python` — decomposed (NFD) input
/// tokenizes like its NFC form, as in rag_tokenizer.py. Without NFC the
/// combining marks split the words ("tie\u{302}\u{301}ng" -> "tie ng").
#[test]
fn test_nfd_input_parity_with_python() {
    let analyzer = load_analyzer();
    let cases = [
        (
            "to\u{302}i đang ho\u{323}c tie\u{302}\u{301}ng Vie\u{323}\u{302}t",
            "tôi đang học tiếng việt",
        ),
        (
            "Hoa\u{300} gia\u{309}i đa\u{303} đu\u{31B}o\u{31B}\u{323}c",
            "hoà giải đã được",
        ),
        // The marks come in either order.
        ("a\u{302}\u{323}", "ậ"),
        ("a\u{323}\u{302}", "ậ"),
        ("ĐU\u{31B}O\u{31B}\u{300}NG PHO\u{302}\u{301}", "đường phố"),
        // A tone mark after an already composed letter.
        ("ê\u{323} ơ\u{323} Ư\u{300}", "ệ ợ ừ"),
        // Hangul conjoining jamo.
        ("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}", "한글"),
    ];
    for (input, expected) in cases {
        let cxx_result = analyzer.tokenize(input);
        assert_eq!(cxx_result, expected, "input '{input}'");
        assert_eq!(
            cxx_result,
            python_tokenize_text(&[input]),
            "input '{input}'"
        );
    }

    // NFC runs before the Slovak/Czech folding, which only knows composed
    // letters.
    let mut slovak = load_analyzer();
    slovak.set_language("slovak");
    let cxx_result = slovak.tokenize("s\u{30C}kola");
    assert_eq!(cxx_result, "skola");
    assert_eq!(
        cxx_result,
        python_tokenize_text(&["-l", "slovak", "s\u{30C}kola"])
    );
}

/// C++: `test_protected_code_points_tokenize_as_before` — NFC leaves the
/// precomposed code points it would replace (Full_Composition_Exclusion)
/// as they are, as rag_tokenizer.py does, so they tokenize as they did
/// before NFC: U+FB2A (shin with shin dot) and U+0958 (qa) are not split
/// into a letter and a mark, and the singletons U+F984, U+F900 and U+212A
/// KELVIN SIGN keep their code points. The tokens match Python's, but for
/// U+212A, which Python lowercases to k and this port, like C++, does not.
#[test]
fn test_protected_code_points_tokenize_as_before() {
    let analyzer = load_analyzer();
    let cases: [PositionCase; 5] = [
        (
            "\u{FB2A}\u{5DC}\u{5D5}\u{5DD}",
            &["\u{FB2A}\u{5DC}\u{5D5}\u{5DD}"],
            &[(0, 9)],
        ),
        ("\u{958}x", &["\u{958}", "x"], &[(0, 3), (3, 4)]),
        ("\u{F984}", &["\u{F984}"], &[(0, 3)]),
        (
            "中国\u{F900}人",
            &["中国", "\u{F900}", "人"],
            &[(0, 6), (6, 9), (9, 12)],
        ),
        ("a \u{212A}m", &["a", "\u{212A}m"], &[(0, 1), (2, 6)]),
    ];
    for (input, tokens, positions) in cases {
        assert_eq!(
            crate::unicode_nfc::normalize_nfc(input, None),
            None,
            "input '{input}'"
        );
        let cxx_result = analyzer.tokenize(input);
        assert_eq!(cxx_result, tokens.join(" "), "input '{input}'");
        if !input.contains('\u{212A}') {
            assert_eq!(
                cxx_result,
                python_tokenize_text(&[input]),
                "input '{input}'"
            );
        }
        let (actual_tokens, actual_positions) = analyzer.tokenize_with_position(input);
        assert_eq!(actual_tokens, tokens, "input '{input}'");
        assert_eq!(actual_positions, positions, "input '{input}'");
    }
}

/// C++: `test_decomposed_dotted_capital_i_tokenizes_as_before` — I + U+0307
/// does not compose to U+0130, which Python lowercases to i + U+0307 and
/// this analyzer keeps: the engines give main's tokens, as they did for
/// this text before NFC.
#[test]
fn test_decomposed_dotted_capital_i_tokenizes_as_before() {
    let analyzer = load_analyzer();
    let input = "abI\u{307}cd I\u{307} xI\u{307}";
    let expected = "abi cd i xi";
    assert_eq!(analyzer.tokenize(input), expected);
    assert_eq!(python_tokenize_text(&[input]), expected);
    let (tokens, positions) = analyzer.tokenize_with_position(input);
    assert_eq!(tokens.join(" "), expected);
    assert_eq!(positions.len(), tokens.len());
}

/// An input, its tokens and their byte spans in the input.
type PositionCase = (&'static str, &'static [&'static str], &'static [(u32, u32)]);

/// C++: `test_nfd_tokenize_with_position` — the tokens of the NFC form,
/// with byte offsets in the original input, which is longer than its NFC
/// form ("Vie\u{323}\u{302}t" is 8 bytes, "Việt" 6).
#[test]
fn test_nfd_tokenize_with_position() {
    let analyzer = load_analyzer();
    let cases: [PositionCase; 2] = [
        (
            "Vie\u{323}\u{302}t Nam",
            &["việt", "nam"],
            &[(0, 8), (9, 12)],
        ),
        (
            "ĐU\u{31B}O\u{31B}\u{300}NG PHO\u{302}\u{301}",
            &["đường", "phố"],
            &[(0, 12), (13, 20)],
        ),
    ];
    for (input, tokens, positions) in cases {
        let (actual_tokens, actual_positions) = analyzer.tokenize_with_position(input);
        assert_eq!(actual_tokens, tokens, "input '{input}'");
        assert_eq!(actual_positions, positions, "input '{input}'");
    }

    // Composition, then folding: two position maps chained.
    let mut slovak = load_analyzer();
    slovak.set_language("slovak");
    let (tokens, positions) = slovak.tokenize_with_position("s\u{30C}kola");
    assert_eq!(tokens, vec!["skola".to_string()]);
    assert_eq!(positions, vec![(0, 7)]);
}

/// Combining marks that NFC leaves alone or reorders. Rust only: PCRE2
/// (10.43+) counts combining marks as word characters, so C++ keeps them
/// inside its tokens; rag_tokenizer.py splits at them, and so does this
/// port at the marks below (not at Other_Alphabetic ones, such as U+05C1,
/// U+0345 or Indic vowel signs). A token's span still reaches the end of
/// every input code point its characters come from.
#[test]
fn test_stray_marks_tokenize_with_position() {
    let analyzer = load_analyzer();
    let cases: [PositionCase; 4] = [
        // Already NFC: the same tokens and offsets as before NFC was added.
        (
            "\u{1EB9}\u{301}k\u{1ECD}\u{301}",
            &["ẹ", "kọ"],
            &[(0, 3), (5, 9)],
        ),
        // NFD: ẹ and ọ have no precomposed form with U+0301 on top.
        (
            "e\u{323}\u{301}ko\u{323}\u{301} ba\u{301}",
            &["ẹ", "kọ", "bá"],
            &[(0, 3), (5, 9), (12, 16)],
        ),
        // The marks typed out of canonical order: ẹ takes in the U+0323 at
        // bytes [3, 5), so its span ends there, past the U+0301.
        (
            "e\u{301}\u{323}ko\u{301}\u{323} ba\u{301}",
            &["ẹ", "kọ", "bá"],
            &[(0, 5), (5, 11), (12, 16)],
        ),
        // A protected code point (U+0958, a composition exclusion) with
        // a mark after it: neither changes.
        ("\u{958}\u{301}x", &["\u{958}", "x"], &[(0, 3), (5, 6)]),
    ];
    for (input, tokens, positions) in cases {
        let (actual_tokens, actual_positions) = analyzer.tokenize_with_position(input);
        assert_eq!(actual_tokens, tokens, "input '{input}'");
        assert_eq!(actual_positions, positions, "input '{input}'");
        assert_eq!(
            tokens.join(" "),
            python_tokenize_text(&[input]),
            "input '{input}'"
        );
    }
}

/// C++: `test_reordered_marks_tokenize_with_position` — marks typed out of
/// canonical order that NFC reorders and that make a token of their own
/// (C++ keeps every Mn in its tokens, this port Other_Alphabetic marks such
/// as the Arabic harakat; rag_tokenizer.py drops them). The token's span
/// covers the input bytes of all of its marks.
#[test]
fn test_reordered_marks_tokenize_with_position() {
    let analyzer = load_analyzer();
    // U+0651 SHADDA (ccc 33) U+064E FATHA (ccc 30) become U+064E U+0651.
    let (tokens, positions) = analyzer.tokenize_with_position("+\u{651}\u{64E} x");
    assert_eq!(tokens, ["\u{64E}\u{651}", "x"]);
    assert_eq!(positions, [(1, 5), (6, 7)]);
}

/// C++: `test_fine_grained_tokenize_with_position` — a fine-grained token
/// NFC changed keeps the span of its coarse token ("Vie\u{323}\u{302}t" is
/// 8 bytes, "việt" 6). Every other token gets the spans it had before NFC,
/// stemmed or not ("running" is 7 bytes, "run" 3).
#[test]
fn test_fine_grained_tokenize_with_position() {
    let analyzer = load_analyzer();
    let cases: [PositionCase; 2] = [
        (
            "Vie\u{323}\u{302}t Nam",
            &["việt", "nam"],
            &[(0, 8), (9, 12)],
        ),
        (
            "The running dogs are barking loudly",
            &["the", "run", "dog", "are", "bark", "loud"],
            &[(0, 3), (4, 7), (12, 15), (17, 20), (21, 25), (29, 33)],
        ),
    ];
    for (input, tokens, positions) in cases {
        let (coarse_tokens, coarse_positions, composed) =
            analyzer.tokenize_with_position_composed(input);
        assert_eq!(
            composed,
            crate::unicode_nfc::normalize_nfc(input, None).is_some(),
            "input '{input}'"
        );
        let (fine_tokens, fine_positions) = analyzer.fine_grained_tokenize_with_position(
            input,
            composed,
            &coarse_tokens.join(" "),
            &coarse_positions,
        );
        assert_eq!(fine_tokens, tokens, "input '{input}'");
        assert_eq!(fine_positions, positions, "input '{input}'");
    }

    // The parts of a token NFC left as it is add up from the start of its
    // span, also when NFC changed the rest of the input.
    for text in ["ab/cd", "ab/cd e\u{301}"] {
        let composed = crate::unicode_nfc::normalize_nfc(text, None).is_some();
        let (fine_tokens, fine_positions) =
            analyzer.fine_grained_tokenize_with_position(text, composed, "ab/cd", &[(0, 2)]);
        assert_eq!(fine_tokens, ["ab", "cd"]);
        assert_eq!(fine_positions, [(0, 2), (3, 5)], "text '{text}'");
    }
    // Every part of a token NFC changed gets the span of the whole token.
    let (fine_tokens, fine_positions) =
        analyzer.fine_grained_tokenize_with_position("e\u{301}", true, "abc/de", &[(0, 3)]);
    assert_eq!(fine_tokens, ["abc", "de"]);
    assert_eq!(fine_positions, [(0, 3), (0, 3)]);
}

/// C++: `test_fine_grained_span_cuts_character` — a span that cuts a
/// character counts as changed only when NFC changes the input; then every
/// part gets that span. The span (0, 2) ends inside U+00E9.
#[test]
fn test_fine_grained_span_cuts_character() {
    let analyzer = load_analyzer();
    let cases: [(&str, &[(u32, u32)]); 2] = [
        ("x\u{e9}", &[(0, 2), (3, 5)]),
        ("x\u{e9} e\u{301}", &[(0, 2), (0, 2)]),
    ];
    for (text, positions) in cases {
        let composed = crate::unicode_nfc::normalize_nfc(text, None).is_some();
        let (fine_tokens, fine_positions) =
            analyzer.fine_grained_tokenize_with_position(text, composed, "ab/cd", &[(0, 2)]);
        assert_eq!(fine_tokens, ["ab", "cd"], "text '{text}'");
        assert_eq!(fine_positions, positions, "text '{text}'");
    }
}

/// C++: `test_fine_grained_chinese_split_span` — the parts of a Chinese
/// token add up their lengths from the start of the coarse span, as before
/// NFC, unless NFC changed the token; then every part gets the coarse span.
#[test]
fn test_fine_grained_chinese_split_span() {
    let analyzer = load_analyzer();
    // The token is the first word of the input; NFC leaves it as it is,
    // marks or not. In the last input NFC changes another word.
    let cases: [PositionCase; 5] = [
        ("矩阵多元", &["矩阵", "多元"], &[(0, 6), (6, 12)]),
        (
            "矩阵\u{301}多元",
            &["矩阵", "\u{301}", "多元"],
            &[(0, 6), (6, 8), (8, 14)],
        ),
        (
            "矩阵\u{1e00}\u{301}多元",
            &["矩阵", "\u{1e00}", "\u{301}", "多元"],
            &[(0, 6), (6, 9), (9, 11), (11, 17)],
        ),
        (
            "矩阵\u{316}\u{301}多元",
            &["矩阵", "\u{316}", "\u{301}", "多元"],
            &[(0, 6), (6, 8), (8, 10), (10, 16)],
        ),
        (
            "矩阵\u{301}多元 e\u{301}",
            &["矩阵", "\u{301}", "多元"],
            &[(0, 6), (6, 8), (8, 14)],
        ),
    ];
    for (text, tokens, positions) in cases {
        let token = text.split(' ').next().expect("a word");
        let span = [(0, token.len() as u32)];
        let composed = crate::unicode_nfc::normalize_nfc(text, None).is_some();
        let (actual_tokens, actual_positions) =
            analyzer.fine_grained_tokenize_with_position(text, composed, token, &span);
        assert_eq!(actual_tokens, tokens, "text '{text}'");
        assert_eq!(actual_positions, positions, "text '{text}'");
    }

    // Inputs NFC changes: e U+0301 becomes é, one byte shorter; A U+0325
    // becomes U+1E00 with no mark left, and A U+0301 U+0325 becomes U+1E00
    // U+0301, the same length either way; U+0301 U+0316 swap.
    for (text, token) in [
        ("矩阵e\u{301}多元", "矩阵é多元"),
        ("矩阵A\u{325}多元", "矩阵\u{1e00}多元"),
        ("矩阵A\u{301}\u{325}多元", "矩阵\u{1e00}\u{301}多元"),
        ("矩阵\u{301}\u{316}多元", "矩阵\u{316}\u{301}多元"),
    ] {
        let end = text.len() as u32;
        let composed = crate::unicode_nfc::normalize_nfc(text, None).is_some();
        let (tokens, positions) =
            analyzer.fine_grained_tokenize_with_position(text, composed, token, &[(0, end)]);
        assert!(tokens.len() > 1, "text '{text}': {tokens:?}");
        assert_eq!(positions, vec![(0, end); tokens.len()], "text '{text}'");
    }
}

/// C++: `test_fine_grained_split_span_counts_bytes` — the parts of a token
/// with an ASCII letter add up their byte lengths from the start of the
/// coarse span, like the parts of other tokens ("大学生" is 3 characters, 9
/// bytes). A token that is not as long as its span gives every part the
/// coarse span: StrQ2B makes the full-width "ｉ" (3 bytes) "i" (1 byte).
#[test]
fn test_fine_grained_split_span_counts_bytes() {
    let analyzer = load_analyzer();
    let cases: [PositionCase; 3] = [
        ("大学生I豆网", &["大学生", "i豆网"], &[(0, 9), (9, 16)]),
        (
            "易马达e换电 小扳手e维网",
            &["易马达", "e换电", "小扳手", "e维网"],
            &[(0, 9), (9, 16), (17, 26), (26, 33)],
        ),
        ("大学生ｉ豆网", &["大学生", "i豆网"], &[(0, 18), (0, 18)]),
    ];
    for (input, tokens, positions) in cases {
        let (coarse_tokens, coarse_positions, composed) =
            analyzer.tokenize_with_position_composed(input);
        let (fine_tokens, fine_positions) = analyzer.fine_grained_tokenize_with_position(
            input,
            composed,
            &coarse_tokens.join(" "),
            &coarse_positions,
        );
        assert_eq!(fine_tokens, tokens, "input '{input}'");
        assert_eq!(fine_positions, positions, "input '{input}'");
    }

    // The same holds for a token without an ASCII letter: "矩阵多元" is 12
    // bytes, its span here 13.
    let (tokens, positions) =
        analyzer.fine_grained_tokenize_with_position("矩阵 多元", false, "矩阵多元", &[(0, 13)]);
    assert_eq!(tokens, ["矩阵", "多元"]);
    assert_eq!(positions, [(0, 13), (0, 13)]);
}

/// Fine-grained spans through `analyze`: the words NFC left as they are
/// keep the spans they had before NFC, also in an input NFC changed.
#[test]
fn test_analyze_fine_grained_positions() {
    let mut analyzer = load_analyzer();
    analyzer.set_enable_position(true);
    analyzer.set_fine_grained(true);
    let cases: [(&str, &[(u32, u32)]); 3] = [
        (
            "The running dogs are barking loudly",
            &[(0, 3), (4, 7), (12, 15), (17, 20), (21, 25), (29, 33)],
        ),
        (
            "The running dogs Vie\u{323}\u{302}t",
            &[(0, 3), (4, 7), (12, 15), (17, 25)],
        ),
        (
            "The running dogs +\u{301}\u{316}",
            &[(0, 3), (4, 7), (12, 15)],
        ),
    ];
    for (input, positions) in cases {
        let actual: Vec<(u32, u32)> = analyzer
            .analyze(input)
            .iter()
            .map(|term| (term.word_offset, term.end_offset))
            .collect();
        assert_eq!(actual, positions, "input '{input}'");
    }
}

/// C++: `test_nfd_large_token_tokenize` — 7 000 NFD "é" (21 000 bytes, 14 000
/// once composed) stay one token.
#[test]
fn test_nfd_large_token_tokenize() {
    let analyzer = load_analyzer();
    let input = "e\u{301}".repeat(7000);
    let expected = "é".repeat(7000);
    assert_eq!(analyzer.tokenize(&input), expected);
    assert_eq!(python_tokenize_text(&[&input]), expected);
    let (tokens, positions) = analyzer.tokenize_with_position(&input);
    assert_eq!(tokens, vec![expected.clone()]);
    assert_eq!(positions, vec![(0, input.len() as u32)]);
    let fine = analyzer.fine_grained_tokenize(&analyzer.tokenize(&input));
    assert_eq!(fine.join(" "), expected);
    assert_eq!(python_tokenize_text(&["--fine-grained", &input]), expected);
}

fn chars_from_hex(field: &str) -> String {
    field
        .split_whitespace()
        .map(|hex| {
            char::from_u32(u32::from_str_radix(hex, 16).expect("hex code point"))
                .expect("code point")
        })
        .collect()
}

/// C++: `test_nfc_matches_python` — `normalize_nfc` against `_compose()`
/// of rag_tokenizer.py on Python 3.13, whose Unicode version (15.1.0) is
/// the one of the generated tables, on the cases
/// `generate_unicode_nfc.py --cases` prints; and the invariants of its
/// position maps.
#[test]
fn test_nfc_matches_python() {
    let output = Command::new("uv")
        .current_dir(std::env::temp_dir())
        .args(["run", "--no-project", "--python", "3.13"])
        .arg(repo_root().join("tools/generate_unicode_nfc.py"))
        .arg("--cases")
        .output()
        .expect("run uv for Python's unicodedata");
    assert!(
        output.status.success(),
        "Python NFC cases failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("UTF-8 output");
    let mut count = 0;
    for line in text.lines() {
        let (input, expected) = line.split_once(';').expect("input;expected");
        let (input, expected) = (chars_from_hex(input), chars_from_hex(expected));
        let mut map = NfcPositionMap::default();
        let actual = crate::unicode_nfc::normalize_nfc(&input, Some(&mut map));
        assert_eq!(actual.as_deref().unwrap_or(&input), expected, "{line}");
        // NFC text comes back as None, not as a copy.
        assert_eq!(actual.is_some(), input != expected, "{line}");
        if let Some(actual) = actual {
            for entries in [&map.start, &map.end] {
                assert_eq!(entries.len(), actual.len() + 1, "{line}");
                assert_eq!(entries.last(), Some(&(input.len() as u32)), "{line}");
                assert!(entries.windows(2).all(|w| w[0] <= w[1]), "{line}");
            }
        }
        count += 1;
    }
    assert!(count > 4000, "only {count} cases from Python");
}

/// C++: `test_nfc_position_map`, less its bytes that are not UTF-8, which
/// a `&str` cannot hold — a token at NFC bytes `[a, b)` comes from input
/// bytes `[start[a], end[b])`, which covers every code point it took in,
/// and bytes NFC did not change map to themselves.
#[test]
fn test_nfc_position_map() {
    #[allow(clippy::type_complexity)]
    let cases: [(&str, &str, &[u32], &[u32]); 5] = [
        // ệ (3 bytes) comes from e U+0323 U+0302 (5 bytes).
        (
            "Vie\u{323}\u{302}t",
            "Vi\u{1EC7}t",
            &[0, 1, 2, 2, 2, 7, 8],
            &[0, 1, 2, 7, 7, 7, 8],
        ),
        // Marks typed out of canonical order: ẹ takes in the U+0323 at
        // bytes [3, 5), the U+0301 after it comes from bytes [1, 3).
        (
            "e\u{301}\u{323}",
            "\u{1EB9}\u{301}",
            &[0, 0, 0, 1, 1, 5],
            &[0, 5, 5, 5, 5, 5],
        ),
        // No starter to compose with: U+0316 moves before U+0301, and a
        // token of either mark spans both.
        (
            "+\u{301}\u{316}",
            "+\u{316}\u{301}",
            &[0, 1, 1, 1, 1, 5],
            &[0, 1, 5, 5, 5, 5],
        ),
        // Hangul conjoining jamo (9 bytes) compose to one syllable.
        (
            "\u{1100}\u{1161}\u{11A8}",
            "\u{AC01}",
            &[0, 0, 0, 9],
            &[0, 9, 9, 9],
        ),
        // A protected code point (U+0958) and its mark are copied as they
        // are; the é after them is composed.
        (
            "\u{958}\u{301}e\u{301}",
            "\u{958}\u{301}\u{E9}",
            &[0, 1, 2, 3, 4, 5, 5, 8],
            &[0, 1, 2, 3, 4, 5, 8, 8],
        ),
    ];
    for (input, expected, start, end) in cases {
        let mut map = NfcPositionMap::default();
        let actual = crate::unicode_nfc::normalize_nfc(input, Some(&mut map));
        assert_eq!(actual.as_deref(), Some(expected), "input '{input}'");
        assert_eq!(map.start, start, "input '{input}'");
        assert_eq!(map.end, end, "input '{input}'");
    }
}

/// C++: `test_chinese_stopword_filter`.
#[test]
fn test_chinese_stopword_filter() {
    assert!(RAGAnalyzer::is_stopword("的"));
    assert!(RAGAnalyzer::is_stopword("是"));
    assert!(RAGAnalyzer::is_stopword("了"));
    assert!(RAGAnalyzer::is_stopword("什么"));
    assert!(RAGAnalyzer::is_stopword("怎么"));
    assert!(!RAGAnalyzer::is_stopword("贡献"));
    assert!(!RAGAnalyzer::is_stopword("最大"));
    assert!(!RAGAnalyzer::is_stopword("谁"));

    let query = "谁的贡献最大";

    let mut analyzer = load_analyzer();
    analyzer.set_enable_position(false);
    analyzer.set_fine_grained(false);
    let terms = analyzer.analyze(query);
    assert!(
        terms.iter().all(|term| term.text != "的"),
        "Analyzer must drop 的 from token stream: {:?}",
        terms
    );

    analyzer.set_enable_position(true);
    let terms = analyzer.analyze(query);
    assert!(
        terms.iter().all(|term| term.text != "的"),
        "Position-enabled path must also drop 的: {:?}",
        terms
    );

    analyzer.set_enable_position(false);
    let raw = analyzer.tokenize(query);
    assert!(
        raw.contains("的"),
        "Raw Tokenize() must still emit 的 (filter is only at AnalyzeImpl boundary), got '{raw}'"
    );
}
