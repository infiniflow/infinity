//! Port of `src/unit_test/main/stats/global_resource_usage_ut.cpp`
//! (`GlobalResourceUsageTest.usage_test`). The C++ body is compiled under
//! `INFINITY_STATS`; the port keeps the same assertions.

use super::*;

/// C++: `GlobalResourceUsageTest.usage_test`.
#[test]
fn usage_test() {
    let usage = GlobalResourceUsage::instance();
    usage.init();

    const TAG: &str = "GlobalResourceUsageTest";

    // Object count.
    usage.incr_object_count(TAG);
    assert_eq!(usage.get_object_count(), 1);

    usage.incr_object_count(TAG);
    assert_eq!(usage.get_object_count(), 2);

    usage.decr_object_count(TAG);
    assert_eq!(usage.get_object_count(), 1);

    usage.decr_object_count(TAG);
    assert_eq!(usage.get_object_count(), 0);

    usage.decr_object_count(TAG);
    assert_eq!(usage.get_object_count(), -1);

    usage.incr_object_count(TAG);
    assert_eq!(usage.get_object_count(), 0);

    // Raw memory count.
    usage.incr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), 1);

    usage.incr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), 2);

    usage.decr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), 1);

    usage.decr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), 0);

    usage.decr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), -1);

    usage.incr_raw_mem_count(TAG);
    assert_eq!(usage.get_raw_memory_count(), 0);

    usage.uninit();
}
