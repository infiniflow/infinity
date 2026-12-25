use super::*;

#[test]
fn write_progress_preserves_status_without_claiming_a_resume_position() {
    for error in [
        Error::TxnConflict("conflict".into()),
        Error::Invalid("parser: bad value".into()),
        Error::Wal("sync failed".into()),
    ] {
        let code = error.status_code();
        let wrapped = error.with_write_progress(10, 30);
        assert_eq!(wrapped.status_code(), code);
        let message = wrapped.to_string();
        assert!(message.contains("10 of 30 request rows completed successfully"));
        assert!(message.contains("may also have applied rows"));
        assert!(!message.contains("resubmit from row"));
    }
}
