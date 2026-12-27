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

//! In-memory secondary-index chunk builders.
//!
//! Port of the two `SecondaryIndexDataBase` implementations in
//! `src/storage/secondary_index/secondary_index_data_impl.cpp`:
//!
//! * [`HighCardinalityIndex`] — the reference's `SecondaryIndexDataHighCardinalityT`:
//!   a sorted `(key, segment offset)` array plus the PGM saved by
//!   [`crate::secondary_segment::write_secondary_segment`]. The base class
//!   reports no unique-key view (`GetUniqueKeyCount` returns 0,
//!   `GetUniqueKeysPtr` returns nullptr).
//! * [`LowCardinalityIndex`] — `SecondaryIndexDataLowCardinalityT`: one sorted
//!   unique-key array plus one Roaring bitmap of offsets per key, saved by
//!   [`crate::secondary_lowcard::write_lowcard_segment`].
//!
//! Keys are the reference's `OrderedKeyType` widened to `u64`; the executor
//! already stores every column's ordered key as a `u64` (integers sign-flipped,
//! floating point bit-ordered, VARCHAR hashed), so the layout matches
//! [`crate::secondary_segment`]'s fixed-width key array.

use std::collections::BTreeMap;
use std::path::Path;

use roaring::RoaringBitmap;

use crate::format::FormatError;
use crate::secondary_lowcard::{write_lowcard_segment, LowCardKey, LowCardReader};
use crate::secondary_segment::{write_secondary_segment, Key, SecondarySegmentReader};

/// Order-preserving map of a signed integer into `u64`: `i64::MIN` -> 0.
pub fn ordered_i64(value: i64) -> u64 {
    (value as u64) ^ (1u64 << 63)
}

/// Order-preserving map of a finite float into `u64`.
pub fn ordered_f64(value: f64) -> u64 {
    let bits = value.to_bits();
    if bits & (1u64 << 63) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    }
}

/// C++ `SecondaryIndexDataHighCardinalityT`.
#[derive(Debug, Default)]
pub struct HighCardinalityIndex {
    entries: Vec<(u64, u32)>,
}

impl HighCardinalityIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// `InsertData`: the reference receives a `multimap` already ordered by key.
    pub fn insert_data(&mut self, entries: impl IntoIterator<Item = (u64, u32)>) {
        self.entries = entries.into_iter().collect();
        self.entries.sort_unstable_by_key(|(key, _)| *key);
    }

    pub fn row_count(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> &[(u64, u32)] {
        &self.entries
    }

    /// `SecondaryIndexDataBase::GetUniqueKeyCount` — the high-cardinality
    /// variant keeps no unique-key view.
    pub fn unique_key_count(&self) -> u32 {
        0
    }

    /// `SecondaryIndexDataBase::GetUniqueKeysPtr` — always null here.
    pub fn unique_keys(&self) -> Option<&[u64]> {
        None
    }

    /// `SaveIndexInner`.
    pub fn save(&self, path: &Path) -> Result<(), FormatError> {
        write_secondary_segment(path, &self.entries)
    }

    /// `ReadIndexInner` into a fresh mapped chunk.
    pub fn load(path: &Path) -> Result<HighCardinalityReader, FormatError> {
        SecondarySegmentReader::open(path).map(|reader| HighCardinalityReader { reader })
    }
}

/// A high-cardinality chunk reloaded from disk.
pub struct HighCardinalityReader {
    reader: SecondarySegmentReader,
}

impl HighCardinalityReader {
    pub fn row_count(&self) -> usize {
        self.reader.len()
    }

    pub fn unique_key_count(&self) -> u32 {
        0
    }

    /// `U64` keys only: this shim models the reference's `u64`-ordered
    /// high-cardinality path. The live engine path is
    /// `infinity-executor`'s `index_lookup`/`index_range_lookup`, which pass a
    /// kind — `F32`/`F64` (raw float) and `I32`/`I64` (date/time) chunks are
    /// **not** representable through this wrapper.
    pub fn lookup(&self, key: u64) -> Vec<u32> {
        self.reader.lookup(Key::U64(key))
    }
}

/// C++ `SecondaryIndexDataLowCardinalityT`.
///
/// One `roaring::RoaringBitmap` per unique key is the reference's
/// `std::vector<Bitmap> offset_bitmaps_` (`secondary_index_data_impl.cpp:288`),
/// so `GetOffsetsForKey` is a bitmap lookup and the saved image is the same
/// portable bitmap the chunk stores.
#[derive(Debug, Default)]
pub struct LowCardinalityIndex {
    bitmaps: BTreeMap<u64, RoaringBitmap>,
}

impl LowCardinalityIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// `InsertData`: group the rows' segment offsets by key.
    pub fn insert_data(&mut self, entries: impl IntoIterator<Item = (u64, u32)>) {
        for (key, offset) in entries {
            self.bitmaps.entry(key).or_default().insert(offset);
        }
    }

    /// `GetUniqueKeyCount`.
    pub fn unique_key_count(&self) -> u32 {
        self.bitmaps.len() as u32
    }

    /// `GetUniqueKeysPtr`: ascending unique keys, `None` for an empty index.
    pub fn unique_keys(&self) -> Option<Vec<u64>> {
        if self.bitmaps.is_empty() {
            None
        } else {
            Some(self.bitmaps.keys().copied().collect())
        }
    }

    /// `GetOffsetsForKey` / `GetOffsetsForKeyPtr`: the bitmap of offsets stored
    /// for `key`.
    pub fn offsets_for_key(&self, key: u64) -> Option<&RoaringBitmap> {
        self.bitmaps.get(&key)
    }

    /// `SaveIndexInner`.
    pub fn save(&self, path: &Path) -> Result<(), FormatError> {
        let entries: Vec<(u64, Vec<u32>)> = self
            .bitmaps
            .iter()
            .map(|(key, offsets)| (*key, offsets.iter().collect()))
            .collect();
        write_lowcard_segment(path, &entries)
    }

    /// `ReadIndexInner` from a mapped chunk.
    pub fn load(path: &Path) -> Result<LowCardinalityReader, FormatError> {
        LowCardReader::open(path).map(|reader| LowCardinalityReader { reader })
    }
}

/// A low-cardinality chunk reloaded from disk.
pub struct LowCardinalityReader {
    reader: LowCardReader,
}

impl LowCardinalityReader {
    pub fn unique_key_count(&self) -> u32 {
        self.reader.len() as u32
    }

    pub fn offsets_for_key(&self, key: u64) -> Vec<u32> {
        self.reader.lookup(LowCardKey::Fixed(Key::U64(key)))
    }
}

#[cfg(test)]
#[path = "secondary_index_data_tests_ut.rs"]
mod tests;
