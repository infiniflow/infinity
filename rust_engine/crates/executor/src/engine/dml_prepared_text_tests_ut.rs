use super::*;

fn terms(word: &str) -> PreparedTerms {
    (vec![(word.to_string(), 0u32, 0u16)], word.len() + 32)
}

/// Two indexes on one column each keep **their own** terms.
///
/// This is the invariant the fan-out depends on: RAGFlow's `content` has
/// `rag-coarse` and `rag-fine` on the same column, and the two produce
/// different terms for the same text. Keying the batch by column alone made
/// the second index's `take` miss, so its documents were re-tokenised inside
/// the publish - correct, but on the critical path, and the regression that
/// took `ft3` from 37k back to 24k rows/s. Asserting it here keeps the key
/// honest without a timing test.
#[test]
fn two_indexes_on_one_column_keep_separate_terms() {
    let mut batch = PreparedText {
        seqs: vec![7],
        columns: vec![
            (
                PreparedText::column_key(1, "body"),
                vec![Some(terms("coarse"))],
            ),
            (
                PreparedText::column_key(2, "body"),
                vec![Some(terms("fine"))],
            ),
        ],
    };
    let mut first = batch.take_column("body", 1).expect("index 1 has terms");
    assert_eq!(
        first.take(1, "body", 7).expect("row is present").0[0].0,
        "coarse"
    );
    // The second index still has its own copy after the first took its.
    let mut second = batch.take_column("body", 2).expect("index 2 has terms");
    assert_eq!(
        second.take(2, "body", 7).expect("row is present").0[0].0,
        "fine"
    );
}

/// A column with no prepared entry yields `None`, so the caller tokenises.
#[test]
fn a_missing_column_has_no_entry() {
    let mut batch = PreparedText {
        seqs: vec![1],
        columns: vec![(PreparedText::column_key(1, "body"), vec![Some(terms("x"))])],
    };
    assert!(batch.take_column("other", 1).is_none());
    assert!(batch.take_column("body", 9).is_none());
}
