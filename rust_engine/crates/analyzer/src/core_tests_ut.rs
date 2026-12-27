use super::*;

fn texts(terms: &[Term]) -> Vec<(&str, u32)> {
    terms
        .iter()
        .map(|t| (t.text.as_str(), t.word_offset))
        .collect()
}

/// `src/unit_test/common/analyzer/standard_analyzer_ut.cpp::test1`.
#[test]
fn standard_analyzer_lowercases_without_stemming() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.init_stemmer_english();
    analyzer.set_extract_eng_stem(false);
    let terms = analyzer.analyze("Boost unit tests.");
    assert_eq!(texts(&terms), vec![("boost", 0), ("unit", 1), ("tests", 2)]);
}

/// `test2`: case-sensitive, no lower-case companion.
#[test]
fn standard_analyzer_keeps_the_source_case() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.set_extract_eng_stem(false);
    analyzer.set_case_sensitive(true, false);
    let terms = analyzer.analyze("Boost unit tests.");
    assert_eq!(texts(&terms), vec![("Boost", 0), ("unit", 1), ("tests", 2)]);
}

/// `test3`: the word and its stem share one position.
#[test]
fn standard_analyzer_emits_word_and_stem() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.init_stemmer_english();
    let terms = analyzer.analyze("Boost unit tests.");
    assert_eq!(
        texts(&terms),
        vec![("boost", 0), ("unit", 1), ("tests", 2), ("test", 2)]
    );
}

/// `test4`: case-sensitive with the lower-case companion.
#[test]
fn standard_analyzer_emits_case_and_lower_forms() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.set_extract_eng_stem(false);
    analyzer.set_case_sensitive(true, true);
    let terms = analyzer.analyze("Boost unit tests.");
    assert_eq!(
        texts(&terms),
        vec![("Boost", 0), ("boost", 0), ("unit", 1), ("tests", 2)]
    );
}

/// `test5`: a token whose stem equals its lower-case form is emitted once.
#[test]
fn standard_analyzer_deduplicates_the_stem() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.set_extract_eng_stem(false);
    let terms = analyzer.analyze("BoostBoostboostBoostboost unit tests.");
    assert_eq!(
        texts(&terms),
        vec![("boostboostboostboostboost", 0), ("unit", 1), ("tests", 2)]
    );
}

/// `test6`: a custom tokenizer config allows `-` inside a date.
#[test]
fn standard_analyzer_honours_the_tokenizer_config() {
    let mut analyzer = StandardAnalyzer::new();
    let mut config = TokenizeConfig::default();
    config.add_allows("-");
    config.add_divides("@#$");
    config.add_unites("/");
    analyzer.set_tokenizer_config(config);
    let terms = analyzer.analyze("2012-01-02 unit tests.");
    assert_eq!(
        texts(&terms),
        vec![("2012-01-02", 0), ("unit", 1), ("tests", 2)]
    );
}

/// `test7`: a large wiki extract is analyzed without panicking (the
/// reference asserts nothing there either).
#[test]
fn standard_analyzer_handles_a_large_extract() {
    let mut analyzer = StandardAnalyzer::new();
    analyzer.init_stemmer_english();
    analyzer.set_extract_eng_stem(true);
    analyzer.set_char_offset(true);
    let mut config = TokenizeConfig::default();
    config.add_allows("-");
    config.add_divides("@#$");
    config.add_unites("/");
    analyzer.set_tokenizer_config(config);
    let input = "{{Redirect|Anarchist|the fictional character|Anarchist (comics)}} \
             '''Anarchism''' is generally defined as the [[political philosophy]] which holds \
             the [[state (polity)|state]] to be undesirable, unnecessary, and harmful, \
             http://www.marxists.org/archive/malatesta/1930s/xx/toanarchy.htm \
             Anarchism as a Theory of Organization 2008-04-14";
    assert!(!analyzer.analyze(input).is_empty());
}
/// `src/unit_test/common/analyzer/ngram_analyzer_ut.cpp::test1`.
#[test]
fn ngram_two_slides_over_words() {
    let analyzer = NGramAnalyzer::new(2);
    let terms = analyzer.analyze("hello world  123");
    assert_eq!(
        texts(&terms),
        vec![
            ("he", 0),
            ("el", 1),
            ("ll", 2),
            ("lo", 3),
            ("wo", 4),
            ("or", 5),
            ("rl", 6),
            ("ld", 7),
            ("12", 8),
            ("23", 9)
        ]
    );
}

/// `ngram_analyzer_ut.cpp::test2` — single-character grams.
#[test]
fn ngram_one_emits_each_character() {
    let analyzer = NGramAnalyzer::new(1);
    let terms = analyzer.analyze("abc de  fg");
    assert_eq!(
        texts(&terms),
        vec![
            ("a", 0),
            ("b", 1),
            ("c", 2),
            ("d", 3),
            ("e", 4),
            ("f", 5),
            ("g", 6)
        ]
    );
}
