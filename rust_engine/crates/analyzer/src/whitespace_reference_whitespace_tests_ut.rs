use super::WhitespaceAnalyzer;

/// The whitespace set is the C locale's, not Unicode's.
///
/// The reference splits on `istringstream >>` (`std::isspace` in the C
/// locale: tab, newline, vertical tab, form feed, carriage return, space),
/// so a no-break space or an ideographic space stays inside the token.
/// `str::split_whitespace` breaks on those too and produced a different
/// token set from the reference for the same text.
#[test]
fn unicode_spaces_do_not_split_a_token() {
    let analyzer = WhitespaceAnalyzer::new("");
    let terms = |text: &str| -> Vec<String> {
        analyzer.analyze(text).into_iter().map(|t| t.text).collect()
    };
    // A plain space still splits.
    assert_eq!(terms("a b"), vec!["a", "b"]);
    // NBSP and the ideographic space do not.
    assert_eq!(terms("a\u{00a0}b"), vec!["a\u{00a0}b"]);
    assert_eq!(terms("a\u{3000}b"), vec!["a\u{3000}b"]);
    // Tab and newline are the reference's whitespace.
    assert_eq!(terms("a\tb\nc"), vec!["a", "b", "c"]);
}
