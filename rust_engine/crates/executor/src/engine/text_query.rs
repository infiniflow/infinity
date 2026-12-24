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

use std::collections::HashSet;
use std::collections::{BTreeSet, HashMap};

use crate::engine::{pg_compat::materialization, state::SharedTextIndex};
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

/// Merges a term's live posting ids into the candidate union and returns the
/// deduplicated document frequency. The cursor only retains its decode block.
pub(crate) fn add_term_candidates(
    index: &crate::TextIndex,
    term: &str,
    candidates: &mut BTreeSet<u64>,
) -> common::Result<usize> {
    let mut cursor = index.term_cursor(term);
    let mut frequency = 0;
    while let Some(doc) = cursor.doc() {
        if !candidates.contains(&doc) {
            materialization::reserve_elements::<u64>(2)?;
            candidates.insert(doc);
        }
        frequency += 1;
        cursor.advance(doc + 1);
    }
    Ok(frequency)
}

/// Acquire each physical index once, in the same order for every multi-field
/// reader. Otherwise queued writers can make two opposite read orders deadlock.
pub(crate) struct LockedTextIndexes<'a>(
    HashMap<usize, tokio::sync::RwLockReadGuard<'a, crate::TextIndex>>,
);

impl<'a> LockedTextIndexes<'a> {
    pub(crate) async fn read(indexes: impl IntoIterator<Item = &'a SharedTextIndex>) -> Self {
        let mut ordered: Vec<_> = indexes.into_iter().collect();
        ordered.sort_unstable_by_key(|index| std::sync::Arc::as_ptr(index) as usize);
        ordered.dedup_by(|a, b| std::sync::Arc::ptr_eq(a, b));
        let mut guards = HashMap::with_capacity(ordered.len());
        for index in ordered {
            guards.insert(std::sync::Arc::as_ptr(index) as usize, index.read().await);
        }
        Self(guards)
    }

    pub(crate) fn get(&self, index: &SharedTextIndex) -> &crate::TextIndex {
        &self.0[&(std::sync::Arc::as_ptr(index) as usize)]
    }
}

/// `TermLookup` over a table's full-text columns.
///
/// Wait for the selected indexes before resolving leaves. Materialised iterators
/// own their postings and can release these guards before ranking.
pub(crate) struct TextTermLookup<'a> {
    /// Column name (`m.column` entry, boost stripped) to its index.
    fields: &'a HashMap<String, SharedTextIndex>,
    guards: LockedTextIndexes<'a>,
    delta_term: f64,
    delta_phrase: f64,
    /// `bm25_param_k1` / `bm25_param_b`.
    k1: f64,
    b: f64,
}

impl<'a> TextTermLookup<'a> {
    pub(crate) async fn new(
        indexes: &'a HashMap<String, SharedTextIndex>,
        delta_term: f64,
        delta_phrase: f64,
        bm25: (f64, f64),
    ) -> Self {
        let guards = LockedTextIndexes::read(indexes.values()).await;
        Self {
            fields: indexes,
            guards,
            delta_term,
            delta_phrase,
            k1: bm25.0,
            b: bm25.1,
        }
    }

    fn index(&self, column: &str) -> Option<&crate::TextIndex> {
        Some(self.guards.get(self.fields.get(column)?))
    }
}

