// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `MATCH TEXT` queries that use the reference's query-string grammar.
//!
//! The plain term list (`a b`, `"a b"`, `a^2`, and the slop form `"a b"~2`,
//! which `query_units` + `PhraseCursor` implement on the fast path) is answered
//! by the block-max WAND path in `statements.rs`. The boolean grammar —
//! `a AND b`, `a OR b`, `a AND NOT b`, `(a OR b) AND c`, `column:a` — needs a
//! query tree, exactly like the reference:
//! `SearchDriver::ParseSingleWithFields` builds a [`QueryNode`] and
//! `QueryBuilder::CreateSearch` turns it into `AndIterator` / `OrIterator` /
//! `AndNotIterator` over posting iterators (`query_builder_impl.cpp`).
//!
//! This module supplies the one piece the port was missing: a [`TermLookup`]
//! over the live `TextIndex`es of a table. The reference streams its postings
//! through `ColumnIndexReader::Lookup`; here each leaf materialises its posting
//! list (`TextIndex::merge`, which already resolves sealed/unsealed duplicates)
//! because the iterator tree outlives the index lock. That is a deviation in
//! peak memory, not in results.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::engine::state::SharedTextIndex;
use crate::query_builder::{
    DocIterator, FullTextQueryContext, PhraseDocIterator, PhrasePostings, QueryBuilder, QueryNode,
    TermDocIterator, TermLookup, INVALID_DOC_ID,
};

/// True when `query` uses anything `query_units` cannot express: a boolean
/// keyword, a group, or a `column:value` qualifier. Quoted text and `^boost` are
/// left to the fast path.
///
/// The keywords are **uppercase only**, like the reference's lexer
/// (`search_lexer.l:66-70` matches `AND`/`OR`/`NOT` literally, and flex is
/// case-sensitive). The lowercase words are ordinary text there, and they are
/// extremely common at the end of a real sentence ("revolution and"), so
/// matching them case-insensitively sent 35 of 1000 enwiki queries down the
/// boolean grammar, which then rejected them.
pub(crate) fn has_query_syntax(query: &str) -> bool {
    let mut token = String::new();
    let mut in_quote = false;
    for ch in query.chars() {
        match ch {
            '"' => {
                in_quote = !in_quote;
                token.clear();
            }
            _ if in_quote => {}
            '(' | ')' => return true,
            c if c.is_whitespace() => {
                if matches!(token.as_str(), "AND" | "OR" | "NOT") || token.contains(':') {
                    return true;
                }
                token.clear();
            }
            c => token.push(c),
        }
    }
    matches!(token.as_str(), "AND" | "OR" | "NOT") || token.contains(':')
}

/// `TermLookup` over a table's full-text columns.
///
/// A leaf resolves to a materialised `TermDocIterator`/`PhraseDocIterator`, so
/// the returned iterator owns its postings and the index lock is only held for
/// the duration of the lookup.
pub(crate) struct TextTermLookup {
    /// Column name (`m.column` entry, boost stripped) to its index.
    indexes: HashMap<String, SharedTextIndex>,
    delta_term: f64,
    delta_phrase: f64,
    /// `bm25_param_k1` / `bm25_param_b`.
    k1: f64,
    b: f64,
}

impl TextTermLookup {
    pub(crate) fn new(
        indexes: HashMap<String, SharedTextIndex>,
        delta_term: f64,
        delta_phrase: f64,
        bm25: (f64, f64),
    ) -> Self {
        Self {
            indexes,
            delta_term,
            delta_phrase,
            k1: bm25.0,
            b: bm25.1,
        }
    }
}

impl TermLookup for TextTermLookup {
    /// `TermQueryNode::CreateSearch` (`query_builder_impl.cpp`): one term's
    /// posting list, scored by `TermDocIterator` (BM25 with the column's corpus
    /// statistics).
    fn lookup(&self, column: &str, term: &str, boost: f64) -> Option<Box<dyn DocIterator>> {
        let index = self.indexes.get(column)?;
        let text = index.try_read().ok()?;
        // `TextIndex::merge` is the port's `ColumnIndexReader::Lookup`: every
        // sealed segment plus the unsealed tail, with stale duplicates resolved.
        let merged = text.merge(&[term.to_string()]);
        let postings = merged.postings.get(term)?.clone();
        if postings.is_empty() {
            return None;
        }
        let doc_lens: Vec<u32> = postings
            .iter()
            .map(|(row, _)| text.doc_len_opt(*row).unwrap_or(1))
            .collect();
        Some(Box::new(
            TermDocIterator::new(
                term,
                postings,
                doc_lens,
                merged.n_docs,
                merged.total_len,
                boost,
                self.delta_term,
            )
            .with_bm25(self.k1, self.b),
        ))
    }

