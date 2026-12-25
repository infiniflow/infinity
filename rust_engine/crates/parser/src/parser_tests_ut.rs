use super::*;
fn one(sql: &str) -> Statement {
    let mut v = parse(sql).unwrap();
    assert_eq!(v.len(), 1);
    v.remove(0)
}

/// The reference rejects a `filter_fulltext` option value it does not
/// understand (`filter_expression_push_down_indexscanfilter_impl.cpp`), so
/// a typo is an error rather than a silently different query.
#[test]
fn filter_fulltext_rejects_invalid_option_values() {
    for sql in [
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','operator=bogus');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','similarity=bogus');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','block_max=bogus');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','bm25_param_b=5');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','bm25_param_k1=-1');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','bm25_param_delta=-1');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','topn=5');",
    ] {
        assert!(parse(sql).is_err(), "expected an error for: {sql}");
    }
    // The accepted spellings keep parsing.
    for sql in [
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','operator=AND');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','similarity=BM25');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','block_max=heap_bmw');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','bm25_param_b=0.5');",
        "SELECT 1 FROM t WHERE filter_fulltext('b','x','minimum_should_match=-49%');",
    ] {
        assert!(parse(sql).is_ok(), "expected success for: {sql}");
    }
}

#[test]
fn create_table() {
    let s = one("CREATE TABLE t (id INT, name VARCHAR, v DOUBLE);");
    assert_eq!(
        s,
        Statement::CreateTable {
            name: "t".into(),
            opts: vec![],
            if_not_exists: false,
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ty: LogicalType::Integer,
                    type_text: "INT".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
                ColumnDef {
                    name: "name".into(),
                    ty: LogicalType::Varchar,
                    type_text: "VARCHAR".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
                ColumnDef {
                    name: "v".into(),
                    ty: LogicalType::Double,
                    type_text: "DOUBLE".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
            ],
        }
    );
}

/// The reference's grammar has no `CREATE TABLE … AS SELECT`, so the
/// definitions-after-name form is a syntax error there ("unexpected AS,
/// expecting end of file"); the port must not accept it and silently drop
/// the `AS <query>` tail.
#[test]
fn create_table_with_columns_does_not_take_an_as_query() {
    let error = parse("CREATE TABLE t (a INT) AS SELECT 1;").unwrap_err();
    assert!(error.to_string().contains("unexpected AS"), "{error}");
    // The bare form still parses: the executor reports it the way the
    // reference's binder does (`NoColumnDefined`).
    let s = one("CREATE TABLE t AS SELECT 1;");
    assert!(matches!(s, Statement::CreateTableAs { .. }));
}

#[test]
fn drop_table() {
    assert_eq!(
        one("DROP TABLE t"),
        Statement::DropTable {
            name: "t".into(),
            if_exists: false
        }
    );
}

/// A fragment a front end carries (a REST `filter`, a projection, a sort
/// key) must not be able to smuggle a second statement in.
#[test]
fn a_single_fragment_rejects_trailing_statements() {
    assert!(parse_one("SELECT 1;").is_ok());
    assert!(parse_one("SELECT 1;;").is_ok());
    assert!(parse_one("SELECT 1; DROP TABLE t;").is_err());
    assert!(parse_one("").is_err());

    assert!(parse_predicate("c1 = 1").is_ok());
    assert!(parse_predicate("c1 = 1 AND c2 > 2").is_ok());
    assert!(parse_predicate("c1 = 1; DROP TABLE t").is_err());
    // A complete statement is not a predicate.
    assert!(parse_predicate("c1 = 1 DROP TABLE t").is_err());

    assert!(parse_expr("c1 + 1").is_ok());
    assert!(parse_expr("c1 DROP TABLE t").is_err());

    // A projection is not an expression: `*` and an aggregate only parse
    // through the select-list grammar.
    assert!(parse_select_item("*").is_ok());
    assert!(parse_select_item("count(*)").is_ok());
    assert!(parse_select_item("c1 AS a").unwrap().1.as_deref() == Some("a"));
    assert!(parse_select_item("c1; DROP TABLE t").is_err());
    assert!(parse_select_item("c1, c2").is_err());
}

#[test]
fn insert_values() {
    assert_eq!(
        one("INSERT INTO t VALUES (1, 'x', 3.5)"),
        Statement::Insert {
            table: "t".into(),
            columns: None,
            rows: vec![vec![
                Literal::Int(1),
                Literal::Str("x".into()),
                Literal::Float(3.5)
            ]],
        }
    );
    assert_eq!(
        one("INSERT INTO t VALUES (1, 'a'), (2, 'b')"),
        Statement::Insert {
            table: "t".into(),
            columns: None,
            rows: vec![
                vec![Literal::Int(1), Literal::Str("a".into())],
                vec![Literal::Int(2), Literal::Str("b".into())],
            ],
        }
    );
}

#[test]
fn select_star_and_literal() {
    assert_eq!(
        one("SELECT * FROM t"),
        Statement::Select {
            items: vec![SelectItem::Star],
            from: Some("t".into()),
            join: None,
            where_pred: None,
            group_by: vec![],
            aliases: vec![None],
            having: None,
            order_by: vec![],
            limit: None,
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
    assert_eq!(
        one("SELECT 1, 'a'"),
        Statement::Select {
            items: vec![
                SelectItem::Literal(Literal::Int(1)),
                SelectItem::Literal(Literal::Str("a".into()))
            ],
            from: None,
            join: None,
            where_pred: None,
            group_by: vec![],
            aliases: vec![None, None],
            having: None,
            order_by: vec![],
            limit: None,
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
}

#[test]
fn parenthesized_predicate_is_an_expression() {
    // A parenthesised item may be a predicate, not just arithmetic:
    // `(num > 2 OR num < 1)` and `(filter_text(...) OR num > 2)`.
    let Statement::Select { items, .. } = one("SELECT num, (num > 2 OR num < 1) FROM t") else {
        panic!("expected a SELECT");
    };
    assert!(
        matches!(items[1], SelectItem::Expr(ExprAst::Or(..))),
        "got {:?}",
        items[1]
    );
    let Statement::Select { items, .. } = one("SELECT (filter_text('doc', 'x') OR num > 2) FROM t")
    else {
        panic!("expected a SELECT");
    };
    assert!(
        matches!(items[0], SelectItem::Expr(ExprAst::Or(..))),
        "got {:?}",
        items[0]
    );
    // Arithmetic parentheses still parse as before.
    let Statement::Select { items, .. } = one("SELECT (1 + 2) FROM t") else {
        panic!("expected a SELECT");
    };
    assert!(
        matches!(items[0], SelectItem::Expr(ExprAst::Binary(..))),
        "got {:?}",
        items[0]
    );
}

/// `ORDER BY` takes an arbitrary expression, as the reference's grammar
/// does (`order_by_expr : expr order_by_type`, `parser.y:1596-1600`).
///
/// Parsing only a leading identifier used to turn `abs(a)` into a column
/// named `abs` and drop the direction, so this pins both the expression and
/// the ASC/DESC flag for the forms that used to break.
#[test]
fn order_by_accepts_an_expression_and_keeps_the_direction() {
    let Statement::Select { order_by, .. } =
        one("SELECT a FROM t ORDER BY abs(a) DESC, -a, (b) ASC, a * 2;")
    else {
        panic!("expected a SELECT");
    };
    assert_eq!(order_by.len(), 4);

    assert_eq!(order_by[0].column, "abs(a)");
    assert!(!order_by[0].asc);
    assert!(matches!(
        &order_by[0].expr,
        Some(ExprAst::Func { name, args })
            if name.eq_ignore_ascii_case("abs")
                && args == &vec![ExprAst::Column("a".into())]
    ));

    // `-a` has no direction keyword, so it stays ascending; only the
    // expression form matters here.
    assert!(order_by[1].asc);
    assert!(matches!(
        &order_by[1].expr,
        Some(ExprAst::Binary(_, BinOp::Sub, _))
    ));

    assert!(order_by[2].asc);
    assert_eq!(order_by[2].expr, Some(ExprAst::Column("b".into())));

    assert!(order_by[3].asc);
    assert!(matches!(
        &order_by[3].expr,
        Some(ExprAst::Binary(left, BinOp::Mul, right))
            if **left == ExprAst::Column("a".into())
                && **right == ExprAst::Literal(Literal::Int(2))
    ));
}

#[test]
fn select_where_and_limit() {
    assert_eq!(
        one("SELECT id, name FROM t WHERE id >= 2 LIMIT 10"),
        Statement::Select {
            items: vec![
                SelectItem::Column("id".into()),
                SelectItem::Column("name".into())
            ],
            from: Some("t".into()),
            join: None,
            where_pred: Some(Predicate::simple("id", CmpOp::Ge, Literal::Int(2))),
            group_by: vec![],
            aliases: vec![None, None],
            having: None,
            order_by: vec![],
            limit: Some(10),
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
}

#[test]
fn select_aggregate_group_order() {
    assert_eq!(
        one("SELECT COUNT(*), SUM(id) FROM t"),
        Statement::Select {
            items: vec![
                SelectItem::Aggregate(SelectAgg {
                    func: AggFunc::Count,
                    args: vec![],
                    arg_exprs: vec![],
                    distinct: false
                }),
                SelectItem::Aggregate(SelectAgg {
                    func: AggFunc::Sum,
                    args: vec!["id".into()],
                    arg_exprs: vec![None],
                    distinct: false
                }),
            ],
            from: Some("t".into()),
            join: None,
            where_pred: None,
            group_by: vec![],
            aliases: vec![None, None],
            having: None,
            order_by: vec![],
            limit: None,
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
    assert_eq!(
        one("SELECT name, COUNT(*) FROM t GROUP BY name ORDER BY name DESC LIMIT 5"),
        Statement::Select {
            items: vec![
                SelectItem::Column("name".into()),
                SelectItem::Aggregate(SelectAgg {
                    func: AggFunc::Count,
                    args: vec![],
                    arg_exprs: vec![],
                    distinct: false
                }),
            ],
            from: Some("t".into()),
            join: None,
            where_pred: None,
            group_by: vec![ExprAst::Column("name".into())],
            aliases: vec![None, None],
            having: None,
            order_by: vec![OrderKey {
                column: "name".into(),
                asc: false,
                expr: Some(ExprAst::Column("name".into())),
            }],
            limit: Some(5),
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
}

#[test]
fn select_join() {
    assert_eq!(
        one("SELECT * FROM a JOIN b ON aid = bid WHERE aid >= 1"),
        Statement::Select {
            items: vec![SelectItem::Star],
            from: Some("a".into()),
            join: Some(JoinClause {
                table: "b".into(),
                left: "aid".into(),
                right: "bid".into(),
                kind: JoinKind::Inner,
            }),
            where_pred: Some(Predicate::simple("aid", CmpOp::Ge, Literal::Int(1))),
            group_by: vec![],
            aliases: vec![None],
            having: None,
            order_by: vec![],
            limit: None,
            offset: None,
            search: None,
            distinct: false,
            highlight: vec![],
            ctes: vec![],
            cross_tables: vec![],
            limit_expr: None,
            offset_expr: None,
        }
    );
}

#[test]
fn create_index() {
    assert_eq!(
        one("CREATE INDEX idx_name ON t (name)"),
        Statement::CreateIndex {
            name: "idx_name".into(),
            table: "t".into(),
            column: "name".into(),
            index_type: String::new(),
            opts: vec![],
            if_not_exists: false,
        }
    );
}

#[test]
fn multiple_statements_and_empty() {
    let v = parse("SELECT 1; SELECT 2;").unwrap();
    assert_eq!(v.len(), 2);
    assert!(parse("   ").unwrap().is_empty());
}

#[test]
fn errors_on_bad_input() {
    assert!(parse("CREATE TABLE").is_err());
    assert!(parse("SELECT * FROM").is_err());
    assert!(parse("SELECT * FROM t WHERE id 2").is_err());
    assert!(parse("BOGUS").is_err());
}

#[test]
fn array_and_brace_literals() {
    let s = one("INSERT INTO t VALUES (1, [0.1, 0.2], {0, 1}, [2 3 4])");
    match s {
        Statement::Insert { rows, .. } => {
            assert_eq!(rows[0][1], Literal::Array(vec!["0.1".into(), "0.2".into()]));
            assert_eq!(rows[0][2], Literal::Array(vec!["0".into(), "1".into()]));
            assert_eq!(
                rows[0][3],
                Literal::Array(vec!["2".into(), "3".into(), "4".into()])
            );
        }
        other => panic!("expected insert, got {other:?}"),
    }
    // sparse + nested tensor
    let s = one("SELECT c1 FROM t SEARCH MATCH SPARSE (c2, [0:1.0,20:2.0], 'ip', 3)");
    assert!(matches!(
        s,
        Statement::Select {
            search: Some(_),
            ..
        }
    ));
}

#[test]
fn function_select_items_and_predicates() {
    let s = one("SELECT ROUND(x, 4), ROW_ID() FROM t WHERE sqrt(x) > 1 AND y = z");
    match s {
        Statement::Select {
            items, where_pred, ..
        } => {
            assert!(matches!(&items[0], SelectItem::Func { name, .. } if name == "ROUND"));
            assert!(matches!(&items[1], SelectItem::Func { name, .. } if name == "ROW_ID"));
            assert!(matches!(where_pred, Some(Predicate::Bool(..))));
        }
        other => panic!("expected select, got {other:?}"),
    }
}

#[test]
fn search_match_vector_with_options() {
    let s = one(
        "SELECT c1 FROM t SEARCH MATCH VECTOR (c2, [0.3, 0.3], 'float', 'cosine', 3) \
             WITH (threshold = 0.85) USING INDEX (idx1)",
    );
    match s {
        Statement::Select {
            search: Some(sc), ..
        } => {
            assert_eq!(sc.matches.len(), 1);
            assert_eq!(sc.matches[0].kind, "VECTOR");
            assert_eq!(sc.matches[0].column, "c2");
            assert!(sc.with_opts.as_deref().unwrap().contains("threshold"));
            assert_eq!(sc.using_index.as_deref(), Some("idx1"));
        }
        other => panic!("expected search, got {other:?}"),
    }
}

#[test]
fn search_chained_fusion_keeps_the_last_tail() {
    // `…, FUSION('rrf'), FUSION('match_tensor', '…')` chains two fusion tails;
    // the outer (last) one decides the final score.
    let s = one(
        "SELECT title FROM t SEARCH MATCH TEXT ('body', 'off', 'topn=4'), \
             MATCH TENSOR (x, [1.0, 0.0], 'float', 'maxsim', 'topn=2'), \
             FUSION('rrf'), FUSION('match_tensor', 'column_name=x;topn=2')",
    );
    match s {
        Statement::Select {
            search: Some(sc), ..
        } => {
            assert_eq!(sc.matches.len(), 2);
            assert_eq!(sc.fusion.as_deref(), Some("match_tensor"));
            assert_eq!(sc.fusion_params.as_deref(), Some("column_name=x;topn=2"));
        }
        other => panic!("expected search, got {other:?}"),
    }
    // A single tail with no params keeps `None` params.
    match one("SELECT a FROM t SEARCH MATCH TEXT ('b', 'x'), FUSION('rrf')") {
        Statement::Select {
            search: Some(sc), ..
        } => {
            assert_eq!(sc.fusion.as_deref(), Some("rrf"));
            assert_eq!(sc.fusion_params, None);
        }
        other => panic!("expected search, got {other:?}"),
    }
}

#[test]
fn drop_if_exists_and_copy_and_utility() {
    assert_eq!(
        one("DROP TABLE IF EXISTS t"),
        Statement::DropTable {
            name: "t".into(),
            if_exists: true
        }
    );
    assert_eq!(
        one("DROP INDEX idx1 ON t"),
        Statement::DropIndex {
            name: "idx1".into(),
            table: Some("t".into()),
            if_exists: false,
        }
    );
    // The table keeps its database, as in `CREATE INDEX … ON db.t`.
    assert_eq!(
        one("DROP INDEX IF EXISTS idx1 ON db1.t"),
        Statement::DropIndex {
            name: "idx1".into(),
            table: Some("db1.t".into()),
            if_exists: true,
        }
    );
    assert_eq!(
        one("DROP INDEX idx1"),
        Statement::DropIndex {
            name: "idx1".into(),
            table: None,
            if_exists: false,
        }
    );
    assert!(parse("DROP INDEX idx1 ON").is_err(), "ON needs a table");
    match one("COPY t FROM '/x/y.csv' WITH (DELIMITER ',', FORMAT CSV)") {
        Statement::Copy {
            table,
            from,
            path,
            opts,
        } => {
            assert_eq!(table, "t");
            assert!(from);
            assert_eq!(path, "/x/y.csv");
            assert_eq!(opts[0].0, "DELIMITER");
        }
        other => panic!("expected copy, got {other:?}"),
    }
    assert!(matches!(one("SET CONFIG a 1"), Statement::SetConfig { .. }));
}

/// A double-quoted name is a name, and a single-quoted one is a value.
///
/// The reference's lexer returns `IDENTIFIER` for `"a"` and a string token
/// for `'a'` (`lexer.l:260-274`), so `SELECT "a"` reads the column and
/// `SELECT 'a'` returns the constant. Sharing one token for both made the
/// quoted form a constant, which silently turned `WHERE "a" = 'a'` into a
/// comparison of two constants (every row matched).
#[test]
fn a_quoted_name_is_a_column_and_a_quoted_value_is_a_literal() {
    let Statement::Select { items, .. } = one("SELECT \"a\" FROM t") else {
        panic!("expected a SELECT");
    };
    assert_eq!(items, vec![SelectItem::Column("a".into())]);

    let Statement::Select { items, .. } = one("SELECT 'a' FROM t") else {
        panic!("expected a SELECT");
    };
    assert_eq!(items, vec![SelectItem::Literal(Literal::Str("a".into()))]);

    // A quoted name stays a name even when it spells a keyword: `"null"`
    // is the column, not the NULL literal.
    let Statement::Select { items, .. } = one("SELECT \"null\" FROM t") else {
        panic!("expected a SELECT");
    };
    assert_eq!(items, vec![SelectItem::Column("null".into())]);
}

/// `SET CONFIG result_cache "on"` is how `test/sql/config/cache_config.slt`
/// spells its values (`ref` spellings come from the C++ lexer, where a
/// double-quoted word is an IDENTIFIER). The value position therefore has
/// to accept a quoted name as well as a string.
#[test]
fn set_config_accepts_a_quoted_value() {
    let Statement::SetConfig { key, value } = one("SET CONFIG result_cache \"on\"") else {
        panic!("expected SET CONFIG");
    };
    assert_eq!(key, "result_cache");
    assert_eq!(value, "on");
}

#[test]
fn set_config_preserves_signed_numbers() {
    for value in ["-8", "+8"] {
        assert_eq!(
            one(&format!("SET CONFIG time_zone_bias {value}")),
            Statement::SetConfig {
                key: "time_zone_bias".into(),
                value: value.into(),
            }
        );
    }
}

/// `--` and `/* … */` are comments, not operators.
///
/// The lexer had no comment rule, so `--` became two minus signs and
/// `a = 1 -- x` parsed as `a = 1 - (0 - x)`: a predicate that depends on a
/// column the query never mentioned. A block comment failed outright.
#[test]
fn comments_are_skipped() {
    let Statement::Select { where_pred, .. } =
        one("SELECT a FROM t WHERE a = 1 -- trailing note\n")
    else {
        panic!("expected a SELECT");
    };
    assert_eq!(
        where_pred,
        Some(Predicate::Cmp(
            ExprAst::Column("a".into()),
            CmpOp::Eq,
            ExprAst::Literal(Literal::Int(1))
        )),
        "the comment must not reach the predicate"
    );

    // A block comment is skipped wherever it appears.
    let Statement::Select { where_pred, .. } =
        one("SELECT a /* projection */ FROM t WHERE /* leading */ a = 2")
    else {
        panic!("expected a SELECT");
    };
    assert_eq!(
        where_pred,
        Some(Predicate::Cmp(
            ExprAst::Column("a".into()),
            CmpOp::Eq,
            ExprAst::Literal(Literal::Int(2))
        ))
    );

    // An unterminated block comment is an error, not a silent truncation.
    assert!(parse("SELECT a FROM t /* never closed").is_err());
}

// C++: src/unit_test/parser/sql_parser_ut.cpp:good_create_index_1
#[test]
fn sql_parser_good_create_index_1() {
    let Statement::CreateIndex {
        name,
        table,
        column,
        index_type,
        opts,
        if_not_exists,
    } = one("CREATE INDEX idx1 ON t1 (a) USING IVF;")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(name, "idx1");
    assert_eq!(table, "t1");
    assert_eq!(column, "a");
    assert_eq!(index_type, "IVF");
    assert!(opts.is_empty());
    assert!(!if_not_exists);

    let Statement::CreateIndex {
        name,
        if_not_exists,
        ..
    } = one("CREATE INDEX IF NOT EXISTS idx1 ON t1 (a) USING IVF;")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(name, "idx1");
    assert!(if_not_exists);

    // The Rust AST keeps the database qualifier on the table name.
    let Statement::CreateIndex { table, .. } = one("CREATE INDEX idx1 ON db1.t1 (a) USING IVF;")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(table, "db1.t1");

    let Statement::CreateIndex { opts, .. } =
        one("CREATE INDEX idx3 ON t1 (a) USING IVF WITH (metric = l2);")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(opts, vec![("METRIC".to_string(), "l2".to_string())]);

    // A double-quoted option value is a quoted *name* to the lexer; the
    // index options must still read it as the same text, or `encode = "lvq"`
    // silently arrives empty and the LVQ/type check never fires.
    let Statement::CreateIndex { opts, .. } =
        one("CREATE INDEX idx4 ON t1 (a) USING Hnsw WITH (M = 16, encode = \"lvq\");")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(
        opts,
        vec![
            ("M".to_string(), "16".to_string()),
            ("ENCODE".to_string(), "lvq".to_string()),
        ]
    );
}

// C++: src/unit_test/parser/sql_parser_ut.cpp:bad_create_index_1
#[test]
fn sql_parser_bad_create_index_1() {
    assert!(parse("CREATE INDEX IF NOT EXISTS ON t1 (a) USING IVF;").is_err());
}

// C++: src/unit_test/parser/sql_parser_ut.cpp:good_test1
//
// Ported for the statements this parser implements: COPY, SHOW, DELETE,
// UPDATE and KNN projections. CREATE/DROP COLLECTION/SCHEMA, DESCRIBE,
// FLUSH and OPTIMIZE use a different statement model and are covered by
// the executor-level tests instead.
#[test]
fn sql_parser_good_test1() {
    let inputs = [
            "copy t1 to '/usr/filename' with (format csv);",
            "copy t1 to '/usr/filename' with (format csv, header);",
            "copy t1 to '/usr/filename' with (format csv, header, delimiter '|');",
            "copy t2 from '/usr/filename' with (format csv);",
            "copy t2 from '/usr/filename' with (format csv, header);",
            "copy t2 from '/usr/filename' with (format csv, header, delimiter '|');",
            "show tables;",
            "DELETE FROM products",
            "DELETE FROM products WHERE price = 10",
            "delete from s1.products where obsoletion_date = 'today'",
            "UPDATE products SET price = price * 1.10 WHERE price <= 99.99;",
            "SELECT KNN(c1, [1, 2], 2, 'integer', 'l2') AS distance1 FROM t1 WHERE a > 0 ORDER BY distance1 LIMIT 3;",
            "SELECT KNN(c1, [1.0, 2.0], 2, 'float', 'cosine') AS distance1 FROM t1 WHERE a > 0 ORDER BY distance1 LIMIT 3;",
            "SELECT KNN(c1, [1,0,1,0,1,1,0,0], 8, 'bit', 'hamming') AS distance1 FROM t1 WHERE a > 0 ORDER BY distance1 LIMIT 3;",
        ];
    for input in inputs {
        assert!(parse(input).is_ok(), "{input}");
    }

    let Statement::Select { items, .. } =
            one("SELECT KNN(c1, [1, 2], 2, 'integer', 'l2') AS distance1 FROM t1 WHERE a > 0 ORDER BY distance1 LIMIT 3;")
        else {
            panic!("expected SELECT");
        };
    match &items[0] {
        SelectItem::Func { name, args } => {
            assert_eq!(name, "KNN");
            assert_eq!(args.len(), 5);
        }
        other => panic!("expected KNN function, got {other:?}"),
    }
}

// C++: src/unit_test/parser/sql_statement_ut.cpp:good_test1
#[test]
fn statement_parsing_good_test1() {
    let Statement::Show { text } = one("SHOW DATABASE default_db") else {
        panic!("expected SHOW");
    };
    assert_eq!(text, "DATABASE default_db");

    let Statement::Update {
        table,
        assignments,
        where_pred,
    } = one("UPDATE t1 SET a = 1, b = 2 WHERE c = 'O''K';")
    else {
        panic!("expected UPDATE");
    };
    assert_eq!(table, "t1");
    assert_eq!(assignments[0].0, "a");
    assert_eq!(assignments[0].1, ExprAst::Literal(Literal::Int(1)));
    assert_eq!(assignments[1].0, "b");
    let Some(Predicate::Cmp(ExprAst::Column(c), CmpOp::Eq, ExprAst::Literal(Literal::Str(s)))) =
        where_pred
    else {
        panic!("expected c = 'O''K'");
    };
    assert_eq!(c, "c");
    assert_eq!(s, "O'K");

    let Statement::Insert { table, rows, .. } = one("INSERT INTO t1 VALUES ('abc', 333);") else {
        panic!("expected INSERT");
    };
    assert_eq!(table, "t1");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], vec![Literal::Str("abc".into()), Literal::Int(333)]);

    let Statement::Insert { rows, .. } = one("INSERT INTO t1 VALUES ('abc', 333), ('def', 444);")
    else {
        panic!("expected INSERT");
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1], vec![Literal::Str("def".into()), Literal::Int(444)]);
}

// C++: src/unit_test/parser/sql_select_statement_ut.cpp:good_test1
#[test]
fn select_statement_parsing_good_test1() {
    let Statement::Select {
        items,
        from,
        where_pred,
        group_by,
        having,
        distinct,
        aliases,
        ..
    } = one("select a from t1;")
    else {
        panic!("expected SELECT");
    };
    assert_eq!(from.as_deref(), Some("t1"));
    assert!(where_pred.is_none());
    assert!(group_by.is_empty());
    assert!(having.is_none());
    assert!(!distinct);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0], SelectItem::Column("a".into()));
    assert_eq!(aliases, vec![None]);
}

// C++: src/unit_test/parser/sql_select_statement_ut.cpp:good_test2
#[test]
fn select_statement_parsing_good_test2() {
    let Statement::Select {
        items,
        from,
        where_pred,
        group_by,
        having,
        distinct,
        ..
    } = one("select 1;")
    else {
        panic!("expected SELECT");
    };
    assert!(from.is_none());
    assert!(where_pred.is_none());
    assert!(group_by.is_empty());
    assert!(having.is_none());
    assert!(!distinct);
    assert_eq!(items, vec![SelectItem::Literal(Literal::Int(1))]);

    let Statement::Select { items, from, .. } =
        one("select a, sum(b), function(c, nested(d)) from t1;")
    else {
        panic!("expected SELECT");
    };
    assert_eq!(from.as_deref(), Some("t1"));
    assert_eq!(items.len(), 3);
    assert_eq!(items[0], SelectItem::Column("a".into()));
    match &items[1] {
        SelectItem::Aggregate(agg) => {
            assert_eq!(agg.func, AggFunc::Sum);
            assert_eq!(agg.args, vec!["b".to_string()]);
        }
        other => panic!("expected SUM aggregate, got {other:?}"),
    }
    match &items[2] {
        SelectItem::Func { name, args } => {
            assert_eq!(name, "function");
            assert_eq!(args.len(), 2);
            assert_eq!(args[0], ExprAst::Column("c".into()));
            match &args[1] {
                ExprAst::Func { name, args } => {
                    assert_eq!(name, "nested");
                    assert_eq!(args, &vec![ExprAst::Column("d".into())]);
                }
                other => panic!("expected nested function, got {other:?}"),
            }
        }
        other => panic!("expected function call, got {other:?}"),
    }
}

// C++: src/unit_test/parser/sql_select_statement_ut.cpp:good_search_test
#[test]
fn select_statement_parsing_good_search_test() {
    let sql = r#"
        SELECT *
        FROM t1
        SEARCH
            MATCH TEXT ('author^2,name^5', 'frank dune'),
            MATCH TEXT ('name', 'to the star', 'operator=OR;fuzziness=AUTO:1,5;minimum_should_match=1'),
            QUERY('name:dune'),
            QUERY('_exists_:"author" AND page_count:>200 AND (name:/star./ OR name:duna~)', 'default_operator=and;default_field=name'),
            MATCH VECTOR (c1, [1, 2], 'integer', 'l2', 3),
            MATCH VECTOR (c1, [3, 10, 1111], 'bigint', 'cosine', 3),
            MATCH VECTOR (c1, [1.0, 2.0], 'double', 'cosine', 3),
            MATCH VECTOR (c1, [1.00, 2.00], 'double', 'ip', 3),
            MATCH VECTOR (c1, [1,0,1,0,1,1,0,0], 'bit', 'hamming', 3),
            MATCH VECTOR (c1, [1.00, 2.00], 'float', 'ip', 3),
            FUSION('rrf', 'rank_constant=60')
        WHERE a > 0
        "#;
    let Statement::Select {
        search, where_pred, ..
    } = one(sql)
    else {
        panic!("expected SELECT");
    };
    assert!(where_pred.is_some());
    let search = search.expect("SEARCH clause");
    assert_eq!(search.matches.len(), 10);

    assert_eq!(search.matches[0].kind, "TEXT");
    assert_eq!(search.matches[0].column, "author^2,name^5");
    assert_eq!(
        search.matches[0].args,
        vec![ExprAst::Literal(Literal::Str("frank dune".into()))]
    );
    assert_eq!(search.matches[1].column, "name");
    assert_eq!(search.matches[1].args.len(), 2);

    assert_eq!(search.matches[2].kind, "QUERY");
    assert_eq!(search.matches[2].column, "name:dune");
    assert!(search.matches[2].args.is_empty());
    assert_eq!(search.matches[3].kind, "QUERY");
    assert_eq!(search.matches[3].args.len(), 1);

    let vector = &search.matches[4];
    assert_eq!(vector.kind, "VECTOR");
    assert_eq!(vector.column, "c1");
    assert_eq!(
        vector.args[0],
        ExprAst::Literal(Literal::Array(vec!["1".into(), "2".into()]))
    );
    assert_eq!(
        vector.args[1],
        ExprAst::Literal(Literal::Str("integer".into()))
    );
    assert_eq!(vector.args[2], ExprAst::Literal(Literal::Str("l2".into())));
    assert_eq!(vector.args[3], ExprAst::Literal(Literal::Int(3)));

    assert_eq!(search.fusion.as_deref(), Some("rrf"));
    assert_eq!(search.fusion_params.as_deref(), Some("rank_constant=60"));
    assert_eq!(search.fusions.len(), 1);
}

// C++: src/unit_test/parser/float_serialize_ut.cpp:test_precision
#[test]
fn float_serialize_test_precision() {
    // Keep this in sync with the C++ test's hex float literals
    // (0x1.fffffcp+9 / 0x1.fffffep+9).
    let f1 = f32::from_bits(0x447f_fffe);
    let f2 = f32::from_bits(0x447f_ffff);
    assert_eq!(format!("{f1}").parse::<f32>().unwrap(), f1);
    assert_eq!(format!("{f2}").parse::<f32>().unwrap(), f2);
    // `max_digits10` (9 and 17) worth of digits round-trip.
    assert_eq!("1023.9999".parse::<f32>().unwrap(), f1);
    assert_eq!("1023.99994".parse::<f32>().unwrap(), f2);
    // 8 significant digits keep f1 but lose f2.
    assert_eq!(format!("{f1:.4}").parse::<f32>().unwrap(), f1);
    assert_ne!(format!("{f2:.4}").parse::<f32>().unwrap(), f2);
    // Scientific notation round-trips.
    assert_eq!(format!("{f1:e}").parse::<f32>().unwrap(), f1);
    assert_eq!(format!("{f2:e}").parse::<f32>().unwrap(), f2);
    // The hex-float branch has no Rust std counterpart.
}

/// `CREATE TABLE IF NOT EXISTS <name>` parses, and the flag survives.
///
/// The parser ate `IF`/`NOT`/`EXISTS` **before** `TABLE`, so the standard
/// spelling failed outright and the flag was always false.
#[test]
fn create_table_if_not_exists() {
    let s = one("CREATE TABLE IF NOT EXISTS t (id INT);");
    let Statement::CreateTable { if_not_exists, .. } = s else {
        panic!("expected CreateTable");
    };
    assert!(if_not_exists);
    let s = one("CREATE TABLE t (id INT);");
    let Statement::CreateTable { if_not_exists, .. } = s else {
        panic!("expected CreateTable");
    };
    assert!(!if_not_exists);
}

#[test]
fn parameterised_column_types() {
    assert_eq!(
        one("CREATE TABLE t (a INT, b TENSOR(FLOAT,16), c EMBEDDING(FLOAT, 4))"),
        Statement::CreateTable {
            name: "t".into(),
            opts: vec![],
            if_not_exists: false,
            columns: vec![
                ColumnDef {
                    name: "a".into(),
                    ty: LogicalType::Integer,
                    type_text: "INT".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
                ColumnDef {
                    name: "b".into(),
                    ty: LogicalType::Invalid,
                    type_text: "TENSOR(FLOAT,16)".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
                ColumnDef {
                    name: "c".into(),
                    ty: LogicalType::Invalid,
                    type_text: "EMBEDDING(FLOAT,4)".into(),
                    default: None,
                    not_null: false,
                    comment: None,
                    sparse_store: None,
                },
            ],
        }
    );
}

/// `SPARSE(<elem>, <bound>) WITH (<hint>)` on a column definition:
/// `SparseInfo::ParseStoreType` (`sparse_info.cpp:29-42`) maps `sort` to
/// `kSort` and `sorted` to `kSorted`; the hint stays out of `type_text`.
/// `sort=SORTED` is accepted too (the reference keys off the name only).
#[test]
fn sparse_column_storage_hint() {
    for (sql, ty_text, want) in [
        (
            "CREATE TABLE t (c1 INT, c2 SPARSE(FLOAT, 30000) WITH (SORTED))",
            "SPARSE(FLOAT,30000)",
            SparseStore::Sorted,
        ),
        (
            "CREATE TABLE t (c1 INT, c2 SPARSE(DOUBLE, 30000) WITH (sort))",
            "SPARSE(DOUBLE,30000)",
            SparseStore::Sort,
        ),
        (
            "CREATE TABLE t (c1 INT, c2 SPARSE(DOUBLE, 30000) WITH (sort=SORTED))",
            "SPARSE(DOUBLE,30000)",
            SparseStore::Sort,
        ),
    ] {
        let Statement::CreateTable { columns, .. } = one(sql) else {
            panic!("expected CREATE TABLE: {sql}");
        };
        assert_eq!(columns[1].type_text, ty_text, "{sql}");
        assert_eq!(columns[1].sparse_store, Some(want), "{sql}");
    }
}

/// `src/unit_test/parser/sql_select_statement_ut.cpp::good_test3`: multiple
/// SELECTs and every JOIN spelling parse.
#[test]
fn select_statements_parse_like_the_reference() {
    let stmts = parse("SELECT * FROM t1; SELECt * FROM t2;").unwrap();
    assert_eq!(stmts.len(), 2);
    for s in &stmts {
        assert!(matches!(s, Statement::Select { .. }));
    }
    // The join spellings the Rust parser models (`FULL`/`OUTER`/`NATURAL`
    // are not parsed yet, so `good_test3` stays unported beyond this).
    let joins = [
        "SELECT * FROM t1 join t2 on x = y;",
        "SELECT * FROM t1 inner join t2 on x = y;",
        "SELECT * FROM t1 left join t2 on x = y;",
        "SELECT * FROM t1 right join t2 on x = y;",
        "SELECT * FROM t1 cross join t2 on x = y;",
    ];
    for sql in joins {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

/// `SelectStatementParsingTest.good_test4`: a CAST date minus an INTERVAL.
#[test]
fn cast_date_minus_interval_parses() {
    assert!(
        parse("SELECT * FROM t where a = cast ('2023-01-01' as date) - INTERVAL 15 DAYS;").is_ok()
    );
}

/// `SelectStatementParsingTest.good_test2`: a bare constant and a nested
/// function call in the select list.
#[test]
fn select_list_accepts_constants_and_nested_calls() {
    assert!(parse("select 1;").is_ok());
    assert!(parse("select a, sum(b), function(c, nested(d)) from t1;").is_ok());
}
/// `FLUSH` names one of the reference's four targets; anything else keeps
/// the tolerated `Utility` shape the parser used before it had a node.
#[test]
fn flush_names_its_target() {
    assert_eq!(
        parse("FLUSH DATA;").unwrap(),
        vec![Statement::Flush {
            kind: FlushKind::Data
        }]
    );
    for (sql, kind) in [
        ("FLUSH catalog", FlushKind::Catalog),
        ("flush log", FlushKind::Log),
        ("FLUSH BUFFER", FlushKind::Buffer),
    ] {
        assert_eq!(
            parse(sql).unwrap(),
            vec![Statement::Flush { kind }],
            "{sql}"
        );
    }
    let Statement::Utility { text } = &parse("FLUSH SOMETHING").unwrap()[0] else {
        panic!("an unknown target stays a utility statement");
    };
    assert_eq!(text, "SOMETHING");
}

/// C++ `src/unit_test/parser/sql_select_statement_ut.cpp:988-1213
/// SelectStatementParsingTest.good_test3`.
#[test]
fn select_statement_parsing_good_test3() {
    // Two SELECT statements in one string.
    let stmts = parse("SELECT * FROM t1; SELECt * FROM t2;").unwrap();
    assert_eq!(stmts.len(), 2);
    let Statement::Select { from, .. } = &stmts[0] else {
        panic!("expected SELECT");
    };
    assert_eq!(from.as_deref(), Some("t1"));
    let Statement::Select { from, .. } = &stmts[1] else {
        panic!("expected SELECT");
    };
    assert_eq!(from.as_deref(), Some("t2"));

    // JOIN spellings.
    let stmts = parse(
        "SELECT * FROM t1 join t2 on x = y; \
             SELECT * FROM t1 inner join t2 on x = y; \
             SELECT * FROM t1 left join t2 on x = y; \
             SELECT * FROM t1 right join t2 on x = y; \
             SELECT * FROM t1 full join t2 on x = y; \
             SELECT * FROM t1 outer join t2 on x = y; \
             SELECT * FROM t1 natural join t2; \
             SELECT * FROM t1 cross join t2 on x = y; \
             SELECT * FROM t1, t2 where x = y;",
    )
    .unwrap();
    assert_eq!(stmts.len(), 9);
    let kinds: Vec<JoinKind> = stmts[..8]
        .iter()
        .map(|s| match s {
            Statement::Select {
                join: Some(join), ..
            } => join.kind,
            other => panic!("expected a join, got {other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            JoinKind::Inner,
            JoinKind::Inner,
            JoinKind::Left,
            JoinKind::Right,
            JoinKind::Full,
            JoinKind::Full,
            JoinKind::Natural,
            JoinKind::Cross,
        ]
    );
    // The comma form is a cross product of two tables.
    let Statement::Select {
        from, cross_tables, ..
    } = &stmts[8]
    else {
        panic!("expected SELECT");
    };
    assert_eq!(from.as_deref(), Some("t1"));
    assert_eq!(cross_tables, &vec!["t2".to_string()]);

    // LIMIT/OFFSET expressions and subqueries.
    let Statement::Select {
        limit,
        limit_expr,
        offset,
        offset_expr,
        ..
    } = one("SELECT * FROM t1 limit 1 + 1 offset 2 + 2;")
    else {
        panic!("expected SELECT");
    };
    assert!(limit.is_none());
    assert!(offset.is_none());
    assert_eq!(
        limit_expr,
        Some(ExprAst::Binary(
            Box::new(ExprAst::Literal(Literal::Int(1))),
            BinOp::Add,
            Box::new(ExprAst::Literal(Literal::Int(1)))
        ))
    );
    assert_eq!(
        offset_expr,
        Some(ExprAst::Binary(
            Box::new(ExprAst::Literal(Literal::Int(2))),
            BinOp::Add,
            Box::new(ExprAst::Literal(Literal::Int(2)))
        ))
    );

    let Statement::Select {
        limit_expr,
        offset_expr,
        ..
    } = one("SELECT * FROM t1 limit (SELECT MIN(x) FROM t2) offset (SELECT MAX(y) FROM t2);")
    else {
        panic!("expected SELECT");
    };
    let ExprAst::Func { name, args } = limit_expr.unwrap() else {
        panic!("expected a subquery limit");
    };
    assert_eq!(name, "SUBQUERY");
    let ExprAst::Literal(Literal::Str(sql)) = &args[0] else {
        panic!("expected the subquery SQL");
    };
    assert!(sql.to_ascii_uppercase().contains("MIN"));
    let ExprAst::Func { name, args } = offset_expr.unwrap() else {
        panic!("expected a subquery offset");
    };
    assert_eq!(name, "SUBQUERY");
    let ExprAst::Literal(Literal::Str(sql)) = &args[0] else {
        panic!("expected the subquery SQL");
    };
    assert!(sql.to_ascii_uppercase().contains("MAX"));

    // EXTRACT(field FROM ...) is named extract_<field>.
    let Statement::Select { items, .. } = one("SELECT extract('year' from date '2025-03-04');")
    else {
        panic!("expected SELECT");
    };
    let SelectItem::Func { name, args } = &items[0] else {
        panic!("expected EXTRACT, got {:?}", items[0]);
    };
    assert_eq!(name, "extract_year");
    assert_eq!(args[0], ExprAst::Literal(Literal::Str("2025-03-04".into())));

    let Statement::Select { where_pred, .. } =
        one("SELECT * FROM t1 WHERE extract('year' from a) < 2023")
    else {
        panic!("expected SELECT");
    };
    let Some(Predicate::Cmp(
        ExprAst::Func { name, args },
        CmpOp::Lt,
        ExprAst::Literal(Literal::Int(2023)),
    )) = where_pred
    else {
        panic!("expected extract_year(a) < 2023");
    };
    assert_eq!(name, "extract_year");
    assert_eq!(args[0], ExprAst::Column("a".into()));

    // CAST.
    let Statement::Select { items, .. } = one("SELECT CAST(5.3 AS BIGINT);") else {
        panic!("expected SELECT");
    };
    let SelectItem::Func { name, args } = &items[0] else {
        panic!("expected CAST, got {:?}", items[0]);
    };
    assert_eq!(name, "CAST");
    assert_eq!(args[0], ExprAst::Literal(Literal::Float(5.3)));
    assert_eq!(args[1], ExprAst::Literal(Literal::Str("BIGINT".into())));

    // WITH bindings and the outer cross product.
    let Statement::Select {
        ctes,
        from: outer_from,
        cross_tables,
        ..
    } = one("WITH t1 AS (SELECT a FROM x), t2 AS (SELECT b FROM y) SELECT * FROM t1, t2;")
    else {
        panic!("expected SELECT");
    };
    assert_eq!(ctes.len(), 2);
    assert_eq!(ctes[0].alias, "t1");
    let Statement::Select {
        items,
        from: cte0_from,
        ..
    } = ctes[0].query.as_ref()
    else {
        panic!("expected CTE SELECT");
    };
    assert_eq!(items, &vec![SelectItem::Column("a".into())]);
    assert_eq!(cte0_from.as_deref(), Some("x"));
    assert_eq!(ctes[1].alias, "t2");
    let Statement::Select {
        items,
        from: cte1_from,
        ..
    } = ctes[1].query.as_ref()
    else {
        panic!("expected CTE SELECT");
    };
    assert_eq!(items, &vec![SelectItem::Column("b".into())]);
    assert_eq!(cte1_from.as_deref(), Some("y"));
    assert_eq!(outer_from.as_deref(), Some("t1"));
    assert_eq!(cross_tables, vec!["t2".to_string()]);

    // `WITH x (a, b) AS (…)` carries its output column aliases.
    let Statement::Select { ctes, .. } =
        one("WITH x (p, q) AS (SELECT a, b FROM t) SELECT * FROM x;")
    else {
        panic!("expected SELECT");
    };
    assert_eq!(ctes[0].columns, vec!["p".to_string(), "q".to_string()]);

    // `a + 3 day`.
    let Statement::Select { items, .. } = one("select a + 3 day from t1;") else {
        panic!("expected SELECT");
    };
    let SelectItem::Expr(ExprAst::Binary(left, BinOp::Add, right)) = &items[0] else {
        panic!("expected a + 3 day, got {:?}", items[0]);
    };
    assert_eq!(**left, ExprAst::Column("a".into()));
    let ExprAst::Func { name, args } = right.as_ref() else {
        panic!("expected an interval operand");
    };
    assert_eq!(name, "INTERVAL");
    assert_eq!(args[0], ExprAst::Literal(Literal::Int(3)));
    assert_eq!(args[1], ExprAst::Literal(Literal::Str("DAY".into())));

    // CAST date minus INTERVAL.
    let Statement::Select { where_pred, .. } =
        one("SELECT * FROM t where a = cast ('2023-01-01' as date) - INTERVAL 15 days;")
    else {
        panic!("expected SELECT");
    };
    let Some(Predicate::Cmp(
        ExprAst::Column(column),
        CmpOp::Eq,
        ExprAst::Binary(left, BinOp::Sub, right),
    )) = where_pred
    else {
        panic!("expected a = CAST(...) - INTERVAL");
    };
    assert_eq!(column, "a");
    let ExprAst::Func { name, args } = left.as_ref() else {
        panic!("expected CAST");
    };
    assert_eq!(name, "CAST");
    assert_eq!(args[1], ExprAst::Literal(Literal::Str("DATE".into())));
    let ExprAst::Func { name, args } = right.as_ref() else {
        panic!("expected INTERVAL");
    };
    assert_eq!(name, "INTERVAL");
    assert_eq!(args[0], ExprAst::Literal(Literal::Str("15 DAYS".into())));
}

/// Chained arithmetic is **left** associative: `a = 1 - 2 - 3` parses as
/// `(1 - 2) - 3`.
///
/// The Go SDK's hand-written splitter used to split at the *first* operator
/// and so produced `1 - (2 - 3)` (upstream #3530); the port parses by
/// precedence climbing, which gives left associativity - this pins it down.
#[test]
fn chained_arithmetic_is_left_associative() {
    let Statement::Select { where_pred, .. } = one("SELECT * FROM t where a = 1 - 2 - 3;") else {
        panic!("expected SELECT");
    };
    let Some(Predicate::Cmp(_, CmpOp::Eq, rhs)) = where_pred else {
        panic!("expected a = ...");
    };
    let ExprAst::Binary(left, BinOp::Sub, right) = rhs else {
        panic!("expected (1 - 2) - 3");
    };
    assert_eq!(right.as_ref(), &ExprAst::Literal(Literal::Int(3)));
    let ExprAst::Binary(inner_left, BinOp::Sub, inner_right) = left.as_ref() else {
        panic!("expected the left side to be 1 - 2");
    };
    assert_eq!(inner_left.as_ref(), &ExprAst::Literal(Literal::Int(1)));
    assert_eq!(inner_right.as_ref(), &ExprAst::Literal(Literal::Int(2)));

    // A mixed chain keeps precedence: `1 - 2 * 3` is `1 - (2 * 3)`.
    let Statement::Select { where_pred, .. } = one("SELECT * FROM t where a = 1 - 2 * 3;") else {
        panic!("expected SELECT");
    };
    let Some(Predicate::Cmp(_, CmpOp::Eq, rhs)) = where_pred else {
        panic!("expected a = ...");
    };
    let ExprAst::Binary(left, BinOp::Sub, right) = rhs else {
        panic!("expected 1 - (2 * 3)");
    };
    assert_eq!(left.as_ref(), &ExprAst::Literal(Literal::Int(1)));
    assert!(matches!(right.as_ref(), ExprAst::Binary(_, BinOp::Mul, _)));
}

/// `SelectStatementParsingTest.bad_test1`: `OFFSET` requires `LIMIT`.
#[test]
fn offset_without_limit_is_rejected() {
    assert!(parse("SELECT b FROM t1 WHERE a > 0 OFFSET 3;").is_err());
}

/// `SelectStatementParsingTest.bad_knn_test`: the vector metric must suit
/// the element type.
#[test]
fn vector_metric_type_mismatches_are_rejected() {
    for sql in [
            "SELECT b FROM t1 SEARCH MATCH VECTOR (c1, [1.0, 2.0], 'double', 'hamming', 3) WHERE a > 0;",
            "SELECT b FROM t1 SEARCH MATCH VECTOR (c1, [1,0,1,0,1,1,0], 'bit', 'hamming', 3) WHERE a > 0;",
            "SELECT b FROM t1 SEARCH MATCH VECTOR (c1, [1,0,1,0,1,1,0,0,1,0,1,0,1,1,0,0], 'bit', 'cosine', 3) WHERE a > 0;",
        ] {
            // The second statement is syntactically valid; C++ rejects it at
            // bind time because the literal width does not match the declared
            // bit dimension, which the parser cannot see. Only the metric/type
            // mismatch is checked here.
            let r = parse(sql);
            if sql.contains("'double', 'hamming'") || sql.contains("'bit', 'cosine'") {
                assert!(r.is_err(), "{sql}");
            }
        }
}

/// `SelectStatementParsingTest.bad_search_test`: `SEARCH` cannot be
/// combined with `ORDER BY` (`parser.y:1546`).
#[test]
fn search_with_order_by_is_rejected() {
    let sql = "SELECT b FROM t1 SEARCH MATCH VECTOR (c1, [1.0, 2.0], 'double', 'l2', 3) WHERE a > 0 ORDER BY c2;";
    assert!(parse(sql).is_err(), "{sql}");
}

/// `SEARCH … LIMIT n [OFFSET m]` is valid: the reference only forbids
/// `ORDER BY` alongside `SEARCH` (cf. `cached_limit.slt`).
#[test]
fn search_with_limit_and_offset_parses() {
    let s = one(
        "SELECT b FROM t1 SEARCH MATCH VECTOR (c1, [1.0, 2.0], 'double', 'l2', 3) \
             WHERE a > 0 LIMIT 2 OFFSET 1;",
    );
    let Statement::Select {
        search,
        limit,
        offset,
        ..
    } = s
    else {
        panic!("expected SELECT");
    };
    assert!(search.is_some());
    assert_eq!(limit, Some(2));
    assert_eq!(offset, Some(1));
}

/// `SQLParserTest.bad_test1` (`sql_parser_ut.cpp`): malformed `CREATE
/// TABLE` column lists must reject the whole statement.
#[test]
fn sql_parser_bad_test1() {
    for sql in [
            "create table t1 (a boolean primary key not null null unique, b tinyint not null null unique,",
            "create table t1 (a boolean primary key not null null unique, b tinyint not null null unique c smallint unique);",
            "create table t1 t2 (a boolean primary key not null null unique);",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
}

/// One NULL has one stored spelling, whatever the temporal type: the
/// marker must survive normalisation instead of being turned into a zero
/// date/time, or the row reads back as an epoch value rather than NULL.
#[test]
fn temporal_null_keeps_one_spelling() {
    for kind in ["DATE", "TIME", "DATETIME", "TIMESTAMP"] {
        assert_eq!(normalize_datetime(kind, "null"), "null", "{kind}");
        assert_eq!(normalize_datetime(kind, "NULL"), "null", "{kind}");
    }
}

/// A real value is still normalised, so the marker did not swallow the
/// ordinary path.
#[test]
fn temporal_values_still_normalize() {
    assert_eq!(normalize_datetime("DATE", "2024/5/6"), "2024-05-06");
    assert_eq!(normalize_datetime("TIME", "7:8:9"), "07:08:09");
    assert_eq!(
        normalize_datetime("DATETIME", "2024-5-6 7:8:9"),
        "2024-05-06 07:08:09"
    );
}
