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

//! C++-compatible on-disk layouts (RUST_REWRITE_PLAN.md §2.6.1, task #68).
//!
//! The byte-level facts implemented here are frozen in
//! `rust_engine/docs/CPP_FORMAT_SPEC.md` (§1, §8.2, §8.3) with `file:line`
//! citations into the C++ tree. Nothing in this module invents a layout: every
//! field below is copied from that spec so a file written by this crate is
//! byte-identical to one written by the C++ engine.
//!
//! Layouts:
//!   * **data file** (`.col`, data blocks, snapshots): `u64 magic` +
//!     `u64 buffer_size` + `buffer_size` body bytes + `u64 checksum`.
//!   * **block `version` file**: raw, *no* magic/checksum —
//!     `u16 create_size` + `create_size × (u64 create_ts, i64 cumulative_row_count)`
//!     + `u16 capacity` + `capacity × u64 delete_ts`.
//!   * **column body inside `.col`**: `[data_region (data_cap_size bytes)]
//!     [null_bitmap ((capacity+7)/8 bytes)]` with **bit = 1 meaning non-NULL**.
//!   * **outline file** (`col_{id}_out`): the raw concatenation of the chunks
//!     referenced by variable-length slots; no header at all.

use ::common::TxnTimeStamp;

/// Data-file magic (`magic` in `src/storage/buffer/file_worker/data_file_worker_impl.cpp`).
pub const DATA_FILE_MAGIC: u64 = 0x00dd_3344;

/// Rows per block (`DEFAULT_BLOCK_CAPACITY` in `src/storage/definition/default_values.cppm`).
pub const DEFAULT_BLOCK_CAPACITY: usize = 8192;

/// Size of the C++ `size_t` on the 64-bit target the format is defined for.
const SIZE_OF_SIZE_T: usize = 8;

/// Errors from decoding an on-disk structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    /// The buffer is shorter than the structure requires.
    Truncated { need: usize, got: usize },
    /// The leading magic did not match [`DATA_FILE_MAGIC`].
    BadMagic(u64),
    /// A stored checksum did not match the computed one.
    Checksum { expected: u32, got: u32 },
    /// An index file could not be read or written.
    Io(String),
    /// The input violates a format invariant (e.g. a row outside the segment's
    /// `base_row_id..base_row_id + doc_count` range, which the reference's
    /// `docid_t` cannot express).
    Invalid(String),
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::Truncated { need, got } => {
                write!(f, "truncated: need {need} bytes, got {got}")
            }
            FormatError::BadMagic(m) => write!(f, "bad data-file magic: {m:#x}"),
            FormatError::Checksum { expected, got } => {
                write!(
                    f,
                    "checksum mismatch: expected {expected:#010x}, got {got:#010x}"
                )
            }
            FormatError::Io(msg) => write!(f, "index file i/o: {msg}"),
            FormatError::Invalid(msg) => write!(f, "invalid index structure: {msg}"),
        }
    }
}

impl std::error::Error for FormatError {}

/// Opens an index data file through the store-aware mapping facade, wrapping
/// an I/O failure as [`FormatError::Io`].
pub fn open_mapped_file(path: &Path) -> Result<crate::mapped::MappedFile, FormatError> {
    crate::chunk_store::open_file(path)
        .map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))
}

// ---------------------------------------------------------------------------
// §1 — generic data file (`DataFileWorker`)
// ---------------------------------------------------------------------------

/// Frames `body` as a C++ data file: `magic` + `buffer_size` + body + `checksum`.
///
/// The C++ writer sets the data size to exactly `buffer_size` (no padding), and
/// the checksum field is written as `0`.
pub fn encode_data_file(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + SIZE_OF_SIZE_T + body.len() + 8);
    out.extend_from_slice(&DATA_FILE_MAGIC.to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&0u64.to_le_bytes());
    out
}

/// The body of a data file written by [`encode_data_file`] (or by C++),
/// borrowed from `buf`.
///
/// A reader that mapped the file decodes straight out of the mapping: the body
/// is a slice of the page cache, not a copy of it.
pub fn data_file_body(buf: &[u8]) -> Result<&[u8], FormatError> {
    let header = 8 + SIZE_OF_SIZE_T;
    if buf.len() < header + 8 {
        return Err(FormatError::Truncated {
            need: header + 8,
            got: buf.len(),
        });
    }
    let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap());
    if magic != DATA_FILE_MAGIC {
        return Err(FormatError::BadMagic(magic));
    }
    let buffer_size = u64::from_le_bytes(buf[8..header].try_into().unwrap()) as usize;
    if buf.len() < header + buffer_size + 8 {
        return Err(FormatError::Truncated {
            need: header + buffer_size + 8,
            got: buf.len(),
        });
    }
    Ok(&buf[header..header + buffer_size])
}

/// Returns the body of a data file written by [`encode_data_file`] (or by C++).
pub fn decode_data_file(buf: &[u8]) -> Result<Vec<u8>, FormatError> {
    Ok(data_file_body(buf)?.to_vec())
}

// ---------------------------------------------------------------------------
// §8.2 — per-block `version` file (`BlockVersion`)
// ---------------------------------------------------------------------------

/// One append batch in the `version` file: the commit timestamp plus the
/// **cumulative** row count after that append.
///
/// `Pod` because a mapped version reads these records in place: the on-disk form
/// is exactly this struct's bytes, and `#[repr(C)]` makes that layout explicit
/// rather than incidental.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct VersionCreate {
    pub create_ts: TxnTimeStamp,
    pub cumulative_row_count: i64,
}

/// The create records of a `version` file: owned while a block is written,
/// borrowed from the mapping while it is read.
///
/// The same split as [`DeletedSlots`], and for the same reason - but the win is
/// different. A block has one create record per append, so the array is small
/// (16 B for a block written in one go, 2 KiB for one filled by 128 small
/// appends); what it costs is not the memory but the **allocation** on every
/// block open. Measured (release): 6.5 us per decode with the allocation, 37-450
/// ns without.
#[derive(Debug, Clone)]
pub enum CreatedRecords {
    /// A block under construction: mutable.
    Owned(Vec<VersionCreate>),
    /// The create section of a mapped `version` file.
    Mapped(MappedCreates),
}

impl Default for CreatedRecords {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl PartialEq for CreatedRecords {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|i| self.get(i) == other.get(i))
    }
}

impl Eq for CreatedRecords {}

type MappedOwner = common::ByteBacking;

fn mapped_window_fits(owner: &MappedOwner, at: usize, len: usize, item_size: usize) -> Option<()> {
    let end = at.checked_add(len.checked_mul(item_size)?)?;
    if end > owner.as_ref().as_ref().len() {
        return None;
    }
    Some(())
}

fn mapped_record_at<T: bytemuck::Pod>(
    owner: &MappedOwner,
    at: usize,
    len: usize,
    index: usize,
) -> Option<T> {
    if index >= len {
        return None;
    }
    let bytes = owner.as_ref().as_ref();
    let offset = at + index * std::mem::size_of::<T>();
    Some(bytemuck::pod_read_unaligned::<T>(
        &bytes[offset..offset + std::mem::size_of::<T>()],
    ))
}

/// A window onto the create section of a mapped `version` file.
#[derive(Clone)]
pub struct MappedCreates {
    owner: common::ByteBacking,
    /// Offset of record 0.
    at: usize,
    len: usize,
}

impl std::fmt::Debug for MappedCreates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MappedCreates(len = {})", self.len)
    }
}

impl MappedCreates {
    fn new(owner: MappedOwner, at: usize, len: usize) -> Option<Self> {
        mapped_window_fits(&owner, at, len, std::mem::size_of::<VersionCreate>())?;
        Some(Self { owner, at, len })
    }

    #[inline]
    fn record(&self, index: usize) -> Option<VersionCreate> {
        mapped_record_at(&self.owner, self.at, self.len, index)
    }
}

impl CreatedRecords {
    /// Record `index`, or `None` past the end.
    #[inline]
    pub fn get(&self, index: usize) -> Option<VersionCreate> {
        match self {
            Self::Owned(records) => records.get(index).copied(),
            Self::Mapped(records) => records.record(index),
        }
    }

    /// The newest record: the one whose `cumulative_row_count` is the block's
    /// extent. Every caller wants this far more often than the whole array.
    #[inline]
    pub fn last(&self) -> Option<VersionCreate> {
        self.get(self.len().checked_sub(1)?)
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Owned(records) => records.len(),
            Self::Mapped(records) => records.len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The records in order.
    ///
    /// An owned array yields its slice directly; a mapped one yields the records
    /// one at a time, read in place. Both are what a caller walking the array
    /// (a block rewrite re-encoding it, a scan computing an extent) expects.
    pub fn iter(&self) -> impl Iterator<Item = VersionCreate> + '_ {
        (0..self.len()).filter_map(move |index| self.get(index))
    }

