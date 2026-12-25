use super::*;
use crate::invertedindex::format::posting_slice::{MAX_DOC_PER_RECORD, SKIP_LIST_BUFFER_SIZE};

const NO_PAYLOAD: u8 = OF_POSITION_LIST | OF_TERM_FREQUENCY;

fn test_decode_with_option_flag(flag: u8, tf: u32, pos_list: &[u32], need_flush: bool) {
    let mut encoder = PositionListEncoder::new(flag);
    for &pos in pos_list.iter().take(tf as usize) {
        encoder.add_position(pos);
    }
    encoder.end_document();
    if need_flush {
        encoder.flush();
    }
    let mut decoder = encoder.in_mem_decoder();
    let option = PositionListFormatOption::new(flag);
    let mut state = InDocPositionState::new(option);
    assert!(decoder.skip_to(0, &mut state));

    let mut temp_tf = 0;
    assert!(decoder.locate_record(&state, &mut temp_tf));
    assert_eq!(0, state.get_record_offset());
    assert_eq!(0, state.get_offset_in_record());

    let mut pos_buffer = Vec::new();
    let mut pos_idx = 0usize;
    let mut last_pos = 0u32;
    let mut i = 0;
    while i < tf / MAX_POS_PER_RECORD as u32 {
        let decode_count = decoder.decode_record(&mut pos_buffer, MAX_POS_PER_RECORD as u32);
        assert_eq!(MAX_POS_PER_RECORD as u32, decode_count);
        for &delta in &pos_buffer {
            assert_eq!(pos_list[pos_idx], last_pos.wrapping_add(delta));
            last_pos = last_pos.wrapping_add(delta);
            pos_idx += 1;
        }
        i += 1;
    }
    if !tf.is_multiple_of(MAX_POS_PER_RECORD as u32) {
        let decode_count = decoder.decode_record(&mut pos_buffer, MAX_POS_PER_RECORD as u32);
        assert_eq!(tf % MAX_POS_PER_RECORD as u32, decode_count);
        for &delta in &pos_buffer {
            assert_eq!(pos_list[pos_idx], last_pos.wrapping_add(delta));
            last_pos = last_pos.wrapping_add(delta);
            pos_idx += 1;
        }
    }
}

fn inner_test_decode(flag: u8, tf: u32) {
    let pos_list: Vec<u32> = (0..tf).map(|i| i * 2 + 1).collect();
    test_decode_with_option_flag(flag, tf, &pos_list, false);
    test_decode_with_option_flag(flag, tf, &pos_list, true);
}

fn inner_test_skip_and_locate_and_decode(flag: u8, ttf: u32, need_flush: bool) {
    let mut encoder = PositionListEncoder::new(flag);
    let mut sum = 0u32;
    for i in 0..ttf {
        sum = sum.wrapping_add(i);
        encoder.add_position(sum);
    }
    encoder.end_document();
    if need_flush {
        encoder.flush();
    }
    let mut decoder = encoder.in_mem_decoder();
    let option = PositionListFormatOption::new(flag);
    let mut state = InDocPositionState::new(option);

    let mut record_offset = 0i32;
    let mut temp_tf = 0u32;
    let mut pos_buffer = Vec::new();
    for i in 0..ttf {
        assert!(decoder.skip_to(i64::from(i), &mut state));
        if i.is_multiple_of(MAX_POS_PER_RECORD as u32) {
            assert!(decoder.locate_record(&state, &mut temp_tf));
            record_offset = state.get_record_offset();
            let decode_count = decoder.decode_record(&mut pos_buffer, MAX_POS_PER_RECORD as u32);
            let expect = std::cmp::min(ttf - i, MAX_POS_PER_RECORD as u32);
            assert_eq!(expect, decode_count);
            for (j, delta) in pos_buffer.iter().enumerate() {
                assert_eq!(i + j as u32, *delta);
            }
        } else {
            assert!(!decoder.locate_record(&state, &mut temp_tf));
            assert_eq!(record_offset, state.get_record_offset());
        }
        assert_eq!(
            (i % MAX_POS_PER_RECORD as u32) as i32,
            state.get_offset_in_record()
        );
    }
}

