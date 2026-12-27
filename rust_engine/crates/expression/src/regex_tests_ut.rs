use super::is_match;

#[test]
fn basic_patterns() {
    assert!(is_match(
        "the colour of the sky",
        "colou?r of the (sky|sea)"
    ));
    assert!(is_match("the color of the sea", "colou?r of the (sky|sea)"));
    assert!(!is_match(
        "the color of the land",
        "colou?r of the (sky|sea)"
    ));
    assert!(is_match(
        "error reading file",
        "error (reading|writing) file"
    ));
    assert!(is_match("fn main()", r"fn (?:main)"));
    assert!(is_match("int fn   main", r"fn\s+main"));
    assert!(is_match("row42x", "[0-9]+"));
    assert!(!is_match("rowXY", "[0-9]+"));
    assert!(is_match("über alles", "(?i)ÜBER ALLES"));
    assert!(is_match("我们的数据模型设计", "数据模型?"));
    assert!(is_match("这段语料很好", "语料{1}"));
    assert!(is_match("abc", "^a"));
    assert!(!is_match("zabc", "^a"));
    assert!(is_match("abc", "c$"));
    assert!(!is_match("abcz", "c$"));
    // Scoped inline flags, quoted text and `\C`.
    assert!(is_match("The Nobel Prize", "(?i:THE NOBEL) Prize"));
    assert!(!is_match("the nobel prize", "(?-i:THE NOBEL) Prize"));
    assert!(is_match("fn main() { return 0; }", r"\Qmain()\E"));
    assert!(is_match("fn main() { return 0; }", r"ma\Cn"));
    assert!(!is_match("maXXn", r"ma\Cn"));
}
