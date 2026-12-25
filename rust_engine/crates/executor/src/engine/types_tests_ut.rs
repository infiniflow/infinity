use super::*;

/// `COPY` must not rewrite a text cell. The reference stores the raw
/// `std::string_view` (`ColumnVector::AppendVarcharInner`), so a bracketed
/// value keeps its spaces and its commas - rewriting it corrupted 2,719
/// lines of the enwiki corpus (`[[GeForce FX]]` became `[[GeForce,FX]]`).
#[test]
fn a_text_cell_keeps_the_file_bytes() {
    for cell in [
        "[[GeForce FX]]",
        " [1.0 2.0] ",
        "  leading and trailing  ",
        "{{Redirect|Anarchist|the fictional character}}",
    ] {
        let kept = crate::engine::state::normalize_cell_cow(cell, !is_text_type("VARCHAR"));
        assert_eq!(kept.as_ref(), cell, "a VARCHAR cell must survive verbatim");
    }
    // ...while a parsed type still trims, because the reference's
    // `StringToValue` sees the untrimmed cell and its `from_chars` stops at
    // the first space.
    assert_eq!(
        crate::engine::state::normalize_cell_cow(" 5 ", !is_text_type("INT")).as_ref(),
        "5"
    );
}

#[test]
fn text_types_are_the_character_columns() {
    for t in ["VARCHAR", "varchar", "TEXT", "STRING", "VARCHAR(100)"] {
        assert!(is_text_type(t), "{t} is a character column");
    }
    for t in ["INT", "BIGINT", "FLOAT", "JSON", "EMBEDDING(FLOAT,4)"] {
        assert!(!is_text_type(t), "{t} is parsed, not stored verbatim");
    }
}

/// The loop `dot_quantized` replaced, kept here as the reference.
fn scalar(a: &[f64], b: &[f64], qa: ElemType, qb: ElemType) -> f32 {
    let n = a.len().min(b.len());
    let mut acc = 0f32;
    for i in 0..n {
        acc += quantize_elem(a[i], qa) * quantize_elem(b[i], qb);
    }
    acc
}

fn values(n: usize, seed: u64) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let x = (i as u64)
                .wrapping_mul(6364136223846793005)
                .wrapping_add(seed);
            ((x >> 33) as f64 / (1u64 << 30) as f64) - 2.0
        })
        .collect()
}

#[test]
fn short_vectors_match_the_scalar_form_exactly() {
    for n in 0..8usize {
        let a = values(n, 1);
        let b = values(n, 2);
        for (qa, qb) in [
            (ElemType::Float32, ElemType::Float32),
            (ElemType::Int8, ElemType::Float32),
            (ElemType::Float16, ElemType::Float64),
        ] {
            assert_eq!(
                dot_quantized(&a, &b, qa, qb).to_bits(),
                scalar(&a, &b, qa, qb).to_bits(),
                "n={n} {qa:?}/{qb:?}"
            );
        }
    }
}

/// Half precision rounds through a bit-manipulating helper, so it never
/// takes the vector path - the result must be identical at every length.
#[test]
fn half_precision_keeps_the_scalar_rounding_at_every_length() {
    for n in [8usize, 13, 128] {
        let a = values(n, 3);
        let b = values(n, 4);
        for (qa, qb) in [
            (ElemType::Float16, ElemType::Float32),
            (ElemType::BFloat16, ElemType::BFloat16),
            (ElemType::Float32, ElemType::Float16),
        ] {
            assert_eq!(
                dot_quantized(&a, &b, qa, qb).to_bits(),
                scalar(&a, &b, qa, qb).to_bits(),
                "n={n} {qa:?}/{qb:?}"
            );
        }
    }
}

#[test]
fn wide_vectors_match_within_float_error() {
    for n in [8usize, 9, 127, 128, 129] {
        let a = values(n, 5);
        let b = values(n, 6);
        let want = scalar(&a, &b, ElemType::Float32, ElemType::Float32);
        let got = dot_quantized(&a, &b, ElemType::Float32, ElemType::Float32);
        let tolerance = want.abs().max(1.0) * 1e-6;
        assert!((got - want).abs() <= tolerance, "n={n}: {got} vs {want}");
    }
}

/// Timing harness for the `MATCH TENSOR` inner product.
///
/// ```text
/// cargo test --release -p executor --lib dot_throughput -- --ignored --nocapture
/// ```
#[test]
#[ignore = "bench: timing"]
fn dot_throughput() {
    let dim = 128usize;
    let a = values(dim, 7);
    let b = values(dim, 8);
    let rounds = 200_000;
    let t0 = std::time::Instant::now();
    let mut acc = 0f32;
    for _ in 0..rounds {
        acc += dot_quantized(&a, &b, ElemType::Float32, ElemType::Float32);
    }
    let simd = t0.elapsed() / rounds;
    let t0 = std::time::Instant::now();
    let mut scalar_acc = 0f32;
    for _ in 0..rounds {
        scalar_acc += scalar(&a, &b, ElemType::Float32, ElemType::Float32);
    }
    let old = t0.elapsed() / rounds;
    eprintln!(
        "dot dim={dim}: scalar={old:?} simd={simd:?} ({:.2}x) acc={acc} {scalar_acc}",
        old.as_secs_f64() / simd.as_secs_f64()
    );
}
