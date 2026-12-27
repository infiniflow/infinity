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

//! Doc-list format, encoder and in-memory decoder.
//!
//! Port of `src/storage/invertedindex/format/{doc_list_format_option,
//! doc_list_encoder,inmem_doc_list_decoder}*` and
//! `src/unit_test/storage/invertedindex/format/inmem_doc_list_decoder_ut.cpp`.

use super::posting_slice::{
    FieldType, PostingByteSlice, PostingField, PostingFields, ReaderState, SkipListFormat,
    SkipListReader, SkipListWriter, MAX_DOC_PER_RECORD, MAX_DOC_PER_RECORD_BIT_NUM,
};

pub const OF_NONE: u8 = 0;
pub const OF_TERM_PAYLOAD: u8 = 1;
pub const OF_DOC_PAYLOAD: u8 = 2;
// Both flags belong to the shared option byte; `position_list` is where they
// are declared (the reference keeps them in `index_defines`), so re-exporting
// them from here as well made the two glob re-exports in `format::mod` ambiguous.
use super::position_list::OF_TERM_FREQUENCY;
pub const OF_BLOCK_MAX: u8 = 16;
pub const OPTION_FLAG_NONE: u8 = OF_NONE;

/// `DocListFormatOption` (`doc_list_format_option.cppm:19-58`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocListFormatOption {
    pub has_tf_list: bool,
    pub has_doc_payload: bool,
    pub has_block_max: bool,
    pub short_list_vbyte_compress: bool,
}

impl DocListFormatOption {
    pub fn new(option_flag: u8) -> Self {
        let has_tf_list = option_flag & OF_TERM_FREQUENCY != 0;
        let has_block_max = option_flag & OF_BLOCK_MAX != 0;
        assert!(
            !has_block_max || has_tf_list,
            "Invalid option flag: block_max must be used with term frequency list."
        );
        Self {
            has_tf_list,
            has_doc_payload: option_flag & OF_DOC_PAYLOAD != 0,
            has_block_max,
            short_list_vbyte_compress: false,
        }
    }

    pub fn has_tf(&self) -> bool {
        self.has_tf_list
    }

    pub fn set_short_list_vbyte_compress(&mut self, flag: bool) {
        self.short_list_vbyte_compress = flag;
    }

    /// `DocListFormat::Init` (`doc_list_format_option.cppm:141-175`).
    pub fn doc_list_fields(&self) -> PostingFields {
        let mut fields = PostingFields::new();
        fields.add(PostingField {
            location: 0,
            offset: 0,
            ty: FieldType::U32,
        });
        let mut offset = 4;
        if self.has_tf_list {
            fields.add(PostingField {
                location: fields.len(),
                offset,
                ty: FieldType::U32,
            });
            offset += 4;
        }
        if self.has_doc_payload {
            fields.add(PostingField {
                location: fields.len(),
                offset,
                ty: FieldType::U16,
            });
        }
        fields
    }

    /// `DocSkipListFormat::Init`.
    pub fn skip_list_format(&self) -> SkipListFormat {
        SkipListFormat::for_doc(self.has_tf_list, self.has_block_max)
    }
}

/// `DocListEncoder` (`doc_list_encoder.cppm:13-75`).
#[derive(Clone, Debug)]
pub struct DocListEncoder {
    pub(crate) option: DocListFormatOption,
    pub(crate) buffer: PostingByteSlice,
    pub(crate) skiplist: SkipListWriter,
    pub(crate) last_doc_id: u32,
    pub(crate) last_doc_payload: u16,
    pub(crate) current_tf: u32,
    pub(crate) total_tf: u32,
    pub(crate) block_max_tf: u32,
    pub(crate) block_max_percentage: f32,
    pub(crate) df: u32,
}

impl DocListEncoder {
    pub fn new(option: DocListFormatOption) -> Self {
        let mut buffer = PostingByteSlice::new();
        buffer.init(&option.doc_list_fields());
        let mut skiplist = SkipListWriter::new();
        skiplist.init(&option.skip_list_format());
        Self {
            option,
            buffer,
            skiplist,
            last_doc_id: 0,
            last_doc_payload: 0,
            current_tf: 0,
            total_tf: 0,
            block_max_tf: 0,
            block_max_percentage: 0.0,
            df: 0,
        }
    }

    pub fn get_current_tf(&self) -> u32 {
        self.current_tf
    }

    pub fn get_total_tf(&self) -> u32 {
        self.total_tf
    }

    pub fn get_df(&self) -> u32 {
        self.df
    }

    pub fn get_last_doc_id(&self) -> u32 {
        self.last_doc_id
    }