    /// `PhraseQueryNode::CreateSearch`: the terms' position lists (`"a b"~N`
    /// carries the slop), matched by `PhraseDocIterator`.
    fn lookup_phrase(
        &self,
        column: &str,
        terms: &[String],
        slop: u32,
        boost: f64,
    ) -> Option<Box<dyn DocIterator>> {
        let index = self.indexes.get(column)?;
        let text = index.try_read().ok()?;
        let mut postings: Vec<PhrasePostings> = Vec::with_capacity(terms.len());
        let mut rows: HashSet<u64> = HashSet::new();
        for term in terms {
            // One arena per term (`PhrasePostings`): the positions are still
            // all in memory, but as two allocations instead of one per document.
            let mut list = PhrasePostings::default();
            let mut stream = text.term_stream_capture(term, true);
            while let Some(doc) = stream.doc() {
                list.push(doc, stream.positions());
                rows.insert(doc);
                stream.advance(doc + 1);
            }
            if list.is_empty() {
                return None;
            }
            postings.push(list);
        }
        let doc_lens: HashMap<u64, u32> = rows
            .into_iter()
            .map(|row| (row, text.doc_len_opt(row).unwrap_or(1)))
            .collect();
        Some(Box::new(
            PhraseDocIterator::new(
                terms.to_vec(),
                postings,
                slop,
                doc_lens,
                text.total_docs(),
                text.corpus_len(),
                boost,
                self.delta_phrase,
            )
            .with_bm25(self.k1, self.b),
        ))
    }

    // The block-max WAND path is the fast path and stays in `statements.rs`; a
    // tree query is not a flat OR of term leaves.
}

/// `rank_features=<col>^<tag>^<weight>`: each listed tag's per-row index
/// payload, decoded with `SmallFloat::UInt16ToFloat122` and multiplied by the
/// tag's weight (`RankFeatureDocIterator`). The tree path adds the sum to the
/// document score, exactly as the WAND path does.
pub struct RankFeatureScores {
    tags: Vec<(f64, std::collections::BTreeMap<u64, u16>)>,
}

impl RankFeatureScores {
    pub fn new(tags: Vec<(f64, std::collections::BTreeMap<u64, u16>)>) -> Self {
        Self { tags }
    }

    /// The score a document gains from every listed tag.
    pub fn bonus(&self, doc: u64) -> f64 {
        self.tags
            .iter()
            .map(|(weight, rows)| {
                rows.get(&doc)
                    .map(|payload| f64::from(analyzer::uint16_to_float122(*payload)) * weight)
                    .unwrap_or(0.0)
            })
            .sum()
    }
}

