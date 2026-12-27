use super::*;

/// C++ `src/unit_test/common/test_simd_ut.cpp:47
/// SimdInitTest.GetSupportedSimdTypesList`.
#[test]
fn simd_supported_types_list() {
    let types = supported_simd_types();
    for name in &types {
        assert!(
            SIMD_TYPE_NAMES.contains(name),
            "unknown SIMD type reported: {name}"
        );
    }
    // No duplicates.
    for (i, a) in types.iter().enumerate() {
        for b in &types[i + 1..] {
            assert_ne!(a, b, "duplicate SIMD type: {a}");
        }
    }
    // A reported AVX2 implies the lower x86 levels it builds on.
    if types.contains(&"avx2") {
        assert!(types.contains(&"avx"), "avx2 without avx");
        assert!(types.contains(&"sse2"), "avx2 without sse2");
    }
    // The test's endianness assertion: a little-endian u16 decode of
    // `{1, 0}` is 1.
    let bytes = [1u8, 0u8];
    let native = u16::from_ne_bytes(bytes);
    assert_eq!(native, 1);
    assert!(is_little_endian());
}

fn lcg(seed: &mut u64) -> f32 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let unit = ((*seed >> 33) as u32 as f32) / (u32::MAX as f32 / 2.0);
    unit * 2.0 - 1.0
}

/// C++ `SIMDTest.testsum256`.
#[test]
fn emvb_simd_sum256() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..20 {
        let mut values = [0f32; 8];
        for value in &mut values {
            *value = lcg(&mut seed) * 1024.0;
        }
        let simd = sum_f32x8(values);
        let expected: f32 = values.iter().sum();
        let abs_sum: f32 = values.iter().map(|v| v.abs()).sum();
        let diff = (simd - expected).abs() / abs_sum;
        assert!(diff <= 1e-6, "diff={diff} simd={simd} expected={expected}");
    }
}

/// C++ `SIMDTest.testloadstore`.
#[test]
fn emvb_simd_load_store() {
    let mut backing = [0u32; 33];
    // `misaligned_addr = test_output.get() + 1`.
    let dst = &mut backing[1..9];
    store_u32x8(dst, [0, 1, 2, 3, 4, 5, 6, 7]);
    let loaded = load_u32x8(&backing[1..9]);
    for (i, value) in loaded.iter().enumerate() {
        assert_eq!(*value, i as u32);
    }
}

/// C++ `SIMDTest.testmask`.
#[test]
fn emvb_simd_mask() {
    let mut values = [0f32; 8];
    values[0] = 1.0;
    values[3] = 1.0;
    values[4] = 1.0;
    let mask = movemask_gt_f32x8(values, 0.5);
    assert_eq!(mask, 0b11001);
}

/// C++ `SIMDTest.testmax`.
#[test]
fn emvb_simd_max() {
    let mut a = [0f32; 8];
    a[0] = 1.0;
    a[3] = 1.0;
    a[4] = 1.0;
    let mut b = [0f32; 8];
    b[2] = 1.0;
    b[6] = 1.0;
    let out = max_f32x8(a, b);
    for (i, value) in out.iter().enumerate() {
        if i == 1 || i == 5 || i == 7 {
            assert_eq!(*value, 0.0);
        } else {
            assert_eq!(*value, 1.0);
        }
    }
}

/// C++ `SIMDTest.testleftpack`.
#[test]
fn emvb_simd_left_pack() {
    let mut backing = vec![0u32; 128];
    let out = &mut backing[1..];
    let mut out_ptr = 0usize;
    let mut values = [0f32; 8];
    values[0] = 1.0;
    values[3] = 1.0;
    values[4] = 1.0;
    let ids = [0u32, 1, 2, 3, 4, 5, 6, 7];
    let mut j = 0u32;
    while j < 64 {
        let mask = movemask_gt_f32x8(values, 0.5);
        let packed = compress_u32x8(ids.map(|id| id + j), mask);
        store_u32x8(&mut out[out_ptr..], packed);
        out_ptr += mask.count_ones() as usize;
        j += 8;
    }
    while j < 70 {
        out[out_ptr] = j;
        out_ptr += 1;
        j += 1;
    }

    let mut expected_id = 0usize;
    let mut i = 0usize;
    while i < 64 {
        let k = i % 8;
        if k == 0 || k == 3 || k == 4 {
            assert_eq!(out[expected_id], i as u32);
            expected_id += 1;
        }
        i += 1;
    }
    while i < 70 {
        assert_eq!(out[expected_id], i as u32);
        expected_id += 1;
        i += 1;
    }
}

/// C++ `SIMDTest.testleftpackf`.
#[test]
fn emvb_simd_left_pack_filter() {
    let mut seed = 0x1234_5678_9ABC_DEF0u64;
    let mut scores = [0f32; 1000];
    let mut expected = Vec::new();
    for (i, score) in scores.iter_mut().enumerate() {
        // Uniform in [0, 2).
        *score = lcg(&mut seed) + 1.0;
        if *score > 1.0 {
            expected.push(i as u32);
        }
    }
    let mut out = vec![0u32; 1008];
    let n = filter_scores_output_ids(&mut out, 1.0, &scores);
    assert_eq!(n, expected.len());
    for (i, id) in expected.iter().enumerate() {
        assert_eq!(out[i], *id);
    }
}
