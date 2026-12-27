use super::*;

fn terms(text: &str) -> Vec<String> {
    flatten_json_terms(text)
}

#[test]
fn scalar_document_emits_value_and_path_terms() {
    // A root scalar keeps the reference's empty path prefix: `$` is only
    // introduced inside an object or an array (`FlattenRecursive(value, "",
    // …)` -> `"" + ":i:" + …`). Matching it keeps the terms identical.
    assert_eq!(terms("1"), vec![":i:8000000000000001", ":p:"]);
    assert_eq!(terms("\"hi\""), vec![":s:hi", ":p:"]);
    assert_eq!(terms("true"), vec![":b:1", ":p:"]);
    // A null scalar has only its value term: the reference skips `:p:`.
    assert_eq!(terms("null"), vec![":n:"]);
}

#[test]
fn nested_object_uses_dotted_paths_and_one_path_term_per_level() {
    assert_eq!(
        terms(r#"{"a":{"b":2}}"#),
        vec!["$.a.b:i:8000000000000002", "$.a.b:p:", "$.a:p:", "$:p:"]
    );
}

#[test]
fn array_elements_carry_their_index_and_repeat_under_the_array_path() {
    assert_eq!(
        terms(r#"{"a":[1,"x"]}"#),
        vec![
            "$.a[0]:i:8000000000000001",
            "$.a[0]:p:",
            "$.a[1]:s:x",
            "$.a[1]:p:",
            // `json_contains(doc, value)` matches these; a numeric element
            // is also written under the other numeric tag, so `50` and
            // `50.0` both find it.
            "$.a:i:8000000000000001",
            "$.a:d:BFF0000000000000",
            "$.a:s:x",
            "$.a:p:",
            "$:p:",
        ]
    );
}

#[test]
fn root_array_uses_dollar_as_its_parent_path() {
    // Elements of a root array are `[0]` (no `$`), while the array's own
    // path terms use `$`.
    assert_eq!(terms("[true]"), vec!["[0]:b:1", "[0]:p:", "$:b:1", "$:p:"]);
}

#[test]
fn integer_terms_sort_numerically() {
    // The encoding's whole point: lexicographic order of the term suffixes
    // is numeric order, negatives first.
    let mut encoded: Vec<String> = [-5i64, -1, 0, 1, 10, 1000]
        .iter()
        .map(|value| encode_integer(*value))
        .collect();
    let sorted = {
        let mut copy = encoded.clone();
        copy.sort();
        copy
    };
    assert_eq!(encoded, sorted);
    encoded.dedup();
    assert_eq!(encode_integer(0), "8000000000000000");
    assert_eq!(encode_integer(-1), "7FFFFFFFFFFFFFFF");
}

#[test]
fn double_terms_sort_numerically() {
    let values = [-1.5f64, -0.0, 0.0, 0.25, 1.5, 1e300];
    let mut encoded: Vec<String> = values.iter().map(|value| encode_double(*value)).collect();
    let sorted = {
        let mut copy = encoded.clone();
        copy.sort();
        copy
    };
    assert_eq!(encoded, sorted);
    // `-0.0` and `0.0` are one term, like the reference.
    assert_eq!(encode_double(-0.0), encode_double(0.0));
    encoded.dedup();
}

#[test]
fn invalid_json_flattens_to_nothing() {
    assert!(terms("{not json").is_empty());
    assert!(terms("").is_empty());
}

/// The reference's long-term case nests ~130 levels, so the bound has to
/// keep accepting it while `unbounded_depth` no longer protects the stack.
#[test]
fn documents_nested_past_the_reference_case_still_flatten() {
    let mut text = String::new();
    for _ in 0..130 {
        text.push_str(r#"{"k":"#);
    }
    text.push('1');
    for _ in 0..130 {
        text.push('}');
    }
    assert!(!exceeds_max_depth(&text, MAX_JSON_DEPTH));
    assert!(terms(&text)
        .iter()
        .any(|term| term.ends_with(":i:8000000000000001")));
}

/// A document past the bound is not "matches nothing": it is a row the
/// index cannot decide, and it keeps exactly one term so a candidate set
/// can find it.
#[test]
fn documents_beyond_the_bound_keep_their_candidate_term() {
    let mut text = "[".repeat(MAX_JSON_DEPTH + 1);
    text.push_str(&"]".repeat(MAX_JSON_DEPTH + 1));
    assert!(exceeds_max_depth(&text, MAX_JSON_DEPTH));
    assert_eq!(terms(&text), vec![OVERFLOW_TERM.to_string()]);
}

/// The sentinel has to sort before every real term, or a predicate's term
/// range could start matching it and treat an undecided row as a hit.
#[test]
fn the_candidate_term_sorts_before_every_real_term() {
    let real = terms(r#"{"a":1,"b":[true,"x"],"c":null}"#);
    assert!(!real.is_empty());
    for term in &real {
        assert!(
            OVERFLOW_TERM.as_bytes() < term.as_bytes(),
            "{OVERFLOW_TERM:?} must sort before {term:?}"
        );
    }
}

/// Invalid JSON still yields nothing: unlike an over-depth document it is
/// not a row the predicate could be true for.
#[test]
fn invalid_json_keeps_yielding_no_terms() {
    assert!(terms("{deep but broken").is_empty());
}

/// Brackets inside a string are text, and an escaped quote must not end the
/// string: the check measures structure, not characters.
#[test]
fn brackets_inside_strings_do_not_count_as_depth() {
    let deep_text = format!("[\"{}\"]", "[".repeat(MAX_JSON_DEPTH + 10));
    assert!(!exceeds_max_depth(&deep_text, MAX_JSON_DEPTH));
    assert!(terms(&deep_text).iter().any(|term| term.contains(":s:[")));

    let escaped = format!("[\"quote \\\" then {}\"]", "{".repeat(MAX_JSON_DEPTH + 10));
    assert!(!exceeds_max_depth(&escaped, MAX_JSON_DEPTH));
}

#[test]
fn object_members_are_visited_in_key_order() {
    let got = terms(r#"{"b":1,"a":2}"#);
    let a = got.iter().position(|term| term.starts_with("$.a")).unwrap();
    let b = got.iter().position(|term| term.starts_with("$.b")).unwrap();
    assert!(a < b, "members should be sorted by key: {got:?}");
}