fn big_positions() -> Vec<u32> {
    vec![
        1,
        MAX_UNCOMPRESSED_POS_LIST_SIZE + 1,
        MAX_POS_PER_RECORD as u32,
        MAX_POS_PER_RECORD as u32 + 10,
        MAX_POS_PER_RECORD as u32 * 5 + 1,
        MAX_POS_PER_RECORD as u32 * 10 + 1,
        MAX_POS_PER_RECORD as u32 * SKIP_LIST_BUFFER_SIZE as u32 + 1,
        MAX_POS_PER_RECORD as u32 * SKIP_LIST_BUFFER_SIZE as u32 * 2 + 1,
    ]
}

#[test]
fn dump_frames_the_two_position_streams() {
    // Two documents: positions `[1, 3]` then `[2]`. `AddPosition` stores the
    // delta from the previous occurrence in the document, `EndDocument`
    // resets it, so the stream is `[1, 2, 2]`.
    let mut encoder = PositionListEncoder::new(OF_POSITION_LIST | OF_TERM_FREQUENCY);
    for pos in [1u32, 3] {
        encoder.add_position(pos);
    }
    encoder.end_document();
    encoder.add_position(2);
    encoder.end_document();

    // `Dump` is the VInt-prefixed framing around the two streams.
    let dumped = encoder.dump(false);
    let (skiplist, pos_list) = encoder.parts();
    let mut want = Vec::new();
    write_vint(&mut want, skiplist.len() as u64);
    write_vint(&mut want, pos_list.len() as u64);
    assert_eq!((skiplist.len(), pos_list.len()), (18, 9));
    want.extend_from_slice(&skiplist);
    want.extend_from_slice(&pos_list);
    assert_eq!(dumped, want);

    // The position list is one 128-position block behind the
    // `IntEncoder<u32>` word count; the values are the deltas above.
    assert_eq!(
        pos_list,
        vec![0x02, 0x00, 0x00, 0x00, 0x00, 0x81, 0x82, 0x82, 0x00]
    );
    assert_eq!(decode_position_list(&pos_list).unwrap(), vec![1, 2, 2]);

    // The skip list holds one item: the total position count and the byte
    // size of the block it indexes (`AddItem(total_pos_count, flush_size)`).
    assert_eq!(
        skiplist,
        vec![
            0x02, 0x00, 0x00, 0x00, 0x00, 0x83, 0x00, 0x00, 0x00, // keys: [3]
            0x02, 0x00, 0x00, 0x00, 0x00, 0x89, 0x00, 0x00, 0x00, // offsets: [9]
        ]
    );
}

#[test]
fn decode_position_list_walks_every_block() {
    // More than one 128-position block, so the walk cannot rely on a
    // length prefix.
    let positions: Vec<u32> = (0..300).collect();
    let mut encoder = PositionListEncoder::new(OF_POSITION_LIST | OF_TERM_FREQUENCY);
    for pos in &positions {
        encoder.add_position(*pos);
    }
    encoder.end_document();
    let (_, pos_list) = encoder.parts();
    let deltas = decode_position_list(&pos_list).unwrap();
    assert_eq!(deltas.len(), positions.len());
    let mut at = 0u32;
    for delta in deltas {
        at = at.wrapping_add(delta);
    }
    assert_eq!(at, 299);

    // Truncating the last block is an error, not a short read.
    assert!(decode_position_list(&pos_list[..pos_list.len() - 4]).is_err());
}

#[test]
fn inmem_position_list_decoder_test1() {
    let mut encoder = PositionListEncoder::new(NO_PAYLOAD);
    encoder.add_position(3);
    encoder.end_document();
    let mut decoder = encoder.in_mem_decoder();
    let option = PositionListFormatOption::new(NO_PAYLOAD);
    let mut state = InDocPositionState::new(option);
    assert!(decoder.skip_to(0, &mut state));
    let mut tf = 0;
    assert!(decoder.locate_record(&state, &mut tf));
    assert_eq!(0, state.get_record_offset());
    assert_eq!(0, state.get_offset_in_record());
    let mut pos_buffer = Vec::new();
    assert_eq!(
        1,
        decoder.decode_record(&mut pos_buffer, MAX_POS_PER_RECORD as u32)
    );
    assert_eq!(3, pos_buffer[0]);
}

