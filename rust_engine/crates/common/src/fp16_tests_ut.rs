use super::f32_to_f16_bits;

/// C++ `src/unit_test/parser/type/fp16_ut.cpp:19 FP16TypeTest.test1`.
#[test]
fn fp16_test1() {
    let cases: [(u32, u16); 12] = [
        (0x3880_0000, 0x0400), // 2^-14 (smallest normal)
        (0x3e00_0000, 0x3000), // 0.125
        (0x3e80_0000, 0x3400), // 0.25
        (0x3f00_0000, 0x3800), // 0.5
        (0x3f80_0000, 0x3c00), // 1.0
        (0x4000_0000, 0x4000), // 2.0
        (0x4080_0000, 0x4400), // 4.0
        (0x4100_0000, 0x4800), // 8.0
        (0x4180_0000, 0x4c00), // 16.0
        (0x4200_0000, 0x5000), // 32.0
        (0x4280_0000, 0x5400), // 64.0
        (0x4700_0000, 0x7800), // 32768.0
    ];
    for (f32_bits, expected) in cases {
        let value = f32::from_bits(f32_bits);
        assert_eq!(
            f32_to_f16_bits(value),
            expected,
            "f32 bits {f32_bits:#010x} ({value})"
        );
    }
}