/// Stream a flat, field-expanded OR through block-max WAND. Resolve the share
/// before removing leaves with empty postings: they still count in the query.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn flat_or_hits(
    tree: &QueryNode,
    indexes: &HashMap<String, SharedTextIndex>,
    msm: &str,
    topn: usize,
    dead: &common::RowBitmap,
    allowed: Option<&crate::engine::wand::DocFilter>,
    threshold: Option<f64>,
    bm25: (f64, f64),
    delta: f64,
    naive_scan: bool,
) -> Option<Vec<(u64, f64)>> {
    use crate::engine::wand::{BlockMaxWandIterator, Bm25Ranker, WandMode};
    use crate::{WandField, WandStream, WandUnit};

    let QueryNode::Or(leaves) = tree.clone().optimize().ok()? else {
        return None;
    };
    let minimum = super::state::minimum_should_match(msm, leaves.len());
    let mut groups = Vec::new();
    let mut positions = HashMap::new();
    for leaf in &leaves {
        let QueryNode::Term(term) = leaf else {
            return None;
        };
        let i = *positions.entry(&term.column).or_insert_with(|| {
            groups.push((&term.column, Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push(term);
    }
    let mut guards = Vec::with_capacity(groups.len());
    for (column, _) in &groups {
        guards.push(indexes.get(*column)?.read().await);
    }
    let ranker = Bm25Ranker::with_params(bm25.0 as f32, bm25.1 as f32, delta as f32);
    let fields = groups
        .into_iter()
        .zip(&guards)
        .map(|((_, terms), text)| {
            let n_docs = text.total_docs();
            let units = terms
                .into_iter()
                .map(|term| WandUnit {
                    stream: WandStream::Term(text.term_stream(&term.term)),
                    weight: term.boost,
                    idf: ranker.idf(n_docs.max(1) as f32, text.term_df(&term.term).max(1) as f32),
                    delta: None,
                })
                .collect();
            WandField {
                n_docs,
                total_len: text.corpus_len(),
                units,
            }
        })
        .collect();
    let mut iter =
        BlockMaxWandIterator::new(fields, topn, dead, delta as f32, minimum, WandMode::Bm25)
            .with_field_clauses()
            .with_bm25_params(ranker.k1, ranker.b);
    if let Some(filter) = allowed {
        iter = iter.with_filter(filter);
    }
    if naive_scan {
        iter = iter.with_naive();
    }
    if let Some(threshold) = threshold {
        iter = iter.with_threshold(threshold as f32);
    }
    let mut hits = iter.run();
    if let Some(threshold) = threshold {
        hits.retain(|(_, score)| *score > f64::from(threshold as f32));
    }
    Some(hits)
}

/// Runs a parsed query tree and returns the top `topn` `(row, score)` pairs,
/// ordered by score descending and row ascending (the reference's
/// `ScoreResultHeap` order).
///
/// `None` means `QueryBuilder::CreateSearch` rejected the tree, which the caller
/// treats as "no syntax match, fall back". A tree that builds successfully but
/// yields no iterator (`Ok(None)`, e.g. a term with no postings) is **not** a
/// failure: it matches nothing, and falling back would answer a different
/// question, so it returns an empty hit list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_query_tree(
    root: QueryNode,
    indexes: HashMap<String, SharedTextIndex>,
    topn: usize,
    dead: &common::RowBitmap,
    // Rows the predicate / `filter=` / `IN (…)` admit. Applied before the sort
    // and the truncation, so a rejected row never takes a `topn` slot.
    allowed: Option<&crate::engine::wand::DocFilter>,
    // `threshold=` is a strict lower bound and is applied before the truncation
    // for the same reason: a rejected row must not occupy a `topn` slot.
    threshold: Option<f64>,
    // `minimum_should_match=<spec>`; resolved against the optimized tree's leaf
    // count inside `QueryBuilder::create_search`.
    minimum_should_match: Option<&str>,
    rank_features: Option<&RankFeatureScores>,
    delta_term: f64,
    delta_phrase: f64,
    bm25: (f64, f64),
) -> Option<Vec<(u64, f64)>> {
    let lookup = TextTermLookup::new(indexes, delta_term, delta_phrase, bm25);
    let mut iterator = match QueryBuilder::new(&lookup).create_search(
        FullTextQueryContext::new(root)
            .with_topn(topn)
            .with_minimum_should_match(minimum_should_match),
    ) {
        Ok(Some(iterator)) => iterator,
        // A tree that built but produced no iterator matches nothing.
        Ok(None) => return Some(Vec::new()),
        // A rejected tree keeps the caller's fallback.
        Err(_) => return None,
    };
    let mut hits: Vec<(u64, f64)> = Vec::new();
    let mut target = 0u64;
    while iterator.next(target) {
        let doc = iterator.doc_id();
        if doc == INVALID_DOC_ID {
            break;
        }
        target = doc + 1;
        if dead.contains(doc) {
            continue;
        }
        if allowed.is_some_and(|rows| !rows.contains(doc)) {
            continue;
        }
        let score = iterator.score() + rank_features.map_or(0.0, |rank| rank.bonus(doc));
        if threshold.is_some_and(|t| score <= t) {
            continue;
        }
        hits.push((doc, score));
    }
    hits.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    hits.truncate(topn.max(1));
    Some(hits)
}

#[cfg(test)]
mod tests {
    use super::has_query_syntax;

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
}
