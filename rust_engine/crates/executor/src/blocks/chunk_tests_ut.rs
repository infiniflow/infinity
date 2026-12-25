use super::*;

#[test]
fn bmp_publication_reports_a_directory_error() {
    let root = tempfile::tempdir().unwrap();
    let segment = root.path().join("seg_0");
    std::fs::write(&segment, b"blocks directory creation").unwrap();
    let rows = std::collections::BTreeMap::from([(0, vec![(0, vec![(1, 1.0)])])]);
    let mut next = 0;
    let result = publish_bmp_chunks_from_rows(
        &segment,
        rows,
        0,
        8,
        storage::bmp::IdxWidth::I32,
        16,
        &std::collections::HashMap::new(),
        &mut next,
    );
    assert!(matches!(result, Err(Error::Io { .. })));
    assert_eq!(next, 0);
}
