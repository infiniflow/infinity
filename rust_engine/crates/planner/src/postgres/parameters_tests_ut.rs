use super::*;
use crate::postgres::ResultColumn;

#[test]
fn postgres_infers_separate_parameter_slots() {
    let statements = parser::postgres::parse("SELECT $1::int4, $10::text, $3;").unwrap();
    let mut oids = vec![Type::Bool.oid(); 10];
    oids[0] = 0;
    oids[2] = 0;
    oids[9] = 0;
    let result = parameter_types(&statements[0], &oids, &[]).unwrap();
    assert_eq!(
        (result[0], result[2], result[9]),
        (Type::Int4, Type::Text, Type::Text)
    );
    assert_eq!(result[1], Type::Bool);
    assert!(parameter_types(&statements[0], &[], &[]).is_err());
    let invalid = parser::postgres::parse("SELECT $65536").unwrap();
    assert!(parameter_types(&invalid[0], &[], &[]).is_err());
}

#[test]
fn postgres_infers_parameters_from_declared_columns() {
    let relations = [Relation {
        scope_depth: 0,
        name: vec!["rows".into()],
        columns: vec![
            ResultColumn::expression("id", Type::Int8, false),
            ResultColumn::expression("note", Type::Varchar, true),
        ],
    }];
    for (sql, string_type) in [
        ("SELECT * FROM rows WHERE id = $1 AND note = $2", Type::Text),
        ("INSERT INTO rows (id, note) VALUES ($1, $2)", Type::Varchar),
    ] {
        let statements = parser::postgres::parse(sql).unwrap();
        assert_eq!(
            parameter_types(&statements[0], &[], &relations).unwrap(),
            [Type::Int8, string_type]
        );
    }
}