    /// `DocListEncoder::SetCurrentTF` (`doc_list_encoder.cppm:29-32`): the
    /// frequency of a document whose occurrences were not replayed through
    /// [`Self::add_position`]. The value also counts into `total_tf`, exactly
    /// like the reference.
    pub fn set_current_tf(&mut self, tf: u32) {
        self.current_tf = tf;
        self.total_tf += tf;
    }

    /// `DocListEncoder::AddPosition`.
    pub fn add_position(&mut self) {
        self.current_tf += 1;
        self.total_tf += 1;
    }

    /// `DocListEncoder::EndDocument`.
    pub fn end_document(&mut self, doc_id: u32, doc_len: u32, doc_payload: u16) {
        self.add_document(doc_id, doc_payload, self.current_tf, doc_len);
        self.df += 1;
        self.current_tf = 0;
    }

    /// `DocListEncoder::AddDocument` (`doc_list_encoder_impl.cpp:57-75`).
    pub fn add_document(&mut self, doc_id: u32, doc_payload: u16, tf: u32, doc_len: u32) {
        self.buffer
            .push_back_u32(0, doc_id.wrapping_sub(self.last_doc_id));
        let mut n = 1;
        if self.option.has_tf_list {
            self.buffer.push_back_u32(n, tf);
            n += 1;
        }
        if self.option.has_doc_payload {
            self.buffer.push_back_u16(n, doc_payload);
        }
        self.buffer.end_push_back();
        self.last_doc_id = doc_id;
        self.last_doc_payload = doc_payload;
        self.block_max_tf = self.block_max_tf.max(tf);
        assert!(tf > 0 && tf <= doc_len);
        self.block_max_percentage = self.block_max_percentage.max(tf as f32 / doc_len as f32);
        if self.buffer.need_flush(MAX_DOC_PER_RECORD) {
            self.flush_doc_list_buffer();
        }
    }

    fn add_skip_list_item(&mut self, item_size: u32) {
        if self.option.has_block_max {
            assert!(self.block_max_percentage > 0.0 && self.block_max_percentage <= 1.0);
            let max_percentage_field =
                (self.block_max_percentage * f32::from(u16::MAX)).ceil() as u32;
            assert!(max_percentage_field <= u32::from(u16::MAX));
            self.skiplist.add_item_4(
                self.last_doc_id,
                self.total_tf,
                self.block_max_tf,
                max_percentage_field as u16,
                item_size,
            );
        } else if self.option.has_tf_list {
            self.skiplist
                .add_item_3(self.last_doc_id, self.total_tf, item_size);
        } else {
            self.skiplist.add_item_2(self.last_doc_id, item_size);
        }
    }

    fn flush_doc_list_buffer(&mut self) {
        let flush_size = self.buffer.flush();
        if flush_size > 0 {
            self.add_skip_list_item(flush_size as u32);
        }
        self.block_max_tf = 0;
        self.block_max_percentage = 0.0;
    }

    /// `DocListEncoder::Flush`.
    pub fn flush(&mut self) {
        self.flush_doc_list_buffer();
        self.skiplist.flush();
    }

    pub fn doc_list_buffer(&mut self) -> &mut PostingByteSlice {
        &mut self.buffer
    }

    /// The two streams of the reference's non-spill `Dump`, before the `VInt`
    /// length framing: `(skip_list, doc_list)` (`doc_list_encoder_impl.cpp:96-117`).
    ///
    /// [`Self::dump`] frames them itself; a caller that assembles a whole
    /// `PostingWriter::Dump` slice (doc half + position half) needs the two
    /// streams separately so it can lay out
    /// `VInt doc_skip_len, VInt doc_len, doc_skip, doc_list`.
    pub fn parts(&mut self) -> (Vec<u8>, Vec<u8>) {
        self.flush();
        (self.skiplist.bytes().to_vec(), self.buffer.bytes.to_vec())
    }

