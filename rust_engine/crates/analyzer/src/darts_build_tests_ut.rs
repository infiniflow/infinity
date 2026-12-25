use super::*;

/// The three words the C++ probe is run on, so the unit array can be
/// compared against Darts::DoubleArray byte for byte.
#[test]
fn builds_the_reference_mini_dictionary() {
    // huqie.txt: "abc 3 n", "abd 5 v", "x 7 n"; pos-id.def: n, v.
    let mut entries: Vec<(Vec<u8>, i32)> = Vec::new();
    // C++ Encode: sign in bit 23, POS index in bits 24-31.
    let encode = |freq: i32, idx: i32| -> i32 {
        let mut encoded: u32 = if freq < 0 {
            ((-freq) as u32) | (1 << 23)
        } else {
            (freq as u32) & 0x7F_FFFF
        };
        encoded |= (idx as u32) << 24;
        encoded as i32
    };
    for (word, raw, pos) in [("abc", 3u32, 0i32), ("abd", 5, 1), ("x", 7, 0)] {
        let freq = (f64::from((raw as f32 / 1_000_000f32).ln()) + 0.5) as i32;
        entries.push((word.as_bytes().to_vec(), encode(freq, pos)));
        let reversed: String = word.chars().rev().collect();
        entries.push((format!("DD{reversed}").into_bytes(), encode(1, 0)));
    }
    let bytes = build_dictionary(entries);
    let units: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(units.len(), 256);
    assert_eq!(units[0], 0x0001_1400);
    assert_eq!(units[1], 0x0001_1c44);
    assert_eq!(units[6], 0x8000_0001);
}
