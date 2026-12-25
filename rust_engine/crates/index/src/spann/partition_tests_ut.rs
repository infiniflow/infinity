use super::*;

/// The `i * 0.01` term breaks the distance ties the `i % 4` cycle would
/// otherwise create, so the exact top-k is unique.
fn points(n: usize) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            (
                i as u64,
                vec![i as f32 * 0.5, (i % 4) as f32, i as f32 * 0.01, -1.0],
            )
        })
        .collect()
}

/// Borrowed members, the shape `Partition::build` takes.
fn refs(pts: &[(u64, Vec<f32>)]) -> Vec<(u64, &[f32])> {
    pts.iter().map(|(id, v)| (*id, v.as_slice())).collect()
}

#[test]
fn search_finds_the_nearest_members() {
    let pts = points(32);
    let rot = Rotation::new(4, 5);
    let part = Partition::build(1, 1, 4, &refs(&pts), &rot, Encode::None);
    let q = [7.75, 1.5, 1.0, -1.0];
    let mut set = SearchSet::new(3, 0);
    let qc = part.make_query(&rot, &q);
    part.search_into(&qc, &q, Metric::L2, &mut set, None);
    let ids: Vec<u64> = set.into_sorted().into_iter().map(|(id, _)| id).collect();

    let mut exact: Vec<(u64, f32)> = pts.iter().map(|(id, v)| (*id, l2_sq(&q, v))).collect();
    exact.sort_by(|a, b| a.1.total_cmp(&b.1));
    let want: Vec<u64> = exact.into_iter().take(3).map(|(id, _)| id).collect();
    assert_eq!(ids, want);
}

/// `encode = none` scores the raw vectors, so the answer is the exact top-k.
#[test]
fn encode_none_matches_the_brute_force_top_k() {
    let pts = points(64);
    let rot = Rotation::new(4, 5);
    let part = Partition::build(1, 1, 4, &refs(&pts), &rot, Encode::None);
    let q = [12.3, 2.2, 0.9, -1.1];
    let mut set = SearchSet::new(5, 0);
    let qc = part.make_query(&rot, &q);
    part.search_into(&qc, &q, Metric::L2, &mut set, None);
    let got: Vec<u64> = set.into_sorted().into_iter().map(|(id, _)| id).collect();

    let mut exact: Vec<(u64, f32)> = pts.iter().map(|(id, v)| (*id, l2_sq(&q, v))).collect();
    exact.sort_by(|a, b| a.1.total_cmp(&b.1));
    let want: Vec<u64> = exact.into_iter().take(5).map(|(id, _)| id).collect();
    assert_eq!(got, want);
}

#[test]
fn radius_bounds_every_member() {
    let pts = points(16);
    let rot = Rotation::new(4, 5);
    let part = Partition::build(1, 1, 4, &refs(&pts), &rot, Encode::Rabitq);
    for (_, v) in &pts {
        assert!(l2_sq(v, &part.centroid).sqrt() <= part.radius + 1e-5);
    }
    let far = [1000.0f32, 0.0, 0.0, 0.0];
    assert!(part.lower_bound(&far, Metric::L2) > 0.0);
}
