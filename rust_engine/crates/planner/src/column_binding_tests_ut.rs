use super::ColumnBinding;

/// C++ `src/unit_test/planner/column_binding_ut.cpp:33 ColumnBindingTest.test1`.
#[test]
fn column_binding_test1() {
    let column1 = ColumnBinding::new(0, 1);
    let column2 = ColumnBinding::new(0, 1);
    let column3 = ColumnBinding::new(1, 2);

    assert_eq!(column1, column2);
    assert_ne!(column1, column3);
}
