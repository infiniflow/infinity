use super::*;
use crate::invertedindex::format::posting_slice::SKIP_LIST_BUFFER_SIZE;

const DEFAULT_DOCUMENT_LENGTH: u32 = 10;

fn test_decode_with_option_flag(
    flag: u8,
    doc_num: usize,
    docids: &[u32],
    tfs: Option<&[u32]>,
    doc_payloads: Option<&[u16]>,
) {
    let option = DocListFormatOption::new(flag);
    let mut buffer = PostingByteSlice::new();
    buffer.init(&option.doc_list_fields());

    let mut prev_doc_id = 0u32;
    for (i, &docid) in docids.iter().enumerate().take(doc_num) {
        let mut row = 0usize;
        buffer.push_back_u32(row, docid.wrapping_sub(prev_doc_id));
        row += 1;
        prev_doc_id = docid;
        if option.has_tf_list {
            buffer.push_back_u32(row, tfs.unwrap()[i]);
            row += 1;
        }
        if option.has_doc_payload {
            buffer.push_back_u16(row, doc_payloads.unwrap()[i]);
        }
        buffer.end_push_back();
    }

    let mut decoder = InMemDocListDecoder::new(option);
    decoder.init(2, None, buffer);

    let decode = decoder.decode_skip_list(0);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id.wrapping_add(doc_buffer[0]);
    assert_eq!(docids[0], first_doc_id);
    assert_eq!(docids[doc_num - 1], decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(docids[0], doc_buffer[0]);
    for i in 1..doc_num {
        assert_eq!(docids[i] - docids[i - 1], doc_buffer[i]);
    }
    if option.has_tf_list {
        let mut tf_buffer = Vec::new();
        assert!(decoder.decode_current_tf_buffer(&mut tf_buffer));
        assert_eq!(tf_buffer, tfs.unwrap());
    }
    if option.has_doc_payload {
        let mut payload_buffer = Vec::new();
        assert!(decoder.decode_current_doc_payload_buffer(&mut payload_buffer));
        assert_eq!(payload_buffer, doc_payloads.unwrap());
    }
}

fn create_decoder(doc_count: u32, need_flush: bool, need_tf: bool) -> InMemDocListDecoder {
    // C++ `NO_TERM_FREQUENCY` = term payload | doc payload.
    let mut op_flag = OF_DOC_PAYLOAD;
    if need_tf {
        op_flag |= OF_TERM_FREQUENCY;
    }
    let option = DocListFormatOption::new(op_flag);
    let mut encoder = DocListEncoder::new(option);
    for i in 0..doc_count {
        encoder.add_position();
        encoder.add_position();
        encoder.end_document(i, DEFAULT_DOCUMENT_LENGTH, (i * 2) as u16);
    }
    if need_flush {
        encoder.flush();
    }
    encoder.in_mem_decoder()
}

fn test_decode(doc_count: u32, need_flush: bool, need_tf: bool) {
    let mut decoder = create_decoder(doc_count, need_flush, need_tf);

    let mut doc_buffer: Vec<u32> = vec![0; doc_count as usize];
    let mut doc_payload: Vec<u16> = vec![0; doc_count as usize];
    let mut tf_buffer: Vec<u32> = vec![0; doc_count as usize];

    let mut last_doc_id = 0u32;
    let mut i = 0u32;
    while i < doc_count / MAX_DOC_PER_RECORD as u32 {
        let decode = decoder.decode_skip_list(i * MAX_DOC_PER_RECORD as u32);
        assert!(decode.success);
        let prev_last_doc_id = decode.prev_last_doc_id;
        last_doc_id = decode.last_doc_id;
        let base = (i * MAX_DOC_PER_RECORD as u32) as usize;
        let mut docs = Vec::new();
        assert!(decoder.decode_current_doc_id_buffer(&mut docs));
        doc_buffer[base..base + docs.len()].copy_from_slice(&docs);
        let first_doc_id = prev_last_doc_id.wrapping_add(doc_buffer[base]);
        assert_eq!(i * MAX_DOC_PER_RECORD as u32, first_doc_id);
        assert_eq!((i + 1) * MAX_DOC_PER_RECORD as u32 - 1, last_doc_id);
        assert_eq!(
            i * MAX_DOC_PER_RECORD as u32,
            decoder.get_seeked_doc_count()
        );
        let expect_ttf = if need_tf {
            i64::from(2 * i * MAX_DOC_PER_RECORD as u32)
        } else {
            0
        };
        assert_eq!(expect_ttf, decode.current_ttf);
        if need_tf {
            let mut tfs = Vec::new();
            assert!(decoder.decode_current_tf_buffer(&mut tfs));
            tf_buffer[base..base + tfs.len()].copy_from_slice(&tfs);
        }
        let mut payload = Vec::new();
        assert!(decoder.decode_current_doc_payload_buffer(&mut payload));
        doc_payload[base..base + payload.len()].copy_from_slice(&payload);
        i += 1;
    }
    if !doc_count.is_multiple_of(MAX_DOC_PER_RECORD as u32) {
        let decode = decoder.decode_skip_list(i * MAX_DOC_PER_RECORD as u32);
        assert!(decode.success);
        let prev_last_doc_id = decode.prev_last_doc_id;
        last_doc_id = decode.last_doc_id;
        let base = (i * MAX_DOC_PER_RECORD as u32) as usize;
        let mut docs = Vec::new();
        assert!(decoder.decode_current_doc_id_buffer(&mut docs));
        doc_buffer[base..base + docs.len()].copy_from_slice(&docs);
        let first_doc_id = prev_last_doc_id.wrapping_add(doc_buffer[base]);
        assert_eq!(
            i * MAX_DOC_PER_RECORD as u32,
            decoder.get_seeked_doc_count()
        );
        assert_eq!(i * MAX_DOC_PER_RECORD as u32, first_doc_id);
        assert_eq!(doc_count - 1, last_doc_id);
        let expect_ttf = if need_tf {
            i64::from(2 * i * MAX_DOC_PER_RECORD as u32)
        } else {
            0
        };
        assert_eq!(expect_ttf, decode.current_ttf);
        if need_tf {
            let mut tfs = Vec::new();
            assert!(decoder.decode_current_tf_buffer(&mut tfs));
            tf_buffer[base..base + tfs.len()].copy_from_slice(&tfs);
        }
        let mut payload = Vec::new();
        assert!(decoder.decode_current_doc_payload_buffer(&mut payload));
        doc_payload[base..base + payload.len()].copy_from_slice(&payload);
    }

    let mut pre_doc_id = 0u32;
    for i in 0..doc_count {
        assert_eq!(
            i.wrapping_sub(pre_doc_id),
            doc_buffer[i as usize],
            "n={doc_count} i={i} doc"
        );
        pre_doc_id = i;
        assert_eq!(
            (i * 2) as u16,
            doc_payload[i as usize],
            "n={doc_count} i={i} payload"
        );
        if need_tf {
            assert_eq!(2, tf_buffer[i as usize]);
        }
    }
    assert!(
        !decoder
            .decode_skip_list(last_doc_id.wrapping_add(1))
            .success
    );
}

#[test]
fn inmem_doc_list_decoder_test1() {
    let option = DocListFormatOption::new(OPTION_FLAG_NONE);
    let mut buffer = PostingByteSlice::new();
    buffer.init(&option.doc_list_fields());

    let doc1 = 1u32;
    let doc2 = 10u32;
    buffer.push_back_u32(0, doc1);
    buffer.end_push_back();
    buffer.push_back_u32(0, doc2 - doc1);
    buffer.end_push_back();

    let mut decoder = InMemDocListDecoder::new(option);
    decoder.init(2, None, buffer);

    let decode = decoder.decode_skip_list(0);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(doc1, first_doc_id);
    assert_eq!(doc2, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(doc1, doc_buffer[0]);
    assert_eq!(doc2 - doc1, doc_buffer[1]);
    assert!(decoder.decode_skip_list(doc2).success);
}

#[test]
fn inmem_doc_list_decoder_test2() {
    let option = DocListFormatOption::new(OPTION_FLAG_NONE);
    let mut buffer = PostingByteSlice::new();
    buffer.init(&option.doc_list_fields());
    for i in 0..128u32 {
        buffer.push_back_u32(0, i);
        buffer.end_push_back();
    }
    buffer.flush();

    let mut decoder = InMemDocListDecoder::new(option);
    decoder.init(2, None, buffer);

    let decode = decoder.decode_skip_list(0);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(0, first_doc_id);
    assert_eq!(8128, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(0, doc_buffer[0]);
    assert_eq!(1, doc_buffer[1]);
    assert_eq!(2, doc_buffer[2]);

    let mut last_doc_id = decode.last_doc_id;
    let failed = decoder.decode_skip_list(last_doc_id);
    assert!(!failed.success);
    last_doc_id = failed.last_doc_id;

    decoder.doc_list_buffer_mut_for_test().push_back_u32(0, 128);
    decoder.doc_list_buffer_mut_for_test().end_push_back();

    let failed = decoder.decode_skip_list(last_doc_id);
    assert!(!failed.success);
    last_doc_id = failed.last_doc_id;

    decoder.doc_list_buffer_mut_for_test().flush();

    assert!(decoder.decode_skip_list(last_doc_id).success);
}

// Helper used only by test2 to reach the encoder-owned buffer. Test2 builds
// the buffer directly, so this reaches the decoder's snapshot instead.
impl InMemDocListDecoder {
    fn doc_list_buffer_mut_for_test(&mut self) -> &mut PostingByteSlice {
        self.doc_list_buffer.as_mut().unwrap()
    }
}

fn make_setup_encoder() -> DocListEncoder {
    let option = DocListFormatOption::new(OPTION_FLAG_NONE);
    let mut encoder = DocListEncoder::new(option);
    for i in 0..128 {
        encoder.add_position();
        encoder.end_document(i, DEFAULT_DOCUMENT_LENGTH, 0);
    }
    for i in 128..256 {
        encoder.add_position();
        encoder.end_document(i * 2, DEFAULT_DOCUMENT_LENGTH, 0);
    }
    encoder.add_position();
    encoder.end_document(1000, DEFAULT_DOCUMENT_LENGTH, 0);
    encoder
}

#[test]
fn inmem_doc_list_decoder_test3() {
    let encoder = make_setup_encoder();
    let mut decoder = encoder.in_mem_decoder();

    let decode = decoder.decode_skip_list(256);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(256, first_doc_id);
    assert_eq!(510, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(129, doc_buffer[0]);
    assert_eq!(2, doc_buffer[1]);

    let decode = decoder.decode_skip_list(1000);
    assert!(decode.success);
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(1000, first_doc_id);
    assert_eq!(1000, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(490, doc_buffer[0]);

    assert!(decoder.decode_skip_list(decode.last_doc_id).success);
}

#[test]
fn inmem_doc_list_decoder_test4() {
    let mut encoder = make_setup_encoder();
    encoder.add_position();
    encoder.end_document(1001, DEFAULT_DOCUMENT_LENGTH, 0);
    encoder.add_position();
    encoder.end_document(1002, DEFAULT_DOCUMENT_LENGTH, 0);

    encoder.doc_list_buffer().flush();

    let mut decoder = encoder.in_mem_decoder();
    let decode = decoder.decode_skip_list(1000);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(1000, first_doc_id);
    assert_eq!(1002, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(490, doc_buffer[0]);
    assert_eq!(1, doc_buffer[1]);
    assert_eq!(1, doc_buffer[2]);

    assert!(!decoder.decode_skip_list(decode.last_doc_id).success);
}

#[test]
fn inmem_doc_list_decoder_test5() {
    let mut encoder = make_setup_encoder();
    // The C++ test pushes straight into the encoder's `PostingByteSlice`
    // without adding skip-list items.
    for i in 0..300u32 {
        encoder.doc_list_buffer().push_back_u32(0, i);
        encoder.doc_list_buffer().end_push_back();
        if encoder.doc_list_buffer().need_flush(MAX_DOC_PER_RECORD) {
            encoder.doc_list_buffer().flush();
        }
    }
    let mut decoder = encoder.in_mem_decoder();

    let decode = decoder.decode_skip_list(1000);
    assert!(decode.success);
    let mut doc_buffer = Vec::new();
    assert!(decoder.decode_current_doc_id_buffer(&mut doc_buffer));
    let first_doc_id = decode.prev_last_doc_id + doc_buffer[0];
    assert_eq!(1000, first_doc_id);
    assert_eq!(9001, decode.last_doc_id);
    assert_eq!(0, decode.current_ttf);
    assert_eq!(490, doc_buffer[0]);
    assert_eq!(0, doc_buffer[1]);
    assert_eq!(1, doc_buffer[2]);
    assert_eq!(2, doc_buffer[3]);

    assert!(decoder.decode_skip_list(decode.last_doc_id).success);
}

#[test]
fn inmem_doc_list_decoder_test6() {
    test_decode_with_option_flag(OF_TERM_FREQUENCY, 2, &[1, 10], Some(&[2, 4]), None);
}

#[test]
fn inmem_doc_list_decoder_test7() {
    test_decode_with_option_flag(OF_DOC_PAYLOAD, 2, &[1, 10], None, Some(&[2, 4]));
}

#[test]
fn inmem_doc_list_decoder_test8() {
    test_decode_with_option_flag(
        OF_TERM_FREQUENCY | OF_DOC_PAYLOAD,
        2,
        &[1, 10],
        Some(&[2, 4]),
        Some(&[2, 4]),
    );
}

const MAX_UNCOMPRESSED_DOC_LIST_SIZE: u32 = 5;

fn decode_set() -> Vec<(u32, bool, bool)> {
    let mut set = Vec::new();
    for need_flush in [false, true] {
        for need_tf in [false, true] {
            for n in [
                1,
                MAX_UNCOMPRESSED_DOC_LIST_SIZE + 1,
                MAX_DOC_PER_RECORD as u32,
                MAX_DOC_PER_RECORD as u32 + 10,
                MAX_DOC_PER_RECORD as u32 * 5 + 1,
                MAX_DOC_PER_RECORD as u32 * 10 + 1,
                MAX_DOC_PER_RECORD as u32 * SKIP_LIST_BUFFER_SIZE as u32 + 1,
                MAX_DOC_PER_RECORD as u32 * SKIP_LIST_BUFFER_SIZE as u32 * 2 + 1,
            ] {
                set.push((n, need_flush, need_tf));
            }
        }
    }
    set
}

#[test]
fn inmem_doc_list_decoder_test9() {
    for &(n, need_flush, need_tf) in &decode_set() {
        if !need_flush && !need_tf {
            test_decode(n, false, false);
        }
    }
}

#[test]
fn inmem_doc_list_decoder_test10() {
    for &(n, need_flush, need_tf) in &decode_set() {
        if need_flush && !need_tf {
            test_decode(n, true, false);
        }
    }
}

#[test]
fn inmem_doc_list_decoder_test11() {
    for &(n, need_flush, need_tf) in &decode_set() {
        if !need_flush && need_tf {
            test_decode(n, false, true);
        }
    }
}

#[test]
fn inmem_doc_list_decoder_test12() {
    for &(n, need_flush, need_tf) in &decode_set() {
        if need_flush && need_tf {
            test_decode(n, true, true);
        }
    }
}
