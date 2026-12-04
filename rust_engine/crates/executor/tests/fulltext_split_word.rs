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

//! A word the analyzer splits into several tokens (`e-mail` into `e` and
//! `mail`, `人工智能` into `人工` and `智能` under `rag-fine`) searches every
//! token, with or without query syntax around it.
//!
//! The reference parses every `MATCH TEXT` query, and an unquoted word with
//! several tokens becomes an `OR` of them (`SearchDriver::AnalyzeAndBuildQueryNode`).
//! Here a query without syntax is scored by block-max WAND instead, and the
//! parentheses only move the same query onto the query-string path, so the two
//! spellings must return the same rows and scores. In the reference `e-mail`
//! and `e mail` analyse to the same terms, so they must also answer alike.

use executor::{Engine, QueryResult};

async fn engine_with(columns: &[&str], analyzer: &str, rows: &str) -> (tempfile::TempDir, Engine) {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let defs: Vec<String> = columns.iter().map(|c| format!("{c} VARCHAR")).collect();
    engine
        .execute(&format!(
            "CREATE TABLE t (id INTEGER, {});",
            defs.join(", ")
        ))
        .await
        .unwrap();
    for column in columns {
        engine
            .execute(&format!(
                "CREATE INDEX ft_{column} ON t ({column}) USING FULLTEXT \
                 WITH (analyzer='{analyzer}');"
            ))
            .await
            .unwrap();
    }
    engine
        .execute(&format!("INSERT INTO t VALUES {rows};"))
        .await
        .unwrap();
    (dir, engine)
}

