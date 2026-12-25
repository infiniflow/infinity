use super::*;
use index::source::VectorSource;

/// A sealed `FLOAT` column: the source borrows each vector out of the block
/// that holds it, which is what makes the scratch file unnecessary.
#[tokio::test]
async fn a_sealed_column_is_read_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    for row in 0..8 {
        engine
            .execute(&format!(
                "INSERT INTO t VALUES ({row}, [{row}, {}, {}, {}]);",
                row + 1,
                row + 2,
                row + 3
            ))
            .await
            .unwrap();
    }
    // The checkpoint writes the append buffer out as a block; a source that
    // still saw buffered rows would stand down (they have no block body).
    engine.flush().await.unwrap();
    let source = engine
        .vector_column("t", 1, None, Rows::Sealed)
        .expect("a sealed FLOAT column borrows");
    assert_eq!(source.len(), 8);
    for row in 0..8usize {
        assert_eq!(
            source.vector(row).as_ref(),
            &[
                row as f32,
                (row + 1) as f32,
                (row + 2) as f32,
                (row + 3) as f32
            ],
            "row {row}"
        );
        if row > 0 {
            assert_eq!(source.id(row), source.id(row - 1) + 1, "row ids ascend");
        }
    }
}

/// A table with rows still in the append buffer answers `None` when only
/// sealed rows were asked for: those rows have no block body, and a caller
/// that must cover every row has to ask for them.
#[tokio::test]
async fn buffered_rows_stand_the_source_down() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1, [1, 2, 3, 4]);")
        .await
        .unwrap();
    assert!(engine.vector_column("t", 1, None, Rows::Sealed).is_none());
}

/// ... and the same rows are served when the buffer is part of the row set:
/// that is the case the scratch file existed for, and it needs no file.
#[tokio::test]
async fn buffered_rows_are_served_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    for row in 0..5 {
        engine
            .execute(&format!("INSERT INTO t VALUES ({row}, [{row}, 0, 0, 0]);"))
            .await
            .unwrap();
    }
    let source = engine
        .vector_column("t", 1, None, Rows::Chunk)
        .expect("the buffer is served");
    assert_eq!(source.len(), 5);
    for row in 0..5usize {
        assert_eq!(
            source.vector(row).as_ref(),
            &[row as f32, 0.0, 0.0, 0.0],
            "buffered row {row}"
        );
        // Random access answers for the same rows, which is what a fixup
        // that only knows the id asks for.
        let id = source.id(row);
        assert_eq!(
            source.at(id).as_deref(),
            Some(&[row as f32, 0.0, 0.0, 0.0][..])
        );
    }
    assert!(source.at(4_000).is_none(), "a row the column does not hold");
}

/// A `FLOAT16` body is widened one block at a time rather than copied to a
/// scratch file; the values are the ones the writer encoded.
#[tokio::test]
async fn a_widened_element_is_read_without_a_scratch_file() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT16,4));")
        .await
        .unwrap();
    for row in 0..6 {
        engine
            .execute(&format!(
                "INSERT INTO t VALUES ({row}, [{row}.5, 0, 0, 0]);"
            ))
            .await
            .unwrap();
    }
    engine.flush().await.unwrap();
    let source = engine
        .vector_column("t", 1, None, Rows::Sealed)
        .expect("a FLOAT16 column is widened");
    assert_eq!(source.len(), 6);
    for row in 0..6usize {
        assert_eq!(
            source.vector(row).as_ref(),
            &[row as f32 + 0.5, 0.0, 0.0, 0.0],
            "row {row}"
        );
    }
}

#[test]
fn contiguous_prefix_requires_every_slot_from_zero() {
    let column = |ids: Vec<u64>| VectorColumn {
        sealed: ids.len(),
        ids,
        dim: 4,
        buffered: Vec::new(),
        blocks: Vec::new(),
    };
    let base = 1u64 << 32;
    // A full committed prefix: rows 0..3.
    assert_eq!(
        column(vec![base, base | 1, base | 2]).contiguous_prefix(1),
        Some(3)
    );
    // A hole in the middle cannot be recorded as one prefix interval.
    assert_eq!(column(vec![base, base | 2]).contiguous_prefix(1), None);
    // Another segment's row cannot be part of this prefix.
    assert_eq!(column(vec![base, 2u64 << 32]).contiguous_prefix(1), None);
    assert_eq!(column(Vec::new()).contiguous_prefix(1), None);
}
