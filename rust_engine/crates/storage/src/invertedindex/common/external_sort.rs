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

//! External sort merger, ported from
//! `src/storage/invertedindex/common/external_sort_merger.cppm`.
//!
//! The reference writes sorted runs as
//! `[u32 size][u32 count][u64 next_run_pos][records...]`, where each record is
//! `[LenType len][len bytes]` and the sort key is the record's own leading
//! bytes ([`SortKey`]). [`SortMerger::run`] k-way merges the runs in place:
//! it writes `path + ".out"`, removes the input and renames the result.
//!
//! This port keeps the on-disk framing and the key orders; it does not keep the
//! reference's predictor/output threads (the merge is a single streaming pass
//! with one [`std::io::BufReader`] per run).

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;

use crate::format::FormatError;

/// `LenType` of a run record: the width and byte order of the length prefix.
pub trait RecordLen {
    /// `sizeof(LenType)`.
    const WIDTH: usize;
    fn read(bytes: &[u8]) -> usize;
    fn write(out: &mut [u8], len: usize);
}

impl RecordLen for u8 {
    const WIDTH: usize = 1;

    fn read(bytes: &[u8]) -> usize {
        usize::from(bytes[0])
    }

    fn write(out: &mut [u8], len: usize) {
        out[0] = len as u8;
    }
}

impl RecordLen for u32 {
    const WIDTH: usize = 4;

    fn read(bytes: &[u8]) -> usize {
        u32::from_le_bytes(bytes[..4].try_into().expect("width checked")) as usize
    }

    fn write(out: &mut [u8], len: usize) {
        out[..4].copy_from_slice(&(len as u32).to_le_bytes());
    }
}

/// The reference's `KeyType`: a record's sort key decoded from its bytes.
pub trait SortKey: Ord + Sized {
    fn from_record(record: &[u8]) -> Option<Self>;
}

impl SortKey for u32 {
    fn from_record(record: &[u8]) -> Option<Self> {
        record
            .get(..4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("width checked")))
    }
}

/// The reference's `TermTuple` (`external_sort_merger.cppm:55`):
/// `term + '\0' + u32 doc_id + u32 term_pos + u16 doc_payload`, ordered by
/// `(term, doc_id, term_pos)`; the payload is not part of the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermTuple {
    pub term: Vec<u8>,
    pub doc_id: u32,
    pub term_pos: u32,
    pub doc_payload: u16,
}

impl TermTuple {
    /// `TermTuple::TermTuple(char *, u32)`.
    pub fn parse(record: &[u8]) -> Option<Self> {
        let term_len = record.iter().position(|byte| *byte == 0)?;
        let rest = record.get(term_len + 1..)?;
        if rest.len() < 10 {
            return None;
        }
        Some(Self {
            term: record[..term_len].to_vec(),
            doc_id: u32::from_le_bytes(rest[..4].try_into().expect("length checked")),
            term_pos: u32::from_le_bytes(rest[4..8].try_into().expect("length checked")),
            doc_payload: u16::from_le_bytes(rest[8..10].try_into().expect("length checked")),
        })
    }
}

impl Ord for TermTuple {
    fn cmp(&self, other: &Self) -> Ordering {
        self.term
            .cmp(&other.term)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
            .then_with(|| self.term_pos.cmp(&other.term_pos))
    }
}

impl PartialOrd for TermTuple {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SortKey for TermTuple {
    fn from_record(record: &[u8]) -> Option<Self> {
        Self::parse(record)
    }
}

/// `SortMerger<KeyType, LenType>`.
///
/// `group_size` is the reference's `MAX_GROUP_SIZE_` (one merge group);
/// `buffer_size` sizes each run's read buffer (`BS_SIZE_`). `output_num` is
/// accepted for signature parity but the single-pass port does not need the
/// reference's output threads.
pub struct SortMerger<K, L> {
    path: String,
    group_size: usize,
    buffer_size: usize,
    _marker: PhantomData<fn() -> (K, L)>,
}

impl<K, L> SortMerger<K, L>
where
    K: SortKey,
    L: RecordLen,
{
    pub fn new(
        path: impl Into<String>,
        group_size: u32,
        buffer_size: u32,
        _output_num: u32,
    ) -> Self {
        Self {
            path: path.into(),
            group_size: usize::try_from(group_size).unwrap_or(usize::MAX),
            buffer_size: usize::try_from(buffer_size).unwrap_or(8192),
            _marker: PhantomData,
        }
    }

    /// `SortMerger::Run`: merge every run of `path` into sorted order.
    pub fn run(&self) -> Result<(), FormatError> {
        let file_len = fs::metadata(&self.path)
            .map_err(|err| FormatError::Io(err.to_string()))?
            .len();
        let count = read_sort_count(&self.path)?;
        let mut runs =
            open_sort_runs::<L>(&self.path, file_len, self.group_size, self.buffer_size)?;
        let mut heap = load_sort_heap::<K>(&mut runs)?;
        let out_path = format!("{}.out", self.path);
        let out = File::create(&out_path).map_err(|err| FormatError::Io(err.to_string()))?;
        let mut out = BufWriter::new(out);
        out.write_all(&count.to_le_bytes())
            .map_err(|err| FormatError::Io(err.to_string()))?;
        let written = merge_sort_heap::<K, L>(&mut heap, &mut runs, &mut out)?;
        out.flush()
            .map_err(|err| FormatError::Io(err.to_string()))?;
        if written != count {
            return Err(FormatError::Io(format!(
                "sort merge wrote {written} of {count} records"
            )));
        }
        drop(out);
        fs::remove_file(&self.path).map_err(|err| FormatError::Io(err.to_string()))?;
        fs::rename(&out_path, &self.path).map_err(|err| FormatError::Io(err.to_string()))?;
        Ok(())
    }
}

fn read_sort_count(path: &str) -> Result<u64, FormatError> {
    let file = File::open(path).map_err(|err| FormatError::Io(err.to_string()))?;
    let mut reader = BufReader::new(file);
    let mut count_bytes = [0u8; 8];
    reader
        .read_exact(&mut count_bytes)
        .map_err(|err| FormatError::Io(err.to_string()))?;
    Ok(u64::from_le_bytes(count_bytes))
}

fn open_sort_runs<L: RecordLen>(
    path: &str,
    file_len: u64,
    group_size: usize,
    buffer_size: usize,
) -> Result<Vec<RunReader>, FormatError> {
    let file = File::open(path).map_err(|err| FormatError::Io(err.to_string()))?;
    let mut reader = BufReader::new(file);
    let mut runs: Vec<RunReader> = Vec::new();
    let mut offset = 8u64;
    while runs.len() < group_size && offset < file_len {
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|err| FormatError::Io(err.to_string()))?;
        let mut header = [0u8; 16];
        reader
            .read_exact(&mut header)
            .map_err(|err| FormatError::Io(err.to_string()))?;
        let size = u64::from(u32::from_le_bytes(
            header[..4].try_into().expect("length checked"),
        ));
        let next = u64::from_le_bytes(header[8..16].try_into().expect("length checked"));
        let start = offset + 16;
        let end = start.saturating_add(size).min(file_len);
        runs.push(RunReader::open(path, start, end, L::WIDTH, buffer_size)?);
        if next <= offset || next >= file_len {
            break;
        }
        offset = next;
    }
    Ok(runs)
}