    /// The records as a vector, materialising a mapped section first. Only a
    /// caller that needs the whole array should use this.
    pub fn to_vec(&self) -> Vec<VersionCreate> {
        match self {
            Self::Owned(records) => records.clone(),
            Self::Mapped(_) => (0..self.len()).filter_map(|i| self.get(i)).collect(),
        }
    }

    /// Pushes a record, for a block under construction. A mapped version is
    /// never appended to.
    fn push(&mut self, record: VersionCreate) {
        if let Self::Owned(records) = self {
            records.push(record);
        }
    }
}

/// The per-slot delete stamps of a `version` file: `0` means a live row.
///
/// Stored two ways because the two paths need different things. A block **being
/// written** mutates them, so it owns a `Vec`. A block **being read** needs the
/// whole array only to answer `deleted(slot)`, and the file is already in a
/// read-only mapping - so the bytes are borrowed and each slot is read where it
/// lies.
///
/// A mapping keeps the 64 KiB of a block's delete array in the page cache
/// instead of in the heap, and it does so with **no alignment requirement**:
/// the array starts at `2 + 16 * creates + 2` in the file, which is 4-byte
/// aligned but never 8 (measured for every `creates` from 1 to 6), so the reads
/// are unaligned. That is free on x86-64; on a target where it is not, the fix
/// is to align the section in the writer, not to copy here.
#[derive(Clone)]
pub enum DeletedSlots {
    /// A block under construction: mutable, one `u64` per slot.
    Owned(Vec<TxnTimeStamp>),
    /// The delete section of a mapped `version` file, read in place.
    Mapped(MappedSlots),
}

impl Default for DeletedSlots {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl std::fmt::Debug for DeletedSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(slots) => f.debug_tuple("Owned").field(slots).finish(),
            Self::Mapped(slots) => write!(f, "Mapped(len = {})", slots.len),
        }
    }
}

/// Compares by content, so a mapped version equals the owned one it was read
/// into - which is what a round-trip test asserts.
impl PartialEq for DeletedSlots {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        (0..self.len()).all(|slot| self.stamp(slot) == other.stamp(slot))
    }
}

impl Eq for DeletedSlots {}

/// A window onto the delete section of a mapped `version` file.
///
/// `Debug` is hand-written below because the owner is a trait object.
///
/// Holds the mapping (so it stays alive) and where the section starts; the
/// length is the block capacity the file declared.
#[derive(Clone)]
pub struct MappedSlots {
    /// Keeps the mapping alive. `Arc<dyn AsRef<[u8]>>` for the same reason the
    /// index chunk readers use it: the owner is a `MappedFile` or a caller's
    /// `Mmap`, and neither is nameable here.
    owner: common::ByteBacking,
    /// Offset of slot 0 within the mapping.
    at: usize,
    /// Number of slots.
    len: usize,
}

impl MappedSlots {
    /// A window starting at `at`, `len` slots long, kept alive by `owner`.
    ///
    /// `None` when the window does not fit the mapping: a truncated `version`
    /// file means the record and the bytes disagree, which the caller must not
    /// paper over with a zero-filled tail.
    pub fn new(owner: MappedOwner, at: usize, len: usize) -> Option<Self> {
        mapped_window_fits(&owner, at, len, std::mem::size_of::<TxnTimeStamp>())?;
        Some(Self { owner, at, len })
    }

    #[inline]
    fn slot(&self, index: usize) -> Option<TxnTimeStamp> {
        mapped_record_at(&self.owner, self.at, self.len, index)
    }
}

impl DeletedSlots {
    /// The delete stamp of `slot`, `None` past the end.
    ///
    /// Unlike [`Self::stamp`] this returns a reference, which a mapped slot
    /// cannot give - it is decoded from the mapping on demand. A mapped slot
    /// therefore reports `Some` only through `stamp`; callers that need the
    /// value (all of them) use `stamp`, and this exists for the `Vec`-shaped
    /// call sites that predate the mapped form.
    ///
    /// **Do not use this for visibility checks**: `None` here means "past the
    /// end" for an owned array but "cannot be returned" for a mapped one, and a
    /// caller treating both as "live" is how a mapped block lost its tombstones.
    /// Use [`Self::stamp`].
    #[inline]
    pub fn get(&self, slot: usize) -> Option<&TxnTimeStamp> {
        match self {
            Self::Owned(slots) => slots.get(slot),
            Self::Mapped(_) => None,
        }
    }

    /// The delete stamp of `slot`; `0` (live) past the end.
    ///
    /// The one accessor every visibility decision must go through: it answers
    /// the same for an owned and a mapped section.
    #[inline]
    pub fn stamp(&self, slot: usize) -> TxnTimeStamp {
        match self {
            Self::Owned(slots) => slots.get(slot).copied().unwrap_or(0),
            Self::Mapped(slots) => slots.slot(slot).unwrap_or(0),
        }
    }

    pub fn len(&self) -> usize {
        if let Self::Mapped(slots) = self {
            return slots.len;
        }
        let Self::Owned(slots) = self else {
            unreachable!()
        };
        slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many slots carry a non-zero stamp (a tombstone).
    ///
    /// The count a test or a sanity check wants; it walks the slots without
    /// copying them, so it is also what a mapped version should use instead of
    /// materialising the array.
    pub fn nonzero_count(&self) -> usize {
        (0..self.len())
            .filter(|slot| self.stamp(*slot) != 0)
            .count()
    }

    /// The slots as a slice, materialising a mapped section first. Only a caller
    /// that needs the whole array should use this; the per-slot accessors above
    /// never copy.
    pub fn to_vec(&self) -> Vec<TxnTimeStamp> {
        match self {
            Self::Owned(slots) => slots.clone(),
            Self::Mapped(slots) => (0..slots.len)
                .map(|slot| slots.slot(slot).unwrap_or(0))
                .collect(),
        }
    }
}

/// The serialized form of a block's `version` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockVersionFile {
    pub created: CreatedRecords,
    /// One entry per block slot (length = block capacity); `0` = live row.
    pub deleted: DeletedSlots,
}

impl BlockVersionFile {
    /// Row count stored in the final `created` entry.
    pub fn row_count(&self) -> usize {
        self.created
            .last()
            .map(|c| c.cumulative_row_count as usize)
            .unwrap_or(0)
    }

    /// [`Self::row_count`] with a negative counter clamped to zero.
    pub fn row_count_clamped(&self) -> usize {
        self.created
            .last()
            .map_or(0, |c| c.cumulative_row_count.max(0) as usize)
    }

    /// Builds the file from `(create_ts, batch_rows)` pairs and the capacity the
    /// block was created with (the C++ `deleted_` array is always that long).
    pub fn new(batches: &[(TxnTimeStamp, u32)], capacity: usize) -> Self {
        let mut created = CreatedRecords::Owned(Vec::with_capacity(batches.len()));
        let mut cumulative = 0i64;
        for (ts, rows) in batches {
            cumulative += i64::from(*rows);
            created.push(VersionCreate {
                create_ts: *ts,
                cumulative_row_count: cumulative,
            });
        }
        Self {
            created,
            deleted: DeletedSlots::Owned(vec![0; capacity]),
        }
    }

    /// Marks `offset` deleted at `ts` (the block capacity already sized `deleted`).
    ///
    /// Only a block under construction is mutated, and that one owns its slots;
    /// a mapped `version` is never written through, so this is a no-op there.
    pub fn delete(&mut self, offset: usize, ts: TxnTimeStamp) {
        if let DeletedSlots::Owned(slots) = &mut self.deleted {
            if offset < slots.len() {
                slots[offset] = ts;
            }
        }
    }

    /// Heap bytes this decoded version holds, so a cache of blocks can charge
    /// it: `deleted` is one timestamp per block slot - 64 KiB for the
    /// 8192-slot blocks - and that is real allocator memory per cached block,
    /// not page cache behind a mapping.
    pub fn heap_bytes(&self) -> usize {
        // A mapped delete section is page cache, not heap: only the created
        // records and (for a block being written) the slot array cost memory.
        let deleted = match &self.deleted {
            DeletedSlots::Owned(slots) => slots.capacity() * std::mem::size_of::<TxnTimeStamp>(),
            DeletedSlots::Mapped(_) => 0,
        };
        // Both sections are page cache once the version is mapped, so a mapped
        // version holds no heap at all.
        deleted
            + match &self.created {
                CreatedRecords::Owned(records) => {
                    records.capacity() * std::mem::size_of::<VersionCreate>()
                }
                CreatedRecords::Mapped(_) => 0,
            }
    }

