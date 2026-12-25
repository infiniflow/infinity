use super::*;

/// The scalar loops these replaced.
fn l2_scalar(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}
fn ip_scalar(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn data(len: usize, seed: u64) -> Vec<f32> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 2000) as f32 / 100.0 - 10.0
        })
        .collect()
}

fn close(got: f32, want: f32, what: &str) {
    let tolerance = 1e-5 * want.abs().max(1.0);
    assert!(
        (got - want).abs() <= tolerance,
        "{what}: got {got}, want {want}"
    );
}

/// Every tail length, and both accumulator paths, agree with the scalar
/// formula the reference's `*BF` fallbacks use.
#[test]
fn kernels_match_the_scalar_formulas() {
    for len in [0usize, 1, 2, 3, 7, 8, 9, 15, 16, 17, 127, 128, 129, 300] {
        let a = data(len, 0x9e37_79b9_7f4a_7c15);
        let b = data(len, 0x1234_5678_9abc_def1);
        close(l2_sq(&a, &b), l2_scalar(&a, &b), "l2");
        close(ip(&a, &b), ip_scalar(&a, &b), "ip");
        let (dot, na, nb) = cos_parts(&a, &b);
        close(dot, ip_scalar(&a, &b), "cos dot");
        close(na, ip_scalar(&a, &a), "cos |a|");
        close(nb, ip_scalar(&b, &b), "cos |b|");
        let want = if na == 0.0 || nb == 0.0 {
            0.0
        } else {
            ip_scalar(&a, &b) / (na.sqrt() * nb.sqrt())
        };
        close(cosine(&a, &b), want, "cosine");
        close(cos_dist(&a, &b), -want, "cos distance");
    }
}

/// A zero vector scores 0 for cosine, not NaN.
#[test]
fn cosine_of_a_zero_vector_is_zero() {
    let zero = vec![0.0f32; 16];
    let other = data(16, 7);
    assert_eq!(cosine(&zero, &other), 0.0);
    assert_eq!(cos_dist(&other, &zero), 0.0);
}

/// Mismatched lengths compare the common prefix, as the `zip` loops did.
#[test]
fn mismatched_lengths_use_the_common_prefix() {
    let a = data(13, 3);
    let b = data(9, 5);
    close(l2_sq(&a, &b), l2_scalar(&a, &b), "l2 prefix");
    close(ip(&a, &b), ip_scalar(&a, &b), "ip prefix");
}
