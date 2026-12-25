use super::*;

#[test]
fn postgres_parser_keeps_parameter_positions_and_identifier_quoting() {
    let sql = "SELECT $1::int4 AS \"Mixed Case\", $10 AS Other";
    let parsed = parse(sql).unwrap();
    let [ast::Statement::Query(query)] = parsed.as_slice() else {
        panic!("expected a SELECT");
    };
    let ast::SetExpr::Select(select) = query.body.as_ref() else {
        panic!("expected a projection");
    };
    let [ast::SelectItem::ExprWithAlias {
        expr: first,
        alias: mixed,
    }, ast::SelectItem::ExprWithAlias {
        expr: second,
        alias: other,
    }] = &select.projection[..]
    else {
        panic!("expected two aliases");
    };
    assert_eq!(identifier(mixed), "Mixed Case");
    assert_eq!(identifier(other), "other");
    assert_eq!(first.to_string(), "$1::INT4");
    assert_eq!(second.to_string(), "$10");
}