impl TermLookup for TextTermLookup<'_> {
    /// `TermQueryNode::CreateSearch` (`query_builder_impl.cpp`): one term's
    /// posting list, scored by `TermDocIterator` (BM25 with the column's corpus
    /// statistics).
    fn lookup(&self, column: &str, term: &str, boost: f64) -> Option<Box<dyn DocIterator>> {
        let text = self.index(column)?;
        let postings = if materialization::active() {
            // The cursor resolves sealed and unsealed duplicates as it walks.
            // A term leaf only needs one owned list of row ids and frequencies.
            let mut cursor = text.term_cursor(term);
            let mut postings = Vec::new();
            while let Some((row, tf, _)) = cursor.posting() {
                materialization::reserve_elements::<(u64, u32, u32)>(1).ok()?;
                postings.push((row, tf));
                cursor.advance(row + 1);
            }
            postings
        } else {
            text.merged_postings(term)
        };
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
                text.total_docs(),
                text.corpus_len(),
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
        let text = self.index(column)?;
        materialization::reserve_elements::<PhrasePostings>(terms.len()).ok()?;
        let mut postings: Vec<PhrasePostings> = Vec::with_capacity(terms.len());
        let mut rows: HashSet<u64> = HashSet::new();
        for term in terms {
            // One arena per term (`PhrasePostings`): the positions are still
            // all in memory, but as two allocations instead of one per document.
            let mut list = PhrasePostings::default();
            if materialization::active() {
                let mut cursor = text.term_cursor(term);
                while let Some((doc, tf, _)) = cursor.posting() {
                    materialization::reserve_elements::<(u64, u64, usize, usize)>(1).ok()?;
                    materialization::reserve_elements::<u32>((tf as usize).saturating_mul(2))
                        .ok()?;
                    list.push(doc, cursor.positions());
                    rows.insert(doc);
                    cursor.advance(doc + 1);
                }
            } else {
                let mut stream = text.term_stream_capture(term, true);
                while let Some(doc) = stream.doc() {
                    list.push(doc, stream.positions());
                    rows.insert(doc);
                    stream.advance(doc + 1);
                }
            }
            if list.is_empty() {
                return None;
            }
            postings.push(list);
        }
        materialization::reserve_elements::<(u64, u32)>(rows.len()).ok()?;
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
pub(crate) fn flat_or_hits(
    tree: &QueryNode,
    lookup: &TextTermLookup<'_>,
    msm: &str,
    topn: usize,
    dead: &common::RowBitmap,
    allowed: Option<&crate::engine::wand::DocFilter>,
    threshold: Option<f64>,
    bm25: (f64, f64),
    delta: f64,
    naive_scan: bool,
) -> common::Result<Option<Vec<(u64, f64)>>> {
    use crate::engine::wand::{BlockMaxWandIterator, Bm25Ranker, WandMode};
    use crate::{WandField, WandStream, WandUnit};

    let Ok(QueryNode::Or(leaves)) = tree.clone().optimize() else {
        return Ok(None);
    };
    let minimum = super::state::minimum_should_match(msm, leaves.len());
    let mut groups = Vec::new();
    let mut positions = HashMap::new();
    for leaf in &leaves {
        let QueryNode::Term(term) = leaf else {
            return Ok(None);
        };
        let i = *positions.entry(&term.column).or_insert_with(|| {
            groups.push((&term.column, Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push(term);
    }

    let ranker = Bm25Ranker::with_params(bm25.0 as f32, bm25.1 as f32, delta as f32);
    let Some(fields) = groups
        .into_iter()
        .map(|(column, terms)| {
            let text = lookup.index(column)?;
            let n_docs = text.total_docs();
            let units = terms
                .into_iter()
                .map(|term| {
                    // Build the term's source list once: `df` is answered from
                    // the same cursor the WAND will walk.
                    let stream = text.term_stream(&term.term);
                    let df = stream.df().max(1) as f32;
                    WandUnit {
                        stream: WandStream::Term(stream),
                        weight: term.boost,
                        idf: ranker.idf(n_docs.max(1) as f32, df),
                        delta: None,
                    }
                })
                .collect();
            Some(WandField {
                n_docs,
                total_len: text.corpus_len(),
                units,
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    BlockMaxWandIterator::reserve_workspace(&fields)?;
    let mut iter = BlockMaxWandIterator::new(
        fields,
        topn.max(1),
        dead,
        delta as f32,
        minimum,
        WandMode::Bm25,
    )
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
    let mut hits = iter.run_bounded()?;
    if let Some(threshold) = threshold {
        hits.retain(|(_, score)| *score > f64::from(threshold as f32));
    }
    Ok(Some(hits))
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
    lookup: TextTermLookup<'_>,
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
) -> common::Result<Option<Vec<(u64, f64)>>> {
    let built = QueryBuilder::new(&lookup).create_search(
        FullTextQueryContext::new(root)
            .with_topn(topn)
            .with_minimum_should_match(minimum_should_match),
    );
    // TermLookup uses None for absent postings. A failed reservation while
    // producing a leaf must propagate even when the builder drops that leaf.
    materialization::check_active()?;
    let mut iterator = match built {
        Ok(Some(iterator)) => iterator,
        // A tree that built but produced no iterator matches nothing.
        Ok(None) => return Ok(Some(Vec::new())),
        // A rejected tree keeps the caller's fallback.
        Err(_) => return Ok(None),
    };
    drop(lookup); // Leaf iterators own their postings.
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
        materialization::reserve_elements::<(u64, f64)>(1)?;
        hits.push((doc, score));
    }
    hits.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    hits.truncate(topn.max(1));
    Ok(Some(hits))
}

#[cfg(test)]
mod tests {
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
}
