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

//! Low-cardinality secondary-index chunk: unique keys plus one bitmap of
//! offsets per key (`SecondaryIndexDataLowCardinalityT::SaveIndexInner`,
//! `secondary_index_data_impl.cpp:298`).
//!
//! ```text
//! u32 unique_key_count
//! u64 keys[unique_key_count]        (the reference's OrderedKeyType)
//! per key: i32 bitmap_size, then Bitmap::WriteAdv's bytes
//! ```
//!
//! `secondary_index_data_impl.cpp:321` sizes each write with
//! `Bitmap::GetSizeInBytes()` and then fills it with `Bitmap::WriteAdv`
//! (`roaring_bitmap.cppm:283`, `:298`). For `Bitmap = RoaringBitmap<false>`
//! that is:
//!
//! ```text
//! u32 count_        the row universe of the chunk (max offset + 1)
//! i32 size          bytes of the portable bitmap that follow
//! portable bitmap   roaring::Roaring::write (CRoaring portable format)
//! ```
//!
//! `count_` is the value the bitmap was constructed with: `InsertData` builds
//! `Bitmap bitmap(max_offset + 1)` over the whole chunk
//! (`secondary_index_data_impl.cpp:433-444`), so every bitmap in one chunk
//! carries the same `count_`. `GetSizeInBytes()` also calls `RunOptimize()`
//! first, so the portable image is CRoaring's post-run-optimisation encoding;
//! the portable payload is written and read by the `roaring` crate, whose
//! format is the [RoaringFormatSpec] CRoaring implements.

use crate::mapped::MappedFile;
use roaring::RoaringBitmap;
use std::path::Path;

use crate::format::FormatError;
use crate::secondary_segment::{Key, KeyKind};

/// `Bitmap::WriteAdv` (`roaring_bitmap.cppm:298`): `u32 count_`, `i32 size`,
/// then the CRoaring portable image (`roaring::Roaring::write`).
///
/// `GetSizeInBytes` run-optimises first, so the image is the post-`RunOptimize`
/// encoding; `roaring::RoaringBitmap::optimize()` is that same step, and
/// `serialize_into` writes the [RoaringFormatSpec] image CRoaring reads.
///
/// [RoaringFormatSpec]: https://github.com/RoaringBitmap/RoaringFormatSpec
fn encode_bitmap(offsets: &[u32]) -> Vec<u8> {
    let mut bitmap: RoaringBitmap = offsets.iter().copied().collect();
    bitmap.optimize();
    let mut out = Vec::with_capacity(bitmap.serialized_size());
    bitmap
        .serialize_into(&mut out)
        .expect("writing a bitmap into a Vec cannot fail");
    out
}

/// The offsets of a portable bitmap (both CRoaring cookies, every container).
fn decode_bitmap(buf: &[u8]) -> Result<Vec<u32>, FormatError> {
    let bitmap = RoaringBitmap::deserialize_from(buf)
        .map_err(|e| FormatError::Io(format!("roaring bitmap: {e}")))?;
    Ok(bitmap.iter().collect())
}

/// A low-cardinality chunk key.
///
/// The reference's key type is `ConvertToOrderedType<RawValueType>`, which is
/// one of the fixed-width integers/floats, `bool`, or `JsonTermT` (a term
/// string). `Bytes` is that term.
// `Key` holds `f32`/`f64`, so equality is `PartialEq` (a NaN key never equals
// itself); ordering goes through [`LowCardKey::compare`], which is total.
#[derive(Debug, Clone, PartialEq)]
pub enum LowCardKey {
    Fixed(Key),
    /// `JsonTermT`: `u32 len` + the term's UTF-8 bytes in the chunk.
    Bytes(Vec<u8>),
}

impl From<u64> for LowCardKey {
    fn from(value: u64) -> Self {
        Self::Fixed(Key::U64(value))
    }
}

