use super::*;

/// `src/unit_test/common/utility/trim_ut.cpp::TrimTest/test1`.
#[test]
fn trim_path_keeps_the_repository_relative_part() {
    assert_eq!(trim_path("/usr/src/storage/db"), "src/storage/db");
}

/// `src/unit_test/common/utility/utility_ut.cpp::UtilityTest/test1`.
#[test]
fn extract_u64_reads_the_key_suffix() {
    let key = "idx_seg|1|45|3|10";
    let prefix = "idx_seg|1|45|3|";
    assert_eq!(
        extract_u64_from_string_suffix(key, prefix.len()),
        (10, true)
    );
}

#[test]
fn non_alphanumeric_suffix_reports_failure() {
    assert_eq!(extract_u64_from_string_suffix("a|b", 1), (u64::MAX, false));
}
