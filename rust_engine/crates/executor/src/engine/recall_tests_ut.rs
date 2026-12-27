use super::*;

#[test]
fn samples_one_query_in_a_hundred() {
    let mut m = RecallMonitor::new(8);
    let hits = (0..1000).filter(|_| m.sample()).count();
    assert_eq!(hits, 10);
}

#[test]
fn a_low_estimate_widens_the_beam_and_suggests_a_rebuild() {
    let mut m = RecallMonitor::new(8);
    assert_eq!(m.base_beam(), 8);
    assert_eq!(m.beam(), 8);
    for i in 0..4 {
        m.observe(1000 + i, 0.80, 1.0);
    }
    assert_eq!(m.estimate(), Some(0.8));
    assert!(m.beam() > 8, "beam {} did not widen", m.beam());
    assert!(m.rebuild_suggested());
    // The ceiling is 4x the base, so a beam that keeps losing stops growing.
    for i in 0..40 {
        m.observe(2000 + i, 0.5, 1.0);
    }
    assert_eq!(m.beam(), 32);
}

#[test]
fn shrinking_needs_both_a_good_estimate_and_a_missed_budget() {
    let mut m = RecallMonitor::new(16);
    // A good estimate and a terrible latency, but no budget named: raw
    // latency must never be allowed to narrow the search.
    for i in 0..10 {
        m.observe(1000 + i, 1.0, 9_999.0);
    }
    assert_eq!(m.beam(), 16);

    // Unreachable target widens it, then a reached target with a missed
    // budget narrows it back - but never below the base.
    m.set_target(0.99);
    for i in 0..5 {
        m.observe(2000 + i, 0.90, 1.0);
    }
    let widened = m.beam();
    assert!(widened > 16, "beam {widened} did not widen");

    m.set_target(0.5);
    m.set_budget(1.0);
    for i in 0..30 {
        m.observe(3000 + i, 1.0, 9.0);
    }
    assert_eq!(m.beam(), 16);
}

/// The window holds buckets, not samples: a mean is two numbers per hour.
#[test]
fn the_window_keeps_buckets_not_samples() {
    let mut m = RecallMonitor::new(8);
    for hour in 0..24u64 {
        m.observe(hour * BUCKET_SECS, 0.9, 1.0);
    }
    assert_eq!((m.samples(), m.buckets()), (24, 24));
    let mean = m.estimate().expect("a mean over the buckets");
    assert!((mean - 0.9).abs() < 1e-5, "mean {mean}");
    // Two samples in one hour share a bucket and average inside it.
    m.observe(24 * BUCKET_SECS, 1.0, 1.0);
    m.observe(24 * BUCKET_SECS + 60, 0.0, 1.0);
    assert_eq!((m.samples(), m.buckets()), (26, 25));
    // Eight days of hourly traffic (`now` only moves forward): the window never
    // grows past seven days.
    for hour in 25..(25 + 8 * 24) {
        m.observe(hour * BUCKET_SECS, 1.0, 1.0);
    }
    assert!(
        m.buckets() <= (WINDOW_SECS / BUCKET_SECS) as usize + 1,
        "{} buckets retained",
        m.buckets()
    );
}

#[test]
fn the_window_forgets_older_than_seven_days() {
    let mut m = RecallMonitor::new(8);
    m.observe(0, 0.10, 1.0);
    assert_eq!(m.samples(), 1);
    // Eight days later the old sample is out of the window.
    m.observe(WINDOW_SECS + 1, 0.99, 1.0);
    assert_eq!(m.samples(), 1);
    assert_eq!(m.estimate(), Some(0.99));
}

#[test]
fn out_of_range_targets_and_budgets_are_ignored() {
    let mut m = RecallMonitor::new(8);
    m.set_target(0.0);
    m.set_target(1.5);
    assert_eq!(m.target(), 0.95);
    m.set_budget(-1.0);
    m.observe(1, 1.0, 100.0);
    // No budget named -> no narrowing, whatever the latency.
    assert_eq!(m.beam(), 8);
}
