// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A fixed-width `EMBEDDING` column slot, read as `f32`s **in place**.
//!
//! An `EMBEDDING(FLOAT, dim)` column is `ColumnLayout::Fixed(dim * 4)` bytes of
//! inline little-endian `f32` per row (`format::embedding_column_layout`), so a
//! row's vector already is the array an index build or an exact rescoring
//! wants: no text rendering, no copy, no scratch file. This is the accessor for
//! that shape, and it lives in `storage` because reinterpreting a block's bytes
//! as numbers is this crate's job (the executor forbids `unsafe`).

/// `dim` elements of `body_data`, starting at row `slot`.
///
/// `None` when the slot is outside the body, or when the body does not start on
/// an `f32` boundary - the caller then copies the cell instead of borrowing it
/// ([`copy_f32_slot`]). A block's column body is section-aligned in practice,
/// so the borrow is the normal path; the check exists because a misaligned read
/// would be undefined behaviour rather than a slow one.
pub fn fixed_f32_slot(body_data: &[u8], slot: usize, dim: usize) -> Option<&[f32]> {
    let width = dim.checked_mul(std::mem::size_of::<f32>())?;
    let at = slot.checked_mul(width)?;
    let bytes = body_data.get(at..at.checked_add(width)?)?;
    // `bytemuck` does the alignment and size checks the hand-written version
    // did, and returns `None` for either rather than relying on the caller to
    // have established them.
    bytemuck::try_cast_slice(bytes).ok()
}

/// One `TENSOR`/`MULTIVECTOR` row's tokens, borrowed from the column's outline
/// file — the variable-length twin of [`fixed_f32_slot`].
///
/// A tensor slot is `u64 { count : 16; offset : 48 }` (`varlen_count_offset_slot`)
/// and the outline is the raw concatenation of every row's payload, so a row's
/// tokens are `count` consecutive `dim * 4`-byte groups at `offset`. Returning
/// them as `&[f32]` keeps a search from rendering the row to text and parsing it
/// back, which is what the row-shaped API (`decode_tensor_value`) does.
///
/// `None` when the range is out of bounds or does not start on an `f32`
/// boundary; the caller then falls back to [`copy_tensor_rows`].
pub fn tensor_rows_f32(
    outline: &[u8],
    offset: usize,
    count: usize,
    dim: usize,
) -> Option<Vec<&[f32]>> {
    let width = dim.checked_mul(std::mem::size_of::<f32>())?;
    let end = offset.checked_add(count.checked_mul(width)?)?;
    let bytes = outline.get(offset..end)?;
    // One cast for the whole region; each row is then a sub-slice of it, so the
    // alignment that `bytemuck` checked covers every row too.
    let flat: &[f32] = bytemuck::try_cast_slice(bytes).ok()?;
    Some(flat.chunks_exact(dim).collect())
}

/// [`tensor_rows_f32`]'s fallback: the rows decoded into owned `f32`s.
pub fn copy_tensor_rows(
    outline: &[u8],
    offset: usize,
    count: usize,
    dim: usize,
) -> Option<Vec<Vec<f32>>> {
    let width = dim.checked_mul(std::mem::size_of::<f32>())?;
    let end = offset.checked_add(count.checked_mul(width)?)?;
    let bytes = outline.get(offset..end)?;
    Some(
        bytes
            .chunks_exact(width)
            .map(|row| {
                row.as_chunks::<{ std::mem::size_of::<f32>() }>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect()
            })
            .collect(),
    )
}

/// [`fixed_f32_slot`]'s fallback: the slot decoded into owned `f32`s.
pub fn copy_f32_slot(body_data: &[u8], slot: usize, dim: usize) -> Option<Vec<f32>> {
    let width = dim.checked_mul(std::mem::size_of::<f32>())?;
    let at = slot.checked_mul(width)?;
    let bytes = body_data.get(at..at.checked_add(width)?)?;
    Some(
        bytes
            .as_chunks::<{ std::mem::size_of::<f32>() }>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect(),
    )
}

#[cfg(test)]
#[path = "fixed_f32_tests_ut.rs"]
mod tests;
