use super::*;

/// `infinity_ut.cpp::test2`'s global list.
#[test]
fn global_names_match_the_reference_table() {
    for name in [
        "total_commit_count",
        "active_txn_count",
        "total_rollback_count",
        "buffer_object_count",
        "unused_buffer_object",
        "next_transaction_id",
        "schedule_policy",
        "active_wal_filename",
        "current_timestamp",
        "session_count",
        "query_count",
        "buffer_usage",
        "profile_record_capacity",
        "profile",
    ] {
        assert!(
            GlobalVariable::from_name(name).is_some(),
            "{name} must be a global variable"
        );
    }
    assert_eq!(GlobalVariable::from_name("error"), None);
    assert_eq!(GlobalVariable::from_name("connected_timestamp"), None);
}

/// Session variables are a strict subset of the global names plus
/// `connected_timestamp`; `profile`/`profile_record_capacity` are global.
#[test]
fn session_names_match_the_reference_table() {
    for name in [
        "query_count",
        "total_commit_count",
        "total_rollback_count",
        "connected_timestamp",
    ] {
        assert!(
            SessionVariable::from_name(name).is_some(),
            "{name} must be a session variable"
        );
    }
    assert_eq!(SessionVariable::from_name("profile"), None);
    assert_eq!(SessionVariable::from_name("error"), None);
}