    /// `DocListEncoder::Dump`.
    pub fn dump(&mut self, spill: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if spill {
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.last_doc_id));
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.last_doc_payload));
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.current_tf));
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.total_tf));
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.df));
            crate::invertedindex::format::write_vint(&mut out, u64::from(self.block_max_tf));
            out.extend_from_slice(&self.block_max_percentage.to_bits().to_le_bytes());
        } else {
            self.flush();
            crate::invertedindex::format::write_vint(&mut out, self.skiplist.bytes().len() as u64);
            crate::invertedindex::format::write_vint(&mut out, self.buffer.bytes.len() as u64);
        }
        out.extend_from_slice(self.skiplist.bytes());
        // The non-spill body is the **slice** stream (`ByteSliceWriter::Dump`
        // writes the rows as they were flushed), not the posting buffer's
        // columnar dump - the reference reads the doc list back through
        // `PostingByteSlice::Load` (`posting_byte_slice_impl.cpp:77`).
        if spill {
            out.extend_from_slice(&self.buffer.dump(spill));
        } else {
            out.extend_from_slice(&self.buffer.bytes);
        }
        out
    }

    /// `DocListEncoder::GetInMemDocListDecoder`.
    pub fn in_mem_decoder(&self) -> InMemDocListDecoder {
        let format = self.option.skip_list_format();
        let mut skiplist_reader = SkipListReader::new(&format);
        skiplist_reader.load_posting_byte_slice(self.skiplist.slice());
        let mut decoder = InMemDocListDecoder::new(self.option);
        decoder.init(self.df, Some(skiplist_reader), self.buffer.snapshot());
        decoder
    }
}

/// The result of `DecodeSkipList`; `last_doc_id` is written even when the
/// requested start is past the decoded record (C++ writes the out-parameter
/// before returning `false`).
#[derive(Clone, Copy, Debug)]
pub struct SkipListDecode {
    pub success: bool,
    pub prev_last_doc_id: u32,
    pub last_doc_id: u32,
    pub current_ttf: i64,
}

/// `InMemDocListDecoder` (`inmem_doc_list_decoder.cppm:13-54`).
pub struct InMemDocListDecoder {
    pub(crate) option: DocListFormatOption,
    pub(crate) skiplist_reader: Option<SkipListReader>,
    pub(crate) doc_list_buffer: Option<PostingByteSlice>,
    pub(crate) doc_list_reader: ReaderState,
    pub(crate) df: u32,
    pub(crate) finish_decoded: bool,
    pub(crate) finish_copy_prepared_doc_buffer: bool,
    pub(crate) doc_buffer_to_copy: Vec<u32>,
    pub(crate) decode_count: usize,
    pub(crate) offset: u32,
    pub(crate) record_len: u32,
    pub(crate) last_doc_id_in_prev_record: u32,
    pub(crate) last_doc_id: u32,
    pub(crate) current_ttf: u32,
    pub(crate) skipped_item_count: u32,
}

impl InMemDocListDecoder {
    pub fn new(option: DocListFormatOption) -> Self {
        Self {
            option,
            skiplist_reader: None,
            doc_list_buffer: None,
            doc_list_reader: ReaderState::default(),
            df: 0,
            finish_decoded: false,
            finish_copy_prepared_doc_buffer: false,
            doc_buffer_to_copy: Vec::new(),
            decode_count: 0,
            offset: 0,
            record_len: 0,
            last_doc_id_in_prev_record: 0,
            last_doc_id: 0,
            current_ttf: 0,
            skipped_item_count: 0,
        }
    }

    /// `InMemDocListDecoder::Init`.
    pub fn init(
        &mut self,
        df: u32,
        skiplist_reader: Option<SkipListReader>,
        doc_list_buffer: PostingByteSlice,
    ) {
        self.df = df;
        self.skiplist_reader = skiplist_reader;
        self.doc_list_reader.open();
        self.doc_list_buffer = Some(doc_list_buffer);
    }

    fn decode_without_skip_list(
        &mut self,
        last_doc_id_in_prev_record: u32,
        offset: u32,
        start_doc_id: u32,
    ) -> (bool, u32) {
        self.finish_decoded = false;
        let Some(buffer) = &self.doc_list_buffer else {
            return (false, self.last_doc_id);
        };
        self.doc_list_reader.seek(buffer, offset as usize);
        let Some(values) = self.doc_list_reader.decode_u32(buffer, MAX_DOC_PER_RECORD) else {
            return (false, self.last_doc_id);
        };
        self.decode_count = values.len();
        self.doc_buffer_to_copy = values;
        self.finish_decoded = true;
        let mut last_doc_id = last_doc_id_in_prev_record;
        for value in &self.doc_buffer_to_copy {
            last_doc_id = last_doc_id.wrapping_add(*value);
        }
        self.last_doc_id = last_doc_id;
        if start_doc_id > last_doc_id {
            return (false, last_doc_id);
        }
        (true, last_doc_id)
    }

