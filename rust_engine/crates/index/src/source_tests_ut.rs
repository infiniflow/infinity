use super::*;

#[test]
fn flattens_and_answers_by_position() {
    let src = Memory::new(vec![(7u64, vec![1.0, 2.0]), (9, vec![3.0, 4.0])]);
    assert_eq!(src.len(), 2);
    assert_eq!(src.id(0), 7);
    assert_eq!(src.vector(1).as_ref(), &[3.0, 4.0]);
    assert_eq!(src.dims(), 2);
}

#[test]
fn an_empty_source_is_empty() {
    let src = Memory::new(Vec::new());
    assert!(src.is_empty());
    assert_eq!(src.dims(), 0);
}