/// `(id, score)` per returned row, in rank order.
///
/// Every argument goes through [`sql_literal`]: a query containing `'` (the
/// `don't` this file's subject matter invites) would otherwise end the SQL
/// string early and fail the fixture with a parse error instead of the
/// assertion the test means to make.
async fn search(engine: &Engine, fields: &str, query: &str, options: &str) -> Vec<(i64, f64)> {
    let sql = format!(
        "SELECT id, SCORE() FROM t SEARCH MATCH TEXT \
         ({}, {}, {});",
        sql_literal(fields),
        sql_literal(query),
        sql_literal(options)
    );
    match &engine.execute(&sql).await.unwrap()[0] {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| {
                let id = r[0].to_slt_string().parse::<i64>().expect("id");
                let score = r[1].to_slt_string().parse::<f64>().expect("score");
                (id, score)
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// `s` as a SQL single-quoted literal. The lexer treats `''` inside a literal
/// as one quote, which is the only escape a `'`-delimited string needs.
fn sql_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn ids(hits: &[(i64, f64)]) -> Vec<i64> {
    hits.iter().map(|(id, _)| *id).collect()
}

/// Same rows in the same order, and the same scores up to the last printed
/// digit: the WAND and query-string paths add the same terms in a different
/// order.
fn assert_same_hits(left: &[(i64, f64)], right: &[(i64, f64)], what: &str) {
    assert_eq!(ids(left), ids(right), "{what}: {left:?} vs {right:?}");
    for ((_, a), (_, b)) in left.iter().zip(right) {
        assert!((a - b).abs() <= 1e-5, "{what}: {left:?} vs {right:?}");
    }
}

const ENGLISH: &str = "(1, 'send e-mail now'), (2, 'e e e word'), (3, 'mail box')";
// `rag-fine` splits `人工智能` into `人工` and `智能`.
const CHINESE: &str = "(1, '人工智能技术发展'), (2, '智能手机评测'), (3, '人工湖公园')";

#[tokio::test]
async fn a_split_word_searches_every_token() {
    for (analyzer, rows, word) in [
        ("standard", ENGLISH, "e-mail"),
        ("rag-fine", CHINESE, "人工智能"),
    ] {
        let (_dir, engine) = engine_with(&["doc"], analyzer, rows).await;
        let plain = search(&engine, "doc", word, "topn=10").await;
        // Row 1 holds both tokens, rows 2 and 3 one each.
        assert_eq!(ids(&plain).first(), Some(&1), "{word}: {plain:?}");
        let mut found = ids(&plain);
        found.sort_unstable();
        assert_eq!(found, [1, 2, 3], "{word}: {plain:?}");
        let grouped = search(&engine, "doc", &format!("({word})"), "topn=10").await;
        assert_same_hits(&plain, &grouped, word);
    }
}

#[tokio::test]
async fn every_token_of_a_split_word_is_required_when_all_are() {
    for (analyzer, rows, word) in [
        ("standard", ENGLISH, "e-mail"),
        ("rag-fine", CHINESE, "人工智能"),
    ] {
        let (_dir, engine) = engine_with(&["doc"], analyzer, rows).await;
        // Only row 1 holds both tokens.
        let all = search(&engine, "doc", word, "topn=10;operator=and").await;
        assert_eq!(ids(&all), [1], "{word}: {all:?}");
        let msm = "topn=10;minimum_should_match=100%";
        let share = search(&engine, "doc", word, msm).await;
        assert_eq!(ids(&share), [1], "{word}: {share:?}");
        let grouped = search(&engine, "doc", &format!("({word})"), msm).await;
        assert_same_hits(&share, &grouped, word);
    }
    // A quoted phrase next to a split word: the phrase is one required
    // clause, `e` and `mail` one each. Only row 1 has `send e` and `mail`.
    let (_dir, engine) = engine_with(&["doc"], "standard", ENGLISH).await;
    let mixed = search(&engine, "doc", "\"send e\" e-mail", "topn=10;operator=and").await;
    assert_eq!(ids(&mixed), [1], "{mixed:?}");
    // `similarity=boolean` requires every token too, those of a phrase as
    // well. Rows 1 and 4 hold `e` and `mail`, only row 1 also `send`; rows 2
    // and 3 hold one token each.
    let rows = format!("{ENGLISH}, (4, 'mail sent by e')");
    let (_dir, engine) = engine_with(&["doc"], "standard", &rows).await;
    let boolean = "topn=10;operator=and;similarity=boolean";
    for (query, expected) in [("e-mail", vec![1, 4]), ("\"send e\" mail", vec![1])] {
        let mut found = ids(&search(&engine, "doc", query, boolean).await);
        found.sort_unstable();
        assert_eq!(found, expected, "{query}");
    }
}

#[tokio::test]
async fn a_split_word_answers_like_its_tokens_as_separate_words() {
    let rows = "(1, 'mail', 'mail box'), (2, 'mail news', 'send e-mail'), \
                (3, 'mail', 'e only'), (4, 'note', 'e e e word')";
    let (_dir, engine) = engine_with(&["title", "body"], "standard", rows).await;
    for fields in ["body", "title,body"] {
        for options in [
            "topn=10",
            "topn=10;operator=and",
            "topn=10;minimum_should_match=100%",
            "topn=10;block_max=false",
            "topn=10;operator=and;block_max=false",
            "topn=10;similarity=boolean",
            "topn=10;operator=and;similarity=boolean",
        ] {
            let split = search(&engine, fields, "e-mail", options).await;
            let words = search(&engine, fields, "e mail", options).await;
            assert_same_hits(&split, &words, &format!("{fields} {options}"));
        }
    }
}

#[tokio::test]
async fn a_token_one_column_lacks_is_still_required_in_the_others() {
    // `title` holds no `e` at all. Only row 3 holds both tokens, in `body`;
    // rows 1 and 2 each lack one of them in every column.
    let rows = "(1, 'mail', 'mail box'), (2, 'note', 'e only'), (3, 'mail news', 'send e-mail')";
    let (_dir, engine) = engine_with(&["title", "body"], "standard", rows).await;
    for query in ["e-mail", "e mail"] {
        let all = search(&engine, "title,body", query, "topn=10;operator=and").await;
        assert_eq!(ids(&all), [3], "{query}: {all:?}");
    }
}

/// `standard-<language>` keeps the default delimiters and analyzer, so its
/// tokeniser differs from plain `standard` **only** by the stemmer field. The
/// WAND path used to pick a tokeniser on the delimiters and the analyzer family
/// alone, which left it on the default English stemmer: under
/// `standard-french`, `manger` then searched the literal word while the
/// parenthesized form searched the French stem, so `mangé` and `mangeais` were
/// found by one spelling and not the other. Both paths must apply the
/// language's stemmer, and it must be that stemmer rather than English's.
#[tokio::test]
async fn a_standard_language_stemmer_reaches_both_paths() {
    // The three spellings share a French stem; English keeps them apart.
    let rows = "(1, 'manger'), (2, 'mangé'), (3, 'mangeais')";
    let (_dir, french) = engine_with(&["doc"], "standard-french", rows).await;
    for word in ["manger", "mangé", "mangeais"] {
        let plain = search(&french, "doc", word, "topn=10").await;
        let grouped = search(&french, "doc", &format!("({word})"), "topn=10").await;
        assert_same_hits(&plain, &grouped, word);
        // The French stemmer folds all three onto one term.
        assert_eq!(ids(&plain), [1, 2, 3], "{word}: {plain:?}");
    }
    // The same rows under plain `standard` must *not* fold: this proves the fix
    // applies the column's language, not merely "some" stemmer.
    let (_dir, english) = engine_with(&["doc"], "standard", rows).await;
    let en = search(&english, "doc", "manger", "topn=10").await;
    assert_eq!(ids(&en), [1], "plain `standard` keeps `manger` alone");
}