    /// Serializes exactly as C++ `BlockVersion::SaveToFile` does.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.created.len() * 16 + 2 + self.deleted.len() * 8);
        // `BlockOffset create_size` (u16 LE).
        out.extend_from_slice(&(self.created.len() as u16).to_le_bytes());
        for index in 0..self.created.len() {
            let c = self.created.get(index).expect("index below len");
            out.extend_from_slice(&c.create_ts.to_le_bytes()); // TxnTimeStamp = u64
            out.extend_from_slice(&c.cumulative_row_count.to_le_bytes()); // i64
        }
        // `BlockOffset capacity` (u16 LE) then one u64 per slot.
        out.extend_from_slice(&(self.deleted.len() as u16).to_le_bytes());
        match &self.deleted {
            DeletedSlots::Owned(slots) => {
                for ts in slots {
                    out.extend_from_slice(&ts.to_le_bytes());
                }
            }
            DeletedSlots::Mapped(slots) => {
                // A mapped version is re-encoded only when a block is rewritten;
                // the slots are read back out of the mapping for it.
                for index in 0..slots.len {
                    out.extend_from_slice(&slots.slot(index).unwrap_or(0).to_le_bytes());
                }
            }
        }
        out
    }

    /// Parses a `version` file into owned arrays. Note there is no magic or
    /// checksum to validate.
    ///
    /// A reader that already holds the file in a mapping should call
    /// [`Self::decode_mapped`] instead: this one copies the delete section into
    /// the heap, which for an 8192-slot block is 64 KiB per block read.
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        let (created, deleted_at, capacity) = Self::parse_header(buf)?;
        let mut deleted = Vec::with_capacity(capacity);
        for slot in 0..capacity {
            let at = deleted_at + slot * std::mem::size_of::<TxnTimeStamp>();
            deleted.push(bytemuck::pod_read_unaligned::<TxnTimeStamp>(
                &buf[at..at + std::mem::size_of::<TxnTimeStamp>()],
            ));
        }
        Ok(Self {
            created: CreatedRecords::Owned(created),
            deleted: DeletedSlots::Owned(deleted),
        })
    }

    /// Parses a `version` file that is **already mapped**, borrowing its delete
    /// section instead of copying it.
    ///
    /// The created records are still decoded (they are a handful of 16-byte
    /// entries), so this costs a small `Vec`; the 64 KiB per-slot array stays in
    /// the page cache behind `backing`, which is what makes a cached block's
    /// charge nearly all mapping rather than heap.
    ///
    /// `backing` must cover `buf` - the caller maps the file and passes its own
    /// bytes, so the window holds the same owner the reader does.
    pub fn decode_mapped(buf: &[u8], backing: common::ByteBacking) -> Result<Self, FormatError> {
        // Both sections are re-derived as windows: the parse only locates them,
        // so a mapped version allocates nothing at all - which is the point of
        // this form (measured: 6.5 us per owned decode, 37-450 ns here).
        let (created_len, deleted_at, capacity) = Self::locate_sections(buf)?;
        let created = MappedCreates::new(std::sync::Arc::clone(&backing), 2, created_len).ok_or(
            FormatError::Truncated {
                need: 2 + created_len * std::mem::size_of::<VersionCreate>(),
                got: buf.len(),
            },
        )?;
        let deleted =
            MappedSlots::new(backing, deleted_at, capacity).ok_or(FormatError::Truncated {
                need: deleted_at + capacity * std::mem::size_of::<TxnTimeStamp>(),
                got: buf.len(),
            })?;
        Ok(Self {
            created: CreatedRecords::Mapped(created),
            deleted: DeletedSlots::Mapped(deleted),
        })
    }

    /// Where the two sections are, without reading either.
    ///
    /// `(create_count, deleted_at, capacity)`: the create records start right
    /// after their 2-byte count, the delete slots at `deleted_at`. Used by the
    /// mapped form, which borrows both instead of decoding them.
    fn locate_sections(buf: &[u8]) -> Result<(usize, usize, usize), FormatError> {
        if buf.len() < 2 {
            return Err(FormatError::Truncated {
                need: 2,
                got: buf.len(),
            });
        }
        let created_len = u16::from_le_bytes(buf[0..2].try_into().unwrap()) as usize;
        let deleted_at = 2 + created_len * std::mem::size_of::<VersionCreate>() + 2;
        if buf.len() < deleted_at {
            return Err(FormatError::Truncated {
                need: deleted_at,
                got: buf.len(),
            });
        }
        let capacity =
            u16::from_le_bytes(buf[deleted_at - 2..deleted_at].try_into().unwrap()) as usize;
        Ok((created_len, deleted_at, capacity))
    }

    /// Parses the header and the create records, returning them with where the
    /// delete section starts and how many slots it holds.
    fn parse_header(buf: &[u8]) -> Result<(Vec<VersionCreate>, usize, usize), FormatError> {
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<usize, FormatError> {
            if buf.len() < *pos + n {
                return Err(FormatError::Truncated {
                    need: *pos + n,
                    got: buf.len(),
                });
            }
            let at = *pos;
            *pos += n;
            Ok(at)
        };

        let at = take(&mut pos, 2)?;
        let create_size = u16::from_le_bytes(buf[at..at + 2].try_into().unwrap()) as usize;
        let mut created = Vec::with_capacity(create_size);
        for _ in 0..create_size {
            let at = take(&mut pos, 8)?;
            let create_ts = u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
            let at = take(&mut pos, 8)?;
            let cumulative_row_count = i64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
            created.push(VersionCreate {
                create_ts,
                cumulative_row_count,
            });
        }
        let at = take(&mut pos, 2)?;
        let capacity = u16::from_le_bytes(buf[at..at + 2].try_into().unwrap()) as usize;
        // The slots themselves are not read here: the owned form copies them and
        // the mapped form borrows them, and neither needs them parsed.
        let deleted_at = pos;
        let deleted_end = deleted_at
            .checked_add(capacity * std::mem::size_of::<TxnTimeStamp>())
            .ok_or(FormatError::Truncated {
                need: deleted_at.saturating_add(1),
                got: buf.len(),
            })?;
        if buf.len() < deleted_end {
            return Err(FormatError::Truncated {
                need: deleted_end,
                got: buf.len(),
            });
        }
        Ok((created, deleted_at, capacity))
    }
}

// ---------------------------------------------------------------------------
// §8.3 — column body inside `.col` (`[data_region][null_bitmap]`)
// ---------------------------------------------------------------------------

/// A column's body as stored inside `{column_id}.col`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnBody {
    /// The fixed-width data region (`data_cap_size` bytes; shorter when fewer
    /// rows are present — the C++ buffer is capacity-sized but only the written
    /// prefix is meaningful here).
    pub data: Vec<u8>,
    /// `(capacity + 7) / 8` bytes; **bit = 1 means the row is non-NULL**.
    pub null_bitmap: Vec<u8>,
}

impl ColumnBody {
    /// Number of bytes the *capacity-sized* data region occupies.
    pub fn data_capacity_bytes(capacity: usize, slot_size: usize) -> usize {
        capacity * slot_size
    }

    /// Length of the null bitmap for `capacity` rows.
    pub fn null_bitmap_len(capacity: usize) -> usize {
        capacity.div_ceil(8)
    }

    /// Builds a body, padding the data region to `capacity * slot_size` and
    /// setting the null bitmap (bit = 1 for rows flagged `true` in `valid`).
    ///
    /// `data` must be exactly `rows * slot_size` bytes.
    pub fn build(
        capacity: usize,
        slot_size: usize,
        data: &[u8],
        valid: &[bool],
    ) -> Result<Self, FormatError> {
        Self::build_with(capacity, slot_size, data, valid, None)
    }

    /// [`Self::build`] with an explicit bitmap **coverage**.
    ///
    /// `covered = Some(n)` sets the bits of rows `[0, n)` only and leaves the
    /// tail of the last byte at zero. That is the convention of a block the
    /// reference wrote through `IMPORT`: its column vectors are created with a
    /// bitmask of exactly the imported row count, so the unused bits of the
    /// final byte stay clear — and rows appended to the same block later do
    /// **not** get a bit either (measured: `IMPORT` 100 + `INSERT` 10 leaves
    /// the bitmap at 100 bits, `0x0f` in its thirteenth byte).
    ///
    /// `None` is the `INSERT` convention: every bit of every byte the rows
    /// touch is set (see [`Self::build`]).
    pub fn build_with(
        capacity: usize,
        slot_size: usize,
        data: &[u8],
        valid: &[bool],
        covered: Option<usize>,
    ) -> Result<Self, FormatError> {
        let cap_bytes = Self::data_capacity_bytes(capacity, slot_size);
        if cap_bytes < data.len() {
            return Err(FormatError::Truncated {
                need: data.len(),
                got: cap_bytes,
            });
        }
        let mut region = vec![0u8; cap_bytes];
        region[..data.len()].copy_from_slice(data);

        // The reference writes the bitmap a byte at a time: appending `n` rows
        // at offset `o` ORs in the whole bytes `[o / 8, (o + n + 7) / 8)`, so
        // the bits *past* the last row in that final byte are set too. Only a
        // NULL row's own bit is ever cleared.
        //
        // Measured, not assumed: a 203-row block whose last three rows are
        // NULL has 203 bits set and the highest of them at row 207 - rows
        // 203..207 do not exist, and rows 200..202 do and are NULL.
        let mut null_bitmap = vec![0u8; Self::null_bitmap_len(capacity)];
        match covered {
            Some(bits) => {
                for row in 0..bits.min(valid.len()) {
                    null_bitmap[row / 8] |= 1 << (row % 8);
                }
            }
            None => {
                let bytes = valid.len().div_ceil(8).min(null_bitmap.len());
                null_bitmap[..bytes].fill(0xff);
            }
        }
        for (row, ok) in valid.iter().enumerate() {
            if !*ok {
                null_bitmap[row / 8] &= !(1 << (row % 8));
            }
        }
        Ok(Self {
            data: region,
            null_bitmap,
        })
    }

