use super::*;
use crate::format::{BlockColumns, ColumnBody};

fn id(segment: u32, block: u16) -> BlockId {
    BlockId {
        db_id: 1,
        table_id: 2,
        segment_id: segment,
        block_id: block,
    }
}

fn column(column_id: u64, values: &[i32]) -> BlockColumn {
    let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let body = ColumnBody::build(values.len(), 4, &data, &vec![true; values.len()]).unwrap();
    BlockColumn {
        column_id,
        body,
        outline: Vec::new(),
    }
}

/// C++ `BlockIndex::BlockCount`/`GetBlockMeta`: every block reads back with
/// its own rows and columns.
#[test]
fn creates_and_reads_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let mut index = BlockIndex::new(dir.path());
    index
        .create_block(id(0, 0), 0, 4, &[column(0, &[1, 2, 3])], 3, 10)
        .unwrap();
    index
        .create_block(id(0, 1), 3, 4, &[column(0, &[4, 5])], 2, 20)
        .unwrap();
    assert_eq!(index.block_count(), 2);
    assert_eq!(index.segment_count(), 1);
    assert_eq!(index.row_count(), 5);
    assert_eq!(index.block_offset(0, 1), Some(3));
    assert_eq!(index.segment_offset(0), Some(0));

    let (meta, block) = index.get_block(&id(0, 0)).unwrap();
    assert_eq!(meta.row_offset, 0);
    assert_eq!(meta.row_count, 3);
    let (body, _) = block.column(0).unwrap();
    assert!(body.len() >= 12, "data region + null bitmap");
    assert_eq!(
        i32::from_le_bytes(body[8..12].try_into().unwrap()),
        3,
        "third value of the first block"
    );

    let (meta, block) = index.get_block(&id(0, 1)).unwrap();
    assert_eq!(meta.row_offset, 3);
    let (body, _) = block.column(0).unwrap();
    assert_eq!(i32::from_le_bytes(body[0..4].try_into().unwrap()), 4);
}

// "Each block maps only its own files, and dropping the mapping takes it
// off the process-wide counter" lives in `tests/mapping_lifecycle.rs`: it
// asserts on the process-wide mapping counters, which the parallel unit
// tests in this binary would perturb.

/// C++ `BlockIndex::NewInit`: the `version` files are enough to rebuild the
/// block list and every block's row range.
#[test]
fn open_recovers_block_ranges_from_version_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut index = BlockIndex::new(dir.path());
    index
        .create_block(id(0, 0), 0, 4, &[column(0, &[1, 2, 3])], 3, 10)
        .unwrap();
    index
        .create_block(id(0, 1), 3, 4, &[column(0, &[4, 5])], 2, 20)
        .unwrap();
    drop(index);

    let reopened = BlockIndex::open(dir.path(), 1, 2).unwrap();
    assert_eq!(reopened.block_count(), 2);
    assert_eq!(reopened.row_count(), 5);
    let offsets: Vec<usize> = reopened.metas().map(|m| m.row_offset).collect();
    assert_eq!(offsets, vec![0, 3]);
    assert_eq!(reopened.get_block(&id(0, 1)).unwrap().0.row_count, 2);
}

#[test]
fn removing_a_block_drops_it_from_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut index = BlockIndex::new(dir.path());
    index
        .create_block(id(0, 0), 0, 4, &[column(0, &[1])], 1, 1)
        .unwrap();
    index.remove_block(&id(0, 0));
    assert_eq!(index.block_count(), 0);
    assert_eq!(index.row_count(), 0);
    assert!(index.get_block(&id(0, 0)).is_err());
}
