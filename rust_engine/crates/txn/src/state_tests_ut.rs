use super::*;

/// `src/unit_test/storage/txn/constants_ut.cpp::TxnContants/test1`.
#[test]
fn started_state_renders_as_started() {
    assert_eq!(txn_state_to_str(TxnState::Started), "Started");
}

#[test]
fn every_state_and_kind_has_the_reference_name() {
    assert_eq!(TxnState::NotStarted.as_str(), "Not Started");
    assert_eq!(TxnState::Committing.as_str(), "Committing");
    assert_eq!(TxnState::Committed.as_str(), "Committed");
    assert_eq!(TxnState::Rollbacking.as_str(), "Rollbacking");
    assert_eq!(TxnState::Rollbacked.as_str(), "Rollbacked");
    assert_eq!(TransactionType::Read.as_str(), "Read");
    assert_eq!(TransactionType::CreateDb.as_str(), "CreateDB");
    assert_eq!(
        TransactionType::CreateDbSnapshot.as_str(),
        "CreateDBSnapshot"
    );
    assert_eq!(TransactionType::OptimizeIndex.as_str(), "optimize_index");
}
