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

//! `minimum_should_match` and `rank_features` alongside the query-string grammar.
//!
//! RAGFlow's retrieval spells a share out on every Chinese query - the default
//! `minimum_should_match=30%` - and its query text is always a boolean
//! expression (`(a OR b)^5 OR ("c d")^0.7`). The reference answers both options on
//! the parsed tree (`MinimumShouldMatchIterator` over the root's clauses, and a
//! `rank_features` bonus added to each score), so rejecting them turned every such
//! search into an error. A share that no clause set can satisfy is the reference's
//! null iterator: it matches nothing.

use executor::{Engine, QueryResult};

async fn engine_with_rows() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INTEGER, doc VARCHAR);")
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX t_ft ON t (doc) USING FULLTEXT;")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1, 'apple pie'), (2, 'banana bread'), (3, 'cherry tart');")
        .await
        .unwrap();
    (dir, engine)
}

/// One row per clause level: `apple`, `apple banana`, `apple banana cherry`.
async fn engine_with_nested_rows() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE m (id INTEGER, doc VARCHAR);")
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX m_ft ON m (doc) USING FULLTEXT;")
        .await
        .unwrap();
    engine
        .execute(
            "INSERT INTO m VALUES (1, 'apple'), (2, 'apple banana'), (3, 'apple banana cherry');",
        )
        .await
        .unwrap();
    (dir, engine)
}

