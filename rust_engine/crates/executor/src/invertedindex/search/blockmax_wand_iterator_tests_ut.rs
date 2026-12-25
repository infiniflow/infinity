use super::*;
use crate::TermStream;
use std::collections::HashMap;

/// A one-field WAND input over materialised lists (the tests' corpus).
fn field<'a>(
    postings: &[(&str, &'a [(u64, u32)])],
    doc_len: &'a [(u64, u32)],
    n: usize,
    weights: Vec<f32>,
) -> WandField<'a> {
    let ranker = Bm25Ranker::new(0.0);
    let units = postings
        .iter()
        .enumerate()
        .map(|(i, (_term, list))| WandUnit {
            stream: WandStream::Term(TermStream::from_slice(list, doc_len)),
            weight: weights.get(i).copied().unwrap_or(1.0),
            idf: ranker.idf(n.max(1) as f32, list.len() as f32),
            delta: None,
        })
        .collect();
    WandField {
        n_docs: n,
        total_len: doc_len.iter().map(|(_, l)| *l as u64).sum(),
        units,
    }
}

#[test]
fn ranker_matches_the_reference_formula() {
    let r = Bm25Ranker::new(0.0);
    let idf = r.idf(4.0, 3.0);
    assert!((idf - ((1.0f64 + 1.5 / 3.5).ln() as f32)).abs() < 1e-6);
    // tf=1, dl=2, avg=2.25
    let expected = idf * (2.2 * 1.0 / (1.0 + 1.2 * (0.25 + 0.75 * 2.0 / 2.25)));
    assert!((r.score(1.0, 2.0, 2.25, idf, 1.0) - expected).abs() < 1e-6);
    // delta adds to the norm
    let rd = Bm25Ranker::new(1.0);
    assert!((rd.score(1.0, 2.0, 2.25, idf, 1.0) - (expected + idf)).abs() < 1e-6);
}

#[test]
fn wand_matches_brute_force() {
    let alpha: &[(u64, u32)] = &[(0, 1), (1, 1), (3, 2)];
    let beta: &[(u64, u32)] = &[(2, 1), (3, 1)];
    let lens: &[(u64, u32)] = &[(0, 2), (1, 2), (2, 2), (3, 3)];
    let dead = common::RowBitmap::new();
    let weights = vec![1.0, 1.0];
    let make = || {
        vec![field(
            &[("alpha", alpha), ("beta", beta)],
            lens,
            4,
            weights.clone(),
        )]
    };

    let got = BlockMaxWandIterator::new(make(), 4, &dead, 0.0, 1, WandMode::Bm25).run();
    assert_eq!(got.len(), 4);
    assert_eq!(got[0].0, 3); // both terms + length boost
    assert_eq!(got[1].0, 2); // only beta (higher idf than alpha)

    let boolean = BlockMaxWandIterator::new(make(), 4, &dead, 0.0, 1, WandMode::Boolean).run();
    assert_eq!(boolean[0], (3, 2.0));
    assert_eq!(boolean[1].1, 1.0);
    // minimum_should_match=2 keeps only the doc with both terms
    let both = BlockMaxWandIterator::new(make(), 4, &dead, 0.0, 2, WandMode::Bm25).run();
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].0, 3);
}

/// The reference's BlockMaxBM25Score() must bound every exact score in the
/// block, otherwise pruning would silently drop documents.
#[test]
fn block_maximum_bounds_every_score_in_the_block() {
    let doc_len: Vec<(u64, u32)> = (0..400).map(|d| (d, 40 + (d % 31) as u32)).collect();
    let postings: Vec<(u64, u32)> = (0..400)
        .map(|d| (d, 1 + (d % 11).min(d % 31) as u32))
        .collect();
    let lens: HashMap<u64, u32> = doc_len.iter().copied().collect();
    let dead = common::RowBitmap::new();
    let ranker = Bm25Ranker::new(0.0);
    let n = 400.0f32;
    let total_len: u64 = doc_len.iter().map(|(_, l)| *l as u64).sum();
    let avg = (total_len as f64 / n as f64) as f32;
    let idf = ranker.idf(n, postings.len() as f32);
    let dl = |row: u64| *lens.get(&row).unwrap_or(&1);
    let mut it = BlockMaxWandIterator::new(
        vec![field(&[("alpha", &postings)], &doc_len, 400, vec![1.7])],
        1,
        &dead,
        0.0,
        1,
        WandMode::Bm25,
    );
    let mut cursor = it.cursors.remove(0);
    let mut from = 0u64;
    loop {
        if cursor.stream.doc().is_none() {
            break;
        }
        let (last, _, _) = cursor.stream.block_stats();
        let bound = cursor.block_max(WandMode::Bm25);
        for (doc, tf) in postings.iter().filter(|(d, _)| *d >= from && *d <= last) {
            let exact = ranker.score(*tf as f32, dl(*doc) as f32, avg, idf, 1.7);
            assert!(exact <= bound + 1e-4, "doc {doc}: {exact} > {bound}");
        }
        from = last + 1;
        cursor.seek(from);
    }
}