    /// Serializes as `[data_region][null_bitmap]`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() + self.null_bitmap.len());
        out.extend_from_slice(&self.data);
        out.extend_from_slice(&self.null_bitmap);
        out
    }

    /// Is row `row` non-NULL?
    pub fn is_valid(&self, row: usize) -> bool {
        common::utility::bitmap_bit(&self.null_bitmap, row)
    }
}

// ---------------------------------------------------------------------------
// §8.1 — path helpers
// ---------------------------------------------------------------------------

/// `db_{db_id}/tbl_{table_id}/seg_{segment_id}/blk_{block_id}` (decimal ids, no
/// zero padding).
pub fn block_dir(db_id: u64, table_id: u64, segment_id: u32, block_id: u16) -> String {
    format!("db_{db_id}/tbl_{table_id}/seg_{segment_id}/blk_{block_id}")
}

/// The table a data file belongs to, read from its path.
///
/// Every per-table file the engine writes lives under `db_{db}/tbl_{table}/`,
/// and this walks the components to find that one - blocks
/// (`…/tbl_{t}/seg_{s}/blk_{b}/{col}.col`) and index chunks
/// (`…/tbl_{t}/idx_{i}/seg_{s}/chunk_{n}.idx`) alike.
///
/// Returned for a memory-reclaim pass that needs to charge a mapping to the
/// table that owns it: the alternative is a registry the writers must maintain,
/// which is one more thing a new file family can forget to update. The path
/// already says it, so it is read from there.
///
/// `None` when no component is a table directory - a catalog file, a WAL
/// segment, a persistence object that holds several tables' parts, or a path
/// outside the engine root entirely. Callers treat that as "not attributable",
/// never as an error.
pub fn table_of_path(path: &std::path::Path) -> Option<u64> {
    id_of_path(path, "tbl_")
}

/// The database a data file belongs to, read from its path. See
/// [`table_of_path`].
pub fn db_of_path(path: &std::path::Path) -> Option<u64> {
    id_of_path(path, "db_")
}

fn id_of_path(path: &std::path::Path, prefix: &str) -> Option<u64> {
    for component in path.components() {
        let text = component.as_os_str().to_str()?;
        if let Some(id) = text.strip_prefix(prefix) {
            // `tbl_12` is a table; `tbl_12_tmp` is not.
            if let Ok(id) = id.parse::<u64>() {
                return Some(id);
            }
        }
    }
    None
}

/// `{column_id}.col` inside a block directory.
pub fn column_file(column_id: u64) -> String {
    format!("{column_id}.col")
}

/// `col_{column_id}_out` (outline for variable-length columns).
pub fn column_outline_file(column_id: u64) -> String {
    format!("col_{column_id}_out")
}

/// The block's `version` file name (written last).
pub const VERSION_FILE: &str = "version";

/// `db_{db_id}/tbl_{table_id}/idx_{index_id}/seg_{segment_id}`.
pub fn segment_index_dir(db_id: u64, table_id: u64, index_id: u64, segment_id: u32) -> String {
    format!("db_{db_id}/tbl_{table_id}/idx_{index_id}/seg_{segment_id}")
}

/// `chunk_{chunk_id}.idx` inside a segment-index directory.
pub fn chunk_index_file(chunk_id: u64) -> String {
    format!("chunk_{chunk_id}.idx")
}

/// A full-text index chunk base name: `ft_{rowid:016x}` (16 lowercase hex
/// digits), suffixed by the row count once chunks are merged.
pub fn fulltext_base_name(row_id: u64, merged_row_count: Option<u64>) -> String {
    match merged_row_count {
        Some(n) => format!("ft_{row_id:016x}_{n:x}"),
        None => format!("ft_{row_id:016x}"),
    }
}

/// `true` for a chunk [`fulltext_base_name`] names with its row count, i.e. one
/// `OptimizeFtIndex` produced by merging (`ft_{rowid:016x}_{rows:x}`).
///
/// The suffix is what tells a merged chunk from a plain one: both start with
/// `ft_` and 16 hex digits, and only the merged name has more after them. A
/// reader needs the distinction to resolve the state a merge's crash window
/// leaves behind - the merged chunk published while one of the sources it
/// replaced is still recorded - where the plain chunk inside the merged span is
/// the older copy.
pub fn is_merged_fulltext_base_name(base_name: &str) -> bool {
    base_name
        .strip_prefix("ft_")
        .and_then(|rest| rest.split_once('_'))
        .is_some_and(|(base, rows)| base.len() == 16 && u64::from_str_radix(rows, 16).is_ok())
}

/// The three full-text index files for a chunk base name.
pub fn fulltext_files(base_name: &str) -> [String; 3] {
    [
        format!("{base_name}.pos"),
        format!("{base_name}.dic"),
        format!("{base_name}.len"),
    ]
}

// ---------------------------------------------------------------------------
// §8.1/§8.3 — a block directory on disk
// ---------------------------------------------------------------------------

use std::path::{Path, PathBuf};

/// One column of a block: its `[data_region][null_bitmap]` body plus the raw
/// contents of the outline file (`col_{id}_out`, empty for fixed-width columns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockColumn {
    pub column_id: u64,
    pub body: ColumnBody,
    pub outline: Vec<u8>,
}

/// Block identifiers, used to build the C++ directory path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId {
    pub db_id: u64,
    pub table_id: u64,
    pub segment_id: u32,
    pub block_id: u16,
}

impl BlockId {
    /// The block directory under `root`: `db_*/tbl_*/seg_*/blk_*`.
    pub fn dir(&self, root: &Path) -> PathBuf {
        root.join(block_dir(
            self.db_id,
            self.table_id,
            self.segment_id,
            self.block_id,
        ))
    }
}

/// One column of a block as read back from disk: the raw `.col` body (i.e.
/// `[data_region][null_bitmap]`, undivided) and the outline contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBlockColumn {
    pub column_id: u64,
    pub body: Vec<u8>,
    pub outline: Vec<u8>,
}

/// A block's column payloads, **borrowed** from wherever they live: the mapping
/// of a sealed block's files (the scan path) or an in-memory copy (a block the
/// caller just built).
///
/// The decoders take `&dyn BlockColumns` so a reader never copies a column body
/// to read a cell out of it - a mapped block answers with slices of the mapping,
/// and the in-memory form answers with slices of its vectors.
pub trait BlockColumns {
    /// `(body, outline)` of `column_id`, where `body` is the
    /// `[data_region][null_bitmap]` region of the `.col` file.
    fn column(&self, column_id: u64) -> Option<(&[u8], &[u8])>;
}

impl BlockColumns for Vec<RawBlockColumn> {
    fn column(&self, column_id: u64) -> Option<(&[u8], &[u8])> {
        <[RawBlockColumn] as BlockColumns>::column(self.as_slice(), column_id)
    }
}

impl BlockColumns for [RawBlockColumn] {
    fn column(&self, column_id: u64) -> Option<(&[u8], &[u8])> {
        self.iter()
            .find(|c| c.column_id == column_id)
            .map(|c| (c.body.as_slice(), c.outline.as_slice()))
    }
}

/// Writes one block directory in the C++ layout.
///
/// Files are created in the C++ order: every column's `{id}.col` (followed by
/// its `col_{id}_out` when present), and the `version` file **last**.
///
/// Each file is synced before its rename is made durable.
pub fn write_block(
    root: &Path,
    id: BlockId,
    columns: &[BlockColumn],
    version: &BlockVersionFile,
) -> std::io::Result<PathBuf> {
    write_block_synced(root, id, columns, version, true)
}

fn prepare_block_dir(root: &Path, id: BlockId) -> std::io::Result<PathBuf> {
    let dir = root.join(block_dir(id.db_id, id.table_id, id.segment_id, id.block_id));
    create_dir_all_synced(&dir)?;
    Ok(dir)
}

/// Writes a block, optionally publishing its version and outlines through
/// the chunk store. Import staging writes those files directly.
pub fn write_block_synced(
    root: &Path,
    id: BlockId,
    columns: &[BlockColumn],
    version: &BlockVersionFile,
    use_chunk_store: bool,
) -> std::io::Result<PathBuf> {
    let dir = prepare_block_dir(root, id)?;
    for col in columns {
        write_block_column_in(&dir, col, use_chunk_store)?;
    }
    let version_bytes = version.encode();
    if use_chunk_store {
        write_synced(&dir.join(VERSION_FILE), &version_bytes)?;
    } else {
        publish_parts(&dir.join(VERSION_FILE), &[&version_bytes])?;
    }
    Ok(dir)
}