fn ids(result: &[QueryResult]) -> Vec<i64> {
    match &result[0] {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r[0].to_slt_string().parse::<i64>().expect("id"))
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn sorted_ids(result: &[QueryResult]) -> Vec<i64> {
    let mut ids = ids(result);
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn multi_field_minimum_should_match_counts_field_clauses() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE m (id INTEGER, f1 VARCHAR, f2 VARCHAR, f3 VARCHAR);")
        .await
        .unwrap();
    for field in ["f1", "f2", "f3"] {
        engine
            .execute(&format!(
                "CREATE INDEX idx_{field} ON m ({field}) USING FULLTEXT;"
            ))
            .await
            .unwrap();
    }
    let terms = "alpha bravo charlie delta echo foxtrot golf hotel";
    engine
        .execute(&format!(
            "INSERT INTO m VALUES
        (1,'alpha bravo','',''), (2,'alpha bravo charlie delta echo foxtrot golf','',''),
        (3,'{terms}','',''), (4,'alpha','bravo','charlie'), (5,'alpha','alpha','alpha'),
        (6,'alpha bravo charlie delta echo foxtrot','',''), (7,'zulu','zulu','zulu'),
        (8,'{terms}','{terms}','{terms}');"
        ))
        .await
        .unwrap();
    for field in ["f1", "f2", "f3"] {
        engine
            .dump_index_transaction("m", &format!("idx_{field}"))
            .await
            .unwrap();
    }
    let explicit_or = format!(
        "({})",
        terms.split_whitespace().collect::<Vec<_>>().join(" OR ")
    );
    for query in [terms, &explicit_or] {
        for (msm, expected) in [
            ("30%", vec![2, 3, 8]),
            ("100%", vec![8]),
            ("2", vec![1, 2, 3, 4, 5, 6, 8]),
        ] {
            for algo in ["bmw", "false"] {
                let sql = format!(
                    "SELECT id FROM m SEARCH MATCH TEXT ('f1^3,f2,f3','{query}',\
                    'topn=100;minimum_should_match={msm};block_max={algo}');"
                );
                assert_eq!(
                    sorted_ids(&engine.execute(&sql).await.unwrap()),
                    expected,
                    "{sql}"
                );
            }
        }
    }
    let qualified = engine
        .execute(
            "SELECT id FROM m SEARCH MATCH TEXT ('f1,f2,f3',
        '(f1:alpha OR f2:bravo OR f3:charlie)', 'topn=100;minimum_should_match=2');",
        )
        .await
        .unwrap();
    assert_eq!(sorted_ids(&qualified), vec![4, 8]);
    // Qualifying all eight terms to f1 asks for 30% of eight, not of 24.
    let one_field = terms
        .split_whitespace()
        .map(|t| format!("f1:{t}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let sql = format!("SELECT id FROM m SEARCH MATCH TEXT ('','{one_field}','topn=100;minimum_should_match=30%');");
    assert_eq!(
        sorted_ids(&engine.execute(&sql).await.unwrap()),
        vec![1, 2, 3, 6, 8]
    );
}

#[tokio::test]
async fn zero_minimum_should_match_is_accepted_with_query_syntax() {
    let (_dir, engine) = engine_with_rows().await;
    let result = engine
        .execute(
            "SELECT id FROM t SEARCH MATCH TEXT ('doc', '(apple OR banana)', 'minimum_should_match=0%');",
        )
        .await
        .expect("a zero share must not be rejected on a parsed query");
    assert_eq!(
        sorted_ids(&result),
        vec![1, 2],
        "the OR expression should match both rows"
    );
}

#[tokio::test]
async fn minimum_should_match_counts_matched_clauses() {
    let (_dir, engine) = engine_with_nested_rows().await;
    let search = |option: &str| {
        format!(
            "SELECT id FROM m SEARCH MATCH TEXT ('doc', '(apple OR banana OR cherry)', 'topn=10;{option}');"
        )
    };

    // All three clauses: only the row carrying every term.
    let all = engine
        .execute(&search("minimum_should_match=100%"))
        .await
        .expect("a full share is answerable on a parsed query");
    assert_eq!(sorted_ids(&all), vec![3]);

    // 67% of three leaves rounds down to two clauses.
    let two = engine
        .execute(&search("minimum_should_match=67%"))
        .await
        .expect("a partial share is answerable on a parsed query");
    assert_eq!(sorted_ids(&two), vec![2, 3]);

    // A bare count is taken literally.
    let two_count = engine
        .execute(&search("minimum_should_match=2"))
        .await
        .expect("a clause count is answerable on a parsed query");
    assert_eq!(sorted_ids(&two_count), vec![2, 3]);

    // `0` and `1` ask for nothing beyond the query's own boolean structure.
    let any = engine
        .execute(&search("minimum_should_match=1"))
        .await
        .expect("a one-clause share keeps the plain OR");
    assert_eq!(sorted_ids(&any), vec![1, 2, 3]);

    // A share above the root's clause count can never be satisfied, which is the
    // reference's null iterator. `(apple AND banana) OR (cherry AND apple)` has
    // two root clauses but four leaves, so a full share asks for four of two.
    let impossible = engine
        .execute(
            "SELECT id FROM m SEARCH MATCH TEXT \
             ('doc', '(apple AND banana) OR (cherry AND apple)', 'topn=10;minimum_should_match=100%');",
        )
        .await
        .expect("an unsatisfiable share answers with no rows");
    assert_eq!(ids(&impossible), Vec::<i64>::new());
}

#[tokio::test]
async fn rank_features_score_a_grammar_query() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE rg (id INTEGER, doc VARCHAR, feat VARCHAR);")
        .await
        .unwrap();
    engine
        .execute(
            "INSERT INTO rg VALUES (1, 'apple', '[{\"Tag1\":1}]'), (2, 'apple', '[{\"Tag1\":2}]');",
        )
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX rg_doc ON rg (doc) USING FULLTEXT;")
        .await
        .unwrap();
    engine
        .execute("CREATE INDEX rg_feat ON rg (feat) USING FULLTEXT WITH (analyzer='rankfeatures');")
        .await
        .unwrap();

    let score_of = |result: &[QueryResult], id: &str| -> f64 {
        match &result[0] {
            QueryResult::Rows { rows, .. } => rows
                .iter()
                .find(|r| r[0].to_slt_string() == id)
                .unwrap_or_else(|| panic!("id {id} missing: {rows:?}"))[1]
                .to_slt_string()
                .parse()
                .unwrap(),
            other => panic!("expected rows, got {other:?}"),
        }
    };

    let base = engine
        .execute(
            "SELECT id, SCORE() FROM rg SEARCH MATCH TEXT ('doc','(apple OR banana)','topn=10');",
        )
        .await
        .unwrap();
    let ranked = engine
        .execute(
            "SELECT id, SCORE() FROM rg SEARCH MATCH TEXT \
             ('doc','(apple OR banana)','topn=10;rank_features=feat^Tag1^1');",
        )
        .await
        .expect("rank_features must be answerable on a parsed query");

    // Both rows carry the same `doc`, so the BM25 half is identical and the
    // difference is exactly the feature weight.
    assert!((score_of(&ranked, "1") - score_of(&base, "1") - 1.0).abs() < 1e-4);
    assert!((score_of(&ranked, "2") - score_of(&base, "2") - 2.0).abs() < 1e-4);

    // A cold handle has to answer both questions the analyzer decides: it must
    // accept the `rankfeatures` column (the maps are written only by `CREATE
    // INDEX`, so a restarted process reads them from the catalog now), and an
    // index it rebuilds from the persisted rows must keep the payload.
    drop(engine);
    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let cold = reopened
        .execute(
            "SELECT id, SCORE() FROM rg SEARCH MATCH TEXT \
             ('doc','(apple OR banana)','topn=10;rank_features=feat^Tag1^1');",
        )
        .await
        .expect("a cold handle must accept a rankfeatures column");
    assert!((score_of(&cold, "1") - score_of(&ranked, "1")).abs() < 1e-4);
    assert!((score_of(&cold, "2") - score_of(&ranked, "2")).abs() < 1e-4);
}

#[tokio::test]
async fn multi_field_msm_uses_the_index_analyzer_and_accepts_spaced_fields() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE t (id INT, body VARCHAR, grams VARCHAR);",
        "CREATE INDEX t_body ON t (body) USING FULLTEXT;",
        "CREATE INDEX t_grams ON t (grams) USING FULLTEXT WITH (analyzer='ngram-2');",
        "INSERT INTO t VALUES (1, 'abc', 'zzz'), (2, 'zzz', 'abc'), (3, 'zzz', 'ab');",
    ] {
        e.execute(sql).await.unwrap();
    }
    e.execute("CREATE INDEX t_grams_std ON t (grams) USING FULLTEXT WITH (analyzer='standard');")
        .await
        .unwrap();
    for fields in [
        "body,grams",
        "body, grams",
        "body,grams@t_grams",
        "grams,grams@t_grams",
    ] {
        let sql = format!("SELECT id FROM t SEARCH MATCH TEXT ('{fields}','abc','topn=10;minimum_should_match=2');");
        assert_eq!(sorted_ids(&e.execute(&sql).await.unwrap()), [2], "{sql}");
    }
    let sql = "SELECT id FROM t SEARCH MATCH TEXT ('body,grams@t_grams_std','abc','topn=10;minimum_should_match=2');";
    assert!(sorted_ids(&e.execute(sql).await.unwrap()).is_empty());
    // The standard index sees the whole token; the bigram index also finds
    // "ab" inside "abc". Both streams count for the row present in both.
    for (msm, expected) in [(1, vec![2, 3]), (2, vec![3])] {
        let sql = format!("SELECT id FROM t SEARCH MATCH TEXT ('grams@t_grams_std,grams@t_grams','ab','minimum_should_match={msm}');");
        assert_eq!(
            sorted_ids(&e.execute(&sql).await.unwrap()),
            expected,
            "{sql}"
        );
    }
    for algo in ["bmw", "false"] {
        let sql = format!("SELECT id FROM t SEARCH MATCH TEXT ('body,grams^-100','abc','minimum_should_match=1;threshold=0.1;block_max={algo}');");
        assert_eq!(sorted_ids(&e.execute(&sql).await.unwrap()), [1], "{sql}");
    }
}

#[tokio::test]
async fn keyword_hits_boost_once_without_satisfying_msm() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    for sql in ["CREATE TABLE t (id INT, body VARCHAR, tags VARCHAR);", "CREATE INDEX t_body ON t (body) USING FULLTEXT;", "CREATE INDEX t_tags ON t (tags) USING FULLTEXT WITH (analyzer='keyword');", "INSERT INTO t VALUES (1,'other','alpha'),(2,'alpha beta','other'),(3,'alpha beta','alpha beta');"] { e.execute(sql).await.unwrap(); }
    let result=e.execute("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('body,tags^3','alpha beta','topn=10;minimum_should_match=100%');").await.unwrap();
    assert_eq!(sorted_ids(&result), [2, 3]);
    let rows = result[0].rows_text();
    assert_eq!(rows[0][0], "3");
    assert!(
        (rows[0][1].parse::<f64>().unwrap() - rows[1][1].parse::<f64>().unwrap() - 3.0).abs()
            < 1e-5
    );
    let result=e.execute("SELECT id FROM t SEARCH MATCH TEXT ('body,tags','alpha beta','minimum_should_match=0%');").await.unwrap();
    assert_eq!(sorted_ids(&result), [1, 2, 3]);
}