/// The pruning ledger must bound the score the iterator will actually
/// produce, which is accumulated in `f32`.
///
/// Summing the exact `f32` bounds in `f64` keeps each addend exact, but the
/// score is still summed in `f32` (`sum_score` in the reference), and a
/// chain of `f32` additions can end up *above* the exact sum. Six boolean
/// fields with weights `[1, s, s, s, s, s]` (`s = 3 * 2^-25`) sum to
/// `1 + 3.75 * 2^-23` exactly while the `f32` accumulation rounds up to
/// `1 + 5 * 2^-23`; a threshold in between then stops the search on a
/// document whose real score clears it.
#[test]
fn the_ledger_bounds_the_f32_score_it_is_compared_against() {
    let doc_len: Vec<(u64, u32)> = vec![(0, 10)];
    let dead = common::RowBitmap::new();
    let s = 3.0f32 * 2f32.powi(-25);
    let weights = [1.0f32, s, s, s, s, s];
    let threshold = 1.0f32 + 4.0 * 2f32.powi(-23);
    // All six fields match document 0.
    let t: &[(u64, u32)] = &[(0, 1)];
    let make = || {
        weights
            .iter()
            .map(|w| field(&[("t", t)], &doc_len, 1, vec![*w]))
            .collect::<Vec<_>>()
    };
    let pruned = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(threshold)
        .run();
    let naive = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(threshold)
        .with_naive()
        .run();
    assert_eq!(
        pruned, naive,
        "the ledger stopped a document whose f32 score clears the threshold"
    );
    assert_eq!(pruned.len(), 1, "document 0 qualifies");
}

/// Retiring a cursor must not lose a bound that `f64` cannot represent
/// beside the retired one.
///
/// The ledger is maintained by subtracting the retired cursor's bound, and
/// even `f64` rounds: `2^53 + 1` is `2^53`, so removing the `2^53` bound
/// leaves `0` where the other cursor still contributes `1`. A `BOOST` far
/// from 1 is what makes the large bound reachable.
#[test]
fn retiring_a_huge_cursor_keeps_the_remaining_bound() {
    let doc_len: Vec<(u64, u32)> = (0..2).map(|d| (d, 10)).collect();
    let dead = {
        let mut d = common::RowBitmap::new();
        d.insert(0);
        d
    };
    let a: &[(u64, u32)] = &[(0, 1)];
    let b: &[(u64, u32)] = &[(1, 1)];
    let make = || {
        vec![
            field(&[("a", a)], &doc_len, 2, vec![2f32.powi(53)]),
            field(&[("b", b)], &doc_len, 2, vec![1.0]),
        ]
    };
    let pruned = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(0.5)
        .run();
    let naive = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(0.5)
        .with_naive()
        .run();
    assert_eq!(
        pruned, naive,
        "the ledger lost the small bound when the huge cursor retired"
    );
    assert_eq!(pruned.len(), 1, "row 1 must survive");
    assert_eq!(pruned[0].0, 1);
}

/// The pivot sum has to be as conservative as the score it stands in for.
///
/// `score_prefix` sums the prefix in *creation* order, but the pivot loop
/// sums the cursors the heap hands it, which is *document* order, and it
/// stops at the first partial sum that reaches the bar. Two orders of the
/// same addends give different `f32` totals, so a prefix the pivot never
/// completes can still score above the threshold when the document is
/// finally scored - and then no pivot is found and the document is lost.
///
/// Eight boolean fields, weights `[1, s, s, s, s, s, s, s]` with
/// `s = 3 * 2^-25`: the first field matches only row 1, the rest match rows
/// 0 and 1, row 0 is deleted. The document-order partial sum reaches only
/// `1 + 5 * 2^-23` where creation order gives `1 + 7 * 2^-23`, so a bar of
/// `1 + 6 * 2^-23` is cleared by the score and missed by the pivot.
#[test]
fn the_pivot_bound_covers_the_scoring_order() {
    let doc_len: Vec<(u64, u32)> = vec![(0, 10), (1, 10)];
    let dead = {
        let mut d = common::RowBitmap::new();
        d.insert(0);
        d
    };
    let s = 3.0f32 * 2f32.powi(-25);
    // Field 0 (weight 1) hits only row 1; the rest (weight s) hit both rows.
    let only_1: &[(u64, u32)] = &[(1, 1)];
    let both: &[(u64, u32)] = &[(0, 1), (1, 1)];
    let make = || {
        let mut fields = vec![field(&[("t", only_1)], &doc_len, 2, vec![1.0])];
        for _ in 0..7 {
            fields.push(field(&[("t", both)], &doc_len, 2, vec![s]));
        }
        fields
    };
    let threshold = 1.0f32 + 6.0 * 2f32.powi(-23);
    let pruned = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(threshold)
        .run();
    let naive = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(threshold)
        .with_naive()
        .run();
    assert_eq!(
        pruned, naive,
        "the pivot sum missed a document the score clears the bar for"
    );
    assert_eq!(pruned.len(), 1, "row 1 qualifies");
    assert_eq!(pruned[0].0, 1);
}

