use super::RowRange;

/// The TLA+ `RowAllocator` model uses `seg * 8 + offset` to keep TLC
/// arithmetic small. This test covers the real `segment << 32 | offset`
/// packing and the seam in `RowRange::seq_at` on the native representation.
#[test]
fn seq_at_uses_high_32_bit_segment_stride() {
    let cap = 4usize;
    let first = (1usize << 32) | 2usize;
    let second = 2usize << 32;
    let range = RowRange {
        base: first,
        append: 5,
        ranges: [(first, 2), (second, 2)],
        range_count: 2,
    };

    assert_eq!(range.seq_at(0), first);
    assert_eq!(range.seq_at(1), first + 1);
    assert_eq!(range.seq_at(2), second);
    assert_eq!(range.seq_at(3), second + 1);
    assert_eq!(range.seq_at(2) - range.seq_at(1), (1usize << 32) - 3);

    for seg in 1..=4usize {
        for off in 0..cap {
            let id = (seg << 32) | off;
            assert_eq!(id >> 32, seg);
            assert_eq!(id & 0xffff_ffff, off);
        }
    }
}
