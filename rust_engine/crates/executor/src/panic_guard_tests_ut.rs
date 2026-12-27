use super::*;

#[test]
fn a_panicking_call_returns_the_payload() {
    let out = guard::<()>(|| panic!("boom in guard"));
    let payload = out.expect_err("a panic must come back as a payload");
    assert!(message(payload.as_ref()).contains("boom in guard"));
    let Error::Unrecoverable(text) = to_error(payload) else {
        panic!("a panic must become an unrecoverable error");
    };
    assert!(text.contains("boom in guard"), "{text}");
}

#[test]
fn a_plain_value_passes_through() {
    assert_eq!(guard(|| 7).unwrap(), 7);
    assert!(guard(|| 7u8).is_ok());
}

#[tokio::test]
async fn a_panicking_future_returns_the_payload() {
    let out = guard_async::<(), _>(async {
        if std::hint::black_box(true) {
            panic!("boom in future");
        }
    })
    .await;
    let payload = out.expect_err("a panicking future must come back as a payload");
    assert!(message(payload.as_ref()).contains("boom in future"));
}

#[tokio::test]
async fn a_healthy_future_passes_through() {
    let out = guard_async(async { 5 }).await;
    assert_eq!(out.unwrap(), 5);
}