/// A rounded threshold must not make the pruning switch change the answer.
///
/// `threshold=0.99999999` rounds to `1.0f32`, exactly the score of a
/// document matching one boolean term. The pruned and the naive path must
/// still agree on which documents survive.
///
/// This covers the iterator only; the end-to-end version, where the
/// caller's filter is the second half of the bug, is
/// `threshold_is_a_strict_lower_bound_and_prunes_the_scan` in `tests_ut`.
#[test]
fn a_rounded_threshold_prunes_and_filters_identically() {
    let doc_len: Vec<(u64, u32)> = (0..2).map(|d| (d, 10)).collect();
    let dead = common::RowBitmap::new();
    let t: &[(u64, u32)] = &[(0, 1), (1, 1)];
    // Two identical fields: a document matching both scores `2.0`, and one
    // matching a single field scores `1.0` - exactly the rounded bar.
    let make = || {
        vec![
            field(&[("t", t)], &doc_len, 2, vec![1.0]),
            field(&[("t", t)], &doc_len, 2, vec![1.0]),
        ]
    };
    let bar = 0.99999999f32;
    assert_eq!(bar, 1.0, "the bar must round up to 1.0 for this test");
    let pruned = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(bar)
        .run();
    let naive = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(bar)
        .with_naive()
        .run();
    assert_eq!(pruned, naive, "block_max must not change the result set");
    assert_eq!(pruned.len(), 2, "score 2.0 clears the rounded bar");
}

/// A retired cursor must not shrink the remaining-bound ledger below the
/// true bound of the cursors that are still live.
///
/// `total_upper` is maintained incrementally: it starts as the sum of every
/// cursor's bound and subtracts a cursor's bound when that cursor runs out.
/// With `f32` the sum rounds, and subtracting the already-rounded addend
/// does not cancel exactly - `16777216f32 + 1f32` is `16777216f32`, so the
/// retirement of the big cursor leaves `0` where `1` is still owed.
///
/// Boost `16777216` is reachable: a `BOOST` factor goes through `f32`.
/// Field `a` then has bound `16777216` and field `b` has `1`; `a` matches
/// only deleted row 0, `b` matches live row 1. Once `a` is exhausted the
/// ledger must still hold `1` for `b`, otherwise the search stops before
/// scoring row 1 - which qualifies on its own.
#[test]
fn retiring_a_cursor_keeps_the_remaining_bound() {
    let doc_len: Vec<(u64, u32)> = (0..2).map(|d| (d, 10)).collect();
    let dead = {
        let mut d = common::RowBitmap::new();
        d.insert(0);
        d
    };
    let a: &[(u64, u32)] = &[(0, 1)];
    let b: &[(u64, u32)] = &[(1, 1)];
    let make = || {
        vec![
            field(&[("a", a)], &doc_len, 2, vec![16_777_216.0]),
            field(&[("b", b)], &doc_len, 2, vec![1.0]),
        ]
    };
    let pruned = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(0.5)
        .run();
    let naive = BlockMaxWandIterator::new(make(), 5, &dead, 0.0, 1, WandMode::Boolean)
        .with_threshold(0.5)
        .with_naive()
        .run();
    assert_eq!(
        pruned, naive,
        "pruning dropped a live document the naive scan keeps"
    );
    assert_eq!(pruned.len(), 1, "row 1 must survive");
    assert_eq!(pruned[0].0, 1);
}

/// An overflowing `f3` must not collapse the block bound to zero.
///
/// `bm25_param_k1` is only checked for being non-negative, so `2e35` is
/// accepted; with `b = 0.75` and `avg = 20` the `k1*b/avg*u16::MAX` that
/// becomes `f3` overflows to infinity, `f3/pct` is infinite, and the norm
/// `1/(1 + ...)` is `0`. A block bound of zero prunes every document in it.
#[test]
fn an_overflowing_coefficient_falls_back_to_the_term_bound() {
    let ranker = Bm25Ranker::with_params(2e35, 0.75, 0.0);
    let idf = ranker.idf(2.0, 2.0);
    let avg = 20.0f32;
    // The block's statistics: one occurrence, the corpus average length.
    let f3 = ranker.f3(avg);
    assert!(
        !f3.is_finite(),
        "f3 must overflow for this test to mean anything"
    );
    let postings: Vec<(u64, u32)> = vec![(0, 1), (1, 10)];
    let doc_len: Vec<(u64, u32)> = vec![(0, 20), (1, 20)];
    let field = field(&[("t", &postings)], &doc_len, 2, vec![1.0]);
    let dead = common::RowBitmap::new();
    let mut it = BlockMaxWandIterator::new(vec![field], 1, &dead, 0.0, 1, WandMode::Bm25)
        .with_bm25_params(2e35, 0.75);
    let cursor = &mut it.cursors[0];
    let id = cursor.stream.block_id();
    cursor.block_index = id;
    cursor.block_stats_cache = (1, 1.0, 65535);
    let bound = cursor.block_max(WandMode::Bm25);
    assert!(bound > 0.0, "the block bound collapsed to {bound}");
    assert!(
        bound >= cursor.upper_bound * 0.5,
        "the fallback is the whole-term bound, not a fraction of it"
    );
    let _ = idf;
}

