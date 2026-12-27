use super::*;
#[test]
fn only_a_segment_local_prefix_can_be_recovered() {
    let base = 1u64 << 32;
    let prefix = |ranges: &[(u64, u64)]| {
        let mut entries: Vec<_> = ranges
            .iter()
            .enumerate()
            .map(|(id, &(base_row_id, row_count))| {
                (
                    id as u64,
                    catalog::layout::ChunkInfo {
                        base_row_id,
                        row_count,
                        ..Default::default()
                    },
                )
            })
            .collect();
        chunk_prefix(1, &mut entries, 8)
    };
    assert_eq!(prefix(&[]), Ok(0));
    assert_eq!(prefix(&[(base + 3, 2), (base, 3)]), Ok(5));
    for invalid in [
        vec![(base + 1, 2)],
        vec![(base, 2), (base + 3, 1)],
        vec![(base, 4), (base + 3, 1)],
        vec![(0, 3)],
        vec![(base, u64::MAX)],
        vec![(base, 9)],
        vec![(base, 0)],
    ] {
        assert!(prefix(&invalid).is_err(), "{invalid:?}");
    }
}
