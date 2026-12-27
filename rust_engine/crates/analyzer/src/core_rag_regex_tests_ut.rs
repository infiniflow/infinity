use super::*;

/// C++: `RAGRegexTest.unicode_replacement_preserves_byte_positions`.
#[test]
fn unicode_replacement_preserves_byte_positions() {
    let (text, positions) = pcre2_global_replace_with_position("A<中>é🙂Z".as_bytes(), r"\W+", " ");
    assert_eq!(text, "A 中 é Z".as_bytes());
    assert_eq!(
        positions,
        vec![
            (0, 0),
            (1, 1),
            (2, 2),
            (3, 3),
            (4, 4),
            (5, 5),
            (6, 6),
            (7, 7),
            (8, 8),
            (12, 12)
        ]
    );
}

/// C++: `RAGRegexTest.empty_and_unmatched_input`.
#[test]
fn empty_and_unmatched_input() {
    let (empty, empty_positions) = pcre2_global_replace_with_position(b"", r"\W+", " ");
    assert!(empty.is_empty());
    assert!(empty_positions.is_empty());

    let (text, positions) = pcre2_global_replace_with_position(b"abc", r"\W+", " ");
    assert_eq!(text, b"abc");
    assert_eq!(positions, vec![(0, 0), (1, 1), (2, 2)]);
}

/// C++: `RAGRegexTest.invalid_utf8_is_checked_before_any_replacement`.
#[test]
fn invalid_utf8_is_checked_before_any_replacement() {
    // An invalid suffix must be detected even when an earlier punctuation
    // match exists.
    for suffix in [&b"\xff"[..], &b"\xe4\xb8"[..]] {
        let mut input = b"a!b".to_vec();
        input.extend_from_slice(suffix);
        let (text, positions) = pcre2_global_replace_with_position(&input, r"\W+", " ");
        assert_eq!(text, input);
        assert_eq!(positions.len(), input.len());
        for (i, position) in positions.iter().enumerate() {
            assert_eq!(*position, (i as u32, i as u32));
        }
    }
}

/// C++: `RAGRegexTest.non_character_offsets_remain_checked`.
#[test]
fn non_character_offsets_remain_checked() {
    // Empty matches and byte-wise patterns can advance into a continuation
    // byte. The checked matcher must copy the suffix instead of passing an
    // unsafe offset.
    let (empty_match, empty_positions) =
        pcre2_global_replace_with_position("中!".as_bytes(), "", "_");
    assert_eq!(empty_match, "_中!".as_bytes());
    assert_eq!(
        empty_positions,
        vec![(0, 0), (0, 0), (1, 1), (2, 2), (3, 3)]
    );

    let (byte_match, byte_positions) =
        pcre2_global_replace_with_position("中!".as_bytes(), r"\C", "_");
    assert_eq!(byte_match, b"_\xb8\xad!");
    assert_eq!(byte_positions, vec![(0, 0), (1, 1), (2, 2), (3, 3)]);
}

/// C++: `RAGRegexTest.large_html_replacement`.
#[test]
fn large_html_replacement() {
    // Repeated UTF validation used to make this dense-match input quadratic.
    let row = "<td>物料123</td>";
    let replaced_row = " td 物料123 td ";
    let rows = 4 * 1024 * 1024 / row.len();
    let mut input = String::with_capacity(rows * row.len());
    let mut expected = String::with_capacity(rows * replaced_row.len());
    for i in 0..rows {
        input.push_str(row);
        // Adjacent closing/opening angle brackets form one non-word match.
        expected.push_str(if i == 0 {
            replaced_row
        } else {
            &replaced_row[1..]
        });
    }

    let (text, positions) = pcre2_global_replace_with_position(input.as_bytes(), r"\W+", " ");
    assert_eq!(text, expected.as_bytes());
    assert_eq!(positions.len(), text.len());
    assert_eq!(positions.last().unwrap().0, input.len() as u32 - 1);
}
