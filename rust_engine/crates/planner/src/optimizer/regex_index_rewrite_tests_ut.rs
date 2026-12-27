use super::*;

fn catalog() -> RegexIndexCatalog {
    RegexIndexCatalog::new().with_column(0, "idx_regex", 3, 12, false)
}

/// C++ `RegexIndexRewrite`: a mandatory run becomes a full-text conjunct
/// and the regex is retained as the residual filter.
#[test]
fn rewrites_a_mandatory_run_into_a_fulltext_filter() {
    let expr = Expr::Regex(
        0,
        Box::new(Expr::Literal(Value::Str(
            "error (reading|writing) file".into(),
        ))),
    );
    let got = RegexIndexRewrite::rewrite(&expr, &catalog());
    // AND(AND(filter_fulltext("error "), filter_fulltext(" file")), regex)
    let mut conjuncts = Vec::new();
    fn flatten<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        if let Expr::And(a, b) = e {
            flatten(a, out);
            flatten(b, out);
        } else {
            out.push(e);
        }
    }
    flatten(&got, &mut conjuncts);
    assert_eq!(
        conjuncts[0],
        &Expr::FullText(
            0,
            "error ".into(),
            "operator=and;similarity=boolean;index=idx_regex".into()
        )
    );
    assert!(conjuncts
        .iter()
        .any(|e| matches!(e, Expr::FullText(0, run, _) if run == " file")));
    assert_eq!(*conjuncts.last().unwrap(), &expr);
}

/// No sparse-gram index for the column: the predicate is unchanged.
#[test]
fn leaves_unindexed_columns_alone() {
    let expr = Expr::Regex(1, Box::new(Expr::Literal(Value::Str("nobel prize".into()))));
    assert_eq!(RegexIndexRewrite::rewrite(&expr, &catalog()), expr);
}

/// A pattern with no mandatory run (all alternatives) cannot be narrowed.
#[test]
fn leaves_alternation_only_patterns_alone() {
    let expr = Expr::Regex(
        0,
        Box::new(Expr::Literal(Value::Str("Nobel|nothing relevant".into()))),
    );
    assert_eq!(RegexIndexRewrite::rewrite(&expr, &catalog()), expr);
}

/// The rewrite descends through boolean conjunctions (C++ `RewriteNode`).
#[test]
fn rewrites_regex_inside_a_conjunction() {
    let regex = Expr::Regex(0, Box::new(Expr::Literal(Value::Str("error".into()))));
    let other = Expr::IsNull(Box::new(Expr::Column(1)), false);
    let got = RegexIndexRewrite::rewrite(&Expr::And(Box::new(regex), Box::new(other)), &catalog());
    match got {
        Expr::And(left, _) => assert!(matches!(*left, Expr::And(..))),
        other => panic!("expected conjunction, got {other:?}"),
    }
}
