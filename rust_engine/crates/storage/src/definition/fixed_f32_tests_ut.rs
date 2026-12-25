use super::*;
use crate::definition::format::pack_tensor_body;

fn body(rows: usize, dim: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows * dim * 4);
    for row in 0..rows {
        for d in 0..dim {
            out.extend_from_slice(&((row * 10 + d) as f32).to_le_bytes());
        }
    }
    out
}

#[test]
fn a_slot_reads_back_the_floats_that_were_written() {
    let dim = 3;
    let bytes = body(2, dim);
    // The body a block hands over starts at a section boundary, which is
    // what makes the borrow legal; `Vec<u8>`'s allocation is aligned the
    // same way.
    let slot = fixed_f32_slot(&bytes, 1, dim).expect("an aligned body borrows");
    assert_eq!(slot, &[10.0, 11.0, 12.0]);
    // Past the last row of a short (tail) block: no read past the body.
    assert!(fixed_f32_slot(&bytes, 2, dim).is_none());
    assert!(copy_f32_slot(&bytes, 2, dim).is_none());
}

#[test]
fn a_tensor_row_borrows_its_tokens_out_of_the_outline() {
    let dim = 2;
    // Two documents of one and two tokens, laid out as `encode_tensor_slot`
    // writes them: the outline is the raw concatenation.
    let mut outline = Vec::new();
    let one: Vec<Vec<f64>> = vec![vec![1.0, 2.0]];
    let two: Vec<Vec<f64>> = vec![vec![3.0, 4.0], vec![5.0, 6.0]];
    let first = pack_tensor_body(&one, dim, 6);
    let second = pack_tensor_body(&two, dim, 6);
    let at_second = first.len();
    outline.extend_from_slice(&first);
    outline.extend_from_slice(&second);

    let rows = tensor_rows_f32(&outline, at_second, 2, dim).expect("an aligned outline borrows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], &[3.0, 4.0]);
    assert_eq!(rows[1], &[5.0, 6.0]);
    // The same bytes, owned.
    assert_eq!(
        copy_tensor_rows(&outline, at_second, 2, dim).unwrap(),
        vec![vec![3.0, 4.0], vec![5.0, 6.0]]
    );
    // Past the end: no read past the outline (three tokens were written).
    assert!(tensor_rows_f32(&outline, 0, 4, dim).is_none());
    assert!(copy_tensor_rows(&outline, 0, 4, dim).is_none());
}

#[test]
fn a_misaligned_body_falls_back_to_the_copy() {
    let dim = 3;
    let mut shifted = vec![0u8];
    shifted.extend_from_slice(&body(1, dim));
    let bytes = &shifted[1..];
    // `bytes` is byte-aligned here only by luck; skip the borrow check on a
    // platform/allocator that happens to align it.
    if let Some(slot) = fixed_f32_slot(bytes, 0, dim) {
        assert_eq!(slot, &[0.0, 1.0, 2.0]);
    } else {
        assert_eq!(copy_f32_slot(bytes, 0, dim).unwrap(), vec![0.0, 1.0, 2.0]);
    }
}
