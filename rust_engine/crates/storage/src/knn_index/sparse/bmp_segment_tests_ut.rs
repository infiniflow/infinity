use super::*;

#[test]
fn roundtrips_and_searches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0.bmp");
    let docs: Vec<Vec<(u32, f32)>> = vec![
        vec![(1, 0.5), (4, 0.2)],
        vec![(2, 0.9)],
        vec![(1, 0.1), (2, 0.3)],
        vec![(4, 0.8)],
    ];
    write_bmp_segment(&path, 16, &docs).unwrap();
    let reader = BmpSegmentReader::open(&path).unwrap();
    assert_eq!(reader.doc_count(), 4);
    let hits = reader.search(&[(1, 1.0)], 2);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0, 0); // 0.5 > 0.1
    assert!((hits[0].1 - 0.5).abs() < 1e-6);
    let hits = reader.search(&[(4, 1.0)], 2);
    assert_eq!(hits[0].0, 3);
    assert!((hits[0].1 - 0.8).abs() < 1e-6);
}
