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

//! Position-list format, encoder and in-memory decoder.
//!
//! Port of `src/storage/invertedindex/format/{position_list_format_option,
//! position_list_encoder,position_list_decoder,inmem_position_list_decoder}*`
//! and `src/unit_test/storage/invertedindex/format/{position_list_encoder_ut,
//! position_list_decoder_ut,inmem_position_list_decoder_ut}.cpp`.

use super::posting_slice::{
    FieldType, PostingByteSlice, PostingField, PostingFields, ReaderState, SkipListFormat,
    SkipListReader, SkipListWriter,
};
use crate::format::FormatError;
use crate::invertedindex::format::{decode_u32_block_all, vint_len, write_vint};

/// `MAX_POS_PER_RECORD` (`index_defines.cppm:46`).
pub const MAX_POS_PER_RECORD: usize = 128;
/// `MAX_UNCOMPRESSED_POS_LIST_SIZE` (`index_defines.cppm:48`).
pub const MAX_UNCOMPRESSED_POS_LIST_SIZE: u32 = 5;

pub const OF_POSITION_LIST: u8 = 4;
pub const OF_TERM_FREQUENCY: u8 = 8;

/// `PositionListFormatOption` (`position_list_format_option.cppm:14-28`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PositionListFormatOption {
    pub has_position_list: bool,
}

impl PositionListFormatOption {
    pub fn new(option_flag: u8) -> Self {
        Self {
            has_position_list: option_flag & OF_POSITION_LIST != 0,
        }
    }

    /// `PositionListFormat::Init`: one delta-coded `u32` position row.
    pub fn fields(&self) -> PostingFields {
        let mut fields = PostingFields::new();
        fields.add(PostingField {
            location: 0,
            offset: 0,
            ty: FieldType::U32,
        });
        fields
    }

    /// `PositionSkipListFormat::Init`: `[u32 total_pos][u32 offset]`.
    pub fn skip_list_format(&self) -> SkipListFormat {
        SkipListFormat::for_position()
    }
}

/// `PositionListEncoder` (`position_list_encoder.cppm:19-57`).
#[derive(Clone, Debug)]
pub struct PositionListEncoder {
    pub(crate) option: PositionListFormatOption,
    pub(crate) buffer: PostingByteSlice,
    pub(crate) skiplist: SkipListWriter,
    pub(crate) last_pos_in_cur_doc: u32,
    pub(crate) total_pos_count: u32,
}

impl PositionListEncoder {
    pub fn new(option_flag: u8) -> Self {
        let option = PositionListFormatOption::new(option_flag);
        let mut buffer = PostingByteSlice::new();
        buffer.init(&option.fields());
        let mut skiplist = SkipListWriter::new();
        skiplist.init(&option.skip_list_format());
        Self {
            option,
            buffer,
            skiplist,
            last_pos_in_cur_doc: 0,
            total_pos_count: 0,
        }
    }

    pub fn get_total_pos_count(&self) -> u32 {
        self.total_pos_count
    }

    /// `PositionListEncoder::AddPosition`.
    pub fn add_position(&mut self, pos: u32) {
        self.buffer
            .push_back_u32(0, pos.wrapping_sub(self.last_pos_in_cur_doc));
        self.buffer.end_push_back();
        self.last_pos_in_cur_doc = pos;
        self.total_pos_count += 1;
        if self.buffer.need_flush(MAX_POS_PER_RECORD) {
            self.flush_position_buffer();
        }
    }

    /// `PositionListEncoder::EndDocument`.
    pub fn end_document(&mut self) {
        self.last_pos_in_cur_doc = 0;
    }

    fn flush_position_buffer(&mut self) {
        let flush_size = self.buffer.flush();
        if flush_size > 0 {
            self.skiplist
                .add_item_2(self.total_pos_count, flush_size as u32);
        }
    }

    /// `PositionListEncoder::Flush`.
    pub fn flush(&mut self) {
        self.flush_position_buffer();
        self.skiplist.flush();
    }

    /// `PositionListEncoder::GetBufferedByteSlice`.
    pub fn buffered_byte_slice(&self) -> &PostingByteSlice {
        &self.buffer
    }

    /// `PositionListEncoder::GetInMemPositionListDecoder`.
    pub fn in_mem_decoder(&self) -> InMemPositionListDecoder {
        let format = self.option.skip_list_format();
        let mut skiplist_reader = SkipListReader::new(&format);
        skiplist_reader.load_posting_byte_slice(self.skiplist.slice());
        let mut decoder = InMemPositionListDecoder::new(self.option);
        decoder.init(
            i64::from(self.total_pos_count),
            Some(skiplist_reader),
            std::mem::size_of::<SkipListReader>() as u32,
            self.buffer.snapshot(),
        );
        decoder
    }

