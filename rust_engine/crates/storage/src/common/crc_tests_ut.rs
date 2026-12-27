use super::*;

#[test]
fn standard_check_value() {
    // The canonical CRC-32/ISO-HDLC check value for "123456789".
    assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32_ieee(b""), 0x0000_0000);
}

#[test]
fn differs_on_one_bit() {
    assert_ne!(crc32_ieee(b"abcdef"), crc32_ieee(b"abcdeg"));
}

/// The incremental form must equal the one-shot form for every split point,
/// because the WAL reader feeds the header, a zeroed checksum field and the
/// body as three separate updates.
#[test]
fn incremental_matches_one_shot() {
    let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    let expected = crc32_ieee(&data);
    for split in [0, 1, 4, 7, 8, 9, 100, 999, 1000] {
        let mut hasher = Crc32::new();
        hasher.update(&data[..split]);
        hasher.update(&data[split..]);
        assert_eq!(hasher.finalize(), expected, "split at {split}");
    }
    // Three parts, like the WAL reader's header / zeroed checksum / body.
    let mut hasher = Crc32::new();
    hasher.update(&data[..4]);
    hasher.update(&[0u8; 4]);
    hasher.update(&data[8..]);
    let mut one_shot = data[..4].to_vec();
    one_shot.extend_from_slice(&[0u8; 4]);
    one_shot.extend_from_slice(&data[8..]);
    assert_eq!(hasher.finalize(), crc32_ieee(&one_shot));
}

/// Every length from 0 to 300, so each `chunks_exact` remainder is covered,
/// checked against the bit-at-a-time definition of the same polynomial.
#[test]
fn every_length_and_remainder() {
    let data: Vec<u8> = (0..300usize).map(|i| (i as u8).wrapping_mul(7)).collect();
    for len in 0..=300 {
        let slice = &data[..len];
        let mut slow = 0xFFFF_FFFFu32;
        for &byte in slice {
            slow ^= u32::from(byte);
            for _ in 0..8 {
                slow = if slow & 1 != 0 {
                    (slow >> 1) ^ 0xEDB8_8320
                } else {
                    slow >> 1
                };
            }
        }
        assert_eq!(crc32_ieee(slice), slow ^ 0xFFFF_FFFF, "len {len}");
    }
}