/// The whole-term bound must cover the term's score, which `f32` rounding
/// makes false for the plain formula.
///
/// `upper_bound` multiplies `idf * (k1 + 1 + delta) * weight`; `score_with`
/// multiplies `common * (tf/(tf+p) + f4)`. With `df = 1`, `n = 1000`,
/// `delta = 3`, `tf = dl = avg = 2^25` and weight `0.6997575163841248` the
/// score is `23.663778305` and the plain bound `23.663772583`, so pruning
/// would stop on a document that clears a threshold of `23.663776398`.
#[test]
fn the_term_bound_covers_the_term_score() {
    let ranker = Bm25Ranker::new(3.0);
    let (n, df) = (1000.0f32, 1.0f32);
    let idf = ranker.idf(n, df);
    let tf = 2f32.powi(25);
    for w in [0.699_757_5_f32, 0.1, 1.0] {
        let score = ranker.score(tf, tf, tf, idf, w);
        let bound = ranker.upper_bound(idf, w);
        assert!(score <= bound, "w={w}: score {score} > upper bound {bound}");
    }
}

/// `BlockMaxBM25Score` must not fall below the exact score of the block it
/// describes - through the production path, cap included.
///
/// The bound evaluates a different expression than `score_with`
/// (`1/(1 + f1/max_tf + f3/pct)` against `tf/(tf + f1 + f2*dl)`), so the two
/// round differently: at `tf = dl = avg = 1216` with a full percentage the
/// exact score is `1.4293134` and the raw bound `1.4293131`, three ulps
/// below. A document whose score just clears the threshold would then be
/// pruned as uncompetitive.
///
/// The `2^24` rows are the ones where the raw bound passes `upper_bound` by
/// a rounding step and `.min` binds - without widening the cap, the margin
/// is removed there and the bound drops back below the score.
///
/// `pct = 65535` claims the block's longest document is the corpus average,
/// which only bounds the block when `dl >= avg`; that is the point sampled.
#[test]
fn block_maximum_never_falls_below_the_exact_score() {
    // `delta = 100` is where the raw bound passes `upper_bound` by more
    // than a rounding step, so `.min` genuinely binds there.
    for delta in [0.0f32, 0.5, 3.0, 100.0] {
        let ranker = Bm25Ranker::new(delta);
        let idf = ranker.idf(1000.0, 1.0);
        for (avg, tf) in [(1216.0f32, 1216.0f32), (16_777_216.0, 1_048_576.0)] {
            for w in [0.1f32, 0.7, 1.7] {
                let postings: Vec<(u64, u32)> = vec![(0, tf as u32)];
                let doc_len: Vec<(u64, u32)> = vec![(0, tf as u32)];
                let mut field = field(&[("t", &postings)], &doc_len, 1, vec![w]);
                field.total_len = (avg * 1000.0) as u64;
                field.n_docs = 1000;
                if let Some(unit) = field.units.first_mut() {
                    unit.idf = idf;
                }
                let dead = common::RowBitmap::new();
                let mut it =
                    BlockMaxWandIterator::new(vec![field], 1, &dead, delta, 1, WandMode::Bm25);
                let cursor = &mut it.cursors[0];
                // Pin the block statistics the bound reads: the largest tf
                // the block holds, and a full percentage (the block's
                // longest document is the corpus average).
                let id = cursor.stream.block_id();
                cursor.block_index = id;
                cursor.block_stats_cache = (0, tf, 65535);
                let exact = ranker.score(tf, tf, avg, idf, w);
                let bound = cursor.block_max(WandMode::Bm25);
                assert!(
                    exact <= bound,
                    "delta={delta} avg={avg} w={w}: exact {exact} > block_max {bound}"
                );
            }
        }
    }
}