    /// `PositionListEncoder::Dump`'s two streams, without the length prefixes:
    /// the (`pos_skiplist`, `pos_list`) bodies the `.pos` framing wraps. Both
    /// encoders are flushed first, exactly as `Dump` does.
    pub fn parts(&mut self) -> (Vec<u8>, Vec<u8>) {
        self.flush();
        (self.skiplist.bytes().to_vec(), (*self.buffer.bytes).clone())
    }

    /// `PositionListEncoder::Dump`.
    pub fn dump(&mut self, spill: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if spill {
            write_vint(&mut out, u64::from(self.last_pos_in_cur_doc));
            write_vint(&mut out, u64::from(self.total_pos_count));
            out.extend_from_slice(self.skiplist.bytes());
            out.extend_from_slice(&self.buffer.dump(spill));
            return out;
        }
        let (pos_skiplist, pos_list) = self.parts();
        write_vint(&mut out, pos_skiplist.len() as u64);
        write_vint(&mut out, pos_list.len() as u64);
        out.extend_from_slice(&pos_skiplist);
        out.extend_from_slice(&pos_list);
        out
    }

    /// `PositionListEncoder::GetDumpLength`'s payload (used by callers that need
    /// the size before dumping).
    pub fn dump_length(&self) -> usize {
        let skiplist_len = self.skiplist.bytes().len();
        let buffer_len = self.buffer.bytes.len();
        vint_len(skiplist_len as u64) + vint_len(buffer_len as u64) + skiplist_len + buffer_len
    }
}

/// Decodes a dumped position-list stream (`PositionListEncoder::Dump`'s
/// `pos_list` body) into the per-occurrence deltas it stores.
///
/// The stream is a run of `PostingByteSlice::DoFlush` blocks: each is the
/// `IntEncoder<u32, SIMDBitPacking>` frame — a `u8` word count followed by the
/// `CompositeCodec<SIMDBinaryPacking, VariableByte>` payload — holding at most
/// `MAX_POS_PER_RECORD` delta-coded positions. The block count is not stored,
/// so the stream is walked until its last byte (`PostingByteSliceReader`
/// instead stops at `flush_length`, which for a sealed segment is its length).
pub fn decode_position_list(bytes: &[u8]) -> Result<Vec<u32>, FormatError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let words = usize::from(bytes[pos]);
        pos += 1;
        let end = pos + words * 4;
        let payload = bytes.get(pos..end).ok_or(FormatError::Truncated {
            need: end,
            got: bytes.len(),
        })?;
        out.extend_from_slice(&decode_u32_block_all(payload)?);
        pos = end;
    }
    Ok(out)
}

/// `InDocPositionState` (`in_doc_pos_state.cppm:13-58`).
#[derive(Clone, Copy, Debug, Default)]
pub struct InDocPositionState {
    pub tf: u32,
    pub(crate) record_offset: i32,
    pub(crate) offset_in_record: i32,
    pub(crate) total_position_count: u32,
    pub(crate) option: PositionListFormatOption,
}

impl InDocPositionState {
    pub fn new(option: PositionListFormatOption) -> Self {
        Self {
            tf: 0,
            record_offset: 0,
            offset_in_record: 0,
            total_position_count: 0,
            option,
        }
    }

    pub fn set_term_freq(&mut self, tf: u32) {
        self.tf = tf;
    }

    pub fn get_term_freq(&self) -> u32 {
        self.tf
    }

    pub fn set_record_offset(&mut self, offset: i32) {
        self.record_offset = offset;
    }

    pub fn get_record_offset(&self) -> i32 {
        self.record_offset
    }

    pub fn set_offset_in_record(&mut self, offset: i32) {
        self.offset_in_record = offset;
    }

    pub fn get_offset_in_record(&self) -> i32 {
        self.offset_in_record
    }

    pub fn set_total_pos_count(&mut self, count: u32) {
        self.total_position_count = count;
    }

    pub fn get_total_pos_count(&self) -> u32 {
        self.total_position_count
    }

    pub fn option(&self) -> PositionListFormatOption {
        self.option
    }
}

/// `InMemPositionListDecoder` (`inmem_position_list_decoder.cppm:17-40`).
pub struct InMemPositionListDecoder {
    pub(crate) option: PositionListFormatOption,
    pub(crate) total_tf: i64,
    pub(crate) skiplist_reader: Option<SkipListReader>,
    pub(crate) skiplist_reader_real_size: u32,
    pub(crate) pos_list_buffer: Option<PostingByteSlice>,
    pub(crate) pos_list_reader: ReaderState,
    pub(crate) decoded_pos_count: u32,
    pub(crate) record_offset: u32,
    pub(crate) pre_record_ttf: u32,
    pub(crate) offset_in_record: i32,
    pub(crate) last_decode_offset: u32,
    pub(crate) need_reopen: bool,
}