#[test]
fn inmem_position_list_decoder_test2() {
    let flag = OF_POSITION_LIST;
    let pos_list = [1, 5, 6, 19, 20];
    test_decode_with_option_flag(flag, 5, &pos_list, false);
    test_decode_with_option_flag(flag, 5, &pos_list, true);
}

#[test]
fn inmem_position_list_decoder_test3() {
    let flag = OF_POSITION_LIST;
    for tf in big_positions() {
        inner_test_decode(flag, tf);
    }
}

#[test]
fn inmem_position_list_decoder_test4() {
    let option = PositionListFormatOption::new(OF_POSITION_LIST);
    let mut state = InDocPositionState::new(option);
    let mut buffer = PostingByteSlice::new();
    buffer.init(&option.fields());
    let mut decoder = InMemPositionListDecoder::new(option);
    decoder.init(100, None, 0, buffer);

    assert!(!decoder.skip_to(101, &mut state));
    assert!(decoder.skip_to(50, &mut state));
    assert_eq!(0, state.get_record_offset());
    assert_eq!(50, state.get_offset_in_record());
}

#[test]
fn inmem_position_list_decoder_test5() {
    let flag = OF_POSITION_LIST;
    for need_flush in [true, false] {
        for ttf in big_positions() {
            inner_test_skip_and_locate_and_decode(flag, ttf, need_flush);
        }
    }
}

#[test]
fn position_list_encoder_test1() {
    let option_flag = OF_POSITION_LIST | OF_TERM_FREQUENCY;
    let mut encoder = PositionListEncoder::new(option_flag);
    for i in 0..=MAX_DOC_PER_RECORD as u32 + 1 {
        encoder.add_position(i);
    }
    encoder.end_document();
    let bytes = encoder.dump(false);
    assert!(!bytes.is_empty());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("position");
    std::fs::write(&path, &bytes).unwrap();
    assert!(path.exists());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn position_list_encoder_test2() {
    let option_flag = OF_POSITION_LIST | OF_TERM_FREQUENCY;
    let mut encoder = PositionListEncoder::new(option_flag);
    for i in 1..=MAX_DOC_PER_RECORD as u32 + 1 {
        encoder.add_position(i);
    }
    encoder.end_document();

    let mut reader = ReaderState::default();
    reader.open();
    let first = reader
        .decode_u32(encoder.buffered_byte_slice(), MAX_POS_PER_RECORD)
        .unwrap();
    assert_eq!(MAX_POS_PER_RECORD, first.len());
    assert!(first.iter().all(|value| *value == 1));
    let second = reader
        .decode_u32(encoder.buffered_byte_slice(), MAX_POS_PER_RECORD)
        .unwrap();
    assert_eq!(vec![1u32], second);
    assert!(reader
        .decode_u32(encoder.buffered_byte_slice(), MAX_POS_PER_RECORD)
        .is_none());
}

#[test]
fn position_list_decoder_test1() {
    let option_flag = OF_POSITION_LIST | OF_TERM_FREQUENCY;
    let mut encoder = PositionListEncoder::new(option_flag);
    for i in 0..MAX_DOC_PER_RECORD as u32 + 2 {
        encoder.add_position(i);
    }
    encoder.end_document();

    let mut decoder = encoder.in_mem_decoder();
    let mut pos_buffer = vec![0u32; 10240];
    let pos_count1 = decoder.decode_record(&mut pos_buffer, MAX_POS_PER_RECORD as u32);
    let mut second = Vec::new();
    let pos_count2 = decoder.decode_record(&mut second, 2);
    assert_eq!(MAX_POS_PER_RECORD as u32, pos_count1);
    assert_eq!(2, pos_count2);
    assert_eq!(MAX_POS_PER_RECORD as u32 + 2, pos_count1 + pos_count2);

    let mut all = pos_buffer[..pos_count1 as usize].to_vec();
    all.extend_from_slice(&second);
    for (i, value) in all.iter().enumerate() {
        let expected_delta = u32::from(i > 0);
        assert_eq!(expected_delta, *value);
    }
}
