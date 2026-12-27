use super::*;

#[test]
fn charges_enforce_all_three_limits_until_released() {
    let instance = InstanceBudget::default();
    let first = instance.connection();
    assert_eq!(first.hold(PORTAL_BYTES + 1).err().unwrap().code, "54000");
    let pinned = first.hold(PORTAL_BYTES).unwrap();
    let second = first.hold(PORTAL_BYTES).unwrap();
    assert!(first.hold(1).is_err());
    drop(second);
    assert!(first.hold(1).is_ok());
    let charges: Vec<_> = (0..7)
        .map(|_| instance.connection().hold(PORTAL_BYTES).unwrap())
        .collect();
    let next = instance.connection();
    assert!(next.hold(1).is_err());
    drop(charges);
    drop(pinned);
    assert!(next.hold(PORTAL_BYTES).is_ok());
}