impl InMemPositionListDecoder {
    pub fn new(option: PositionListFormatOption) -> Self {
        Self {
            option,
            total_tf: 0,
            skiplist_reader: None,
            skiplist_reader_real_size: 0,
            pos_list_buffer: None,
            pos_list_reader: ReaderState::default(),
            decoded_pos_count: 0,
            record_offset: 0,
            pre_record_ttf: 0,
            offset_in_record: 0,
            last_decode_offset: 0,
            need_reopen: true,
        }
    }

    /// `InMemPositionListDecoder::Init`.
    pub fn init(
        &mut self,
        total_tf: i64,
        skiplist_reader: Option<SkipListReader>,
        skiplist_reader_real_size: u32,
        pos_list_buffer: PostingByteSlice,
    ) {
        self.total_tf = total_tf;
        self.skiplist_reader = skiplist_reader;
        self.skiplist_reader_real_size = skiplist_reader_real_size;
        self.pos_list_reader.open();
        self.pos_list_buffer = Some(pos_list_buffer);
        self.decoded_pos_count = 0;
    }

    /// `InMemPositionListDecoder::SkipTo`.
    pub fn skip_to(&mut self, current_ttf: i64, state: &mut InDocPositionState) -> bool {
        if self.total_tf <= current_ttf {
            return false;
        }
        if self.skiplist_reader.is_none() {
            assert!(self.total_tf <= MAX_POS_PER_RECORD as i64);
            state.set_record_offset(0);
            state.set_offset_in_record(current_ttf as i32);
            return true;
        }
        if i64::from(self.decoded_pos_count) > current_ttf {
            state.set_offset_in_record(current_ttf as i32 - self.pre_record_ttf as i32);
            return true;
        }
        let result = self
            .skiplist_reader
            .as_mut()
            .unwrap()
            .skip_to(current_ttf as u32 + 1);
        let offset = if let Some(result) = result {
            self.pre_record_ttf = self.skiplist_reader.as_ref().unwrap().get_prev_key();
            self.decoded_pos_count = result.doc_id;
            result.offset
        } else {
            let reader = self.skiplist_reader.as_ref().unwrap();
            self.pre_record_ttf = reader.get_current_key();
            self.decoded_pos_count = self.total_tf as u32;
            reader.get_last_value_in_buffer()
        };
        self.record_offset = offset;
        state.set_record_offset(offset as i32);
        state.set_offset_in_record(current_ttf as i32 - self.pre_record_ttf as i32);
        true
    }

    /// `InMemPositionListDecoder::LocateRecord`.
    pub fn locate_record(&mut self, state: &InDocPositionState, tf: &mut u32) -> bool {
        self.record_offset = state.get_record_offset() as u32;
        self.offset_in_record = state.get_offset_in_record();
        *tf = state.tf;

        if !self.need_reopen && self.last_decode_offset == self.record_offset {
            return false;
        }
        if self.need_reopen || self.last_decode_offset > self.record_offset {
            self.pos_list_reader.open();
            self.last_decode_offset = 0;
        }
        if let Some(buffer) = &self.pos_list_buffer {
            self.pos_list_reader
                .seek(buffer, self.record_offset as usize);
        }
        self.need_reopen = false;
        true
    }

    /// `InMemPositionListDecoder::DecodeRecord`.
    pub fn decode_record(&mut self, pos_buffer: &mut Vec<u32>, pos_buffer_len: u32) -> u32 {
        self.last_decode_offset = self.pos_list_reader.tell() as u32;
        let Some(buffer) = &self.pos_list_buffer else {
            pos_buffer.clear();
            return 0;
        };
        match self
            .pos_list_reader
            .decode_u32(buffer, pos_buffer_len as usize)
        {
            Some(values) => {
                pos_buffer.clear();
                pos_buffer.extend_from_slice(&values);
                values.len() as u32
            }
            None => {
                pos_buffer.clear();
                0
            }
        }
    }

    pub fn get_record_offset(&self) -> u32 {
        self.record_offset
    }

    pub fn get_offset_in_record(&self) -> i32 {
        self.offset_in_record
    }

    pub fn option(&self) -> PositionListFormatOption {
        self.option
    }

    pub fn total_tf(&self) -> i64 {
        self.total_tf
    }

    pub fn skiplist_reader_real_size(&self) -> u32 {
        self.skiplist_reader_real_size
    }
}

#[cfg(test)]
#[path = "position_list_tests_ut.rs"]
mod tests;