/// One column's files of a block: `{column_id}.col` and, when the column has
/// an outline, `col_{column_id}_out`.
///
/// This is what `AddColumnsDataInBlock` writes for a block that did not have
/// the column yet (`NewCatalog::AddNewBlockColumn` + the default fill,
/// `new_txn_data_impl.cpp:1294`): the file names carry the **column id**, which
/// is never recycled, so an added or dropped column needs neither a rename nor
/// a rewrite of the columns beside it.
pub fn write_block_column(root: &Path, id: BlockId, col: &BlockColumn) -> std::io::Result<PathBuf> {
    write_block_column_synced(root, id, col, true)
}

/// Writes a column, optionally publishing its outline through the chunk store.
pub fn write_block_column_synced(
    root: &Path,
    id: BlockId,
    col: &BlockColumn,
    use_chunk_store: bool,
) -> std::io::Result<PathBuf> {
    let dir = prepare_block_dir(root, id)?;
    write_block_column_in(&dir, col, use_chunk_store)?;
    Ok(dir)
}

fn write_block_column_in(
    dir: &Path,
    col: &BlockColumn,
    use_chunk_store: bool,
) -> std::io::Result<()> {
    // The header and the body go out in one write: encoding the file into a
    // second `Vec` copied the whole block (8192 rows spread over the columns)
    // a second time before `write_synced` copied it again.
    let body = col.body.encode();
    let parts: [&[u8]; 4] = [
        &DATA_FILE_MAGIC.to_le_bytes()[..],
        &(body.len() as u64).to_le_bytes()[..],
        &body,
        &0u64.to_le_bytes()[..],
    ];
    let target = dir.join(column_file(col.column_id));
    publish_parts(&target, &parts)?;
    if !col.outline.is_empty() {
        // The outline file is raw: no header, no trailer.
        let target = dir.join(column_outline_file(col.column_id));
        if use_chunk_store {
            write_synced(&target, &col.outline)?;
        } else {
            publish_parts(&target, &[&col.outline])?;
        }
    }
    Ok(())
}

/// Publishes one data file: [`write_synced_direct`] plus, on a persistence
/// profile, the object the manager publishes it as.
///
/// This is the write half of the reference's rule that **every** data file goes
/// through the persistence manager (`FileWorker::WriteToFile` →
/// `pm->Persist`, `file_worker_impl.cpp:170`; the full-text and index writers do
/// the same). With no manager installed the store is the direct-disk one and
/// this is exactly the old behaviour.
pub fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::chunk_store::chunk_store().write(path, bytes)
}

/// `VirtualStore::Open` + `Append` + atomic rename: write the file to a
/// sibling temp file, sync its data, then rename it and sync the directory.
///
/// This is the raw primitive that bypasses the chunk store: [`write_synced`]
/// publishes through the store and both of its backends bottom out here, so a
/// direct-disk profile behaves exactly as it did before the seam existed.
///
/// Used for every file a checkpoint publishes: block columns here and the
/// index chunks in `executor::blocks`. The reference's file workers sync
/// each file they finish (`FileWorker::WriteToFile`,
/// `memory_indexer_impl.cpp:535-536,762-763`, `column_index_merger_impl.cpp:151-152`),
/// so a chunk named by a catalog record is on disk, not just in the page cache.
///
/// The bytes go to a sibling temp file that is renamed over `path`. A block is
/// rewritten **in place** when a commit re-publishes its rows (`ALTER TABLE
/// ADD/DROP COLUMN`, an update), while readers hold an `mmap` of it
/// (`buffer::MappedFile` maps block columns and index chunks, and the mapping
/// outlives the catalog's map cache); truncating the file under a live mapping
/// raises SIGBUS. The rename swaps the directory entry, so whoever mapped the
/// old file keeps a valid inode (measured: the periodic checkpoint died with
/// SIGBUS inside `MappedBlock::column` while a client's `ADD COLUMN` rewrite
/// truncated `blk_0/0.col`).
pub fn write_synced_direct(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    publish_parts(path, &[bytes])
}

/// [`write_synced_direct`] for bytes that are **produced while they are
/// written**, returning how many there were.
///
/// A spann chunk is one segment's tree - tens of MB at 1536d - and
/// `knn_index::spann::writer::write_to` streams it precisely so it never has to
/// be resident: buffering it here just to hand the store a slice would undo
/// that. Like the buffered writer, it syncs the completed file before rename.
pub fn write_synced_stream(
    path: &Path,
    produce: &mut dyn FnMut(&mut dyn std::io::Write) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    use std::io::Write;
    publish_file(path, |file| {
        let mut out = ByteCount {
            inner: std::io::BufWriter::with_capacity(1 << 20, file),
            written: 0,
        };
        produce(&mut out)?;
        out.flush()?;
        Ok(out.written)
    })
}

/// A sink that counts what passed through it.
struct ByteCount<W> {
    inner: W,
    written: u64,
}

impl<W: std::io::Write> std::io::Write for ByteCount<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Writes and syncs `parts` before publishing them as one file.
pub fn publish_parts(path: &Path, parts: &[&[u8]]) -> std::io::Result<()> {
    use std::io::Write;
    publish_file(path, |mut file| {
        for part in parts {
            file.write_all(part)?;
        }
        Ok(())
    })
}

fn publish_file<T>(
    path: &Path,
    write: impl FnOnce(&std::fs::File) -> std::io::Result<T>,
) -> std::io::Result<T> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".{}.tmp{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let publish = || -> std::io::Result<T> {
        let file = std::fs::File::create(&tmp)?;
        let result = write(&file)?;
        file.sync_data()?;
        std::fs::rename(&tmp, path)?;
        sync_parent(path)?;
        Ok(result)
    };
    let result = publish();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Writes a format file after creating its parent directory, through the store
/// (`write_synced`) or directly (`write_synced_direct`), reporting errors as
/// [`FormatError::Io`] with the path.
pub fn write_format_file(path: &Path, bytes: &[u8], direct: bool) -> Result<(), FormatError> {
    if let Some(parent) = path.parent() {
        create_dir_all_synced(parent)
            .map_err(|e| FormatError::Io(format!("{}: {e}", parent.display())))?;
    }
    let result = if direct {
        write_synced_direct(path, bytes)
    } else {
        write_synced(path, bytes)
    };
    result.map_err(|e| FormatError::Io(format!("{}: {e}", path.display())))
}

/// Creates the directory and confirms its ancestor entries are durable.
pub fn create_dir_all_synced(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    create_dir_synced(dir, &sync_parent).map(|_| ())
}

#[derive(Default, PartialEq, Eq)]
enum DirectoryBarrier {
    #[default]
    Unconfirmed,
    NewEntry,
    Confirmed,
}

type DirectoryBarriers = std::collections::HashMap<
    std::path::PathBuf,
    std::sync::Arc<std::sync::Mutex<DirectoryBarrier>>,
>;
static BARRIERS: std::sync::LazyLock<std::sync::Mutex<DirectoryBarriers>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

fn create_dir_synced(
    dir: &Path,
    sync: &impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    // Confirm entries once per process, including those left in the kernel
    // cache by an earlier process whose parent sync failed.
    let dir = canonical_dir(dir, sync)?;
    let barrier = BARRIERS
        .lock()
        .unwrap()
        .entry(dir.clone())
        .or_default()
        .clone();
    let mut state = barrier.lock().unwrap();
    let exists = dir.is_dir();
    if *state != DirectoryBarrier::Confirmed || !exists {
        confirm_directory_entry(&dir, exists, &mut state, sync)?;
    }
    Ok(dir)
}