impl From<Key> for LowCardKey {
    fn from(key: Key) -> Self {
        Self::Fixed(key)
    }
}

impl From<&LowCardKey> for LowCardKey {
    fn from(key: &LowCardKey) -> Self {
        key.clone()
    }
}

impl LowCardKey {
    pub fn fixed(key: Key) -> Self {
        Self::Fixed(key)
    }

    pub fn bytes(text: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(text.into())
    }

    fn compare(&self, other: &LowCardKey) -> std::cmp::Ordering {
        match (self, other) {
            (LowCardKey::Bytes(a), LowCardKey::Bytes(b)) => a.cmp(b),
            (LowCardKey::Fixed(a), LowCardKey::Fixed(b)) => a.order(b),
            // A caller that mixes the two is comparing across key domains; keep
            // the order total so a binary search still terminates.
            (LowCardKey::Fixed(_), LowCardKey::Bytes(_)) => std::cmp::Ordering::Less,
            (LowCardKey::Bytes(_), LowCardKey::Fixed(_)) => std::cmp::Ordering::Greater,
        }
    }
}

/// `sizeof(OrderedKeyType)` bytes of `key`, or the `u32 len` + bytes of a term.
fn push_lowcard_key(out: &mut Vec<u8>, key: &LowCardKey) -> Result<(), FormatError> {
    match key {
        LowCardKey::Bytes(bytes) => {
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        LowCardKey::Fixed(Key::Bool(flag)) => out.push(u8::from(*flag)),
        LowCardKey::Fixed(Key::I8(value)) => out.push(*value as u8),
        LowCardKey::Fixed(Key::I16(value)) => out.extend_from_slice(&value.to_le_bytes()),
        LowCardKey::Fixed(Key::I32(value)) => out.extend_from_slice(&value.to_le_bytes()),
        LowCardKey::Fixed(Key::I64(value)) => out.extend_from_slice(&value.to_le_bytes()),
        LowCardKey::Fixed(Key::F32(value)) => out.extend_from_slice(&value.to_le_bytes()),
        LowCardKey::Fixed(Key::F64(value)) => out.extend_from_slice(&value.to_le_bytes()),
        LowCardKey::Fixed(Key::U64(value)) => out.extend_from_slice(&value.to_le_bytes()),
    }
    Ok(())
}

/// Writes one low-cardinality chunk for `(key, offsets)` pairs sorted by key.
///
/// The key array is `unique_key_count_` followed by the keys in the
/// reference's own layout (`SaveIndexInner`, `secondary_index_data_impl.cpp:
/// 298-328`): fixed-width keys concatenated, or `u32 len` + bytes for a JSON
/// term. Every key's posting list follows as `i32 bitmap_size` + a portable
/// roaring bitmap, all sized against the same `max_offset + 1` universe.
pub fn write_lowcard_segment_typed(
    path: &Path,
    entries: &[(LowCardKey, Vec<u32>)],
) -> Result<(), FormatError> {
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (key, _) in entries {
        push_lowcard_key(&mut out, key)?;
    }
    // `InsertData` sizes every bitmap with the chunk-wide row universe
    // (`max_offset + 1`), so all `count_` prefixes in a chunk are equal.
    let max_offset = entries
        .iter()
        .flat_map(|(_, offsets)| offsets.iter().copied())
        .max()
        .unwrap_or(0);
    let count = max_offset.wrapping_add(1);
    for (_, offsets) in entries {
        let mut sorted = offsets.clone();
        sorted.sort_unstable();
        sorted.dedup();
        let bitmap = encode_bitmap(&sorted);
        // `bitmap_size = GetSizeInBytes() = sizeof(count_) + sizeof(i32) + portable`.
        let bitmap_size = 4 + 4 + bitmap.len();
        out.extend_from_slice(&(bitmap_size as i32).to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&(bitmap.len() as i32).to_le_bytes());
        out.extend_from_slice(&bitmap);
    }
    if let Some(parent) = path.parent() {
        crate::format::create_dir_all_synced(parent)
            .map_err(|e| FormatError::Io(format!("{}: {e}", parent.display())))?;
    }
    crate::format::write_synced_direct(path, &out)
        .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))
}

