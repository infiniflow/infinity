use super::*;

fn clusters() -> Vec<Vec<f32>> {
    let mut out = Vec::new();
    for i in 0..40 {
        let base = if i % 2 == 0 { 0.0 } else { 10.0 };
        out.push(vec![
            base + (i % 5) as f32 * 0.1,
            base + (i % 3) as f32 * 0.1,
        ]);
    }
    out
}

#[test]
fn splits_two_well_separated_clusters() {
    let data = clusters();
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let split = balanced_kmeans_2(&refs, 2, 16, 7);
    let (a, b) = split.sizes();
    assert_eq!(a, b);
    // Every even row is near 0, every odd one near 10.
    for (i, second) in split.second.iter().enumerate() {
        assert_eq!(*second, i % 2 == 1, "row {i} landed in the wrong half");
    }
}

#[test]
fn is_balanced_and_deterministic() {
    let data: Vec<Vec<f32>> = (0..101)
        .map(|i| vec![i as f32, (i * 7 % 13) as f32])
        .collect();
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let a = balanced_kmeans_2(&refs, 2, 8, 3);
    let b = balanced_kmeans_2(&refs, 2, 8, 3);
    assert_eq!(a, b);
    let (na, nb) = a.sizes();
    assert!(na.abs_diff(nb) <= 1, "unbalanced: {na} vs {nb}");
    assert_eq!(na + nb, 101);
}

#[test]
fn handles_degenerate_input() {
    let one = [[1.0f32, 2.0]];
    let split = balanced_kmeans_2(&[one[0].as_slice()], 2, 4, 1);
    assert_eq!(split.second, vec![false]);

    let same: Vec<Vec<f32>> = (0..8).map(|_| vec![1.0, 1.0]).collect();
    let refs: Vec<&[f32]> = same.iter().map(|v| v.as_slice()).collect();
    let split = balanced_kmeans_2(&refs, 2, 4, 1);
    assert_eq!(split.second.len(), 8);
    let (na, nb) = split.sizes();
    assert!(na.abs_diff(nb) <= 1);
}

/// The reference's one-move-per-pass loop, kept as the oracle for the sorted
/// form below.
fn rebalance_old(
    points: &[&[f32]],
    dim: usize,
    centroids: &mut [Vec<f32>; 2],
    second: &mut [bool],
) {
    loop {
        let (na, nb) = {
            let a = second.iter().filter(|s| !**s).count();
            (a, second.len() - a)
        };
        if na.abs_diff(nb) <= 1 {
            break;
        }
        let (from_second, from_centroid) = if na > nb { (false, 0) } else { (true, 1) };
        let mut worst: Option<(usize, f32)> = None;
        for (i, p) in points.iter().enumerate() {
            if second[i] != from_second {
                continue;
            }
            let d = d2(p, &centroids[from_centroid]);
            if worst.is_none_or(|(_, w)| d > w) {
                worst = Some((i, d));
            }
        }
        let Some((idx, _)) = worst else { break };
        second[idx] = !from_second;
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for (p, s) in points.iter().zip(second) {
        if *s {
            b.push(*p);
        } else {
            a.push(*p);
        }
    }
    *centroids = [mean(&a, dim), mean(&b, dim)];
}

/// The sorted form moves the same points in the same order, so the split it
/// hands the tree is the one the reference's rescans produce.
#[test]
fn sorted_rebalance_matches_the_pass_loop() {
    let mut state = 12345u64;
    let mut rand = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((state >> 33) as f32) / ((1u64 << 31) as f32)
    };
    for trial in 0..200 {
        let n = 4 + trial % 37;
        let dim = 3;
        let data: Vec<Vec<f32>> = (0..n)
            .map(|_| (0..dim).map(|_| rand() * 10.0).collect())
            .collect();
        let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
        for (c0, c1) in [
            (data[0].clone(), data[n - 1].clone()),
            (
                (0..dim).map(|_| rand()).collect::<Vec<f32>>(),
                (0..dim).map(|_| rand()).collect::<Vec<f32>>(),
            ),
        ] {
            // The unbalanced shape the pass loop exists for: most points on
            // one side. `rebalance` is what evens them out.
            let mut old_second = vec![false; n];
            old_second[n - 1] = true;
            if n > 3 {
                old_second[n - 2] = true;
            }
            let new_second_start = old_second.clone();
            let (mut old_c, mut new_c) = ([c0.clone(), c1.clone()], [c0, c1]);
            rebalance_old(&refs, dim, &mut old_c, &mut old_second);
            // The new form takes the distances `assign` paid for, so build
            // the cells from the same mask and centroids the old one starts
            // from.
            let mut cells: Vec<Cell> = new_second_start
                .iter()
                .enumerate()
                .map(|(i, s)| Cell {
                    second: *s,
                    dist: d2(refs[i], &new_c[if *s { 1 } else { 0 }]),
                })
                .collect();
            rebalance(&|at| Cow::Borrowed(refs[at]), dim, &mut new_c, &mut cells);
            let new_second: Vec<bool> = cells.iter().map(|c| c.second).collect();
            assert_eq!(old_second, new_second, "trial {trial}: mask differs");
            assert_eq!(old_c, new_c, "trial {trial}: centroids differ");
        }
    }
}

/// The norm expansion must pick the same centroid as the direct form
/// wherever the two are not a rounding tie apart.
#[test]
fn norm_expansion_assigns_like_the_direct_form() {
    let mut state = 987_654_321u64;
    let mut rand = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((state >> 33) as f32) / ((1u64 << 31) as f32)
    };
    for trial in 0..40 {
        let (k, dim) = (2 + trial % 7, 3 + trial % 5);
        let n = 9 + trial % 23;
        let points: Vec<Vec<f32>> = (0..n)
            .map(|_| (0..dim).map(|_| rand() * 10.0).collect())
            .collect();
        let centroids: Vec<Vec<f32>> = (0..k)
            .map(|_| (0..dim).map(|_| rand() * 10.0).collect())
            .collect();
        let refs: Vec<&[f32]> = points.iter().map(|p| p.as_slice()).collect();
        let got = assign_by_norms(&refs, &centroids);
        for (i, row) in refs.iter().enumerate() {
            let mut best = 0u32;
            let mut best_d = f32::INFINITY;
            for (c, centre) in centroids.iter().enumerate() {
                let d = d2(row, centre);
                if d < best_d {
                    best_d = d;
                    best = c as u32;
                }
            }
            let ours = best_d - d2(row, &centroids[got[i] as usize]);
            assert!(
                got[i] == best || ours.abs() < 1e-3 * best_d.max(1.0),
                "trial {trial} row {i}: expansion picked {} (direct {best}), \
                     d(worse) - d(best) = {ours}",
                got[i]
            );
        }
    }
}

/// A pinned centre keeps the region it owns: with two well separated
/// clusters and the pin on one of them, that half is the pinned one and the
/// other centre is found against it.
#[test]
fn a_pinned_split_keeps_the_pinned_region() {
    let data = clusters();
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let pinned = vec![0.0f32, 0.0];
    let split = balanced_kmeans_2_pinned(&refs, 2, 16, 7, Some(&pinned));
    let (a, b) = split.sizes();
    assert_eq!(a, b, "a pinned split is still balanced");
    for (i, second) in split.second.iter().enumerate() {
        // The even rows sit at 0 and are the pinned half (`second == false`).
        assert_eq!(*second, i % 2 == 1, "row {i} landed in the wrong half");
    }
}
