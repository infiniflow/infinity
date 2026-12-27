use super::*;

#[test]
fn test_2000() {
    const NUM: u64 = 2000;
    let mut data = vec![0u64; NUM as usize];
    for (i, slot) in data.iter_mut().enumerate() {
        *slot = i as u64 * NUM;
    }
    let mut filter = BinaryFuse::new();
    // test build
    filter.build(0, &data).expect("build");
    // test contain
    for i in 0..NUM {
        let item = i * NUM;
        assert!(filter.contain(1, item), "missing {item}");
    }
    // test fake contain
    let mut fake_contain = 0u64;
    let mut total_cnt = 0u64;
    for i in 0..NUM * NUM {
        if i % NUM != 0 {
            total_cnt += 1;
            if filter.contain(1, i) {
                fake_contain += 1;
            }
        }
    }
    let ratio = fake_contain as f64 / total_cnt as f64;
    assert!(ratio < 0.005, "false positive ratio {ratio}");
}

#[test]
fn query_at_or_before_build_time_skips_the_filter() {
    let mut filter = BinaryFuse::new();
    filter.build(10, &[1, 2, 3]).expect("build");
    assert!(filter.contain(10, 999));
    assert!(!filter.contain(11, 999));
    assert!(filter.build(12, &[4]).is_err());
}