/// Writes one low-cardinality chunk whose keys are `u64` (the hashed VARCHAR
/// key, or the port's order-mapped integer key). Kept as the short form of
/// [`write_lowcard_segment_typed`] for callers that already hold `u64`s.
pub fn write_lowcard_segment(path: &Path, entries: &[(u64, Vec<u32>)]) -> Result<(), FormatError> {
    let entries: Vec<(LowCardKey, Vec<u32>)> = entries
        .iter()
        .map(|(key, offsets)| (LowCardKey::Fixed(Key::U64(*key)), offsets.clone()))
        .collect();
    write_lowcard_segment_typed(path, &entries)
}

/// Reject a file whose bitmap postings do not end exactly at EOF. With no
/// header, that check keeps PGM bytes from being read as a bitmap chunk.
fn validate_lowcard_tail(map: &[u8], count: usize, start: usize) -> Result<(), FormatError> {
    if start > map.len() {
        return Err(FormatError::Truncated {
            need: start,
            got: map.len(),
        });
    }
    let mut at = start;
    for i in 0..count {
        let size_at = at
            .checked_add(4)
            .ok_or_else(|| FormatError::Invalid("bitmap size overflow".to_string()))?;
        if size_at > map.len() {
            return Err(FormatError::Truncated {
                need: size_at,
                got: map.len(),
            });
        }
        let size = i32::from_le_bytes(map[at..size_at].try_into().unwrap());
        if size < 8 {
            return Err(FormatError::Invalid(format!(
                "bitmap {i}: size {size} is smaller than its headers"
            )));
        }
        let size = size as usize;
        let end = size_at
            .checked_add(size)
            .ok_or_else(|| FormatError::Invalid("bitmap length overflow".to_string()))?;
        if end > map.len() {
            return Err(FormatError::Truncated {
                need: end,
                got: map.len(),
            });
        }
        let record = &map[size_at..end];
        let nested = i32::from_le_bytes(record[4..8].try_into().unwrap());
        if nested < 0 || nested as usize + 8 != size {
            return Err(FormatError::Invalid(format!(
                "bitmap {i}: nested size {nested} does not match {size}"
            )));
        }
        decode_bitmap(&record[8..])
            .map_err(|e| FormatError::Invalid(format!("bitmap {i}: {e}")))?;
        at = end;
    }
    if at != map.len() {
        return Err(FormatError::Invalid(format!(
            "low-cardinality bitmap array ends at {at}, file ends at {}",
            map.len()
        )));
    }
    Ok(())
}

/// A low-cardinality chunk mapped read-only.
///
/// The chunk carries no key-kind header, so the reader is told the kind (from
/// the column's declared type, or `U64` for the port's hashed/order-mapped
/// chunks).
pub struct LowCardReader {
    map: MappedFile,
    count: usize,
    kind: KeyKind,
    /// Start byte of each key plus one past the last, for a variable-length
    /// (`Bytes`) key array; empty for a fixed-width one.
    key_offsets: Vec<u32>,
}

impl LowCardReader {
    pub fn open(path: &Path) -> Result<Self, FormatError> {
        Self::open_with_kind(path, KeyKind::U64)
    }

