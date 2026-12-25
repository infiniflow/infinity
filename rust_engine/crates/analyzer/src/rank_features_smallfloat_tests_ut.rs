use super::{float122_to_uint16, uint16_to_float122};

/// The zero weight survives the round trip.
///
/// `UInt16ToFloat122(0)` is 0 in the reference (`smallfloat.cppm`); the
/// arithmetic form alone produced 0.25, so a stored zero weight came back
/// as a quarter and perturbed every rank-feature score.
#[test]
fn a_zero_weight_round_trips_to_zero() {
    assert_eq!(uint16_to_float122(0), 0.0);
    assert_eq!(float122_to_uint16(0.0), 0);
    // A non-zero weight still round-trips approximately.
    let encoded = float122_to_uint16(2.5);
    assert!((uint16_to_float122(encoded) - 2.5).abs() < 1e-3);
}
