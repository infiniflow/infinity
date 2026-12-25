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

//! Segment-level full-text index: one inverted index per segment, in the two
//! forms the reference keeps (`memory_indexer*`, `disk_segment_reader*`).
//!
//! A table's rows are split into segments; each segment owns one full-text
//! index. While a segment is being built its index lives in memory; once it is
//! sealed the index is written as the C++ file family and queried through
//! `mmap`, so the resident set no longer grows with the table:
//!
//!   * `{index_dir}/{base_name}.dic` — TermMeta records followed by the FST
//!     mapping `term -> TermMeta offset` ([`crate::invertedindex::format::encode_dic`]).
//!   * `{index_dir}/{base_name}.pos` — the per-term postings slices.
//!   * `{index_dir}/{base_name}.len` — `u32[row_count]` document lengths.
//!
//! `docid_t` is a segment offset, exactly like the reference: a segment covers
//! the contiguous row-id range `base_row_id..base_row_id + doc_count`, and a
//! posting's id is `row - base_row_id`. A row that carries no text (the
//! reference's `InsertGap`) is a document with no posting and a zero length, so
//! no row-id table is needed on disk - the three files above are the whole
//! segment, byte for byte what the reference writes.
//!
//! The `.pos` slice uses the reference framing
//! (`VInt doc_skip_len, VInt doc_len, doc_skip, doc_list, VInt pos_skip_len,
//! VInt pos_len, pos_skip, pos_list`). A doc-list body is, per 128-row block,
//! the document-id deltas block followed by the term-frequency block, each
//! through `IntEncoder<u32>` — a `u8` word count and the SIMD-BP128 payload
//! (`int_encoder.cppm:92-99`, `PostingByteSlice::DoFlush`
//! `posting_byte_slice_impl.cpp:18-32`) — and, when `of_doc_payload` is set, a
//! payload block through `IntEncoder<u16>`/NewPForDelta, which has no word
//! count prefix (`int_encoder.cppm:47-54`).
//!
//! The position half is produced by
//! [`crate::invertedindex::format::position_list::PositionListEncoder`], i.e. by the
//! same code `PositionListEncoder::Dump` runs
//! (`position_list_encoder_impl.cpp:66-92`): delta-coded positions flushed in
//! `MAX_POS_PER_RECORD`-position blocks, each block framed by the
//! `IntEncoder<u32>` `u8` word count, with a position skip list holding
//! `(total_pos_count, block_size)` per flushed block and a `VInt`-prefixed pair
//! of stream lengths. `TermMeta::pos_start`/`pos_end` delimit that half, which
//! is what `Lookup(term, fetch_position = true)` slices
//! (`posting_writer_impl.cpp:52-63`, `disk_segment_reader_impl.cpp:120-131`), so
//! a sealed segment can serve phrase queries through
//! [`SegmentIndexReader::positions`].
//!
//! `.dic` and `.len` are byte-identical to the reference, and so is `.pos`: the
//! doc half is written by [`crate::invertedindex::format::DocListEncoder`],
//! which applies the same `IntEncoder` field framing as `DocListEncoder::Dump`
//! (`doc_list_encoder_impl.cpp:96-117`), and the position half by the port's
//! `PositionListEncoder` (see `docs/CPP_FORMAT_SPEC.md` §9.3.5).

use std::collections::BTreeMap;

use crate::invertedindex::chunk_manifest::{ChunkManifest, LiveStats};
use crate::mapped::MappedFile;

use crate::format::FormatError;
use crate::invertedindex::format::position_list::decode_position_list;
use crate::invertedindex::format::{
    build_fst, decode_dic_meta_at, decode_u32_block_all, dic_fst, encode_column_lengths,
    encode_dic, encode_term_meta_region_with_offsets, fst_get, fulltext_chunk_file,
    DocListFormatOption, FstStream, SkipListFormat, SkipListReader, TermMeta, TermMetaFlags,
    TermPostings, FULLTEXT_DICT_SUFFIX, FULLTEXT_LENGTH_SUFFIX, FULLTEXT_POSTING_SUFFIX,
    POSTING_MINI_BLOCK,
};
use crate::invertedindex::index_merger::{decode_doc_block, PostingWriter};

/// One term's posting entry in a segment: `(row id, term frequency, positions)`.
///
/// The positions are the ascending token offsets [`PostingWriter::add_position`]
/// recorded for that document. An empty vector means the term was indexed
/// without a position list, which is written as the reference's
/// `of_position_list`-less slice.
pub type PostingEntry = (u64, u32, Vec<u32>);

/// A term's occurrences per document: `(row id, ascending positions)`, ordered
/// by row id. This is what [`SegmentIndexReader::positions`] returns.
pub type TermPositions = Vec<(u64, Vec<u32>)>;

/// Writes one segment's full-text index.
///
/// `docs` must be sorted by row id and `postings` must be sorted by term
/// (a `BTreeMap` is), with each posting list sorted by row id. `base_row_id`
/// is the segment's first row id; every `row - base_row_id` must fit `u32`.
///
/// This is the reference's single-source case: one `PostingWriter` per term,
/// exactly the objects [`crate::invertedindex::index_merger::ColumnIndexMerger`]
/// drives for a multi-source merge, so both paths write the same bytes.
pub async fn write_segment_index(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    postings: &BTreeMap<String, Vec<PostingEntry>>,
    flags: TermMetaFlags,
) -> Result<(), FormatError> {
    write_segment_index_inner(
        index_dir,
        base_name,
        base_row_id,
        docs,
        postings,
        flags,
        &|_, _| 0,
    )
    .await
}

/// Same as [`write_segment_index`], with the per-`(term, row)` **doc payload**
/// (`DocListEncoder::AddDocument`'s third column) taken from `payloads`.
///
/// The reference writes that column when `of_doc_payload` is set; a
/// `rankfeatures` index uses it to carry the feature weight. The merge copies it
/// per `(term, document)`, so this entry point is what makes that dimension
/// testable against the reference's bytes.
pub async fn write_segment_index_with_payloads(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    postings: &BTreeMap<String, Vec<PostingEntry>>,
    payloads: &BTreeMap<String, BTreeMap<u64, u16>>,
    flags: TermMetaFlags,
) -> Result<(), FormatError> {
    let payload_of = |term: &str, row: u64| -> u16 {
        payloads
            .get(term)
            .and_then(|rows| rows.get(&row))
            .copied()
            .unwrap_or(0)
    };
    write_segment_index_inner(
        index_dir,
        base_name,
        base_row_id,
        docs,
        postings,
        flags,
        &payload_of,
    )
    .await
}

async fn write_segment_index_inner(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    postings: &BTreeMap<String, Vec<PostingEntry>>,
    flags: TermMetaFlags,
    payload_of: &(dyn Fn(&str, u64) -> u16 + Send + Sync),
) -> Result<(), FormatError> {
    write_segment_index_streaming(
        index_dir,
        base_name,
        base_row_id,
        docs,
        flags,
        None,
        &mut |emit| {
            for (term, list) in postings {
                let payload = |row: u64| payload_of(term, row);
                emit(term, list, &payload);
            }
        },
    )
    .await
}

/// Writes the three files of a segment while the caller produces one term at a
/// time, in ascending byte order.
///
/// This is the reference's `SortMergerTermTuple` shape (`memory_indexer_impl.cpp`
/// `OfflineDump`): the term metadata and the FST dictionary still accumulate
/// (they are per term, not per posting), but only one term's postings exist at a
/// time, so sealing a large tail never needs the whole segment's postings in the
/// heap. `write_segment_index` drives the same writer from a materialised map, so
/// both paths emit identical bytes.
/// One term's postings plus the payload lookup for its rows: what
/// [`write_segment_index_streaming`] hands to the callback it is given.
pub type TermSink<'a> = dyn FnMut(&str, &[PostingEntry], &dyn Fn(u64) -> u16) + 'a;

/// One mini-block's decoded columns: `doc_id` deltas, frequencies, doc payloads.
pub type DecodedDocBlock = (Vec<u32>, Vec<u32>, Vec<u16>);

/// How many terms one seal batch encodes before the writer appends them.
///
/// Encoding is parallel, appending is sequential, and the batch bounds how much
/// encoded output is in flight: the streaming shape's point was that sealing a
/// large tail never holds the whole segment's postings, and a batch keeps that
/// true while giving the pool something to do.
const SEAL_BATCH_TERMS: usize = 256;

/// One term waiting to be encoded: its name, postings and per-document payloads.
///
/// The payloads are resolved when the term is produced (`payload_of` borrows the
/// caller's map) because the encoder runs later, on another thread.
struct TermBatch {
    term: String,
    list: Vec<PostingEntry>,
    payloads: Vec<u16>,
}

