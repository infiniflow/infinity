use super::{InlineVarchar, Varchar, VectorVarchar};

/// C++ `src/unit_test/parser/type/complex/varchar_ut.cpp:28
/// VarcharTest.structure_check`.
#[test]
fn varchar_structure_check() {
    assert_eq!(std::mem::size_of::<InlineVarchar>(), 13);
    assert_eq!(std::mem::size_of::<VectorVarchar>(), 13);
    assert_eq!(std::mem::size_of::<Varchar>(), 16);
    assert_eq!(Varchar::LENGTH_LIMIT, 16 * 1024 * 1024 - 1);
}