    /// `InMemDocListDecoder::DecodeSkipList`.
    pub fn decode_skip_list(&mut self, start_doc_id: u32) -> SkipListDecode {
        enum Outcome {
            Matched(u32, u32, u32, u32, i32),
            Exhausted(u32, u32, u32, i32),
        }
        let outcome = match self.skiplist_reader.as_mut() {
            None => {
                let (success, last_doc_id) =
                    self.decode_without_skip_list(self.last_doc_id_in_prev_record, 0, start_doc_id);
                return SkipListDecode {
                    success,
                    prev_last_doc_id: 0,
                    last_doc_id,
                    current_ttf: 0,
                };
            }
            Some(reader) => match reader.skip_to(start_doc_id) {
                Some(result) => Outcome::Matched(
                    result.doc_id,
                    result.prev_doc_id,
                    result.offset,
                    result.delta,
                    reader.get_skipped_item_count(),
                ),
                None => Outcome::Exhausted(
                    reader.get_last_key_in_buffer(),
                    reader.get_last_value_in_buffer(),
                    reader.get_current_ttf(),
                    reader.get_skipped_item_count(),
                ),
            },
        };
        match outcome {
            Outcome::Matched(doc_id, prev_doc_id, offset, delta, skipped) => {
                self.last_doc_id_in_prev_record = prev_doc_id;
                self.last_doc_id = doc_id;
                self.offset = offset;
                self.record_len = delta;
                self.skipped_item_count = skipped as u32;
                self.current_ttf = self
                    .skiplist_reader
                    .as_ref()
                    .map_or(0, SkipListReader::get_prev_ttf);
                SkipListDecode {
                    success: true,
                    prev_last_doc_id: prev_doc_id,
                    last_doc_id: doc_id,
                    current_ttf: i64::from(self.current_ttf),
                }
            }
            Outcome::Exhausted(last_key, offset, ttf, skipped) => {
                self.last_doc_id_in_prev_record = last_key;
                self.offset = offset;
                self.current_ttf = ttf;
                self.skipped_item_count = skipped as u32;
                let (success, last_doc_id) =
                    self.decode_without_skip_list(last_key, offset, start_doc_id);
                SkipListDecode {
                    success,
                    prev_last_doc_id: last_key,
                    last_doc_id,
                    current_ttf: i64::from(self.current_ttf),
                }
            }
        }
    }

    /// `InMemDocListDecoder::DecodeCurrentDocIDBuffer`.
    pub fn decode_current_doc_id_buffer(&mut self, doc_buffer: &mut Vec<u32>) -> bool {
        if self.finish_decoded {
            doc_buffer.clear();
            doc_buffer.extend_from_slice(&self.doc_buffer_to_copy[..self.decode_count]);
            self.finish_copy_prepared_doc_buffer = true;
            return true;
        }
        let Some(buffer) = &self.doc_list_buffer else {
            return false;
        };
        self.doc_list_reader.seek(buffer, self.offset as usize);
        match self.doc_list_reader.decode_u32(buffer, MAX_DOC_PER_RECORD) {
            Some(values) => {
                doc_buffer.clear();
                doc_buffer.extend_from_slice(&values);
                true
            }
            None => false,
        }
    }

    /// `InMemDocListDecoder::DecodeCurrentTFBuffer`.
    pub fn decode_current_tf_buffer(&mut self, tf_buffer: &mut Vec<u32>) -> bool {
        let Some(buffer) = &self.doc_list_buffer else {
            return false;
        };
        match self.doc_list_reader.decode_u32(buffer, MAX_DOC_PER_RECORD) {
            Some(values) => {
                tf_buffer.clear();
                tf_buffer.extend_from_slice(&values);
                true
            }
            None => false,
        }
    }

    /// `InMemDocListDecoder::DecodeCurrentDocPayloadBuffer`.
    pub fn decode_current_doc_payload_buffer(&mut self, payload: &mut Vec<u16>) -> bool {
        let Some(buffer) = &self.doc_list_buffer else {
            return false;
        };
        match self.doc_list_reader.decode_u16(MAX_DOC_PER_RECORD, buffer) {
            Some(values) => {
                payload.clear();
                payload.extend_from_slice(&values);
                true
            }
            None => false,
        }
    }

    /// `InMemDocListDecoder::GetSeekedDocCount`.
    pub fn get_seeked_doc_count(&self) -> u32 {
        self.skipped_item_count << MAX_DOC_PER_RECORD_BIT_NUM
    }

    /// `InMemDocListDecoder::GetBlockMaxInfo`.
    pub fn get_block_max_info(&self) -> (u32, u16) {
        if !self.finish_decoded {
            if let Some(reader) = &self.skiplist_reader {
                return reader.get_block_max_info();
            }
        }
        (u32::MAX, u16::MAX)
    }

    pub fn option(&self) -> DocListFormatOption {
        self.option
    }

    pub fn df(&self) -> u32 {
        self.df
    }
}

#[cfg(test)]
#[path = "doc_list_tests_ut.rs"]
mod tests;