/// Encodes `batch` (in parallel) and appends the results to `pos` in order.
///
/// The per-term `TermMeta` offsets are relative to the buffer the encoder wrote
/// into; shifting them by the position the term ends up at keeps the `.pos`
/// slice layout identical to the serial writer's - only who did the encoding
/// changes (plan 6.13.3).
#[allow(clippy::too_many_arguments)] // one argument per piece of the segment being built
async fn flush_term_batch(
    batch: &mut Vec<TermBatch>,
    flags: TermMetaFlags,
    base_row_id: u64,
    doc_count: u32,
    doc_len: std::sync::Arc<std::collections::HashMap<u64, u32>>,
    encode_workers: Option<usize>,
    pos: &mut Vec<u8>,
    metas: &mut Vec<TermMeta>,
    terms: &mut Vec<Vec<u8>>,
) -> Result<(), FormatError> {
    if batch.is_empty() {
        return Ok(());
    }
    // Pure encoding: each term is independent and writes only its own frame, so
    // a term is the CPU leaf. Each becomes a tokio task under the core bound and
    // runs on the CPU-bound dispatch; the writer stays a single sequential
    // append.
    //
    // `map_cpu_bound`, not `map_blocking`: the encode waits on nothing, so it
    // must not share the blocking pool with work that does. That pool is where
    // a scan parks while it waits for its scan-gate slot, and a leaf that took
    // a thread from it was enough to starve the fan-out underneath the seal.
    //
    // The closure owns everything it reads (the term comes with the item, the
    // doc lengths are shared by `Arc`), so each body is `'static` and a decode
    // never borrows the caller's stack.
    // The startup recovery states its own cap so four table tasks do not each
    // fan out over every core; online callers pass `None` and keep the
    // process-wide default.
    let cap = encode_workers.unwrap_or(usize::MAX).max(1);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(batch.len())
        .min(cap);
    let items: Vec<TermBatch> = std::mem::take(batch);
    let encode_one = std::sync::Arc::new(
        move |item: TermBatch| -> Result<(String, Vec<u8>, TermMeta), common::Error> {
            let fail = |e: FormatError| common::Error::Invalid(e.to_string());
            let mut frame: Vec<u8> = Vec::new();
            let mut writer = PostingWriter::new(flags);
            for ((row, tf, positions), payload) in item.list.iter().zip(&item.payloads) {
                // `docid_t` is the segment offset (`row - base_row_id`), the same
                // subtraction the reference makes; no table and no search.
                let Some(doc) = row
                    .checked_sub(base_row_id)
                    .filter(|offset| *offset < u64::from(doc_count))
                else {
                    return Err(fail(FormatError::Invalid(format!(
                        "term '{}' has a posting for row {row}, which is outside the segment \
                     starting at {base_row_id}",
                        item.term
                    ))));
                };
                let doc = doc as u32;
                let len = doc_len.get(row).copied().unwrap_or(*tf);
                // `PostingWriter::AddPosition` counts the frequency and writes the
                // position stream (`posting_writer_impl.cpp:87-92`), so the two can
                // never disagree.
                if positions.is_empty() {
                    // Indexed without a position list: the frequency can only come
                    // from the caller (`SetCurrentTF`).
                    writer.set_current_tf(*tf);
                } else if positions.len() == *tf as usize {
                    for p in positions {
                        writer.add_position(*p);
                    }
                } else {
                    return Err(fail(FormatError::Invalid(format!(
                        "term '{}' has {} positions for document {row} but its frequency is {tf}",
                        item.term,
                        positions.len()
                    ))));
                }
                writer.end_document(doc, len, *payload);
            }
            let meta = writer.dump(&mut frame);
            Ok((item.term, frame, meta))
        },
    );
    let encoded: Vec<(String, Vec<u8>, TermMeta)> = match encode_workers {
        // The startup recovery caps the encode width, so one job per term paid
        // a per-term round trip through the runtime (spawn, permit, spawn the
        // blocking body, wake the joining task) for work that is a pure CPU
        // leaf. Hand each worker one **contiguous** shard instead: the shards
        // keep the term order, so appending them in shard order produces the
        // same bytes, and the runtime only sees one job per shard.
        Some(_) => {
            let shard_count = workers.min(items.len()).max(1);
            let per_shard = items.len().div_ceil(shard_count);
            let mut shards: Vec<Vec<TermBatch>> = Vec::with_capacity(shard_count);
            let mut rest = items;
            while !rest.is_empty() {
                let tail = rest.split_off(rest.len().min(per_shard));
                shards.push(rest);
                rest = tail;
            }
            let count = shards.len();
            let one = std::sync::Arc::clone(&encode_one);
            index::parallel::map_cpu_bound(shards, count, move |shard: Vec<TermBatch>| {
                let mut out = Vec::with_capacity(shard.len());
                for item in shard {
                    out.push(one(item)?);
                }
                Ok(out)
            })
            .await
            .map_err(|e| FormatError::Invalid(e.to_string()))?
            .into_iter()
            .flatten()
            .collect()
        }
        // Online callers keep the original one-task-per-term fan-out.
        None => {
            let one = std::sync::Arc::clone(&encode_one);
            index::parallel::map_cpu_bound(items, workers, move |item| one(item))
                .await
                .map_err(|e| FormatError::Invalid(e.to_string()))?
        }
    };
    for (term, frame, mut meta) in encoded {
        let base = pos.len() as u64;
        meta.doc_start += base;
        meta.pos_start += base;
        meta.pos_end += base;
        pos.extend_from_slice(&frame);
        metas.push(meta);
        terms.push(term.into_bytes());
    }
    Ok(())
}

