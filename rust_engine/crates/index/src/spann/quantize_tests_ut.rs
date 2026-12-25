use super::*;
use crate::rabitq::random_orthogonal_matrix;

fn data() -> Vec<Vec<f32>> {
    (0..64)
        .map(|i| {
            (0..16)
                .map(|d| ((i * 17 + d * 5) % 23) as f32 * 0.1 - 1.0)
                .collect()
        })
        .collect()
}

#[test]
fn rotation_is_orthogonal_and_invertible() {
    for dim in [1usize, 3, 4, 16, 100, 1536] {
        let rot = Rotation::new(dim, 7);
        let v: Vec<f32> = (0..dim).map(|i| ((i * 13) % 29) as f32 - 14.0).collect();
        let r = rot.apply(&v);
        let back = rot.apply_inverse(&r);
        for (a, b) in v.iter().zip(&back) {
            assert!((a - b).abs() < 1e-3, "dim {dim}: {a} vs {b}");
        }
        let n0: f32 = v.iter().map(|x| x * x).sum();
        let n1: f32 = r.iter().map(|x| x * x).sum();
        assert!((n0 - n1).abs() < 1e-2 * n0.max(1.0), "dim {dim} norm");
    }
}

/// The same seed rebuilds the same transform (§18 第一条风险的门禁).
#[test]
fn rotation_is_reproducible_from_the_seed() {
    let a = Rotation::new(96, 42);
    let b = Rotation::new(96, 42);
    assert_eq!(a, b);
    assert_ne!(a, Rotation::new(96, 43));
}

#[test]
fn code_width_matches_the_design() {
    assert_eq!(code_bytes(128), 16);
    assert_eq!(code_bytes(1536), 192);
    assert_eq!(record_bytes(1536), 208);
    assert_eq!(record_bytes(128), 32);
}

#[test]
fn estimate_and_bound_hold_on_random_vectors() {
    let data = data();
    let centroid: Vec<f32> = (0..16).map(|_| 0.0).collect();
    let rot = Rotation::new(16, 11);
    let rot_centroid = rot.apply(&centroid);
    let qc = make_query(&rot, &rot_centroid, &data[0]);
    let mut worst = 0.0f32;
    for v in &data {
        let c = encode(&rot, &rot_centroid, v);
        let est = distance_estimate(&qc, &c, 16);
        let truth: f32 = v.iter().zip(&data[0]).map(|(a, b)| (a - b) * (a - b)).sum();
        let err = (est - truth).abs();
        worst = worst.max(err);
        let bound = error_bound(&qc, &c);
        assert!(
            err <= bound + 1e-3,
            "estimate {est} vs truth {truth} (err {err} > bound {bound})"
        );
    }
    assert!(worst.is_finite());
}

/// A row sitting on its centroid keeps a zero residual norm.
///
/// The norm is what `recover_l2` multiplies by, so storing the `1.0` that only
/// the divisor needs put a `‖o−c‖` of 1 into every recovery of that member.
/// With the norm kept at 0 the estimate collapses to `‖q−c‖²`, which is the
/// truth, and the bound collapses to 0 with it.
#[test]
fn a_zero_residual_keeps_its_norm() {
    let rot = Rotation::new(16, 5);
    let centroid: Vec<f32> = (0..16).map(|d| d as f32 * 0.25).collect();
    let rot_centroid = rot.apply(&centroid);
    let c = encode(&rot, &rot_centroid, &centroid);
    assert_eq!(c.norm, 0.0);
    let q: Vec<f32> = (0..16).map(|d| 1.0 + d as f32).collect();
    let qc = make_query(&rot, &rot_centroid, &q);
    let truth: f32 = q
        .iter()
        .zip(&centroid)
        .map(|(a, b)| (a - b) * (a - b))
        .sum();
    let est = distance_estimate(&qc, &c, 16);
    assert!(
        (est - truth).abs() < 1e-2 * truth.max(1.0),
        "estimate {est} vs truth {truth}"
    );
    assert_eq!(error_bound(&qc, &c), 0.0);
    let back = dequantize(&rot, &rot_centroid, &c);
    let err: f32 = back
        .iter()
        .zip(&centroid)
        .map(|(a, b)| (a - b) * (a - b))
        .sum();
    assert!(err < 1e-3, "the centroid comes back, err {err}");
}

#[test]
fn dequantize_returns_a_nearby_vector() {
    let data = data();
    let rot = Rotation::new(16, 3);
    let rot_centroid = rot.apply(&[0.0f32; 16]);
    for v in data.iter().take(8) {
        let c = encode(&rot, &rot_centroid, v);
        let back = dequantize(&rot, &rot_centroid, &c);
        let err: f32 = v.iter().zip(&back).map(|(a, b)| (a - b) * (a - b)).sum();
        let norm: f32 = v.iter().map(|x| x * x).sum();
        assert!(
            err.sqrt() < norm.sqrt() * 0.6 + 0.5,
            "err {err} norm {norm}"
        );
    }
}

/// Cross-check the RHT against the reference's dense matrix on the one
/// property the codes depend on: both are isometries, so they preserve the
/// norm and produce the same *distribution* of signs.
#[test]
fn rht_is_an_isometry_like_the_dense_matrix() {
    let dim = 16;
    let rom = random_orthogonal_matrix(dim, 9);
    let v: Vec<f32> = (0..dim).map(|i| (i as f32) - 7.5).collect();
    let mut dense = vec![0.0f32; dim];
    for (j, o) in dense.iter_mut().enumerate() {
        let mut sum = 0.0;
        for (i, x) in v.iter().enumerate() {
            sum += x * rom[i * dim + j];
        }
        *o = sum;
    }
    let rht = Rotation::new(dim, 9).apply(&v);
    let n_dense: f32 = dense.iter().map(|x| x * x).sum();
    let n_rht: f32 = rht.iter().map(|x| x * x).sum();
    assert!(
        (n_dense - n_rht).abs() < 1e-3,
        "both are isometries: {n_dense} vs {n_rht}"
    );
}