/// Block maxima exist to stop the scan early: when the whole top-k lives in
/// the first posting block, no later block may be scored at all.
#[test]
fn top_k_in_the_first_block_never_scores_later_blocks() {
    // alpha hits all 2000 docs. The first block is term-dense, the rest are
    // single-occurrence, so once the cut-off settles on the first block every
    // later block's maximum falls below it.
    let docs = 2000u64;
    let doc_len: Vec<(u64, u32)> = (0..docs).map(|d| (d, 100)).collect();
    let postings: Vec<(u64, u32)> = (0..docs)
        .map(|d| (d, if (d as usize) < BLOCK_SIZE { 20 } else { 1 }))
        .collect();
    let dead = common::RowBitmap::new();
    let make = || {
        vec![field(
            &[("alpha", &postings)],
            &doc_len,
            docs as usize,
            vec![1.0],
        )]
    };

    let mut it = BlockMaxWandIterator::new(make(), 10, &dead, 0.0, 1, WandMode::Bm25);
    assert!(it.next(None));
    let deepest = it.max_scored_block;
    let first_block_evals = it.score_evaluations;
    assert_eq!(deepest, 0, "scored a block past the first one");

    let (best, evaluations, deepest_block) =
        BlockMaxWandIterator::new(make(), 10, &dead, 0.0, 1, WandMode::Bm25).drive_with_stats();
    assert_eq!(best.len(), 10);
    assert!(best.iter().all(|(doc, _)| (*doc as usize) < BLOCK_SIZE));
    assert_eq!(deepest_block, 0, "scored a block past the first one");
    assert_eq!(
        evaluations, BLOCK_SIZE,
        "only the first block may be decoded, got {evaluations}"
    );
    assert!(first_block_evals > 0);

    let (all, full_evaluations, _) =
        BlockMaxWandIterator::new(make(), docs as usize, &dead, 0.0, 1, WandMode::Bm25)
            .drive_with_stats();
    assert_eq!(all.len(), docs as usize);
    assert_eq!(full_evaluations, docs as usize);
    assert!(evaluations * 10 < full_evaluations);
}

/// The filtered pushdown returns exactly what a post-filtered scan does, and
/// only scores admitted rows.
#[test]
fn filter_pushdown_matches_a_post_filtered_scan() {
    const DOCS: u64 = 2000;
    let doc_len: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 20 + (d % 37) as u32)).collect();
    let postings: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 1 + (d % 5) as u32)).collect();
    let dead = common::RowBitmap::new();
    // Every fifth row survives the filter.
    let allowed: Vec<u64> = (0..DOCS).step_by(5).collect();
    let filter = DocFilter::new(allowed.clone());
    assert_eq!(filter.len(), allowed.len());
    assert_eq!(filter.next_ge(3), Some(5));
    assert!(filter.contains(10));
    assert!(!filter.contains(11));
    assert_eq!(filter.next_ge(DOCS), None);

    let make = || {
        vec![field(
            &[("alpha", &postings)],
            &doc_len,
            DOCS as usize,
            vec![1.0],
        )]
    };
    let k = allowed.len();
    let got = BlockMaxWandIterator::new(make(), k, &dead, 0.0, 1, WandMode::Bm25)
        .with_filter(&filter)
        .run();
    assert_eq!(got.len(), k, "every admitted row is a candidate");
    // The same query answered without the pushdown, filtered afterwards.
    let want: Vec<(u64, f64)> =
        BlockMaxWandIterator::new(make(), DOCS as usize, &dead, 0.0, 1, WandMode::Bm25)
            .run()
            .into_iter()
            .filter(|(doc, _)| filter.contains(*doc))
            .take(k)
            .collect();
    assert_eq!(got.len(), want.len());
    for (a, b) in got.iter().zip(&want) {
        assert_eq!(a.0, b.0, "different document order");
        assert!((a.1 - b.1).abs() < 1e-12, "score of doc {}", a.0);
    }
}

/// A rejected candidate costs a seek, not a scoring pass: the pruned path
/// scores at most one document per admitted row, where the unfiltered scan
/// scores every document the postings hold.
#[test]
fn filter_pushdown_scores_only_admitted_rows() {
    const DOCS: u64 = 2000;
    let doc_len: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 50)).collect();
    let postings: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 1)).collect();
    let dead = common::RowBitmap::new();
    let allowed: Vec<u64> = (0..DOCS).step_by(20).collect();
    let filter = DocFilter::new(allowed.clone());
    let make = || {
        vec![field(
            &[("alpha", &postings)],
            &doc_len,
            DOCS as usize,
            vec![1.0],
        )]
    };
    let (best, evaluations, _) =
        BlockMaxWandIterator::new(make(), allowed.len(), &dead, 0.0, 1, WandMode::Bm25)
            .with_filter(&filter)
            .drive_with_stats();
    assert_eq!(best.len(), allowed.len());
    assert!(
        evaluations <= allowed.len(),
        "scored {evaluations} documents for {} admitted rows",
        allowed.len()
    );
    let (_, without, _) =
        BlockMaxWandIterator::new(make(), DOCS as usize, &dead, 0.0, 1, WandMode::Bm25)
            .drive_with_stats();
    assert_eq!(
        without, DOCS as usize,
        "the unfiltered scan scores every row"
    );
    assert!(without >= evaluations * 10, "the pushdown skipped nothing");
}

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}

