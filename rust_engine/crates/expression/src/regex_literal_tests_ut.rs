use super::*;

fn runs(p: &str, fold: bool) -> Vec<String> {
    extract_regex_literal_runs(p, false, fold)
}

/// Port of `regex_literal_extractor_ut.cpp`: the mandatory-run cases that
/// the regex index rewrite relies on.
#[test]
fn extracts_only_mandatory_runs() {
    assert!(runs("Nobel|nothing relevant", false).is_empty());
    assert!(runs("a|bcd|efg", false).is_empty());
    assert_eq!(runs("(?:Nobel|nothing) Prize", false), [" Prize"]);
    assert_eq!(runs("(?i:THE NOBEL) Prize", false), [" Prize"]);
    assert_eq!(runs("(?i:THE NOBEL) Prize", true), ["the nobel", " Prize"]);
    assert!(runs(r"\Qmain()\E", false).is_empty());
    assert_eq!(runs(r"ma\Cn", false), ["ma", "n"]);
    assert_eq!(runs(r"x\ay", false), ["x\u{7}y"]);
    assert_eq!(
        runs("colou?r of the (sky|sea)", false),
        ["colo", "r of the "]
    );
    assert_eq!(
        runs("error (reading|writing) file", false),
        ["error ", " file"]
    );
    assert_eq!(runs("fn (?:main)", false), ["fn ", "main"]);
    assert_eq!(runs("error\\Creading", false), ["error", "reading"]);
}

#[test]
fn sparsegram_analyzer_names() {
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-3-12"),
        Some((3, 12, false))
    );
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-3-12-fold"),
        Some((3, 12, true))
    );
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram"),
        Some((3, 12, false))
    );
    // `fold` is a segment of its own and may appear anywhere.
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-fold"),
        Some((3, 12, true))
    );
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-fold-5-8"),
        Some((5, 8, true))
    );
    // One number only sets the floor; the ceiling keeps its default.
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-5"),
        Some((5, 12, false))
    );
    // `ParseSparseGramAnalyzerName` bounds the window by 1024 inclusive.
    assert_eq!(
        parse_sparsegram_analyzer("sparsegram-1024-1024"),
        Some((1024, 1024, false))
    );

    assert_eq!(parse_sparsegram_analyzer("jieba"), None);
    // A suffix segment must be `fold` or a decimal number: an empty
    // segment, letters, a third number, >1024, and `min == 0` or
    // `max < min` are all syntax errors.
    for rejected in [
        "sparsegram-0",
        "sparsegram-20",
        "sparsegram-1025",
        "sparsegram--3",
        "sparsegram-3-",
        "sparsegram-3x",
        "sparsegram-1-2-3",
        "sparsegram-3-FOLD",
        "sparsegram3",
        "Sparsegram-3",
    ] {
        assert_eq!(parse_sparsegram_analyzer(rejected), None, "{rejected}");
    }
}

#[test]
fn gram_floor_follows_the_script() {
    assert!(!has_any_sparse_gram("ab", 3, 12));
    assert!(has_any_sparse_gram("abc", 3, 12));
    // Dense scripts need four code points.
    assert!(!has_any_sparse_gram("数据模", 3, 12));
    assert!(has_any_sparse_gram("数据模型", 3, 12));
}
