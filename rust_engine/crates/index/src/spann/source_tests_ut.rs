use super::*;

#[test]
fn row_source_answers_by_id_whatever_the_order() {
    let src = Memory::new(vec![(9u64, vec![3.0, 4.0]), (7, vec![1.0, 2.0])]);
    let rows = row_source(&src);
    assert_eq!(rows(7).as_deref(), Some(&[1.0, 2.0][..]));
    assert_eq!(rows(9).as_deref(), Some(&[3.0, 4.0][..]));
    assert!(rows(8).is_none(), "a row the source does not hold");
}