/// Exhaustive evaluation of the same query: no pivot, no pruning.
#[allow(clippy::too_many_arguments)]
fn full_scan(
    postings: &HashMap<String, Vec<(u64, u32)>>,
    lens: &HashMap<u64, u32>,
    n: usize,
    total_len: u64,
    weights: &[f32],
    terms: &[String],
    k: usize,
    dead: &common::RowBitmap,
    delta: f32,
    min_should: usize,
    mode: WandMode,
) -> Vec<(u64, f64)> {
    let ranker = Bm25Ranker::new(delta);
    let mut candidates: Vec<u64> = Vec::new();
    for term in terms {
        if let Some(list) = postings.get(term) {
            candidates.extend(list.iter().map(|p| p.0));
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    let avg = ((total_len as f64 / n.max(1) as f64) as f32).max(1e-9);
    let mut scored = Vec::new();
    for doc in candidates {
        let mut score = 0.0f32;
        let mut seen_terms = HashSet::new();
        let mut matched = 0;
        for (ti, term) in terms.iter().enumerate() {
            let Some(list) = postings.get(term) else {
                continue;
            };
            let Ok(pos) = list.binary_search_by_key(&doc, |p| p.0) else {
                continue;
            };
            matched += 1;
            seen_terms.insert(ti);
            let w = weights.get(ti).copied().unwrap_or(1.0);
            match mode {
                WandMode::Bm25 => {
                    let tf = list[pos].1 as f32;
                    let dl = *lens.get(&doc).unwrap_or(&1) as f32;
                    let idf = ranker.idf(n.max(1) as f32, list.len() as f32);
                    score += ranker.score(tf, dl, avg, idf, w);
                }
                WandMode::Boolean => score += w,
            }
        }
        let hits = match mode {
            WandMode::Bm25 => seen_terms.len(),
            WandMode::Boolean => matched,
        };
        if hits < min_should.max(1) || dead.contains(doc) {
            continue;
        }
        scored.push((doc, f64::from(score)));
    }
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    scored.truncate(k);
    scored
}

/// Random corpus: the pivot search and the block-max pruning must return
/// exactly what the full scan returns, scores included.
#[test]
fn wand_matches_full_scan_on_a_random_corpus() {
    const DOCS: u64 = 2000;
    let mut rng = 0x5eed_1234_abcd_0001u64;
    let terms: Vec<String> = ["alpha", "beta", "gamma", "delta", "epsilon"]
        .iter()
        .map(|t| t.to_string())
        .collect();
    let mut lens = HashMap::new();
    for doc in 0..DOCS {
        lens.insert(doc, 5 + (lcg(&mut rng) % 200) as u32);
    }
    let mut postings: HashMap<String, Vec<(u64, u32)>> = HashMap::new();
    for (ti, term) in terms.iter().enumerate() {
        let density = 30 - ti as u64 * 4;
        let mut list = Vec::new();
        for doc in 0..DOCS {
            if lcg(&mut rng) % 100 < density {
                let len = lens[&doc];
                let tf = 1 + (lcg(&mut rng) % len as u64) as u32;
                list.push((doc, tf));
            }
        }
        postings.insert(term.clone(), list);
    }
    let total_len: u64 = lens.values().map(|l| *l as u64).sum();
    let weights = vec![1.0, 0.5, 1.0, 2.0, 1.0];
    let dead: common::RowBitmap = (0..DOCS)
        .filter(|_| lcg(&mut rng).is_multiple_of(20))
        .collect();

    let lens_slice: Vec<(u64, u32)> = lens.iter().map(|(d, l)| (*d, *l)).collect();
    let make = || {
        let ranker = Bm25Ranker::new(0.0);
        let units = terms
            .iter()
            .enumerate()
            .map(|(i, t)| WandUnit {
                stream: WandStream::Term(TermStream::from_slice(
                    postings[t].as_slice(),
                    &lens_slice,
                )),
                weight: weights.get(i).copied().unwrap_or(1.0),
                idf: ranker.idf(DOCS as f32, postings[t].len() as f32),
                delta: None,
            })
            .collect();
        vec![WandField {
            n_docs: DOCS as usize,
            total_len,
            units,
        }]
    };

    for k in [1usize, 10, 100] {
        for (delta, min_should) in [(0.0, 1usize), (0.5, 1), (0.0, 2)] {
            for mode in [WandMode::Bm25, WandMode::Boolean] {
                let want = full_scan(
                    &postings,
                    &lens,
                    DOCS as usize,
                    total_len,
                    &weights,
                    &terms,
                    k,
                    &dead,
                    delta,
                    min_should,
                    mode,
                );
                let got =
                    BlockMaxWandIterator::new(make(), k, &dead, delta, min_should, mode).run();
                assert_eq!(
                    got,
                    want,
                    "k={k} delta={delta} min_should={min_should} mode={}",
                    mode == WandMode::Bm25
                );
            }
        }
    }

    // Block maxima must also pay off on the random corpus.
    let mut candidates: Vec<u64> = Vec::new();
    for term in &terms {
        candidates.extend(postings[term].iter().map(|p| p.0));
    }
    candidates.sort_unstable();
    candidates.dedup();
    let (best, evaluations, _) =
        BlockMaxWandIterator::new(make(), 10, &dead, 0.0, 1, WandMode::Bm25).drive_with_stats();
    assert_eq!(
        best,
        full_scan(
            &postings,
            &lens,
            DOCS as usize,
            total_len,
            &weights,
            &terms,
            10,
            &dead,
            0.0,
            1,
            WandMode::Bm25
        )
    );
    assert!(
        evaluations * 2 < candidates.len(),
        "{evaluations} exact scores for {} candidates: no pruning happened",
        candidates.len()
    );
}

/// The heap must not change a single answer. Several corpora, each mixing
/// dense lists (deep prefixes, block skips) with sparse ones (document gaps
/// between cursors, which is the "lists[0] is not on the pivot document"
/// jump), compared against the naive OR scan on document ids *and* scores.
#[test]
fn heap_wand_matches_naive_scan_on_many_corpora() {
    const DOCS: u64 = 400;
    for seed in [
        0x1234_5678_9abc_def1u64,
        0x0f0f_0f0f_1111_2222,
        0xdead_beef_cafe_0001,
    ] {
        let mut rng = seed;
        let terms: Vec<String> = (0..6).map(|i| format!("t{i}")).collect();
        let mut lens = HashMap::new();
        for doc in 0..DOCS {
            lens.insert(doc, 3 + (lcg(&mut rng) % 97) as u32);
        }
        let mut postings: HashMap<String, Vec<(u64, u32)>> = HashMap::new();
        for (ti, term) in terms.iter().enumerate() {
            let density = if ti % 2 == 0 { 55 } else { 7 };
            let mut list = Vec::new();
            for doc in 0..DOCS {
                if lcg(&mut rng) % 100 < density {
                    let len = lens[&doc];
                    let tf = 1 + (lcg(&mut rng) % len as u64) as u32;
                    list.push((doc, tf));
                }
            }
            postings.insert(term.clone(), list);
        }
        let total_len: u64 = lens.values().map(|l| *l as u64).sum();
        let weights = vec![1.0, 0.5, 2.0, 1.0, 1.5, 0.25];
        let dead: common::RowBitmap = (0..DOCS).filter(|_| lcg(&mut rng) % 13 == 0).collect();
        let lens_slice: Vec<(u64, u32)> = lens.iter().map(|(d, l)| (*d, *l)).collect();
        let make = || {
            let ranker = Bm25Ranker::new(0.0);
            let units = terms
                .iter()
                .enumerate()
                .map(|(i, t)| WandUnit {
                    stream: WandStream::Term(TermStream::from_slice(
                        postings[t].as_slice(),
                        &lens_slice,
                    )),
                    weight: weights[i],
                    idf: ranker.idf(DOCS as f32, postings[t].len() as f32),
                    delta: None,
                })
                .collect();
            vec![WandField {
                n_docs: DOCS as usize,
                total_len,
                units,
            }]
        };

        for k in [1usize, 3, 25, DOCS as usize] {
            for (delta, min_should) in [(0.0, 1usize), (0.3, 3)] {
                for mode in [WandMode::Bm25, WandMode::Boolean] {
                    let want = full_scan(
                        &postings,
                        &lens,
                        DOCS as usize,
                        total_len,
                        &weights,
                        &terms,
                        k,
                        &dead,
                        delta,
                        min_should,
                        mode,
                    );
                    let got =
                        BlockMaxWandIterator::new(make(), k, &dead, delta, min_should, mode).run();
                    assert_eq!(
                        got, want,
                        "seed={seed:x} k={k} delta={delta} min_should={min_should}"
                    );
                }
            }
        }
    }
}

/// block_max=false must not change a single answer: it only scores every
/// candidate instead of pruning. Dense and sparse lists interleaved, so the
/// pivot, the document-gap jump and the block skip all fire on the pruned path.
#[test]
fn naive_and_pruned_agree() {
    const DOCS: u64 = 3000;
    let doc_len: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 10 + (d % 90) as u32)).collect();
    let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
    let mut rng = 0xabcd_1234_5678_9ef1u64;
    for doc in 0..DOCS {
        if lcg(&mut rng) % 100 < 40 {
            a.push((doc, 1 + (lcg(&mut rng) % 5) as u32));
        }
        if lcg(&mut rng) % 100 < 15 {
            b.push((doc, 1 + (lcg(&mut rng) % 9) as u32));
        }
        if lcg(&mut rng) % 100 < 3 {
            c.push((doc, 1 + (lcg(&mut rng) % 3) as u32));
        }
    }
    let dead = common::RowBitmap::new();
    let make = || {
        vec![field(
            &[("a", &a), ("b", &b), ("c", &c)],
            &doc_len,
            DOCS as usize,
            vec![1.0, 0.5, 2.0],
        )]
    };
    for k in [1usize, 5, 100, DOCS as usize] {
        for mode in [WandMode::Bm25, WandMode::Boolean] {
            let pruned = BlockMaxWandIterator::new(make(), k, &dead, 0.0, 1, mode).run();
            let naive = BlockMaxWandIterator::new(make(), k, &dead, 0.0, 1, mode)
                .with_naive()
                .run();
            assert_eq!(pruned, naive, "k={k}");
        }
    }
}