fn canonical_dir(
    dir: &Path,
    sync: &impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    use std::io::ErrorKind;
    use std::path::Component;

    // Canonical names make different spellings, including symlinked parents,
    // coordinate on the same entry. Resolve `..` only after its preceding
    // directory exists so traversal through a symlink follows the filesystem.
    match dir.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let Some(parent) = dir.parent() else {
                return Err(error);
            };
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let parent = create_dir_synced(parent, sync)?;
            match dir.components().next_back() {
                Some(Component::Normal(name)) => Ok(parent.join(name)),
                Some(Component::ParentDir) => create_dir_synced(&parent.join(".."), sync),
                _ => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn confirm_directory_entry(
    dir: &Path,
    exists: bool,
    state: &mut DirectoryBarrier,
    sync: &impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::ErrorKind;

    // Gates are acquired only from a child toward its ancestors. The
    // process-wide registry mutex is released before any gate or I/O.
    if let Some(parent) = dir.parent() {
        create_dir_synced(parent, sync)?;
    }
    let created = if exists {
        false
    } else {
        match std::fs::create_dir(dir) {
            Ok(()) => {
                *state = DirectoryBarrier::NewEntry;
                true
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists && dir.is_dir() => false,
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = sync(dir) {
        // An existing directory under an unreadable parent is the
        // boundary provided by the filesystem owner. Inside it, every
        // new entry still needs a successful parent barrier.
        if error.kind() != ErrorKind::PermissionDenied || *state == DirectoryBarrier::NewEntry {
            if created {
                std::fs::remove_dir(dir)?;
            }
            return Err(error);
        }
    }
    *state = DirectoryBarrier::Confirmed;
    Ok(())
}

/// `fsync`s the directory holding `path`/// `fsync`s the directory holding `path`, so a rename (or an unlink) in it is
/// durable.
///
/// The barrier is what makes "the file is on the disk" mean "the entry naming
/// it is on the disk too", so a failure here is reported: a caller that cannot
/// sync the directory has not reached durability, and pretending otherwise is
/// how a chunk that never got its directory entry survives a power cut as a
/// published one. Two cases are genuinely not a barrier: a directory that does
/// not exist (`NotFound` - nothing to sync), and a platform that cannot open a
/// directory for `fsync` at all (Windows reports `PermissionDenied`), where the
/// rename is journaled by the filesystem itself.
pub fn sync_parent(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    sync_dir(dir)
}

/// Confirms a file left by an earlier restore, including its directory entry.
pub(crate) fn sync_existing_file(path: &Path, file: &std::fs::File) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_all_synced(parent)?;
    }
    file.sync_data()?;
    sync_parent(path)
}

/// [`sync_parent`] for a directory the caller names directly.
///
/// Same barrier and the same two exceptions: a directory that does not exist
/// has nothing to sync, and a platform that refuses to open one for `fsync`
/// (Windows) journals the entry itself.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    let handle = match std::fs::File::open(dir) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        #[cfg(windows)]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
        Err(error) => return Err(error),
    };
    handle.sync_all()
}

/// `{id}.col` files directly under `dir`, paired with their parsed column id.
pub(crate) fn column_files_in(dir: &Path) -> std::io::Result<Vec<(u64, std::fs::DirEntry)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(".col") else {
            continue;
        };
        let Ok(column_id) = stem.parse::<u64>() else {
            continue;
        };
        out.push((column_id, entry));
    }
    Ok(out)
}

