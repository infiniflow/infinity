use super::has_query_syntax;

#[tokio::test]
async fn query_reader_waits_for_the_writer_and_reuses_aliases() {
    use crate::query_builder::TermLookup;
    use crate::{TextIndex, TextTokenizer};
    let tokenizer = TextTokenizer::default();
    let text = TextIndex::new(String::new(), tokenizer.clone());
    let shared = std::sync::Arc::new(tokio::sync::RwLock::new(text));
    let fields = std::collections::HashMap::from([
        ("body".into(), shared.clone()),
        ("body@idx".into(), shared.clone()),
    ]);
    let mut writer = shared.write().await;
    assert!(writer.mem.insert(7, "alpha beta", &tokenizer, usize::MAX));
    let reader = super::TextTermLookup::new(&fields, 0.0, 0.0, (1.2, 0.75));
    tokio::pin!(reader);
    tokio::select! { biased;
        _ = &mut reader => panic!("a busy index was treated as empty"),
        _ = std::future::ready(()) => {}
    }
    drop(writer);
    let reader = reader.await;
    assert_eq!(reader.guards.0.len(), 1);
    for field in fields.keys() {
        let mut it = reader.lookup(field, "alpha", 1.0).unwrap();
        assert!(it.next(0));
        assert_eq!(it.doc_id(), 7);
    }
}

#[test]
fn plain_queries_stay_on_the_fast_path() {
    assert!(!has_query_syntax("alpha beta"));
    assert!(!has_query_syntax("\"alpha beta\""));
    assert!(!has_query_syntax("\"alpha beta\"~2"));
    assert!(!has_query_syntax("alpha^2 beta"));
}

#[test]
fn boolean_and_field_queries_need_the_tree() {
    assert!(has_query_syntax("alpha AND beta"));
    assert!(has_query_syntax("alpha OR beta"));
    assert!(has_query_syntax("alpha NOT beta"));
    assert!(has_query_syntax("(alpha OR beta) AND gamma"));
    assert!(has_query_syntax("body:alpha"));
    // A keyword inside quotes is text, not an operator.
    assert!(!has_query_syntax("\"alpha AND beta\""));
}

/// The reference's lexer matches `AND`/`OR`/`NOT` literally
/// (`search_lexer.l:66-70`), so the lowercase words are ordinary text. A
/// case-insensitive match here sent 35 of 1000 enwiki queries - ones whose
/// prose happens to end in "and"/"or" - to the boolean grammar, which then
/// rejected them while the reference answered with rows.
#[test]
fn lowercase_boolean_words_are_text() {
    assert!(!has_query_syntax("revolution and"));
    assert!(!has_query_syntax("political philosophy or"));
    assert!(!has_query_syntax("not"));
    assert!(!has_query_syntax("harmful and chemical"));
    // Uppercase in the same positions is still an operator.
    assert!(has_query_syntax("revolution AND"));
}
