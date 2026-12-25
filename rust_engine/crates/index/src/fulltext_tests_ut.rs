use super::*;

#[test]
fn tokenize_basic() {
    assert_eq!(tokenize("Hello, World!"), vec!["hello", "world"]);
    assert!(tokenize("   ").is_empty());
}

#[test]
fn single_term_lookup() {
    let mut idx = InvertedIndex::new();
    idx.add_document(1, "the quick brown fox");
    idx.add_document(2, "the lazy dog");
    assert_eq!(idx.lookup("fox"), &[1]);
    assert_eq!(idx.lookup("the"), &[1, 2]);
    assert_eq!(idx.lookup("missing"), &[] as &[u64]);
}

#[test]
fn and_query_and_ranking() {
    let mut idx = InvertedIndex::new();
    idx.add_document(1, "rust database rust systems");
    idx.add_document(2, "database systems design");
    idx.add_document(3, "cooking recipes");
    let hits = idx.search_and("rust database", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, 1);
    // doc 1 has more "rust" occurrences contextually (longer doc) but is the
    // only one containing both terms
    assert!(idx.search_and("systems", 10).len() == 2);
    assert!(idx.search_and("nonexistent", 10).is_empty());
}

#[test]
fn top_k_limits() {
    let mut idx = InvertedIndex::new();
    for i in 0..5 {
        idx.add_document(i, "common token");
    }
    assert_eq!(idx.search_and("common", 2).len(), 2);
}