fn load_sort_heap<K: SortKey>(
    runs: &mut [RunReader],
) -> Result<BinaryHeap<Reverse<(K, usize, Vec<u8>)>>, FormatError> {
    let mut heap: BinaryHeap<Reverse<(K, usize, Vec<u8>)>> = BinaryHeap::new();
    for (index, run) in runs.iter_mut().enumerate() {
        if let Some(record) = run.next_record()? {
            heap.push(Reverse((decode_key::<K>(&record)?, index, record)));
        }
    }
    Ok(heap)
}

fn merge_sort_heap<K: SortKey, L: RecordLen>(
    heap: &mut BinaryHeap<Reverse<(K, usize, Vec<u8>)>>,
    runs: &mut [RunReader],
    out: &mut BufWriter<File>,
) -> Result<u64, FormatError> {
    let mut written = 0u64;
    while let Some(Reverse((_key, index, record))) = heap.pop() {
        let mut len = [0u8; 4];
        L::write(&mut len, record.len());
        out.write_all(&len[..L::WIDTH])
            .map_err(|err| FormatError::Io(err.to_string()))?;
        out.write_all(&record)
            .map_err(|err| FormatError::Io(err.to_string()))?;
        written += 1;
        if let Some(record) = runs[index].next_record()? {
            heap.push(Reverse((decode_key::<K>(&record)?, index, record)));
        }
    }
    Ok(written)
}

fn decode_key<K: SortKey>(record: &[u8]) -> Result<K, FormatError> {
    K::from_record(record).ok_or_else(|| {
        FormatError::Io(format!(
            "sort record of {} bytes has no decodable key",
            record.len()
        ))
    })
}

/// One run's records, streamed from the shared input file.
struct RunReader {
    reader: BufReader<File>,
    /// Bytes left in the run (records only, headers excluded).
    remaining: u64,
    len_width: usize,
}

impl RunReader {
    fn open(
        path: &str,
        start: u64,
        end: u64,
        len_width: usize,
        buffer_size: usize,
    ) -> Result<Self, FormatError> {
        let mut file = File::open(path).map_err(|err| FormatError::Io(err.to_string()))?;
        file.seek(SeekFrom::Start(start))
            .map_err(|err| FormatError::Io(err.to_string()))?;
        Ok(Self {
            reader: BufReader::with_capacity(buffer_size.max(1), file),
            remaining: end.saturating_sub(start),
            len_width,
        })
    }

    fn next_record(&mut self) -> Result<Option<Vec<u8>>, FormatError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut len_bytes = [0u8; 4];
        self.reader
            .read_exact(&mut len_bytes[..self.len_width])
            .map_err(|err| FormatError::Io(err.to_string()))?;
        let len = u64::try_from(RecordLenU32::read(&len_bytes[..self.len_width]))
            .map_err(|_| FormatError::Io("record length overflow".to_string()))?;
        let total = len + self.len_width as u64;
        if total > self.remaining {
            return Err(FormatError::Truncated {
                need: usize::try_from(total).unwrap_or(usize::MAX),
                got: usize::try_from(self.remaining).unwrap_or(usize::MAX),
            });
        }
        let mut record = vec![
            0u8;
            usize::try_from(len).map_err(|_| {
                FormatError::Io("record length does not fit in memory".to_string())
            })?
        ];
        self.reader
            .read_exact(&mut record)
            .map_err(|err| FormatError::Io(err.to_string()))?;
        self.remaining -= total;
        Ok(Some(record))
    }
}

/// Reads a length prefix of any supported width (the type parameter only says
/// which width the run uses, so the decoder is picked dynamically here).
struct RecordLenU32;

impl RecordLenU32 {
    fn read(bytes: &[u8]) -> usize {
        match bytes.len() {
            1 => usize::from(bytes[0]),
            _ => u32::from_le_bytes(bytes[..4].try_into().expect("width checked")) as usize,
        }
    }
}

#[cfg(test)]
#[path = "external_sort_tests_ut.rs"]
mod tests;
