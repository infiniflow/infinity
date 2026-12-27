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

//! Read-only typed windows over an owned byte mapping.
//!
//! An index loaded from a chunk keeps its arrays as windows into the mapped
//! file, with the owner `Arc` in the same value so dropping the window drops
//! the mapping only after its last reader. One generic type carries that
//! self-referential shape for every element type.

use std::sync::Arc;

/// A typed slice window into a mapping kept alive by `owner`.
pub struct MappedSlice<T: 'static> {
    owner: Arc<dyn AsRef<[u8]> + Send + Sync>,
    ptr: *const T,
    len: usize,
}

impl<T> Clone for MappedSlice<T> {
    fn clone(&self) -> Self {
        Self {
            owner: Arc::clone(&self.owner),
            ptr: self.ptr,
            len: self.len,
        }
    }
}

impl<T> std::fmt::Debug for MappedSlice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedSlice")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<T> MappedSlice<T> {
    /// Records a window over `ptr`/`len`, which must point into `owner`'s
    /// mapping and stay valid for as long as `owner` keeps it mapped.
    pub fn from_raw(owner: Arc<dyn AsRef<[u8]> + Send + Sync>, ptr: *const T, len: usize) -> Self {
        Self { owner, ptr, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[allow(unsafe_code)]
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: `owner` keeps the mapping alive for `&self`; the bytes are
        // immutable (a chunk is published by rename); `ptr`/`len` were checked
        // by the constructor.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl<T: bytemuck::Pod> MappedSlice<T> {
    /// A window over `bytes`, which must cast to `T` inside `owner`'s mapping.
    pub fn new(owner: Arc<dyn AsRef<[u8]> + Send + Sync>, bytes: &[u8]) -> Option<Self> {
        let values: &[T] = bytemuck::try_cast_slice(bytes).ok()?;
        Some(Self::from_raw(owner, values.as_ptr(), values.len()))
    }
}

impl<T> std::ops::Deref for MappedSlice<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: PartialEq> PartialEq for MappedSlice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

// SAFETY: the only shared state is the `Arc` (already `Send + Sync`) and a
// pointer into immutable memory that the `Arc` keeps alive.
#[allow(unsafe_code)]
unsafe impl<T: Sync> Send for MappedSlice<T> {}
#[allow(unsafe_code)]
unsafe impl<T: Sync> Sync for MappedSlice<T> {}

/// A `Vec` while building, a typed window once loaded.
#[derive(Clone, Debug)]
pub enum OwnedMapped<T: 'static, M> {
    Owned(Vec<T>),
    Mapped(M),
}

impl<T: 'static, M> Default for OwnedMapped<T, M> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<T: 'static + PartialEq, M: std::ops::Deref<Target = [T]>> PartialEq for OwnedMapped<T, M> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: 'static, M: std::ops::Deref<Target = [T]>> OwnedMapped<T, M> {
    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(m) => m,
        }
    }
}

impl<T: 'static, M: std::ops::Deref<Target = [T]>> std::ops::Deref for OwnedMapped<T, M> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

/// Common addressing for a record table mapped into a chunk file.
#[derive(Clone)]
pub struct MappedRecordWindow {
    owner: common::ByteBacking,
    at: usize,
    record_size: usize,
    extra: usize,
    n: usize,
}

impl std::fmt::Debug for MappedRecordWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt_mapped_records(f, self.n, self.record_size)
    }
}

impl PartialEq for MappedRecordWindow {
    fn eq(&self, other: &Self) -> bool {
        self.n == other.n && self.record_size == other.record_size && self.extra == other.extra
    }
}

impl MappedRecordWindow {
    pub fn new(
        records: &[u8],
        owner: common::ByteBacking,
        record_size: usize,
        extra: usize,
        n: usize,
    ) -> Self {
        let base = owner.as_ref().as_ref().as_ptr() as usize;
        let at = records.as_ptr() as usize - base;
        Self {
            owner,
            at,
            record_size,
            extra,
            n,
        }
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn record_size(&self) -> usize {
        self.record_size
    }

    pub fn owner(&self) -> common::ByteBacking {
        std::sync::Arc::clone(&self.owner)
    }

    /// The 16-byte numeric head and variable `extra`-byte tail of record `i`.
    pub fn record_parts(&self, index: usize) -> Option<(&[u8], &[u8])> {
        if index >= self.n {
            return None;
        }
        let bytes = self.owner.as_ref().as_ref();
        let start = self.at + index * self.record_size;
        Some((
            bytes.get(start..start + 16)?,
            bytes.get(start + 16..start + 16 + self.extra)?,
        ))
    }
}

/// A mapping-backed record table whose record `i` is read on demand.
pub trait MappedRecordsSource<T> {
    fn mapped_len(&self) -> usize;
    fn mapped_record(&self, index: usize) -> Option<T>;
}

/// Records either owned in a `Vec` or read from a mapping.
#[derive(Clone, Debug, PartialEq)]
pub enum RecordSet<T, M> {
    Owned(Vec<T>),
    Mapped(M),
}

impl<T, M: MappedRecordsSource<T>> RecordSet<T, M> {
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Mapped(m) => m.mapped_len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_owned(&self) -> Option<&[T]> {
        match self {
            Self::Owned(v) => Some(v),
            Self::Mapped(_) => None,
        }
    }
}

impl<T: Clone, M: MappedRecordsSource<T>> RecordSet<T, M> {
    pub fn get(&self, index: usize) -> Option<T> {
        match self {
            Self::Owned(v) => v.get(index).cloned(),
            Self::Mapped(m) => m.mapped_record(index),
        }
    }
}

/// Shared `Debug` body for a mapped record table.
pub fn fmt_mapped_records(
    f: &mut std::fmt::Formatter<'_>,
    n: usize,
    record_size: usize,
) -> std::fmt::Result {
    f.debug_struct("MappedRecords")
        .field("n", &n)
        .field("record_size", &record_size)
        .finish_non_exhaustive()
}

/// A store that can load `n` fixed-size records and report its stride.
pub trait QuantizedStoreLoad: Sized {
    fn quantized_record_size(&self) -> usize;
    fn quantized_load_records(
        &mut self,
        records: &[u8],
        backing: Option<common::ByteBacking>,
        n: usize,
    ) -> Option<()>;
}

/// Loads a store from `bytes` starting at `at`, advancing by its records.
pub fn load_from_bytes<S: QuantizedStoreLoad>(
    mut store: S,
    at: usize,
    bytes: &[u8],
    n: usize,
) -> Option<(S, usize)> {
    let record = store.quantized_record_size();
    store.quantized_load_records(&bytes[at..], None, n)?;
    Some((store, at + n * record))
}

/// Returns `record` when `records` holds at least `n` complete records.
pub(crate) fn check_record_buffer(records: &[u8], record: usize, n: usize) -> Option<usize> {
    (records.len() >= n * record).then_some(record)
}

/// Validates a record buffer and builds its mapped window when `backing` is
/// present, returning the validated record size and optional window.
pub(crate) fn load_record_backing(
    records: &[u8],
    backing: Option<common::ByteBacking>,
    record: usize,
    stride: usize,
    n: usize,
) -> Option<(usize, Option<MappedRecordWindow>)> {
    let record = check_record_buffer(records, record, n)?;
    let window = backing.map(|owner| MappedRecordWindow::new(records, owner, record, stride, n));
    Some((record, window))
}
