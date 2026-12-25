use super::*;

#[test]
fn postgres_describes_literal_and_cast_projections() {
    let sql = "SELECT 1::text, (1)::int8, (NULL)::bigint, 1.0, (-2147483648), NULL";
    let statements = parser::postgres::parse(sql).unwrap();
    let [ast::Statement::Query(query)] = statements.as_slice() else {
        panic!("expected query");
    };
    let ast::SetExpr::Select(select) = query.body.as_ref() else {
        panic!("expected SELECT");
    };
    let columns = describe_projection(&select.projection, &[], &[]).unwrap();
    let described: Vec<_> = columns
        .iter()
        .map(|column| (column.name.as_str(), column.data_type))
        .collect();
    assert_eq!(
        described,
        [
            ("text", Type::Text),
            ("int8", Type::Int8),
            ("int8", Type::Int8),
            ("?column?", Type::Numeric),
            ("?column?", Type::Int4),
            ("?column?", Type::Text),
        ]
    );
    assert!(columns[2].nullable);
    assert!(!columns[3].nullable);
    assert!(columns[5].nullable);
}