/// A phrase unit's block bound is the minimum over its terms', so blocks
/// with no phrase occurrence are skipped without verifying each document.
#[test]
fn phrase_unit_prunes_blocks_without_phrase_matches() {
    const DOCS: u64 = 2000;
    // Documents 0..128 carry the phrase 20 times (`a` at even offsets, `b`
    // right after); the rest carry `a` and `b` far apart, so the phrase
    // never occurs there.
    let mut a: Vec<(u64, u32, Vec<u32>)> = Vec::new();
    let mut b: Vec<(u64, u32, Vec<u32>)> = Vec::new();
    for doc in 0..DOCS {
        if doc < BLOCK_SIZE as u64 {
            let pa: Vec<u32> = (0..20).map(|i| i * 2).collect();
            let pb: Vec<u32> = (0..20).map(|i| i * 2 + 1).collect();
            a.push((doc, 20, pa));
            b.push((doc, 20, pb));
        } else {
            a.push((doc, 1, vec![0]));
            b.push((doc, 1, vec![10]));
        }
    }
    let lens: Vec<(u64, u32)> = (0..DOCS).map(|d| (d, 100)).collect();
    let ranker = Bm25Ranker::new(0.0);
    let n = DOCS as f32;
    let idf_a = ranker.idf(n, a.len() as f32);
    let idf_b = ranker.idf(n, b.len() as f32);
    let make = || {
        let cursor = crate::PhraseCursor::new(
            vec![
                TermStream::from_postings(a.clone(), &lens),
                TermStream::from_postings(b.clone(), &lens),
            ],
            0,
        );
        vec![WandField {
            n_docs: DOCS as usize,
            total_len: DOCS * 100,
            units: vec![WandUnit {
                stream: WandStream::Phrase(cursor),
                weight: 1.0,
                idf: idf_a + idf_b,
                delta: None,
            }],
        }]
    };
    let dead = common::RowBitmap::new();
    let (best, evaluations, deepest) =
        BlockMaxWandIterator::new(make(), 10, &dead, 0.0, 1, WandMode::Bm25).drive_with_stats();
    assert_eq!(best.len(), 10);
    assert!(best.iter().all(|(doc, _)| *doc < BLOCK_SIZE as u64));
    assert_eq!(deepest, 0, "scored a block past the first one");
    assert!(
        evaluations <= BLOCK_SIZE,
        "{evaluations} exact scores: the later blocks were not pruned"
    );
}

/// `seek_block` is the reference's `NextShallow`: it repositions the unit
/// without decoding any offsets, so a block the WAND skips never pays for
/// the phrase verification.
#[test]
fn phrase_seek_block_defers_the_offset_check() {
    let mut a = Vec::new();
    let mut b = Vec::new();
    for doc in 0..400u64 {
        if doc < 128 {
            a.push((doc, 2, vec![0u32, 2]));
            b.push((doc, 2, vec![1u32, 3]));
        } else {
            a.push((doc, 1, vec![0u32]));
            b.push((doc, 1, vec![9u32]));
        }
    }
    let lens: Vec<(u64, u32)> = (0..400u64).map(|d| (d, 10)).collect();
    let mut cursor = crate::PhraseCursor::new(
        vec![
            TermStream::from_postings(a, &lens),
            TermStream::from_postings(b, &lens),
        ],
        0,
    );
    assert_eq!(cursor.doc(), Some(0));
    let before = cursor.verified();
    cursor.seek_block(200);
    assert_eq!(
        cursor.verified(),
        before,
        "seek_block decoded offsets for documents it skipped"
    );
    assert_eq!(cursor.doc(), None);
    assert!(cursor.verified() > before, "resolve must verify");
}
