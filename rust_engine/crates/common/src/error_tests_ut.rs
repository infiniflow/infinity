use super::*;

/// `src/unit_test/common/utility/exception_ut.cpp::ExceptionTest/all_exception_cases`.
#[test]
fn exception_messages_match_the_reference() {
    assert_eq!(
        Error::Unrecoverable("unrecoverable error".to_string()).to_string(),
        "unrecoverable error"
    );
    assert_eq!(
        Error::Unexpected("recoverable error".to_string()).to_string(),
        "Unexpected error: recoverable error"
    );
}

/// `ErrorCode::kInvalidNodeRole` is 8007 (`src/common/status.cppm:213`) and
/// `Status::InvalidNodeRole` carries the bare message, so the wire code and
/// the wire text both match the reference (the SDK dispatches on the code).
#[test]
fn invalid_node_role_maps_to_8007() {
    let error = Error::InvalidNodeRole("Attempt to write on non-writable node".to_string());
    assert_eq!(error.status_code(), 8007);
    assert_eq!(error.to_string(), "Attempt to write on non-writable node");
}

/// A RAG resource the analyzer cannot load is the reference's
/// `Status::InvalidAnalyzerFile`, whose code is `kInvalidAnalyzerName`
/// (3079, `status_impl.cpp:447-448`).
#[test]
fn an_analyzer_file_error_maps_to_3079() {
    let error = Error::InvalidAnalyzerFile("/r/rag/huqie.txt".to_string());
    assert_eq!(error.status_code(), 3079);
    assert_eq!(
        error.to_string(),
        "Invalid analyzer file path: /r/rag/huqie.txt"
    );
}

/// `IndexSecondary::ValidateColumnDataType` rejects a column type that
/// cannot carry the index with `Status::InvalidIndexDefinition` (3009), the
/// code the SDK's `test_sparse_knn_with_invalid_index_type` asserts.
#[test]
fn a_secondary_index_on_an_unsupported_column_type_maps_to_3009() {
    let error =
        Error::Invalid("Cannot build secondary index on data type: SPARSE(FLOAT,1000)".to_string());
    assert_eq!(error.status_code(), 3009);
}
