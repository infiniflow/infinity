use super::*;

fn schema() -> Vec<String> {
    vec![
        "INTEGER".to_string(),
        "VARCHAR".to_string(),
        "VARCHAR".to_string(),
        "EMBEDDING(FLOAT,4)".to_string(),
        "SPARSE(FLOAT,INT)".to_string(),
        "FLOAT".to_string(),
    ]
}

fn rows(count: i64) -> Vec<(usize, Vec<Value>)> {
    let words = ["the", "quick", "brown", "fox", "jumps"];
    (0..count)
        .map(|i| {
            let k = i as usize;
            let body = format!(
                "{} doc{}",
                words[k % 5..]
                    .iter()
                    .chain(words[..k % 5].iter())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                i
            );
            (
                i as usize,
                vec![
                    Value::Int(i),
                    Value::Str(format!("title-{i}")),
                    Value::Str(body),
                    Value::Str("[0.0,0.1,0.2,0.3]".to_string()),
                    Value::Str("[0:0.5,1:1.0]".to_string()),
                    Value::Float(i as f64 * 0.5),
                ],
            )
        })
        .collect()
}

/// The reference's record for segment 0 of the six-column, 100-row import
/// (captured with a catalog dump: `seg|1|0|0|fast_rough_filter`, 130 bytes,
/// build time 21 = the import's commit ts 22 minus one).
const REFERENCE_SEGMENT_ZERO: &str = "820000001500000000000000140000000600000001000100010001000100010062000000060000000300000000630000000a7469746c652d307f7f7f7f7f7f7f7f7f077469746c652d39390000000000000000080a62726f776e20666f78206a756d7073201074686520717569636b2062726f776e201000000b0000000000004642";

#[test]
fn the_record_matches_the_reference_bytes() {
    let record = build(&schema(), &rows(100), 21);
    let expected: Vec<u8> = (0..REFERENCE_SEGMENT_ZERO.len() / 2)
        .map(|i| u8::from_str_radix(&REFERENCE_SEGMENT_ZERO[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    assert_eq!(record, expected);
}

/// The block's record is the same shape over its own rows; a table without
/// any min-max-capable column only carries the header and the empty halves.
#[test]
fn a_vector_only_table_has_no_minmax() {
    let types = vec!["EMBEDDING(FLOAT,4)".to_string()];
    let record = build(&types, &[(0, vec![Value::Str("[0.0]".into())])], 7);
    // total = 12 + (8 + 2) + (8 + 1)
    assert_eq!(u32::from_le_bytes(record[0..4].try_into().unwrap()), 31);
    assert_eq!(
        record[12..].to_vec(),
        vec![10, 0, 0, 0, 1, 0, 0, 0, 1, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0]
    );
    assert_eq!(u64::from_le_bytes(record[4..12].try_into().unwrap()), 7);
}

/// A decoded block record answers the comparisons a scan pushes down, and
/// stays conservative where it cannot.
#[test]
fn a_decoded_record_refutes_only_what_it_can_prove() {
    let types = schema();
    let record = build(&types, &rows(4), 0);
    let filters = Filters::decode(&record).expect("the record decodes");
    let may = |column: usize, op: PruneOp, value: Value| filters.may_contain(column, op, &value);
    // `id` is 0..3.
    assert!(may(0, PruneOp::Eq, Value::Int(3)));
    assert!(!may(0, PruneOp::Eq, Value::Int(4)));
    assert!(!may(0, PruneOp::Gt, Value::Int(3)));
    assert!(may(0, PruneOp::Ge, Value::Int(3)));
    assert!(!may(0, PruneOp::Lt, Value::Int(0)));
    assert!(may(0, PruneOp::Le, Value::Int(0)));
    // `title` is `title-0` … `title-3`.
    assert!(may(1, PruneOp::Eq, Value::Str("title-2".into())));
    assert!(!may(1, PruneOp::Eq, Value::Str("title-9".into())));
    assert!(!may(1, PruneOp::Gt, Value::Str("title-9".into())));
    // A column without a min/max half (`EMBEDDING`) answers "may match".
    assert!(may(3, PruneOp::Eq, Value::Str("[0.0,0.1,0.2,0.3]".into())));
    // A value the variant cannot represent stays conservative too.
    assert!(may(0, PruneOp::Eq, Value::Str("not-a-number".into())));
    // Two conditions are a conjunction.
    assert!(!filters.may_contain_all(&[
        (0, PruneOp::Eq, Value::Int(2)),
        (0, PruneOp::Eq, Value::Int(9)),
    ]));
    assert!(filters.may_contain_all(&[
        (0, PruneOp::Ge, Value::Int(1)),
        (1, PruneOp::Lt, Value::Str("title-3".into())),
    ]));
    // A truncated record (a different layout) is refused, not misread.
    assert!(Filters::decode(&record[..record.len() - 1]).is_none());
}