pub async fn write_segment_index_streaming(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    flags: TermMetaFlags,
    encode_workers: Option<usize>,
    for_each_term: &mut (dyn FnMut(&mut TermSink<'_>) + Send),
) -> Result<(), FormatError> {
    write_segment_index_streaming_live(
        index_dir,
        base_name,
        base_row_id,
        docs,
        flags,
        None,
        encode_workers,
        for_each_term,
    )
    .await
}

/// [`write_segment_index_streaming`] with the chunk's live statistics stated.
///
/// `docs` still describes every row the chunk spans (the `.len` slots are
/// addressed by `row - base_row_id`, so they cannot be compacted), while
/// `live` is what a predicate still sees: the token count of the documents the
/// caller kept (`sum(dl)`) and how many of them there are (BM25 `N`). `None`
/// means the chunk holds every document it lists, which is the seal path's
/// answer once deleted rows are filtered out of `docs`.
#[allow(clippy::too_many_arguments)] // one argument per piece of the chunk being built
pub async fn write_segment_index_streaming_live(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    flags: TermMetaFlags,
    live: Option<LiveStats>,
    encode_workers: Option<usize>,
    for_each_term: &mut (dyn FnMut(&mut TermSink<'_>) + Send),
) -> Result<(), FormatError> {
    write_segment_index_streaming_with_live(
        index_dir,
        base_name,
        base_row_id,
        docs,
        flags,
        SEAL_BATCH_TERMS,
        live,
        encode_workers,
        for_each_term,
    )
    .await
}

/// [`write_segment_index_streaming`] with the encode batch size stated.
///
/// The batch only decides how many terms are encoded together; the bytes are
/// the same for any value, which is what `batching_does_not_change_the_bytes`
/// pins. It exists so a test can drive the extremes (one term per batch, one
/// batch for the whole segment) without a build-time knob.
pub async fn write_segment_index_streaming_with(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    flags: TermMetaFlags,
    batch_terms: usize,
    for_each_term: &mut (dyn FnMut(&mut TermSink<'_>) + Send),
) -> Result<(), FormatError> {
    write_segment_index_streaming_with_live(
        index_dir,
        base_name,
        base_row_id,
        docs,
        flags,
        batch_terms,
        None,
        None,
        for_each_term,
    )
    .await
}

/// [`write_segment_index_streaming_with`] with the live statistics and the
/// publish marker of the chunk.
#[allow(clippy::too_many_arguments)] // one argument per piece of the chunk being built, as `write_segment_index`
pub async fn write_segment_index_streaming_with_live(
    index_dir: &str,
    base_name: &str,
    base_row_id: u64,
    docs: &[(u64, u32)],
    flags: TermMetaFlags,
    batch_terms: usize,
    live: Option<LiveStats>,
    encode_workers: Option<usize>,
    for_each_term: &mut (dyn FnMut(&mut TermSink<'_>) + Send),
) -> Result<(), FormatError> {
    let batch_terms = batch_terms.max(1);

    // A segment covers the **contiguous** row-id range `base_row_id..base_row_id
    // + doc_count`, exactly like the reference's `ChunkIndexMetaInfo`: a posting's
    // `docid_t` is `row - base_row_id` and `.len` is indexed by that subtraction,
    // so a row that carries no text (the reference's `InsertGap`) is simply a
    // document with no posting and length 0 - it is still addressable. `docs`
    // only lists the rows that do carry text; the holes between them are padded
    // into `.len` here instead of being compressed away.
    if docs.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err(FormatError::Invalid(
            "a segment's documents must be strictly ascending by row id".into(),
        ));
    }
    let Some((first_row, _)) = docs.first() else {
        return Err(FormatError::Invalid(
            "a segment needs at least one document".into(),
        ));
    };
    if *first_row < base_row_id {
        return Err(FormatError::Invalid(format!(
            "the segment starts at row {base_row_id} but holds a document at row {first_row}"
        )));
    }
    let last_row = docs[docs.len() - 1].0;
    // A chunk is one `base_row_id` plus one `.len` for `base_row_id..=last_row`,
    // so a set that mixes two `ROW_ID` segments (2^32 apart) is not a wide chunk
    // but a hole: it would allocate and write up to 4 G padding entries where no
    // row exists. The caller splits at the boundary (`TextIndex::claim_seal`
    // seals a tail before a row of the next segment arrives) - refuse instead of
    // padding across the gap.
    if (base_row_id >> 32) != (last_row >> 32) {
        return Err(FormatError::Invalid(format!(
            "a segment cannot span two ROW_ID segments: it starts at row {base_row_id} \
             (segment {}) and holds row {last_row} (segment {})",
            base_row_id >> 32,
            last_row >> 32
        )));
    }
    let doc_count = u32::try_from(last_row - base_row_id + 1).map_err(|_| {
        FormatError::Invalid(format!(
            "the segment at {base_row_id} spans more than u32::MAX rows"
        ))
    })?;
    // `doc_count` is the span, holes included, so a sparse segment can ask for a
    // large padding buffer. `try_reserve` turns "the span is absurd" into a
    // format error the caller can report, instead of an abort from `vec![0; n]`.
    let mut lengths: Vec<u32> = Vec::new();
    lengths
        .try_reserve_exact(doc_count as usize)
        .map_err(|error| {
            FormatError::Invalid(format!(
                "the segment at {base_row_id} would need {doc_count} length entries: {error}"
            ))
        })?;
    lengths.resize(doc_count as usize, 0);
    let mut doc_len: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::with_capacity(docs.len());
    for (row, len) in docs {
        lengths[(row - base_row_id) as usize] = *len;
        doc_len.insert(*row, *len);
    }
    // Shared with every encode task instead of copied per batch.
    let doc_len = std::sync::Arc::new(doc_len);
    let len_bytes = encode_column_lengths(&lengths);

    let mut pos: Vec<u8> = Vec::new();
    let mut metas: Vec<TermMeta> = Vec::new();
    let mut terms: Vec<Vec<u8>> = Vec::new();
    // Terms are encoded as tokio tasks in batches (plan 6.13.3): the CPU
    // half - doc-list and position-list encoding - is what a large seal spends
    // its time on, while the writer itself must stay a single sequential
    // append. A batch bounds the memory at `batch_terms` terms' postings,
    // which is the same bound the streaming shape was introduced for.
    // `for_each_term` is a synchronous sink (the seal reads the caller's tail
    // through it), so it only **collects** here; the encode runs afterwards, in
    // one fan-out per `batch_terms` chunk. Encoding inside the sink would need
    // an `await` in a `FnMut`, and blocking on it there is what put a blocking
    // thread inside a fan-out that another blocking thread was waiting for.
    let mut batches: Vec<Vec<TermBatch>> = vec![Vec::new()];
    {
        let mut emit = |term: &str, list: &[PostingEntry], payload_of: &dyn Fn(u64) -> u16| {
            if list.is_empty() {
                return;
            }
            // The payload closure borrows the caller's storage, so the values
            // are taken now; encoding later must not touch it.
            let payloads: Vec<u16> = list.iter().map(|(row, _, _)| payload_of(*row)).collect();
            let current = batches.last_mut().expect("one batch is always open");
            current.push(TermBatch {
                term: term.to_string(),
                list: list.to_vec(),
                payloads,
            });
            // Close the batch at the caller's bound so the memory the postings
            // occupy stays bounded while the sink runs.
            if current.len() >= batch_terms {
                batches.push(Vec::new());
            }
        };
        for_each_term(&mut emit);
    }
    for mut batch in batches {
        if batch.is_empty() {
            continue;
        }
        flush_term_batch(
            &mut batch,
            flags,
            base_row_id,
            doc_count,
            std::sync::Arc::clone(&doc_len),
            encode_workers,
            &mut pos,
            &mut metas,
            &mut terms,
        )
        .await?;
    }

    let (meta_region, offsets) = encode_term_meta_region_with_offsets(&metas, flags);
    let entries: Vec<(Vec<u8>, u64)> = terms.into_iter().zip(offsets).collect();
    let fst = build_fst(&entries);
    let dic = encode_dic(&meta_region, &fst);

    // Every file goes through the chunk store, dedicated (`try_compose = false`
    // like the reference's full-text writer): a persistence profile publishes it
    // as an object of its own at the same moment, instead of a checkpoint-time
    // sweep finding it later.
    // The publish marker goes last: it is what makes "all three files are on
    // the disk at these sizes" a fact the loader can check. Without it a crash
    // between the writes above leaves a `.dic` that `load_sealed` would find
    // beside the previous generation's `.pos`/`.len`.
    let live = live.unwrap_or_else(|| LiveStats::of(docs));
    let manifest = ChunkManifest {
        span_docs: doc_count,
        live_docs: live.docs.min(doc_count),
        total_len: live.total_len,
        dic_len: dic.len() as u64,
        pos_len: pos.len() as u64,
        len_len: len_bytes.len() as u64,
    };
    // Tokio's blocking pool runs the file publication without parking the
    // executor. This storage leaf carries no session or read timestamp.
    let index_dir = index_dir.to_owned();
    let base_name = base_name.to_owned();
    #[expect(
        clippy::disallowed_methods,
        reason = "storage file publication without executor state"
    )]
    tokio::task::spawn_blocking(move || {
        crate::format::create_dir_all_synced(std::path::Path::new(&index_dir))
            .map_err(|e| FormatError::Io(e.to_string()))?;
        let store = crate::chunk_store::chunk_store();
        for (suffix, bytes) in [
            (FULLTEXT_DICT_SUFFIX, dic),
            (FULLTEXT_POSTING_SUFFIX, pos),
            (FULLTEXT_LENGTH_SUFFIX, len_bytes),
        ] {
            let path = fulltext_chunk_file(&index_dir, &base_name, suffix);
            store
                .write_dedicated(std::path::Path::new(&path), &bytes)
                .map_err(|e| FormatError::Io(e.to_string()))?;
        }
        manifest.write(&index_dir, &base_name)
    })
    .await
    .map_err(|e| FormatError::Io(e.to_string()))??;
    Ok(())
}

/// A sealed segment's index, mapped from disk. Postings are decoded per term on
/// demand: the mapping shares the page cache, so a query does not keep the
/// table's postings in the process heap.
pub struct SegmentIndexReader {
    dic: MappedFile,
    pos: MappedFile,
    len: MappedFile,
    /// First row id of the segment: the reference's `base_row_id`, which makes a
    /// posting's `docid_t` equal `row - base_row_id`
    /// (`ChunkIndexMetaInfo::base_row_id_`).
    base_row_id: u64,
    flags: TermMetaFlags,
    /// The name the three files were opened under (`ft_{base:016x}` or the
    /// merged `ft_{base:016x}_{rows:x}`), which a merge needs as its source id.
    base_name: String,
}

impl SegmentIndexReader {
    /// Opens `{dir}/{base_name}.{dic,pos,len}` and validates the set.
    ///
    /// The mapping is the one `unsafe` operation on this path (see PORTING.md
    /// §2.8): a segment is immutable once sealed, so the mapped region cannot
    /// change underneath the reader (rebuilds write a new base name instead of
    /// overwriting).
    ///
    /// Validation, in the order it costs:
    ///
    /// * `.len` must be a whole number of `u32` slots — a truncated write
    ///   leaves a partial slot, and `doc_count` is derived from that length;
    /// * `.dic` must carry a parseable FST region — a truncated dictionary
    ///   would otherwise be read as a shorter one with valid-looking offsets;
    /// * when the chunk's [`ChunkManifest`] is present, the three files must be
    ///   the exact bytes it recorded. That is what rejects a file set published
    ///   in two generations (`.dic` from a retried seal, `.pos`/`.len` left from
    ///   the previous one), which decodes into wrong rows rather than failing.
    ///
    /// A chunk with no manifest (written by the reference, or by this port
    /// before the marker existed) passes on the structural checks alone, so old
    /// data stays readable.
    pub fn open(
        dir: &str,
        base_name: &str,
        base_row_id: u64,
        flags: TermMetaFlags,
    ) -> Result<Self, FormatError> {
        // `chunk_store().open` is the resolution step of the reference's
        // `pm->GetObjCache` + `MmapFile(pm->GetObjPath(...))`: the local copy is
        // used when it is there, and the object's part is mapped when the file
        // set was only ever published to the persistence manager.
        let store = crate::chunk_store::chunk_store();
        let map = |suffix: &str| -> Result<MappedFile, FormatError> {
            let path = fulltext_chunk_file(dir, base_name, suffix);
            store
                .open(std::path::Path::new(&path))
                .map_err(|e| FormatError::Io(e.to_string()))
        };
        let len = map(FULLTEXT_LENGTH_SUFFIX)?;
        if len.len() % 4 != 0 {
            return Err(FormatError::Invalid(format!(
                "chunk '{base_name}': the .len file is {} bytes, not a whole number of u32 slots",
                len.len()
            )));
        }
        let dic = map(FULLTEXT_DICT_SUFFIX)?;
        // The FST region's own trailer is the only structural check a `.dic`
        // carries; a truncated write loses it.
        dic_fst(&dic)?;
        let pos = map(FULLTEXT_POSTING_SUFFIX)?;
        if let Some(manifest) = ChunkManifest::read(dir, base_name)? {
            if !manifest.matches_files(dic.len() as u64, pos.len() as u64, len.len() as u64) {
                return Err(FormatError::Invalid(format!(
                    "chunk '{base_name}': the files are {} / {} / {} bytes, but its marker \
                     records {} / {} / {}",
                    dic.len(),
                    pos.len(),
                    len.len(),
                    manifest.dic_len,
                    manifest.pos_len,
                    manifest.len_len
                )));
            }
            if manifest.span_docs as usize != len.len() / 4 {
                return Err(FormatError::Invalid(format!(
                    "chunk '{base_name}': the marker records {} documents but .len holds {}",
                    manifest.span_docs,
                    len.len() / 4
                )));
            }
        }
        Ok(Self {
            dic,
            pos,
            len,
            base_row_id,
            flags,
            base_name: base_name.to_string(),
        })
    }

    /// Row ids in segment order: the contiguous range
    /// `base_row_id..base_row_id + doc_count`, which is the only shape the
    /// reference's segments have (there is no row table on disk).
    pub fn rows(&self) -> Vec<u64> {
        let base = self.base_row_id;
        (0..self.doc_count() as u64).map(|ord| base + ord).collect()
    }

    /// Row id of segment offset `ord`.
    pub fn row_at(&self, ord: u32) -> Option<u64> {
        (ord as usize)
            .lt(&self.doc_count())
            .then_some(self.base_row_id + u64::from(ord))
    }

    /// Segment offset (`docid_t`) of `row`, if the segment holds it.
    pub fn ordinal(&self, row: u64) -> Option<u32> {
        let doc = row.checked_sub(self.base_row_id)?;
        (doc < self.doc_count() as u64).then_some(doc as u32)
    }

    /// Ordinal (`docid_t`) of the first row the segment holds at or after
    /// `row`, `None` when it holds nothing that far out.
    ///
    /// This is the mapping a seek needs: the skip list is keyed by ordinal, and
    /// an ordinal is `row - base_row_id` **only while the segment is dense**.
    /// Deriving it from the stored rows keeps a segment that skips row ids
    /// addressable - a target inside a hole seeks to the next stored row instead
    /// of to a doc id that carries no posting.
    pub fn ordinal_at_or_after(&self, row: u64) -> Option<u32> {
        let span = self.doc_count() as u64;
        if span == 0 {
            return None;
        }
        Some(match row.checked_sub(self.base_row_id) {
            // Before the segment: its first row is the first one at or after.
            None => 0,
            Some(offset) if offset < span => offset as u32,
            Some(_) => return None,
        })
    }

    /// The document length of `row` (BM25 `dl`), addressed by its segment
    /// offset, which is the index into `.len`.
    pub fn doc_len_of_row(&self, row: u64) -> Option<u32> {
        self.doc_len(self.ordinal(row)?)
    }

    /// The document length at segment offset `doc` (the BM25 `dl`).
    pub fn doc_len(&self, doc: u32) -> Option<u32> {
        let off = doc as usize * 4;
        let bytes = self.len.get(off..off + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// The row range the segment covers (first and last row id), when it holds
    /// any document. Consecutive segments are disjoint, which is what lets a
    /// query concatenate their posting lists instead of merging them.
    pub fn row_range(&self) -> Option<(u64, u64)> {
        let doc_count = self.doc_count();
        if doc_count == 0 {
            return None;
        }
        Some((self.base_row_id, self.base_row_id + doc_count as u64 - 1))
    }

    /// Number of documents in the segment.
    pub fn doc_count(&self) -> usize {
        self.len.len() / 4
    }

    /// The term's dictionary entry, exactly what the FST lookup yields.
    pub fn lookup(&self, term: &str) -> Result<Option<TermMeta>, FormatError> {
        let fst = dic_fst(&self.dic)?;
        let Some(offset) = fst_get(fst, term.as_bytes())? else {
            return Ok(None);
        };
        decode_dic_meta_at(&self.dic, offset, self.flags).map(Some)
    }

    /// Every term in the segment's dictionary, in lexicographic order
    /// (`DictionaryReader::Next`).
    pub fn terms(&self) -> Result<Vec<String>, FormatError> {
        let fst = dic_fst(&self.dic)?;
        Ok(FstStream::new(fst)?
            .map(|(key, _)| String::from_utf8_lossy(&key).into_owned())
            .collect())
    }

    /// The dictionary as `(term, TermMeta)` in lexicographic order — what
    /// `ColumnIndexIterator::Next` walks (`column_index_iterator_impl.cpp:73-84`)
    /// and therefore what a merge iterates.
    pub fn term_entries(&self) -> Result<Vec<(String, TermMeta)>, FormatError> {
        let fst = dic_fst(&self.dic)?;
        let mut out = Vec::new();
        for (key, offset) in FstStream::new(fst)? {
            let term = String::from_utf8_lossy(&key).into_owned();
            out.push((term, decode_dic_meta_at(&self.dic, offset, self.flags)?));
        }
        Ok(out)
    }

    /// This segment's base row id (`ChunkIndexMetaInfo::base_row_id_`).
    pub fn base_row_id(&self) -> u64 {
        self.base_row_id
    }

    /// The base name the segment was opened under
    /// (`ChunkIndexMetaInfo::base_name_`).
    pub fn base_name(&self) -> &str {
        &self.base_name
    }

    /// The option flags the segment is read (and was written) with.
    pub fn flags(&self) -> TermMetaFlags {
        self.flags
    }

    /// The term's `.pos` slice, i.e. `pos[doc_start..pos_end]`.
    pub fn posting_slice(&self, meta: &TermMeta) -> Result<Option<&[u8]>, FormatError> {
        let start = meta.doc_start as usize;
        let end = meta.pos_end as usize;
        if end < start {
            return Ok(None);
        }
        Ok(self.pos.get(start..end))
    }

    /// Decodes one term's posting list into `(row id, term frequency)` pairs,
    /// ascending by row id, with `base_row_id` added back.
    pub fn postings(&self, term: &str) -> Result<Vec<(u64, u32)>, FormatError> {
        let Some(meta) = self.lookup(term)? else {
            return Ok(Vec::new());
        };
        let start = meta.doc_start as usize;
        let end = meta.pos_end as usize;
        let slice = self.pos.get(start..end).ok_or(FormatError::Truncated {
            need: end,
            got: self.pos.len(),
        })?;
        let (framed, _) = TermPostings::decode(slice)?;
        let df = meta.doc_freq as usize;
        let mut docs: Vec<u32> = Vec::with_capacity(df);
        let mut tfs: Vec<u32> = Vec::with_capacity(df);
        let mut off = 0usize;
        let mut left = df;
        while left > 0 {
            let take = left.min(POSTING_MINI_BLOCK);
            let (d, t, _) = self.decode_doc_block(&framed.doc_list, &mut off, take)?;
            docs.extend_from_slice(&d);
            tfs.extend_from_slice(&t);
            left -= take;
        }
        let mut out = Vec::with_capacity(df);
        let mut last: u32 = 0;
        for (doc, tf) in docs.into_iter().zip(tfs) {
            last = last.wrapping_add(doc);
            // An ordinal beyond `.len` would mean a corrupt index.
            if let Some(row) = self.row_at(last) {
                out.push((row, tf));
            }
        }
        Ok(out)
    }

    /// The doc-payload column of `term`'s doc list (`of_doc_payload`, written by
    /// `DocListEncoder::add_document`): `(row id, payload)` ascending by row id.
    ///
    /// The `rankfeatures` analyzer is the only producer (its
    /// `SmallFloat::Float122ToUInt16` weight) and
    /// `RankFeatureDocIterator` the only consumer. An index without the payload
    /// column, or a term that carries no payload, yields an empty list.
    pub fn doc_payloads(&self, term: &str) -> Result<Vec<(u64, u16)>, FormatError> {
        if !DocListFormatOption::new(self.flags.option_flag()).has_doc_payload {
            return Ok(Vec::new());
        }
        let Some(meta) = self.lookup(term)? else {
            return Ok(Vec::new());
        };
        let start = meta.doc_start as usize;
        let end = meta.pos_end as usize;
        let slice = self.pos.get(start..end).ok_or(FormatError::Truncated {
            need: end,
            got: self.pos.len(),
        })?;
        let (framed, _) = TermPostings::decode(slice)?;
        let mut off = 0usize;
        let mut left = meta.doc_freq as usize;
        let mut out = Vec::with_capacity(left);
        let mut last: u32 = 0;
        while left > 0 {
            let take = left.min(POSTING_MINI_BLOCK);
            let (deltas, _, payloads) = self.decode_doc_block(&framed.doc_list, &mut off, take)?;
            for (delta, payload) in deltas.into_iter().zip(payloads) {
                last = last.wrapping_add(delta);
                if let Some(row) = self.row_at(last) {
                    out.push((row, payload));
                }
            }
            left -= take;
        }
        Ok(out)
    }

    /// A lazy reader over one term's doc list: the reference's
    /// `DocListReader`, decoded one 128-document mini-block at a time straight
    /// from the mmap. `postings()` above materialises the whole list; the query
    /// path uses this instead so a lookup costs `O(block)` and not `O(df)`.
    pub fn term_doc_cursor(&self, term: &str) -> Result<Option<TermDocCursor<'_>>, FormatError> {
        self.term_doc_cursor_with_budget(term, |_| true)
    }

    /// Reserves the owned skip-list and reusable decode buffers before opening
    /// the cursor. A caller that denies the reservation reports its own limit.
    pub fn term_doc_cursor_with_budget(
        &self,
        term: &str,
        reserve: impl FnOnce(usize) -> bool,
    ) -> Result<Option<TermDocCursor<'_>>, FormatError> {
        let Some(meta) = self.lookup(term)? else {
            return Ok(None);
        };
        let start = meta.doc_start as usize;
        let end = meta.pos_end as usize;
        let slice = self.pos.get(start..end).ok_or(FormatError::Truncated {
            need: end,
            got: self.pos.len(),
        })?;
        // Framing: `VInt doc_skip_len, VInt doc_list_len, doc_skip, doc_list, …`
        let (doc_skip_len, n1) = crate::invertedindex::format::read_vint(slice)?;
        let (doc_list_len, n2) = crate::invertedindex::format::read_vint(&slice[n1..])?;
        let body = n1 + n2 + doc_skip_len as usize;
        let doc_list =
            slice
                .get(body..body + doc_list_len as usize)
                .ok_or(FormatError::Truncated {
                    need: body + doc_list_len as usize,
                    got: slice.len(),
                })?;
        // The position half is the second framed pair of the slice
        // (`VInt pos_skip_len, VInt pos_list_len, pos_skip, pos_list`); take a
        // slice of it instead of decoding the whole list.
        let mut pos_bytes = None;
        let mut pos_skip = None;
        let mut at = body + doc_list_len as usize;
        if let Ok((pos_skip_len, n3)) = crate::invertedindex::format::read_vint(&slice[at..]) {
            at += n3;
            if let Ok((pos_list_len, n4)) = crate::invertedindex::format::read_vint(&slice[at..]) {
                let skip_start = at + n4;
                let list_start = skip_start + pos_skip_len as usize;
                // The position skip list is `[u32 total_pos][u32 offset]` per
                // flushed record (`PositionListEncoder::flush_position_buffer`
                // → `SkipListWriter::add_item_2`), the same pair the in-memory
                // decoder seeks with (`InMemPositionListDecoder::skip_to`). It
                // is what keeps a hop from replaying the whole prefix.
                if pos_skip_len > 0 {
                    pos_skip = slice.get(skip_start..list_start);
                }
                if let Some(list) = slice.get(list_start..list_start + pos_list_len as usize) {
                    if !list.is_empty() {
                        pos_bytes = Some(list);
                    }
                }
            }
        }
        // The doc half's skip list (`DocListEncoder::add_skip_list_item`), read
        // with the same format the writer used. `skip_to` turns a forward seek
        // into one block decode instead of one per block in between; a list
        // that never filled a block has no items and is left out.
        let doc_skip = (doc_skip_len > 0)
            .then(|| slice.get(n1 + n2..n1 + n2 + doc_skip_len as usize))
            .flatten();
        let skip_bytes = [doc_skip, pos_skip]
            .into_iter()
            .flatten()
            .fold(0usize, |total, bytes| {
                total
                    .saturating_add(size_of::<SkipListReader>())
                    .saturating_add(bytes.len())
            });
        let decode_bytes = 2 * POSTING_MINI_BLOCK * size_of::<(u64, [u32; 4])>();
        if !reserve(skip_bytes.saturating_add(decode_bytes)) {
            return Ok(None);
        }
        let skip_reader = |bytes: &[u8], format: &SkipListFormat| {
            let mut reader = SkipListReader::new(format);
            reader.load_byte_slice(bytes, 0, bytes.len());
            Box::new(reader)
        };
        let skiplist = doc_skip.map(|bytes| {
            let option = DocListFormatOption::new(self.flags.option_flag());
            skip_reader(bytes, &option.skip_list_format())
        });
        let pos_skiplist =
            pos_skip.map(|bytes| skip_reader(bytes, &SkipListFormat::for_position()));
        Ok(Some(TermDocCursor {
            reader: self,
            doc_list,
            off: 0,
            left: meta.doc_freq as usize,
            rows: Vec::new(),
            tfs: Vec::new(),
            ordinals: Vec::new(),
            delta_buf: Vec::new(),
            tf_payload: None,
            tfs_decoded: false,
            at: 0,
            last_ordinal: 0,
            df: meta.doc_freq as usize,
            pos_bytes,
            pos_skiplist,
            pos_off: 0,
            pos_buf: Vec::new(),
            pos_at: 0,
            consumed: 0,
            cur_positions: Vec::new(),
            skiplist,
            skiplist_at: None,
            block_max: None,
            pos_skip: 0,
            track_positions: true,
            #[cfg(test)]
            blocks_decoded: 0,
            #[cfg(test)]
            pos_records_decoded: 0,
        }))
    }

    /// The row id of segment offset `doc` (`base_row_id + docid_t`).
    fn row_of_doc(&self, doc: u32) -> Option<u64> {
        self.row_at(doc)
    }

    /// Decodes one 128-document mini-block of a doc list: the `doc_id` column,
    /// the term-frequency column and the doc-payload column, each in the
    /// reference's per-field framing (`IntEncoder<u32>` writes a `u8` word
    /// count, `IntEncoder<u16>`/NewPForDelta writes none) — see
    /// `PostingByteSlice::DoFlush` (`posting_byte_slice_impl.cpp:18-32`) and
    /// `DocListEncoder::AddDocument` (`doc_list_encoder_impl.cpp:57-75`).
    ///
    /// Returnsthe `doc_id` deltas, the frequencies and the doc-payload column,
    /// and advances `off` past the block.
    fn decode_doc_block(
        &self,
        doc_list: &[u8],
        off: &mut usize,
        count: usize,
    ) -> Result<DecodedDocBlock, FormatError> {
        // One decoder for the cursor and the merger
        // (`index_merger::decode_doc_block`).
        let block = decode_doc_block(doc_list, off, count, self.flags)?;
        Ok((block.doc_ids, block.tfs, block.doc_payloads))
    }

    /// The positions of `term`, per document, the read side of
    /// `Lookup(term, fetch_position = true)` (`column_index_reader.cppm:56`).
    ///
    /// Returns `(row id, positions)` ascending by row id, where the positions of
    /// a row are its ascending occurrence offsets. `None` means the term is
    /// absent *or* was indexed without a position list — the reference's
    /// `PositionListDecoder::Init` with `HasPositionList()` off
    /// (`position_list_decoder_impl.cpp:61-83`).
    pub fn positions(&self, term: &str) -> Result<Option<TermPositions>, FormatError> {
        let Some(meta) = self.lookup(term)? else {
            return Ok(None);
        };
        // `pos_end == pos_start` is a slice with no position half at all, which
        // the reference writes when `of_position_list` is off.
        let start = meta.doc_start as usize;
        let end = meta.pos_end as usize;
        if end <= start {
            return Ok(None);
        }
        let slice = self.pos.get(start..end).ok_or(FormatError::Truncated {
            need: end,
            got: self.pos.len(),
        })?;
        let (framed, _) = TermPostings::decode(slice)?;
        if framed.pos_list.is_empty() {
            return Ok(None);
        }
        // The stored stream is delta-coded within a document, so the term
        // frequencies are needed to know where each document starts.
        let deltas = decode_position_list(&framed.pos_list)?;
        let postings = self.postings(term)?;
        let mut out = Vec::with_capacity(postings.len());
        let mut at = 0usize;
        for (row, tf) in postings {
            let tf = tf as usize;
            let chunk = deltas.get(at..at + tf).ok_or(FormatError::Truncated {
                need: at + tf,
                got: deltas.len(),
            })?;
            let mut pos = 0u32;
            let mut positions = Vec::with_capacity(tf);
            for delta in chunk {
                pos = pos.wrapping_add(*delta);
                positions.push(pos);
            }
            out.push((row, positions));
            at += tf;
        }
        Ok(Some(out))
    }
}

/// The reference's `DocListReader` for one term of one sealed segment
/// (`doc_list_reader.cppm`, `SkipListReader` + `DocListDecoder`): the 128-document
/// mini-blocks are decoded on demand, so `seek` costs at most one block decode
/// per call and a query that prunes never touches the rest of the list.
pub struct TermDocCursor<'a> {
    reader: &'a SegmentIndexReader,
    doc_list: &'a [u8],
    off: usize,
    /// Documents still undecoded.
    left: usize,
    /// The decoded mini-block (`row id`, `tf`, segment ordinal) and the
    /// position inside it. The ordinal indexes the segment's `.len`, so BM25's
    /// document length costs an array read instead of a search from the row id.
    rows: Vec<u64>,
    tfs: Vec<u32>,
    ordinals: Vec<u32>,
    /// Reusable buffer for decoding `doc_ids` deltas without per-block heap
    /// allocations.
    delta_buf: Vec<u32>,
    /// Compressed `tfs` payload for the current block, decoded lazily when
    /// `tf()` / `block()` / `posting()` / `positions()` actually reads it.
    tf_payload: Option<&'a [u8]>,
    tfs_decoded: bool,
    at: usize,
    /// Running document ordinal (the store is ordinal-coded, see the module
    /// docs) and the term's total document frequency.
    last_ordinal: u32,
    df: usize,
    /// The position half of the term's `.pos` slice, decoded one record at a
    /// time (`MAX_POS_PER_RECORD` delta-coded positions per `u8`-framed record).
    pos_bytes: Option<&'a [u8]>,
    /// The term's position skip list, one item per `MAX_POS_PER_RECORD`-position
    /// record (`PositionSkipListFormat`: `[u32 total_pos][u32 offset]`). A block
    /// hop uses it to land on the record that holds the target occurrence
    /// instead of replaying the stream from its start; `None` for a position
    /// list shorter than one record, which the writer never flushed an item for.
    pos_skiplist: Option<Box<SkipListReader>>,
    pos_off: usize,
    pos_buf: Vec<u32>,
    pos_at: usize,
    /// Documents of the loaded block whose positions were consumed.
    consumed: usize,
    /// The current document's absolute positions (reused buffer).
    cur_positions: Vec<u32>,
    /// The term's doc skip list (`DocListEncoder`'s items, one per
    /// `MAX_DOC_PER_RECORD`-document block). `None` for a list the writer never
    /// flushed a block for, i.e. one shorter than a block. Boxed: the reader's
    /// 32-item decode buffers make it larger than the whole cursor.
    skiplist: Option<Box<SkipListReader>>,
    /// The last doc id the skip list was positioned at. The reader only moves
    /// forward, so a target at or before it is walked block by block instead.
    skiplist_at: Option<u32>,
    /// The loaded block's `(block_max_tf, block_max_percentage)` **as stored by
    /// the writer** in the doc skip list (`DocListEncoder::add_skip_list_item`),
    /// read back through `SkipListReader::GetBlockMaxInfo`. `None` for a list
    /// without a skip item (shorter than one block), where the caller has to
    /// compute the bound from the decoded postings.
    block_max: Option<(u32, u16)>,
    /// Occurrences still to drop from the position stream, discarded lazily by
    /// [`Self::next_delta`]. A hop sets it to the prefix of the record it
    /// landed in (`seek_positions` / `reset_positions`), and a document whose
    /// offsets nobody asks for adds its whole term frequency to it
    /// ([`Self::positions`]) - so this is **not** bounded by one record, and a
    /// skip costs nothing until an offset is actually needed.
    pos_skip: usize,
    /// Whether `consume_to_end` should advance the position stream across
    /// blocks. Plain BM25/boolean queries never call `positions()` and disable
    /// this so they don't decode unused position lists.
    track_positions: bool,
    /// Blocks decoded so far (the seek path's cost; tests assert on it).
    #[cfg(test)]
    blocks_decoded: usize,
    /// Position records decoded so far (the position seek's cost; a hop into a
    /// long list must not touch the records before the one it landed in).
    #[cfg(test)]
    pos_records_decoded: usize,
}

impl<'a> TermDocCursor<'a> {
    /// Disables position stream decoding across block boundaries (for queries
    /// that never call `positions()`).
    pub fn disable_positions(&mut self) {
        self.track_positions = false;
    }

    /// `GetDF`: documents containing the term in this segment.
    pub fn df(&self) -> usize {
        self.df
    }

    /// Whether no undecoded or buffered postings remain, without decoding the
    /// next block.
    pub fn is_exhausted(&self) -> bool {
        self.at >= self.rows.len() && self.left == 0
    }

    fn ensure_tfs(&mut self) -> bool {
        if self.tfs_decoded {
            return true;
        }
        self.tfs.clear();
        if let Some(payload) = self.tf_payload {
            if crate::invertedindex::format::decode_u32_block_all_into(payload, &mut self.tfs)
                .is_err()
                || self.tfs.len() != self.rows.len()
            {
                self.tfs.clear();
                self.rows.clear();
                self.ordinals.clear();
                self.at = 0;
                self.left = 0;
                return false;
            }
        } else {
            self.tfs.resize(self.rows.len(), 1);
        }
        self.tfs_decoded = true;
        true
    }

    /// Decodes the next mini-block. Returns false at the end of the list.
    fn fill(&mut self) -> bool {
        while self.left > 0 {
            let take = self.left.min(POSTING_MINI_BLOCK);
            let Some(buf) = self.doc_list.get(self.off..) else {
                self.left = 0;
                return false;
            };
            let Ok(doc_used) =
                crate::invertedindex::format::decode_u32_field_into(buf, &mut self.delta_buf)
            else {
                self.left = 0;
                return false;
            };
            if self.delta_buf.len() != take {
                self.left = 0;
                return false;
            }
            self.off += doc_used;
            let flags = self.reader.flags;
            let tf_payload = if flags.has_term_frequency {
                let Some(&words) = self.doc_list.get(self.off) else {
                    self.left = 0;
                    return false;
                };
                let start = self.off + 1;
                let end = start + usize::from(words) * 4;
                let Some(slice) = self.doc_list.get(start..end) else {
                    self.left = 0;
                    return false;
                };
                self.off = end;
                Some(slice)
            } else {
                None
            };
            if flags.has_doc_payload {
                let Some(pbuf) = self.doc_list.get(self.off..) else {
                    self.left = 0;
                    return false;
                };
                let Ok((_, pused)) = crate::invertedindex::format::decode_u16_block(pbuf, take)
                else {
                    self.left = 0;
                    return false;
                };
                self.off += pused;
            }
            self.left -= take;
            #[cfg(test)]
            {
                self.blocks_decoded += 1;
            }
            // The position stream is sequential, so the documents this block
            // still holds consume their deltas before the block is dropped.
            self.consume_to_end();
            self.rows.clear();
            self.tfs.clear();
            self.ordinals.clear();
            self.tf_payload = tf_payload;
            self.tfs_decoded = false;
            self.at = 0;
            // `consume_to_end` pushed `consumed` to the *previous* block's length;
            // the new block starts its own position accounting, so a cursor that
            // crosses a block boundary naturally (no `seek`, no hop) would
            // otherwise hand back the old block's last document positions.
            self.consumed = 0;
            let doc_count = self.reader.doc_count() as u32;
            let base = self.reader.base_row_id;
            self.rows.resize(take, 0);
            self.ordinals.resize(take, 0);
            let mut last = self.last_ordinal;
            let mut valid = 0usize;
            for ((&delta, row_out), ord_out) in self
                .delta_buf
                .iter()
                .zip(&mut self.rows)
                .zip(&mut self.ordinals)
            {
                last = last.wrapping_add(delta);
                if last < doc_count {
                    *row_out = base + u64::from(last);
                    *ord_out = last;
                    valid += 1;
                }
            }
            self.last_ordinal = last;
            self.rows.truncate(valid);
            self.ordinals.truncate(valid);
            if !self.rows.is_empty() {
                // Keep the doc skip list on the block that was just decoded: an
                // item is keyed by its block's **last** doc id, so seeking to
                // this block's last ordinal lands on its own item. Only then is
                // `GetBlockMaxInfo` the bound of the postings now in `rows`.
                if let Some(skiplist) = self.skiplist.as_mut() {
                    if let Some(&block_last) = self.ordinals.last() {
                        if skiplist.current_doc_id() != block_last {
                            skiplist.skip_to(block_last);
                        }
                        self.skiplist_at = Some(block_last);
                        if skiplist.current_doc_id() == block_last {
                            let (max_tf, pct) = skiplist.block_max_info();
                            // `(0, 0)` means the list has no item here (a block the
                            // writer's flush never reached): no bound to hand out.
                            self.block_max = (max_tf > 0 && pct > 0).then_some((max_tf, pct));
                        } else {
                            // Trailing partial block past the last skip-list item:
                            // no skip-list bound exists for it.
                            self.block_max = None;
                        }
                    }
                }
                return true;
            }
        }
        false
    }

    /// The loaded block's `(block_max_tf, block_max_percentage)` from the doc
    /// skip list, i.e. the values the writer recorded for this exact block
    /// (`term_doc_iterator_impl.cpp:99`, `PostingIterator::GetBlockMaxInfo`).
    pub fn block_max(&self) -> Option<(u32, u16)> {
        self.block_max
    }

    /// `PostingIterator::SkipTo` **without** decoding the landed block: the
    /// block cursor moves to the block that holds `target` and the postings are
    /// left untouched, which is what `TermDocIterator::NextShallow` pays for.
    ///
    /// `Some(true)` when the cursor moved (the caller reads
    /// [`Self::block_last_only`] / [`Self::block_max_only`] for that block);
    /// `Some(false)` when it did not have to or could not hop - the target is
    /// inside the block it already stands on, or the list has no skip item - in
    /// which case the caller must run the decoding `advance`; `None` when the
    /// hop exhausted the list.
    ///
    /// Reporting "did not move" separately from "exhausted" matters: a hop that
    /// did not move leaves the cursor exactly where it was, so the caller's
    /// fallback seek starts from a consistent state.
    pub fn skip_block_shallow(&mut self, target: u64) -> Option<bool> {
        // A list shorter than one block has no skip items; the caller must decode.
        let Some(skiplist) = self.skiplist.as_mut() else {
            return Some(false);
        };
        let query = self.reader.ordinal_at_or_after(target)?;
        // The skip list only moves forward; a target inside the current block
        // needs the in-block walk of `advance`.
        if self.skiplist_at.is_some_and(|at| query <= at) {
            return Some(false);
        }
        // Peek before mutating: `skip_to` advances the list even when it finds
        // nothing, so a miss is reported as exhaustion.
        let Some(hit) = skiplist.skip_to(query) else {
            self.exhaust();
            return None;
        };
        let blocks = skiplist.get_skipped_item_count().max(0) as usize;
        let prev_ttf = skiplist.get_prev_ttf();
        let (max_tf, pct) = skiplist.block_max_info();
        self.block_max = (max_tf > 0 && pct > 0).then_some((max_tf, pct));
        self.skiplist_at = Some(hit.doc_id);
        self.off = hit.offset as usize;
        self.last_ordinal = hit.prev_doc_id;
        self.left = self.df.saturating_sub(blocks * POSTING_MINI_BLOCK);
        self.rows.clear();
        self.tfs.clear();
        self.ordinals.clear();
        self.tf_payload = None;
        self.tfs_decoded = false;
        self.at = 0;
        // Land the position stream on the occurrence the hop skipped so the
        // decode that follows starts from the right record; a list without
        // positions ignores it.
        if self.track_positions {
            self.seek_positions(prev_ttf);
        }
        Some(true)
    }

    /// `BlockLastDocID()` of the block the cursor stands on, from the skip list
    /// item - no posting bytes are decoded. `None` when no block is positioned.
    pub fn block_last_only(&self) -> Option<u64> {
        let last = self.skiplist_at?;
        self.reader.row_of_doc(last)
    }

    /// `GetBlockMaxInfo()` of the positioned block from the skip list.
    pub fn block_max_only(&self) -> Option<(u32, u16)> {
        self.block_max
    }

    fn ensure(&mut self) -> bool {
        self.at < self.rows.len() || self.fill()
    }

    /// The rest of the decoded mini-block as the three columns the BM25 path
    /// reads: rows, term frequencies and segment ordinals. A caller that wants
    /// the whole block can copy the slices instead of pulling one posting per
    /// call; `None` once the block is exhausted.
    pub fn block(&mut self) -> Option<(&[u64], &[u32], &[u32])> {
        if self.at >= self.rows.len() {
            return None;
        }
        if !self.ensure_tfs() {
            return None;
        }
        Some((
            &self.rows[self.at..],
            &self.tfs[self.at..],
            &self.ordinals[self.at..],
        ))
    }

    /// The rest of the decoded mini-block's row IDs without decoding `tfs`.
    pub fn block_rows(&self) -> Option<&[u64]> {
        if self.at >= self.rows.len() {
            return None;
        }
        Some(&self.rows[self.at..])
    }

    /// Current cursor index within the decoded block.
    pub fn pos(&self) -> usize {
        self.at
    }

    /// Term frequency at absolute index `abs_i` in the current decoded block.
    pub fn tf_at(&mut self, abs_i: usize) -> u32 {
        if !self.ensure_tfs() {
            return 0;
        }
        self.tfs.get(abs_i).copied().unwrap_or(0)
    }

    /// Document length at absolute index `abs_i` in the current decoded block.
    pub fn doc_len_at_abs(&self, abs_i: usize) -> u32 {
        let ordinal = self.ordinals.get(abs_i).copied().unwrap_or(u32::MAX);
        self.reader.doc_len(ordinal).unwrap_or(1)
    }

    /// The document length of the block entry `i` positions ahead of the
    /// cursor (the same `.len` read [`Self::len`] does, without re-checking
    /// the block).
    pub fn doc_len_at(&self, i: usize) -> u32 {
        let ordinal = self.ordinals.get(self.at + i).copied().unwrap_or(u32::MAX);
        self.reader.doc_len(ordinal).unwrap_or(1)
    }

    /// Consumes `n` entries of the decoded block.
    pub fn skip(&mut self, n: usize) {
        self.at = (self.at + n).min(self.rows.len());
    }

    /// The current document (`INVALID_ROW_ID` on the reference's exhausted
    /// cursor).
    pub fn doc(&mut self) -> Option<u64> {
        if !self.ensure() {
            return None;
        }
        self.rows.get(self.at).copied()
    }

    /// The reader the cursor decodes from, for the row range a query needs to
    /// decide whether two sources can be concatenated.
    pub fn reader(&self) -> &'a SegmentIndexReader {
        self.reader
    }

    /// The current document's segment ordinal (the index into `.len`).
    pub fn ordinal(&mut self) -> u32 {
        if !self.ensure() {
            return u32::MAX;
        }
        self.ordinals.get(self.at).copied().unwrap_or(u32::MAX)
    }

    /// The current document's length (BM25 `dl`), read straight from `.len`
    /// through the ordinal the cursor already carries.
    #[allow(clippy::len_without_is_empty)] // this is BM25's `dl`, not a container size
    pub fn len(&mut self) -> u32 {
        let ordinal = self.ordinal();
        self.reader.doc_len(ordinal).unwrap_or(1)
    }

    /// The current posting in one call: row, term frequency and document
    /// length. One `ensure` and one `.len` read for the three fields every
    /// BM25 score needs, instead of one call each.
    pub fn posting(&mut self) -> Option<(u64, u32, u32)> {
        if !self.ensure() {
            return None;
        }
        if !self.ensure_tfs() {
            return None;
        }
        let row = *self.rows.get(self.at)?;
        let tf = self.tfs.get(self.at).copied().unwrap_or(0);
        let ordinal = self.ordinals.get(self.at).copied().unwrap_or(u32::MAX);
        Some((row, tf, self.reader.doc_len(ordinal).unwrap_or(1)))
    }

    /// `GetCurrentTF` for the document [`Self::doc`] returned.
    pub fn tf(&mut self) -> u32 {
        if !self.ensure() || !self.ensure_tfs() {
            return 0;
        }
        self.tfs.get(self.at).copied().unwrap_or(0)
    }

    /// `GetCurrentPosition`: the current document's token offsets, in order.
    /// Empty when the term carries no position list.
    ///
    /// Documents the cursor stepped over without anyone reading their offsets
    /// are skipped by counting their term frequencies into `pos_skip` instead
    /// of decoding them into `cur_positions` and throwing the result away - the
    /// stream is delta-coded and sequential, so the occurrences of a skipped
    /// document can be dropped just as well when the next read needs them.
    pub fn positions(&mut self) -> &[u32] {
        if !self.ensure() || self.pos_bytes.is_none() || !self.ensure_tfs() {
            return &[];
        }
        while self.consumed < self.at {
            let tf = self.tfs.get(self.consumed).copied().unwrap_or(0);
            // Deferred: `next_delta` drops these, so nothing is rebuilt.
            self.pos_skip += tf as usize;
            self.consumed += 1;
        }
        if self.consumed == self.at {
            let tf = self.tfs.get(self.at).copied().unwrap_or(0);
            self.consume_doc(tf);
            self.consumed += 1;
        }
        &self.cur_positions
    }

    /// Positions of every document of the loaded block that was not consumed
    /// yet (the block is about to be replaced).
    ///
    /// The occurrences are **not** rebuilt: their term frequencies are counted
    /// into `pos_skip`, which [`Self::next_delta`] drops when a later document
    /// actually needs an offset. The position stream is sequential and stays
    /// where it is, so deferring costs nothing and saves one array rebuild per
    /// posting of the block.
    fn consume_to_end(&mut self) {
        if !self.track_positions || self.pos_bytes.is_none() || self.consumed >= self.rows.len() {
            return;
        }
        if !self.ensure_tfs() {
            return;
        }
        while self.consumed < self.rows.len() {
            let tf = self.tfs.get(self.consumed).copied().unwrap_or(0);
            self.pos_skip += tf as usize;
            self.consumed += 1;
        }
    }

    fn consume_doc(&mut self, tf: u32) {
        self.cur_positions.clear();
        let mut pos = 0u32;
        for _ in 0..tf {
            let Some(delta) = self.next_delta() else {
                break;
            };
            pos = pos.wrapping_add(delta);
            self.cur_positions.push(pos);
        }
    }

    /// The next delta-coded offset from the position stream, dropping the
    /// occurrences a seek (or a document nobody read the offsets of) skipped.
    ///
    /// The skip counter is absolute, so a decoded record whose occurrences are
    /// all inside the skipped run is dropped in one step. The record still has
    /// to be decoded - its element count is not stored, only its byte length -
    /// but its values are never appended to `cur_positions`, which is the work
    /// this defers.
    fn next_delta(&mut self) -> Option<u32> {
        loop {
            while self.pos_at >= self.pos_buf.len() {
                let bytes = self.pos_bytes?;
                let words = usize::from(*bytes.get(self.pos_off)?);
                self.pos_off += 1;
                let end = self.pos_off + words * 4;
                let payload = bytes.get(self.pos_off..end)?;
                self.pos_off = end;
                self.pos_buf = decode_u32_block_all(payload).ok()?;
                self.pos_at = 0;
                #[cfg(test)]
                {
                    self.pos_records_decoded += 1;
                }
                if self.pos_buf.is_empty() {
                    return None;
                }
            }
            let left = self.pos_buf.len() - self.pos_at;
            if self.pos_skip >= left {
                self.pos_skip -= left;
                self.pos_at = self.pos_buf.len();
                continue;
            }
            let delta = self.pos_buf[self.pos_at];
            self.pos_at += 1;
            if self.pos_skip > 0 {
                self.pos_skip -= 1;
                continue;
            }
            return Some(delta);
        }
    }

    /// `SeekDoc`: position on the first document `>= target`.
    ///
    /// Inside the decoded block this is a linear step, exactly like the
    /// reference's `PostingIterator::SkipTo`, which only leaves the block when
    /// the target is past `last_doc_id_in_current_block_`. Leaving it hops to
    /// the block that holds the target through the doc skip list
    /// (`SkipListReader::SkipTo`) instead of decoding every block in between, so
    /// a seek across a long posting list costs O(1) block decodes.
    pub fn advance(&mut self, target: u64) {
        loop {
            if !self.ensure() {
                return;
            }
            let Some(doc) = self.rows.get(self.at).copied() else {
                return;
            };
            if doc >= target {
                return;
            }
            // Still inside the loaded block, with the target in it: one step.
            if self.rows.last().is_some_and(|last| target <= *last) {
                self.at += 1;
                continue;
            }
            if !self.seek_block_of(target) {
                return;
            }
        }
    }

    /// Leaves the loaded block for the one holding `target` and decodes it.
    ///
    /// `None` for the skip list (a list the writer never filled a block for)
    /// falls back to decoding the blocks one by one, which is what this cursor
    /// always did.
    fn seek_block_of(&mut self, target: u64) -> bool {
        if self.skiplist.is_none() {
            return self.fill();
        }
        // The skip list is keyed by the segment's own doc id (`docid_t`), so the
        // target row id has to be mapped to the ordinal it occupies among the
        // segment's rows - not subtracted from `base_row_id`, which only holds
        // while the segment is dense. A target before the segment seeks to its
        // first block; one past its last row exhausts the cursor.
        let Some(query) = self.reader.ordinal_at_or_after(target) else {
            self.exhaust();
            return false;
        };
        // `SkipListReader::SkipTo` only moves forward: a target at or before the
        // block it already points at is walked through `fill`, which is the
        // reference's in-block path.
        if self.skiplist_at.is_some_and(|at| query <= at) {
            return self.fill();
        }
        let skiplist = self.skiplist.as_mut().expect("checked above");
        let Some(hit) = skiplist.skip_to(query) else {
            self.exhaust();
            return false;
        };
        // The running item count is the block ordinal the cursor landed on: a
        // sequential walk advances one item per block too, so the total stays
        // "blocks already passed", which is what the remaining count needs.
        let blocks = skiplist.get_skipped_item_count().max(0) as usize;
        let prev_ttf = skiplist.get_prev_ttf();
        self.skiplist_at = Some(hit.doc_id);
        // `offset` is where the hit's block starts (the previous block's end) and
        // its first doc id delta is relative to `prev_doc_id`.
        self.off = hit.offset as usize;
        self.last_ordinal = hit.prev_doc_id;
        self.left = self.df.saturating_sub(blocks * POSTING_MINI_BLOCK);
        self.rows.clear();
        self.tfs.clear();
        self.ordinals.clear();
        self.tf_payload = None;
        self.tfs_decoded = false;
        self.at = 0;
        // The doc skip list already counted the occurrences the hop skipped; the
        // position skip list turns that count into a record offset, so only the
        // landed record's prefix is dropped (one record, not the whole prefix).
        if self.track_positions {
            self.seek_positions(prev_ttf);
        }
        self.fill()
    }

    /// Drops the rest of the list (`left == 0`, no block loaded).
    fn exhaust(&mut self) {
        self.left = 0;
        self.at = 0;
        self.rows.clear();
        self.tfs.clear();
        self.ordinals.clear();
        self.tf_payload = None;
        self.tfs_decoded = false;
        // Nothing is positioned any more, so the skip-list answers must stop
        // describing a block: `block_last_only`/`block_max_only` report `None`
        // and a caller reading bounds sees an exhausted cursor instead of the
        // last block it happened to hop through.
        self.skiplist_at = None;
        self.block_max = None;
    }

    /// Lands the position stream on occurrence `skip`.
    ///
    /// Where [`Self::reset_positions`] rewinds to the start and drops `skip`
    /// deltas one by one — a cost proportional to how far into the list the hop
    /// landed, i.e. quadratic over a full scan — the position skip list maps the
    /// occurrence count to the record that holds it (`[u32 total_pos][u32
    /// offset]`, the pair `InMemPositionListDecoder::skip_to` seeks with). The
    /// reference's `PositionIterator::SkipTo` does the same; a term whose
    /// position list never flushed a record has no skip list and keeps the
    /// rewind.
    fn seek_positions(&mut self, skip: u32) {
        // An item is keyed by the **last** occurrence of its record, so `+ 1`
        // sends a `skip` that lands exactly on a record's end to the next
        // record, whose `prev_doc_id` is that end: nothing is left to drop.
        let hit = self
            .pos_skiplist
            .as_mut()
            .and_then(|list| list.skip_to(skip.saturating_add(1)));
        let Some(hit) = hit else {
            self.reset_positions(skip);
            return;
        };
        // `offset` is the accumulated offset **before** this item, i.e. where
        // the record it names starts; `prev_doc_id` counts the occurrences of
        // the records before it.
        self.pos_off = hit.offset as usize;
        self.pos_buf.clear();
        self.pos_at = 0;
        self.pos_skip = skip.saturating_sub(hit.prev_doc_id) as usize;
        self.consumed = 0;
        self.cur_positions.clear();
    }

    /// Rewinds the position stream and marks the first `skip` occurrences as
    /// already consumed (the blocks a seek hopped over). The fallback for a term
    /// without a position skip list; see [`Self::seek_positions`].
    fn reset_positions(&mut self, skip: u32) {
        self.pos_off = 0;
        self.pos_buf.clear();
        self.pos_at = 0;
        self.pos_skip = skip as usize;
        self.consumed = 0;
        self.cur_positions.clear();
    }

    /// Position records decoded so far (the position seek's cost).
    #[cfg(test)]
    pub fn pos_records_decoded(&self) -> usize {
        self.pos_records_decoded
    }
}

/// The reference's `INVALID_ROWID`.
pub const INVALID_ROW_ID: u64 = u64::MAX;

/// A decoded posting list plus its occurrences, in row-id order.
///
/// The reference has no such type: a posting list only exists encoded
/// (`PostingWriter` on the write side,
/// [`crate::invertedindex::index_merger::PostingWriter`] here, and
/// `PostingDecoder` on the read side). This is the materialised form the
/// in-memory tests drive `PostingIterator` with.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecodedPostingList {
    postings: Vec<(u64, u32)>,
    /// Every occurrence, in document order; the documents' term frequencies
    /// delimit them, exactly like the reference's flat position list.
    positions: Vec<u32>,
    current_tf: u32,
}

impl DecodedPostingList {
    pub fn new() -> Self {
        Self::default()
    }

    /// A list preloaded with one decoded posting list (`PostingWriter::Load`).
    pub fn with_postings(postings: Vec<(u64, u32)>) -> Self {
        Self {
            postings,
            positions: Vec::new(),
            current_tf: 0,
        }
    }

    /// `PostingWriter::AddPosition`: record one occurrence of the term in the
    /// current document at token offset `position`.
    pub fn add_position(&mut self, position: u32) {
        self.positions.push(position);
        self.current_tf += 1;
    }

    /// `PostingWriter::EndDocument`: append the current document's frequency.
    pub fn end_document(&mut self, row: u64) {
        self.postings.push((row, self.current_tf));
        self.current_tf = 0;
    }

    /// `GetDF`.
    pub fn doc_freq(&self) -> u32 {
        self.postings.len() as u32
    }

    /// `GetTotalTF`.
    pub fn total_tf(&self) -> u32 {
        self.postings.iter().map(|(_, tf)| *tf).sum()
    }

    /// `GetCurrentTF`.
    pub fn current_tf(&self) -> u32 {
        self.current_tf
    }

    pub fn postings(&self) -> &[(u64, u32)] {
        &self.postings
    }

    /// Every recorded occurrence position, in document order (`GetTotalTF`
    /// delimited); the per-document slices are
    /// [`Self::document_positions`].
    pub fn positions(&self) -> &[u32] {
        &self.positions
    }

    /// The positions recorded for the `index`th finished document.
    pub fn document_positions(&self, index: usize) -> Option<&[u32]> {
        let start: usize = self
            .postings
            .iter()
            .take(index)
            .map(|(_, tf)| *tf as usize)
            .sum();
        let tf = self.postings.get(index)?.1 as usize;
        self.positions.get(start..start + tf)
    }
}

/// A posting iterator over one or more segments (`PostingIterator`,
/// `posting_iterator_impl.cpp`).
///
/// `seek_doc` decodes the term frequency of the document it lands on, while
/// `skip_to` only positions the cursor: `current_tf` is `0` until the next
/// `seek_doc`, matching the reference (`SkipTo` resets `current_row_id_`).
#[derive(Debug, Default, Clone)]
pub struct PostingIterator {
    /// Per segment: `(row id, term frequency)`, ascending.
    segments: Vec<Vec<(u64, u32)>>,
    segment: usize,
    index: usize,
    doc_id: u64,
    tf: u32,
}

impl PostingIterator {
    pub fn new(segments: Vec<Vec<(u64, u32)>>) -> Self {
        Self {
            segments,
            segment: 0,
            index: 0,
            doc_id: INVALID_ROW_ID,
            tf: 0,
        }
    }

    /// `PostingIterator::DocID`.
    pub fn doc_id(&self) -> u64 {
        self.doc_id
    }

    /// `PostingIterator::GetCurrentTF`.
    pub fn current_tf(&self) -> u32 {
        self.tf
    }

    /// `PostingIterator::SkipTo`: positions at the first posting whose row id
    /// is at least `row`, but leaves the term frequency undecoded.
    pub fn skip_to(&mut self, row: u64) -> bool {
        for (segment, list) in self.segments.iter().enumerate() {
            let index = list.partition_point(|(doc, _)| *doc < row);
            if index < list.len() {
                self.segment = segment;
                self.index = index;
                self.doc_id = INVALID_ROW_ID;
                self.tf = 0;
                return true;
            }
        }
        self.segment = self.segments.len();
        self.index = 0;
        self.doc_id = INVALID_ROW_ID;
        self.tf = 0;
        false
    }

    /// `PostingIterator::SeekDoc`: advances to the first posting at or after
    /// `row` and returns its row id, or [`INVALID_ROW_ID`].
    pub fn seek_doc(&mut self, row: u64) -> u64 {
        if self.doc_id != INVALID_ROW_ID && row <= self.doc_id {
            return self.doc_id;
        }
        if !self.skip_to(row) {
            return INVALID_ROW_ID;
        }
        let (doc, tf) = self.segments[self.segment][self.index];
        self.doc_id = doc;
        self.tf = tf;
        doc
    }
}

#[cfg(test)]
#[path = "disk_segment_reader_tests_ut.rs"]
mod tests;