/// Reads a block directory written by [`write_block`] (or by the C++ engine).
///
/// Returns the `version` file plus every `{id}.col` body, sorted by column id.
pub fn read_block(
    root: &Path,
    id: BlockId,
) -> std::io::Result<(BlockVersionFile, Vec<RawBlockColumn>)> {
    let dir = root.join(block_dir(id.db_id, id.table_id, id.segment_id, id.block_id));
    let version = BlockVersionFile::decode(&std::fs::read(dir.join(VERSION_FILE))?)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let mut columns = Vec::new();
    for (column_id, entry) in column_files_in(&dir)? {
        let body = decode_data_file(&std::fs::read(entry.path())?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let outline_path = dir.join(column_outline_file(column_id));
        let outline = if outline_path.exists() {
            std::fs::read(&outline_path)?
        } else {
            Vec::new()
        };
        columns.push(RawBlockColumn {
            column_id,
            body,
            outline,
        });
    }
    columns.sort_by_key(|c| c.column_id);
    Ok((version, columns))
}

/// Splits a raw `.col` body into its `[data_region][null_bitmap]` parts.
pub fn split_body(raw: &[u8], capacity: usize, slot_size: usize) -> ColumnBody {
    let cap_bytes = ColumnBody::data_capacity_bytes(capacity, slot_size);
    split_body_at(raw, cap_bytes)
}

/// Splits a raw `.col` body given the column's layout, which knows the data
/// region size for compact-bit (boolean) columns as well.
pub fn split_body_for_layout(raw: &[u8], capacity: usize, layout: ColumnLayout) -> ColumnBody {
    let cap_bytes = match layout {
        ColumnLayout::CompactBit => ColumnBody::null_bitmap_len(capacity),
        ColumnLayout::Fixed(width) | ColumnLayout::VarLen(width) => capacity * width,
    };
    split_body_at(raw, cap_bytes)
}

/// [`split_body_for_layout`] without copying: the data and NULL-bitmap regions
/// of a block module column body, as slices.
pub fn split_body_refs(raw: &[u8], capacity: usize, layout: ColumnLayout) -> (&[u8], &[u8]) {
    let cap_bytes = match layout {
        ColumnLayout::CompactBit => ColumnBody::null_bitmap_len(capacity),
        ColumnLayout::Fixed(width) | ColumnLayout::VarLen(width) => capacity * width,
    };
    let data = raw.get(..cap_bytes).unwrap_or(raw);
    let bitmap_len = raw.len().saturating_sub(cap_bytes);
    let null_bitmap = raw.get(cap_bytes..cap_bytes + bitmap_len).unwrap_or(&[]);
    (data, null_bitmap)
}

fn split_body_at(raw: &[u8], cap_bytes: usize) -> ColumnBody {
    let bitmap_len = raw.len().saturating_sub(cap_bytes);
    let data = raw.get(..cap_bytes).unwrap_or(raw).to_vec();
    let null_bitmap = raw
        .get(cap_bytes..cap_bytes + bitmap_len)
        .unwrap_or(&[])
        .to_vec();
    ColumnBody { data, null_bitmap }
}

// ---------------------------------------------------------------------------
// Date/time text -> wire/disk integers
// ---------------------------------------------------------------------------

/// Parses `YYYY-MM-DD` (or `YYYY/MM/DD`) into days since the epoch — the
/// `ColumnDate`/`ColumnDateTime` integer form.
pub fn date_to_days(s: &str) -> Option<i32> {
    let mut it = s.trim().split(['-', '/']);
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    i32::try_from(common::datetime::days_from_civil(y, m, d)).ok()
}

/// Parses `HH:MM:SS` into seconds since midnight — the `ColumnTime` form.
pub fn time_to_secs(s: &str) -> Option<i32> {
    let mut it = s.trim().split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next().unwrap_or("0").parse().ok()?;
    let sec: i64 = it.next().unwrap_or("0").parse().ok()?;
    i32::try_from(h * 3600 + m * 60 + sec).ok()
}

/// Splits `YYYY-MM-DD HH:MM:SS` into `(epoch days, seconds of day)` — the
/// `ColumnDateTime`/`ColumnTimestamp` form.
pub fn datetime_to_pair(s: &str) -> Option<(i32, i32)> {
    let (d, t) = s.trim().split_once([' ', 'T'])?;
    Some((date_to_days(d)?, time_to_secs(t)?))
}

/// Formats epoch days as `YYYY-MM-DD` (the inverse of [`date_to_days`]).
pub fn days_to_date(days: i32) -> String {
    let (y, m, d) = common::datetime::civil_from_days(i64::from(days));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Formats seconds since midnight as `HH:MM:SS` (the inverse of [`time_to_secs`]).
pub fn secs_to_time(secs: i32) -> String {
    let s = secs.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

// ---------------------------------------------------------------------------
// Outline-backed (variable-length) value parsing/encoding
// ---------------------------------------------------------------------------

/// Strips exactly one outer `[ … ]` pair (no-op when absent).
pub fn strip_one_bracket(t: &str) -> &str {
    let t = t.trim();
    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Splits array content into its top-level comma-separated segments, keeping
/// nested `[…]` groups intact (`[1,2],[3,4]` → `["[1,2]", "[3,4]"]`).
///
/// Borrowed rather than owned, and scanned by byte: a `tensorarray,100,float`
/// cell holds 1 M elements, and building a `String` per element (plus a second
/// pass to parse each one) made a five-row insert of such cells take 23 s
/// against the reference's 3 s.
pub fn split_top_level(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => depth -= 1,
            b',' if depth == 0 => {
                let segment = content[start..i].trim();
                if !segment.is_empty() {
                    out.push(segment);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let segment = content[start..].trim();
    if !segment.is_empty() {
        out.push(segment);
    }
    out
}

/// Parses a comma-separated list of numbers.
pub fn parse_flat(s: &str) -> Vec<f64> {
    s.split(',')
        .filter_map(|x| x.trim().parse::<f64>().ok())
        .collect()
}

fn parse_group(content: &str) -> Vec<Vec<f64>> {
    if !content.contains('[') {
        return vec![parse_flat(content)];
    }
    split_top_level(content)
        .iter()
        .map(|seg| parse_flat(strip_one_bracket(seg)))
        .collect()
}

/// Parses a tensor rendering into its vectors (`[[1,2],[3,4]]` → two).
pub fn parse_nested_f64(cell: &str) -> Vec<Vec<f64>> {
    let content = strip_one_bracket(cell);
    if content.trim().is_empty() {
        return Vec::new();
    }
    parse_group(content)
}

/// Parses a `TENSORARRAY` rendering into tensors of vectors.
pub fn parse_tensorarray_f64(cell: &str) -> Vec<Vec<Vec<f64>>> {
    let content = strip_one_bracket(cell);
    if content.trim().is_empty() {
        return Vec::new();
    }
    split_top_level(content)
        .iter()
        .map(|tensor| parse_group(strip_one_bracket(tensor)))
        .collect()
}

/// Packs one tensor body: each vector padded/truncated to `dim` elements.
pub fn pack_tensor_body(vectors: &[Vec<f64>], dim: usize, element_type: i32) -> Vec<u8> {
    let mut body = Vec::new();
    for v in vectors {
        if element_type == 0 {
            // `kElemBit`: a row of `dim` bits is `ceil(dim/8)` bytes, bit `k`
            // at `byte[k/8]` bit `k%8` - the same packing an `EMBEDDING(BIT, dim)`
            // body uses (`embedding_type.h:253-262`).
            let mut packed = vec![0u8; dim.div_ceil(8)];
            for k in 0..dim {
                if v.get(k).copied().unwrap_or(0.0) != 0.0 {
                    packed[k / 8] |= 1 << (k % 8);
                }
            }
            body.extend_from_slice(&packed);
            continue;
        }
        for k in 0..dim {
            push_embedding_element(&mut body, element_type, v.get(k).copied().unwrap_or(0.0));
        }
    }
    body
}

/// The `(count, outline offset)` slot of a `Tensor`/`TensorArray`/`MultiVector`
/// /`Array` column: `u64 { count : 16; file_offset : 48 }`.
///
/// §9.5 flags the bit order as **VERIFY** (it follows the compiler's bit-field
/// allocation on x86_64: the low 16 bits hold the count).
pub fn varlen_count_offset_slot(count: u64, offset: u64) -> [u8; 8] {
    ((count & 0xffff) | (offset << 16)).to_le_bytes()
}

/// The `(nnz, outline offset)` slot of a `Sparse` column: `i64 nnz` + `i64 offset`.
pub fn sparse_slot(nnz: i64, offset: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&nnz.to_le_bytes());
    out[8..].copy_from_slice(&offset.to_le_bytes());
    out
}

/// Inline length of a `Varchar`/`Json` slot (`VARCHAR_INLINE_LENGTH`, `varchar.h`).
pub const VARCHAR_INLINE_LENGTH: usize = 13;

/// Encodes one `Varchar`/`Json` slot (`varchar.h`): a 24-bit length plus a union
/// of an inline payload (at most [`VARCHAR_INLINE_LENGTH`] bytes) or a 5-byte
/// prefix and an outline offset. The payload is appended to `outline` only when
/// it does not fit inline.
///
/// The prefix is left **zero**, as the reference leaves it: its
/// `ColumnVector::AppendVarcharInner` (`column_vector_impl.cpp:2986`) sets
/// only `length_` and `vector_.file_offset_` and never fills `prefix_`, so the
/// bytes on disk are whatever the block buffer held. The reference reads a
/// long value back from the outline through `file_offset_`
/// (`GetVarcharInner`, `column_vector_impl.cpp:3006`) and never looks at the
/// prefix, so it is dead weight in the file - and writing it would make the
/// port's `.col` differ from the reference's byte for byte.
pub fn encode_varchar_slot(payload: &[u8], outline: &mut Vec<u8>) -> [u8; 16] {
    let len = payload.len() as u64 & 0x00ff_ffff;
    let mut slot = [0u8; 16];
    slot[0..3].copy_from_slice(&len.to_le_bytes()[..3]);
    if payload.len() <= VARCHAR_INLINE_LENGTH {
        slot[3..3 + payload.len()].copy_from_slice(payload);
    } else {
        let offset = outline.len() as u64;
        outline.extend_from_slice(payload);
        slot[8..16].copy_from_slice(&offset.to_le_bytes());
    }
    slot
}

/// Decodes one `Varchar`/`Json` slot, following the outline for a long payload.
pub fn decode_varchar_slot(slot: &[u8], outline: &[u8]) -> Option<Vec<u8>> {
    let s: &[u8; 16] = slot.try_into().ok()?;
    let len = (u64::from_le_bytes(s[0..8].try_into().ok()?) & 0x00ff_ffff) as usize;
    if len <= VARCHAR_INLINE_LENGTH {
        Some(s[3..3 + len].to_vec())
    } else {
        let offset = u64::from_le_bytes(s[8..16].try_into().ok()?) as usize;
        Some(outline.get(offset..offset + len)?.to_vec())
    }
}

/// How a column's values occupy the `.col` data region (spec §8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnLayout {
    /// Boolean/null: `(capacity + 7) / 8` packed bits (C++ `kCompactBit`).
    CompactBit,
    /// `capacity * n` bytes, one little-endian value per row.
    Fixed(usize),
    /// `capacity * n` bytes of slot structs; the payload lives in the outline
    /// file (C++ `kVarBuffer`).
    VarLen(usize),
}

/// Maps the SDK/wire `ColumnType` code to its `.col` layout. `None` for types
/// this module does not pack yet (embedding/tensor/… — fixed but dim-dependent).
pub fn column_layout(column_type: i32) -> Option<ColumnLayout> {
    const LAYOUTS: &[(i32, ColumnLayout)] = &[
        (0, ColumnLayout::CompactBit),  // Boolean
        (1, ColumnLayout::Fixed(1)),    // Int8
        (2, ColumnLayout::Fixed(2)),    // Int16
        (3, ColumnLayout::Fixed(4)),    // Int32
        (4, ColumnLayout::Fixed(8)),    // Int64
        (5, ColumnLayout::Fixed(4)),    // Float32
        (6, ColumnLayout::Fixed(8)),    // Float64
        (7, ColumnLayout::Fixed(2)),    // Float16
        (8, ColumnLayout::Fixed(2)),    // BFloat16
        (9, ColumnLayout::VarLen(16)),  // Varchar
        (13, ColumnLayout::VarLen(16)), // Sparse (i64 nnz + i64 offset)
        (16, ColumnLayout::Fixed(4)),   // Date
        (17, ColumnLayout::Fixed(4)),   // Time
        (18, ColumnLayout::Fixed(8)),   // DateTime
        (19, ColumnLayout::Fixed(8)),   // Timestamp
        (20, ColumnLayout::Fixed(8)),   // Interval
        (21, ColumnLayout::VarLen(8)),  // Array
        (22, ColumnLayout::VarLen(16)), // Json
        (11, ColumnLayout::VarLen(8)),  // Tensor
        (12, ColumnLayout::VarLen(8)),  // TensorArray
        (14, ColumnLayout::VarLen(8)),  // MultiVector
    ];
    LAYOUTS
        .iter()
        .find(|(code, _)| *code == column_type)
        .map(|(_, layout)| *layout)
}

/// The `.col` layout of an embedding/vector column: `dimension * element_width`
/// inline bytes per row (`kStandard`, no outline — spec §8.3).
pub fn embedding_column_layout(dimension: usize, element_width: usize) -> ColumnLayout {
    ColumnLayout::Fixed(dimension * element_width)
}

/// `EmbeddingType::EmbeddingSize` (`embedding_type.h:129-137`): a vector of
/// `dimension` elements takes `dimension * width` bytes, **except** a `BIT`
/// element, which packs to `ceil(dimension / 8)` bytes with value `j` at byte
/// `j / 8`, bit `j % 8` (LSB-first; `:253-262`). The C++ additionally requires
/// a BIT dimension to be a multiple of 8.
pub fn embedding_size(element_code: i32, dimension: usize) -> usize {
    common::types::embedding_row_size(element_code, dimension)
}

/// IEEE-754 binary16 of an `f32` (round to nearest even).
pub fn f32_to_f16_bits(f: f32) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        return sign;
    }
    if exp >= 31 {
        return sign | 0x7c00;
    }
    let half = sign | ((exp as u16) << 10) | ((mant >> 13) as u16);
    let rest = mant & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && half & 1 == 1) {
        half + 1
    } else {
        half
    }
}

/// Appends one embedding element, little-endian, for the SDK `ElementType` code.
pub fn push_embedding_element(out: &mut Vec<u8>, element_type: i32, value: f64) {
    match element_type {
        0 | 1 => out.push(value as u8),   // Bit / UInt8
        2 => out.push(value as i8 as u8), // Int8
        3 => out.extend_from_slice(&(value as i16).to_le_bytes()),
        4 => out.extend_from_slice(&(value as i32).to_le_bytes()),
        5 => out.extend_from_slice(&(value as i64).to_le_bytes()),
        7 => out.extend_from_slice(&value.to_le_bytes()),
        8 => out.extend_from_slice(&f32_to_f16_bits(value as f32).to_le_bytes()),
        // A bfloat is two bytes: the high half of the `f32`'s bits. Narrowing
        // is what makes the element half as wide as a float - without it the
        // shift's `u32` is written whole and every later element lands past
        // where the reader (`read_embedding_element`, width 2) looks.
        9 => out.extend_from_slice(&(((value as f32).to_bits() >> 16) as u16).to_le_bytes()),
        _ => out.extend_from_slice(&(value as f32).to_le_bytes()), // Float32
    }
}

/// Reads one embedding element, little-endian, for the SDK `ElementType` code.
pub fn read_embedding_element(bytes: &[u8], element_type: i32) -> Option<f64> {
    match element_type {
        0 | 1 => Some(f64::from(bytes[0])),
        2 => Some(f64::from(bytes[0] as i8)),
        3..=5 => read_integer_element(bytes, element_type),
        7..=9 => read_float_element(bytes, element_type),
        _ => read_le_f32(bytes).map(f64::from),
    }
}

fn read_le_array<const N: usize>(bytes: &[u8]) -> Option<[u8; N]> {
    bytes.try_into().ok()
}

fn read_le_u16(bytes: &[u8]) -> Option<u16> {
    read_le_array(bytes).map(u16::from_le_bytes)
}

fn read_le_i16(bytes: &[u8]) -> Option<i16> {
    read_le_array(bytes).map(i16::from_le_bytes)
}

fn read_le_i32(bytes: &[u8]) -> Option<i32> {
    read_le_array(bytes).map(i32::from_le_bytes)
}

fn read_le_i64(bytes: &[u8]) -> Option<i64> {
    read_le_array(bytes).map(i64::from_le_bytes)
}

fn read_le_f32(bytes: &[u8]) -> Option<f32> {
    read_le_array(bytes).map(f32::from_le_bytes)
}

fn read_le_f64(bytes: &[u8]) -> Option<f64> {
    read_le_array(bytes).map(f64::from_le_bytes)
}

fn read_integer_element(bytes: &[u8], element_type: i32) -> Option<f64> {
    Some(match element_type {
        3 => f64::from(read_le_i16(bytes)?),
        4 => f64::from(read_le_i32(bytes)?),
        5 => read_le_i64(bytes)? as f64,
        _ => return None,
    })
}

fn read_float_element(bytes: &[u8], element_type: i32) -> Option<f64> {
    Some(match element_type {
        7 => read_le_f64(bytes)?,
        8 => f64::from(::common::fp16::f16_bits_to_f32(read_le_u16(bytes)?)),
        9 => f64::from(::common::fp16::bf16_bits_to_f32(read_le_u16(bytes)?)),
        _ => return None,
    })
}

/// Byte width of one embedding element (bit elements are handled by the caller,
/// which packs `dimension / 8` bytes per row).
pub fn element_width(element_type: i32) -> usize {
    common::types::embedding_element_width(element_type)
}

/// Packs a **scalar** column into its `.col` body plus outline contents.
///
/// `slots[i]` is the row's already-encoded value; `None` marks a NULL (the slot
/// is zeroed and the row's null bit cleared). Rules by layout:
///   * `CompactBit` — `Some(b"\x01")` (or `b"true"`/`b"1"`) sets the bit.
///   * `Fixed(n)` — `Some` must be exactly `n` bytes, little-endian.
///   * `VarLen(16)` for `Varchar`(9)/`Json`(22) — `Some` is the UTF-8 payload:
///     at most 13 bytes are inlined in the slot, a longer one is appended to
///     the outline and the slot records `u64(24-bit length | 40-bit prefix)` plus
///     the outline offset.
///
/// Array / tensor / sparse columns carry an element count that the string
/// level does not know, so they are packed by the caller (see the wire layer's
/// `rows_to_column_fields_typed`); this function rejects them.
pub fn pack_column(
    column_type: i32,
    slots: &[Option<&[u8]>],
    capacity: usize,
) -> Result<(ColumnBody, Vec<u8>), FormatError> {
    let layout = column_layout(column_type).ok_or(FormatError::Truncated {
        need: 0,
        got: slots.len(),
    })?;
    pack_column_with_layout(column_type, layout, slots, capacity)
}

/// Like [`pack_column`] but with an explicit layout, which embedding columns
/// need because their fixed width depends on the declared dimension.
pub fn pack_column_with_layout(
    column_type: i32,
    layout: ColumnLayout,
    slots: &[Option<&[u8]>],
    capacity: usize,
) -> Result<(ColumnBody, Vec<u8>), FormatError> {
    pack_column_with_coverage(column_type, layout, slots, capacity, None)
}

fn pack_fixed_slots(
    slots: &[Option<&[u8]>],
    width: usize,
    valid: &mut Vec<bool>,
) -> Result<Vec<u8>, FormatError> {
    let err = || FormatError::Truncated {
        need: 0,
        got: slots.len(),
    };
    let mut data = Vec::with_capacity(slots.len() * width);
    for v in slots {
        valid.push(v.is_some());
        match v {
            Some(bytes) if bytes.len() == width => data.extend_from_slice(bytes),
            Some(_) => return Err(err()), // wrong slot encoding
            None => data.resize(data.len() + width, 0),
        }
    }
    Ok(data)
}

/// [`pack_column_with_layout`] with an explicit null-bitmap coverage; see
/// [`ColumnBody::build_with`].
pub fn pack_column_with_coverage(
    column_type: i32,
    layout: ColumnLayout,
    slots: &[Option<&[u8]>],
    capacity: usize,
    bitmap_bits: Option<usize>,
) -> Result<(ColumnBody, Vec<u8>), FormatError> {
    let err = || FormatError::Truncated {
        need: 0,
        got: slots.len(),
    };
    let mut valid = Vec::with_capacity(slots.len());

    match layout {
        ColumnLayout::CompactBit => Ok((
            pack_bitmap_bits(slots, capacity, bitmap_bits, &mut valid),
            Vec::new(),
        )),
        ColumnLayout::Fixed(width) => {
            pack_fixed_layout(slots, width, capacity, bitmap_bits, &mut valid)
        }
        ColumnLayout::VarLen(16) if matches!(column_type, 9 | 22) => {
            pack_varchar_slots(slots, capacity, bitmap_bits, &mut valid)
        }
        ColumnLayout::VarLen(width) if !matches!(column_type, 9 | 22) => {
            pack_fixed_layout(slots, width, capacity, bitmap_bits, &mut valid)
        }
        _ => Err(err()),
    }
}

fn pack_fixed_layout(
    slots: &[Option<&[u8]>],
    width: usize,
    capacity: usize,
    bitmap_bits: Option<usize>,
    valid: &mut Vec<bool>,
) -> Result<(ColumnBody, Vec<u8>), FormatError> {
    let data = pack_fixed_slots(slots, width, valid)?;
    Ok((
        ColumnBody::build_with(capacity, width, &data, valid, bitmap_bits)?,
        Vec::new(),
    ))
}

fn pack_bitmap_bits(
    slots: &[Option<&[u8]>],
    capacity: usize,
    bitmap_bits: Option<usize>,
    valid: &mut Vec<bool>,
) -> ColumnBody {
    let mut bits = vec![0u8; ColumnBody::null_bitmap_len(capacity)];
    // Same rule as `ColumnBody::build`: every bit of an appended byte
    // starts set and only a NULL row clears its own.
    let mut null_bitmap = vec![0u8; ColumnBody::null_bitmap_len(capacity)];
    match bitmap_bits {
        Some(bits) => {
            for row in 0..bits.min(slots.len()) {
                null_bitmap[row / 8] |= 1 << (row % 8);
            }
        }
        None => {
            let covered = slots.len().div_ceil(8).min(null_bitmap.len());
            null_bitmap[..covered].fill(0xff);
        }
    }
    for (row, v) in slots.iter().enumerate() {
        let Some(v) = v else {
            valid.push(false);
            null_bitmap[row / 8] &= !(1 << (row % 8));
            continue;
        };
        valid.push(true);
        let on: &[u8] = v;
        if on == b"1" || on.eq_ignore_ascii_case(b"true") {
            bits[row / 8] |= 1 << (row % 8);
        }
    }
    ColumnBody {
        data: bits,
        null_bitmap,
    }
}

fn pack_varchar_slots(
    slots: &[Option<&[u8]>],
    capacity: usize,
    bitmap_bits: Option<usize>,
    valid: &mut Vec<bool>,
) -> Result<(ColumnBody, Vec<u8>), FormatError> {
    // C++ `Varchar` (16 bytes, `varchar.h`): the first 24 bits hold the
    // length. A payload of at most `VARCHAR_INLINE_LENGTH` (13) is stored
    // **inline** in the remaining 13 bytes; only a longer one is appended
    // to the outline, with the slot holding a 5-byte prefix and the offset.
    let mut outline = Vec::new();
    let mut data = Vec::with_capacity(slots.len() * 16);
    for v in slots {
        valid.push(v.is_some());
        let Some(payload) = v else {
            // A NULL slot is left all-zero; nothing is appended.
            data.extend_from_slice(&[0u8; 16]);
            continue;
        };
        let slot = encode_varchar_slot(payload, &mut outline);
        data.extend_from_slice(&slot);
    }
    Ok((
        ColumnBody::build_with(capacity, 16, &data, valid, bitmap_bits)?,
        outline,
    ))
}

#[cfg(test)]
#[path = "format_tests_ut.rs"]
mod tests;