    pub fn open_with_kind(path: &Path, kind: KeyKind) -> Result<Self, FormatError> {
        // `open_path` rather than a hand-rolled `Mmap::map`: it registers the
        // mapping under the file's own identity, so a second open of the same
        // chunk reuses the mapping instead of adding a VMA
        // (`docs/MAP_MANAGER_PLAN.md` §4 stage 5).
        let map = MappedFile::open_path(path)
            .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))?;
        if map.len() < 4 {
            return Err(FormatError::Truncated {
                need: 4,
                got: map.len(),
            });
        }
        let count = u32::from_le_bytes(map[0..4].try_into().unwrap()) as usize;
        let mut key_offsets = Vec::new();
        if kind == KeyKind::Bytes {
            // A term array is `[u32 len][bytes]…`, so the only way to index it
            // is a prefix pass; it runs once, at open.
            key_offsets.reserve(count + 1);
            key_offsets.push(4u32);
            let mut at = 4usize;
            for _ in 0..count {
                if at + 4 > map.len() {
                    return Err(FormatError::Truncated {
                        need: at + 4,
                        got: map.len(),
                    });
                }
                let len = u32::from_le_bytes(map[at..at + 4].try_into().unwrap()) as usize;
                at += 4 + len;
                if at > map.len() {
                    return Err(FormatError::Truncated {
                        need: at,
                        got: map.len(),
                    });
                }
                key_offsets.push(at as u32);
            }
        }
        let bitmap_start = if kind == KeyKind::Bytes {
            key_offsets.last().copied().unwrap_or(4) as usize
        } else {
            let key_bytes = count
                .checked_mul(kind.key_width())
                .ok_or_else(|| FormatError::Invalid("key array length overflow".to_string()))?;
            4usize
                .checked_add(key_bytes)
                .ok_or_else(|| FormatError::Invalid("key array length overflow".to_string()))?
        };
        validate_lowcard_tail(&map, count, bitmap_start)?;
        Ok(Self {
            map,
            count,
            kind,
            key_offsets,
        })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The kind this chunk was opened with.
    pub fn kind(&self) -> KeyKind {
        self.kind
    }

    /// Bytes taken by the key array, after the four-byte count.
    fn keys_len(&self) -> usize {
        match self.kind {
            KeyKind::Bytes => self
                .key_offsets
                .last()
                .map(|end| *end as usize - 4)
                .unwrap_or(0),
            kind => self.count * kind.key_width(),
        }
    }

    fn fixed_key(&self, i: usize) -> Key {
        let at = 4 + i * self.kind.key_width();
        match self.kind {
            KeyKind::U64 => Key::U64(u64::from_le_bytes(self.map[at..at + 8].try_into().unwrap())),
            KeyKind::I64 => Key::I64(i64::from_le_bytes(self.map[at..at + 8].try_into().unwrap())),
            KeyKind::F64 => Key::F64(f64::from_bits(u64::from_le_bytes(
                self.map[at..at + 8].try_into().unwrap(),
            ))),
            KeyKind::I32 => Key::I32(i32::from_le_bytes(self.map[at..at + 4].try_into().unwrap())),
            KeyKind::F32 => Key::F32(f32::from_bits(u32::from_le_bytes(
                self.map[at..at + 4].try_into().unwrap(),
            ))),
            KeyKind::I16 => Key::I16(i16::from_le_bytes(self.map[at..at + 2].try_into().unwrap())),
            KeyKind::I8 => Key::I8(self.map[at] as i8),
            KeyKind::Bool => Key::Bool(self.map[at] != 0),
            KeyKind::Bytes => Key::U64(0),
        }
    }

    fn bytes_key(&self, i: usize) -> &[u8] {
        let start = self.key_offsets[i] as usize + 4;
        let end = self.key_offsets[i + 1] as usize;
        &self.map[start..end]
    }

    /// The stored key at `i`.
    pub fn key_at(&self, i: usize) -> Option<LowCardKey> {
        if i >= self.count {
            return None;
        }
        Some(match self.kind {
            KeyKind::Bytes => LowCardKey::Bytes(self.bytes_key(i).to_vec()),
            _ => LowCardKey::Fixed(self.fixed_key(i)),
        })
    }

    fn compare_at(&self, i: usize, key: &LowCardKey) -> std::cmp::Ordering {
        match (self.kind, key) {
            (KeyKind::Bytes, LowCardKey::Bytes(want)) => self.bytes_key(i).cmp(want.as_slice()),
            // Cross-domain probe: keep the order total so the search ends.
            (KeyKind::Bytes, LowCardKey::Fixed(_)) => std::cmp::Ordering::Greater,
            (_, LowCardKey::Bytes(_)) => std::cmp::Ordering::Less,
            (_, LowCardKey::Fixed(want)) => self.fixed_key(i).order(want),
        }
    }

    /// First index whose key is `>= key`.
    fn lower_bound(&self, key: &LowCardKey) -> usize {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.compare_at(mid, key) == std::cmp::Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// First index whose key is `> key`.
    fn upper_bound(&self, key: &LowCardKey) -> usize {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.compare_at(mid, key) == std::cmp::Ordering::Greater {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    }

    /// The ascending unique keys (`GetUniqueKeysPtr`) of a `u64` chunk; `None`
    /// when empty or for any other kind.
    pub fn unique_keys(&self) -> Option<Vec<u64>> {
        if self.count == 0 || self.kind != KeyKind::U64 {
            return None;
        }
        Some(
            (0..self.count)
                .map(|i| match self.fixed_key(i) {
                    Key::U64(value) => value,
                    _ => 0,
                })
                .collect(),
        )
    }

    /// The ascending unique keys, whatever the kind.
    pub fn unique_keys_typed(&self) -> Option<Vec<LowCardKey>> {
        if self.count == 0 {
            None
        } else {
            Some((0..self.count).filter_map(|i| self.key_at(i)).collect())
        }
    }

    /// All offsets stored for `key`. Accepts a `u64` (the port's order-mapped
    /// key), a [`Key`], or a [`LowCardKey`] by value or reference.
    pub fn lookup(&self, key: impl Into<LowCardKey>) -> Vec<u32> {
        let key = key.into();
        let lo = self.lower_bound(&key);
        if lo >= self.count || self.compare_at(lo, &key) != std::cmp::Ordering::Equal {
            return Vec::new();
        }
        self.bitmap_at(lo)
    }

    /// All offsets whose key lies in the inclusive range `[lo, hi]`.
    pub fn range(&self, lo: impl Into<LowCardKey>, hi: impl Into<LowCardKey>) -> Vec<u32> {
        let (lo, hi) = (lo.into(), hi.into());
        if self.count == 0 || lo.compare(&hi) == std::cmp::Ordering::Greater {
            return Vec::new();
        }
        let begin = self.lower_bound(&lo);
        let stop = self.upper_bound(&hi);
        self.bitmaps()
            .skip(begin)
            .take(stop - begin)
            .flat_map(|bytes| decode_bitmap(bytes).unwrap_or_default())
            .collect()
    }

    /// Every segment offset the chunk holds, ascending and de-duplicated.
    pub fn offsets(&self) -> Vec<u32> {
        let mut out: Vec<_> = self
            .bitmaps()
            .flat_map(|bytes| decode_bitmap(bytes).unwrap_or_default())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    fn bitmap_at(&self, i: usize) -> Vec<u32> {
        self.bitmaps()
            .nth(i)
            .and_then(|bytes| decode_bitmap(bytes).ok())
            .unwrap_or_default()
    }

    fn bitmaps(&self) -> impl Iterator<Item = &[u8]> {
        let mut rest = self.map.get(4 + self.keys_len()..).unwrap_or_default();
        std::iter::from_fn(move || {
            let size = usize::try_from(i32::from_le_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
            let (record, next) = rest.get(4..)?.split_at_checked(size)?;
            rest = next;
            // WriteAdv stores a count and a nested serialized bitmap size.
            let size =
                usize::try_from(i32::from_le_bytes(record.get(4..8)?.try_into().ok()?)).ok()?;
            record.get(8..)?.get(..size)
        })
        .take(self.count)
    }
}

#[cfg(test)]
#[path = "secondary_lowcard_tests_ut.rs"]
mod tests;
