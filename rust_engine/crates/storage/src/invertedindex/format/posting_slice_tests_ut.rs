use super::*;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

// -----------------------------------------------------------------------
// PostingBufferTest (posting_buffer_ut.cpp)
// -----------------------------------------------------------------------

fn check_posting_buffer(
    values: &[u32],
    row_num: usize,
    col_num: usize,
    existing: Option<&mut PostingBuffer>,
    expected_capacity: Option<u8>,
) {
    let mut owned;
    let buffer = match existing {
        Some(buffer) => buffer,
        None => {
            owned = PostingBuffer::new();
            owned.init(&u32_fields(row_num));
            &mut owned
        }
    };
    assert_eq!(expected_capacity.unwrap_or(0), buffer.capacity());
    assert_eq!(0, buffer.size());
    assert_eq!(row_num, buffer.row_count());
    for c in 0..col_num {
        for r in 0..row_num {
            assert!(buffer.push_back_u32(r, values[c + r * col_num]));
        }
        buffer.end_push_back();
        assert_eq!((c + 1) as u8, buffer.size());
        let want = expected_capacity.unwrap_or_else(|| PostingBuffer::allocate_plan(c as u8));
        assert_eq!(want, buffer.capacity());
    }
    assert_eq!(row_num, buffer.row_count());
    assert_eq!(col_num as u8, buffer.size());
    for r in 0..row_num {
        let row = buffer.row_u32(r);
        for c in 0..col_num {
            assert_eq!(values[c + r * col_num], row[c]);
        }
    }
}

#[test]
fn posting_buffer_test1() {
    let mut buffer = PostingBuffer::new();
    buffer.init(&u32_fields(1));
    assert_eq!(0, buffer.capacity());
    assert_eq!(0, buffer.size());
    assert!(buffer.push_back_u32(0, 100));
    buffer.end_push_back();
    assert_eq!(2, buffer.capacity());
    assert_eq!(1, buffer.size());
}

#[test]
fn posting_buffer_test2() {
    let values = [100, 101, 102, 200, 201, 202];
    check_posting_buffer(&values, 2, 3, None, None);
}

#[test]
fn posting_buffer_test3() {
    let mut rng = Rng::new(7);
    let mut values = [0u32; 128 * 8];
    for c in 0..128 {
        for r in 0..8 {
            values[c + r * 128] = rng.next();
        }
    }
    let mut buffer = PostingBuffer::new();
    buffer.init(&u32_fields(8));
    check_posting_buffer(&values, 8, 128, Some(&mut buffer), None);
    buffer.clear();
    check_posting_buffer(&values, 8, 128, Some(&mut buffer), Some(128));
}

#[test]
fn posting_buffer_test4() {
    {
        let mut buffer = PostingBuffer::new();
        buffer.init(&u32_fields(2));
        assert!(buffer.push_back_u32(0, 100));
        buffer.end_push_back();
        assert!(buffer.push_back_u32(0, 200));
    }
    {
        let mut buffer = PostingBuffer::new();
        buffer.init(&u32_fields(1));
        for col in 0..128u32 {
            assert!(buffer.push_back_u32(0, col));
            buffer.end_push_back();
        }
        assert!(!buffer.push_back_u32(0, 128));
    }
}

#[test]
fn posting_buffer_test5() {
    let mut buffer = PostingBuffer::new();
    buffer.init(&u32_fields(2));
    assert!(buffer.push_back_u32(0, 100));
    assert_eq!(0, buffer.size());
    assert!(buffer.push_back_u32(1, 200));
    buffer.end_push_back();
    assert_eq!(1, buffer.size());
}

#[test]
fn posting_buffer_test6() {
    let mut buffer = PostingBuffer::new();
    buffer.init(&u32_fields(3));
    assert_eq!(0, buffer.capacity());
    assert_eq!(0, buffer.size());
    assert!(buffer.push_back_u32(2, 100));
    assert_eq!(2, buffer.capacity());
    assert_eq!(0, buffer.size());
    assert!(buffer.push_back_u32(0, 100));
    assert_eq!(2, buffer.capacity());
    assert_eq!(0, buffer.size());
    assert!(buffer.push_back_u32(1, 100));
    buffer.end_push_back();
    assert_eq!(2, buffer.capacity());
    assert_eq!(1, buffer.size());
}

#[test]
fn posting_buffer_test7() {
    let mut buffer = PostingBuffer::new();
    buffer.init(&u32_fields(1));
    buffer.push_back_u32(0, 100);
    buffer.end_push_back();
    assert_eq!(1, buffer.size());
    assert_eq!(2, buffer.capacity());
    buffer.clear();
    assert_eq!(0, buffer.size());
    assert_eq!(2, buffer.capacity());
}

#[test]
fn posting_buffer_test8() {
    let mut fields = PostingFields::new();
    for (i, ty) in [
        FieldType::U32,
        FieldType::U32,
        FieldType::U16,
        FieldType::U16,
    ]
    .into_iter()
    .enumerate()
    {
        fields.add(PostingField {
            location: i,
            offset: i * 2,
            ty,
        });
    }
    let mut buffer = PostingBuffer::new();
    buffer.init(&fields);
    assert_eq!(0, buffer.capacity());
    assert_eq!(0, buffer.size());
    for i in 0..128u32 {
        assert!(buffer.push_back_u32(0, i));
        assert!(buffer.push_back_u32(1, i));
        assert!(buffer.push_back_u16(2, i as u16));
        assert!(buffer.push_back_u16(3, i as u16));
        buffer.end_push_back();
    }
    assert_eq!(128, buffer.capacity());
    assert_eq!(128, buffer.size());
    for i in 0..128usize {
        assert_eq!(i as u32, buffer.row_u32(0)[i]);
        assert_eq!(i as u32, buffer.row_u32(1)[i]);
        assert_eq!(i as u16, buffer.row_u16(2)[i]);
        assert_eq!(i as u16, buffer.row_u16(3)[i]);
    }
}

// -----------------------------------------------------------------------
// PostingByteSliceTest (posting_byte_slice_ut.cpp)
// -----------------------------------------------------------------------

/// `NO_TERM_FREQUENCY`: doc id (`u32`) and doc payload (`u16`).
fn doc_payload_fields() -> PostingFields {
    let mut fields = PostingFields::new();
    fields.add(PostingField {
        location: 0,
        offset: 0,
        ty: FieldType::U32,
    });
    fields.add(PostingField {
        location: 1,
        offset: 4,
        ty: FieldType::U16,
    });
    fields
}

#[test]
fn posting_byte_slice_test1() {
    let mut slice = PostingByteSlice::new();
    slice.init(&doc_payload_fields());
    slice.push_back_u32(0, 1);
    slice.push_back_u16(1, 2);
    slice.end_push_back();
    assert!(slice.flush_info.is_valid_posting_buffer());
    slice.push_back_u32(0, 2);
    slice.push_back_u16(1, 3);
    slice.end_push_back();

    let mut reader = ReaderState::default();
    reader.open();
    assert_eq!(
        reader.decode_u32(&slice, MAX_DOC_PER_RECORD),
        Some(vec![1, 2])
    );
    assert_eq!(
        reader.decode_u16(&slice, MAX_DOC_PER_RECORD),
        Some(vec![2, 3])
    );
}

#[test]
fn posting_byte_slice_test2() {
    let mut slice = PostingByteSlice::new();
    slice.init(&doc_payload_fields());
    slice.push_back_u32(0, 1);
    slice.push_back_u16(1, 2);
    slice.end_push_back();
    slice.flush();
    assert!(!slice.flush_info.is_valid_posting_buffer());
    assert_eq!(1, slice.flush_info.get_flush_count());
    assert_eq!(0, slice.buffer_size());
    assert_eq!(0, slice.flush());
}

#[test]
fn posting_byte_slice_test3() {
    let mut slice = PostingByteSlice::new();
    slice.init(&doc_payload_fields());
    let decode_len = 5;
    let count = 11;
    for i in 0..count {
        slice.push_back_u32(0, i);
        slice.push_back_u16(1, (i * 2) as u16);
        slice.end_push_back();
        if slice.need_flush(decode_len) {
            slice.flush();
        }
    }
    let snapshot = slice.snapshot();
    assert_eq!(snapshot.total_count(), slice.total_count());
    assert!(Arc::ptr_eq(&snapshot.bytes, &slice.bytes));

    let mut reader = ReaderState::default();
    reader.open();
    let mut buffer = Vec::new();
    let mut payload = Vec::new();
    for _ in 0..3 {
        buffer.extend(reader.decode_u32(&slice, decode_len).unwrap());
        payload.extend(reader.decode_u16(&slice, decode_len).unwrap());
    }
    for i in 0..count {
        assert_eq!(i, buffer[i as usize]);
        assert_eq!(i * 2, u32::from(payload[i as usize]));
    }
}

// -----------------------------------------------------------------------
// PostingByteSliceReaderTest (posting_byte_slice_reader_ut.cpp)
// -----------------------------------------------------------------------

#[test]
fn posting_byte_slice_reader_test1() {
    let fields = u32_fields(1);

    // empty posting buffer
    {
        let mut slice = PostingByteSlice::new();
        slice.init(&fields);
        let mut reader = ReaderState::default();
        reader.open();
        assert!(reader.decode_u32(&slice, MAX_DOC_PER_RECORD).is_none());
    }
    // only has short buffer
    {
        let mut slice = PostingByteSlice::new();
        slice.init(&fields);
        slice.push_back_u32(0, 1);
        slice.end_push_back();
        let mut reader = ReaderState::default();
        reader.open();
        assert!(reader.decode_u32(&slice, 0).is_none());
    }
    // only has flushed byte slice
    {
        let mut slice = PostingByteSlice::new();
        slice.init(&fields);
        slice.push_back_u32(0, 1);
        slice.end_push_back();
        slice.flush();
        let mut reader = ReaderState::default();
        reader.open();
        assert!(reader.decode_u32(&slice, 0).is_none());
    }
    // has both
    {
        let mut slice = PostingByteSlice::new();
        slice.init(&fields);
        slice.push_back_u32(0, 1);
        slice.end_push_back();
        slice.flush();
        slice.push_back_u32(0, 1);
        slice.end_push_back();
        let mut reader = ReaderState::default();
        reader.open();
        assert!(reader.decode_u32(&slice, 0).is_none());
    }
}

fn create_reader(doc_count: u32, flush_count: usize) -> (PostingByteSlice, ReaderState) {
    let mut slice = PostingByteSlice::new();
    slice.init(&doc_payload_fields());
    for i in 0..doc_count {
        slice.push_back_u32(0, i);
        slice.push_back_u16(1, (i * 2) as u16);
        slice.end_push_back();
        if slice.need_flush(flush_count) {
            slice.flush();
        }
    }
    let mut reader = ReaderState::default();
    reader.open();
    (slice, reader)
}

#[test]
fn posting_byte_slice_reader_test2() {
    let flush_size = 5usize;
    let (slice, mut reader) = create_reader(33, flush_size);

    for block in 0..6usize {
        let doc = reader.decode_u32(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(flush_size, doc.len());
        assert_eq!((block * flush_size + 4) as u32, doc[4]);
        let payload = reader.decode_u16(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(flush_size, payload.len());
        assert_eq!(((block * flush_size + 4) * 2) as u16, payload[4]);
    }
    let doc = reader.decode_u32(&slice, MAX_DOC_PER_RECORD).unwrap();
    assert_eq!(3, doc.len());
    assert_eq!(32, doc[2]);
    let payload = reader.decode_u16(&slice, MAX_DOC_PER_RECORD).unwrap();
    assert_eq!(3, payload.len());
    assert_eq!(64, payload[2]);
}

fn check_decode(doc_count: usize, flush_count: usize) {
    let (slice, mut reader) = create_reader(doc_count as u32, flush_count);
    let doc_id: Vec<u32> = (0..doc_count as u32).collect();
    let payload: Vec<u16> = (0..doc_count).map(|i| (i * 2) as u16).collect();
    let mut doc_buffer = Vec::with_capacity(doc_count * 2);
    let mut payload_buffer = Vec::with_capacity(doc_count * 2);

    let mut i = 0;
    while i < doc_count / flush_count {
        let docs = reader.decode_u32(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(docs.len(), flush_count);
        doc_buffer.extend(docs);
        let payloads = reader.decode_u16(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(payloads.len(), flush_count);
        payload_buffer.extend(payloads);
        i += 1;
    }
    if !doc_count.is_multiple_of(flush_count) {
        let docs = reader.decode_u32(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(docs.len(), doc_count % flush_count);
        doc_buffer.extend(docs);
        let payloads = reader.decode_u16(&slice, MAX_DOC_PER_RECORD).unwrap();
        assert_eq!(payloads.len(), doc_count % flush_count);
        payload_buffer.extend(payloads);
    }
    assert!(reader.decode_u32(&slice, MAX_DOC_PER_RECORD).is_none());
    assert!(reader.decode_u16(&slice, MAX_DOC_PER_RECORD).is_none());

    assert_eq!(doc_buffer, doc_id);
    assert_eq!(payload_buffer, payload);
}

#[test]
fn posting_byte_slice_reader_test3() {
    check_decode(10, 5);
    check_decode(513, 128);
}

// -----------------------------------------------------------------------
// SkipListWriterTest (skiplist_writer_ut.cpp)
// -----------------------------------------------------------------------

#[test]
fn skiplist_writer_test1() {
    let format = SkipListFormat {
        fields: u32_fields(1),
        has_tf_list: false,
        has_block_max: false,
    };
    let mut writer = SkipListWriter::new();
    writer.init(&format);
    let delta = 10u32;
    let mut expected = Vec::new();
    let mut now = 0u32;
    for _ in 0..SKIP_LIST_BUFFER_SIZE + 2 {
        writer.add_item_1(delta);
        now += delta;
        expected.push(now);
    }
    assert!(!writer.bytes().is_empty());

    let mut reader = ReaderState::default();
    reader.open();
    let first = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let mut buffer = first;
    buffer.extend(reader.decode_u32(writer.slice(), 2).unwrap());
    assert_eq!(buffer, expected);
}

#[test]
fn skiplist_writer_test2() {
    let format = SkipListFormat {
        fields: u32_fields(2),
        has_tf_list: false,
        has_block_max: false,
    };
    let mut writer = SkipListWriter::new();
    writer.init(&format);
    let delta = 10u32;

    let mut expected_keys = Vec::new();
    let mut expected_values = Vec::new();
    let mut now_key = 0u32;
    let mut now_value = 0u32;
    writer.add_item_2(now_key, now_value);
    expected_keys.push(now_key);
    expected_values.push(now_value);
    for _ in 0..SKIP_LIST_BUFFER_SIZE + 2 {
        now_key += delta;
        now_value += delta - 1;
        writer.add_item_2(now_key, now_value);
        expected_keys.push(now_key);
        expected_values.push(now_value);
    }

    let mut reader = ReaderState::default();
    reader.open();
    let keys1 = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let values1 = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let keys2 = reader.decode_u32(writer.slice(), 3).unwrap();
    let values2 = reader.decode_u32(writer.slice(), 3).unwrap();
    let mut read_key = 0u32;
    let mut read_values = Vec::new();
    read_values.extend(values1);
    read_values.extend(values2);
    for (i, (delta_key, value)) in keys1
        .iter()
        .chain(keys2.iter())
        .zip(&read_values)
        .enumerate()
    {
        read_key += delta_key;
        assert_eq!(read_key, expected_keys[i]);
        assert_eq!(*value, expected_values[i]);
    }
}

#[test]
fn skiplist_writer_test3() {
    let format = SkipListFormat {
        fields: u32_fields(3),
        has_tf_list: false,
        has_block_max: false,
    };
    let mut writer = SkipListWriter::new();
    writer.init(&format);
    let delta = 10u32;

    let mut expected_keys = Vec::new();
    let mut expected_values1 = Vec::new();
    let mut expected_values2 = Vec::new();
    let mut now_key = 0u32;
    let mut now_value1 = 0u32;
    let mut now_value2 = 0u32;
    writer.add_item_3(now_key, now_value1, now_value2);
    expected_keys.push(now_key);
    expected_values1.push(now_value1);
    expected_values2.push(now_value2);
    for _ in 0..SKIP_LIST_BUFFER_SIZE + 2 {
        now_key += delta;
        now_value1 += delta - 1;
        now_value2 += delta - 2;
        writer.add_item_3(now_key, now_value1, now_value2);
        expected_keys.push(now_key);
        expected_values1.push(now_value1);
        expected_values2.push(now_value2);
    }

    let mut reader = ReaderState::default();
    reader.open();
    let keys1 = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let vals1_1 = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let vals2_1 = reader
        .decode_u32(writer.slice(), SKIP_LIST_BUFFER_SIZE)
        .unwrap();
    let keys2 = reader.decode_u32(writer.slice(), 3).unwrap();
    let vals1_2 = reader.decode_u32(writer.slice(), 3).unwrap();
    let vals2_2 = reader.decode_u32(writer.slice(), 3).unwrap();

    let mut read_key = 0u32;
    let mut read_value1 = 0u32;
    let mut i = 0usize;
    for (delta_key, (dv1, value2)) in keys1.iter().chain(keys2.iter()).zip(
        vals1_1
            .iter()
            .chain(vals1_2.iter())
            .zip(vals2_1.iter().chain(vals2_2.iter())),
    ) {
        read_key += delta_key;
        read_value1 += dv1;
        assert_eq!(read_key, expected_keys[i]);
        assert_eq!(read_value1, expected_values1[i]);
        assert_eq!(*value2, expected_values2[i]);
        i += 1;
    }
    assert_eq!(expected_keys.len(), i);
}

// -----------------------------------------------------------------------
// SkiplistReaderTest (skiplist_reader_ut.cpp)
// -----------------------------------------------------------------------

fn init_skiplist_writer(
    doc_num: usize,
) -> (SkipListWriter, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>) {
    let mut fields = PostingFields::new();
    for i in 0..3 {
        fields.add(PostingField {
            location: i,
            offset: i * 4,
            ty: FieldType::U32,
        });
    }
    let format = SkipListFormat {
        fields,
        has_tf_list: true,
        has_block_max: false,
    };
    let mut writer = SkipListWriter::new();
    writer.init(&format);

    let mut doc_ids = Vec::new();
    let mut tfs = Vec::new();
    let mut deltas = Vec::new();
    let mut offsets = Vec::new();
    let mut now_offset = 0u32;
    for i in 0..doc_num {
        let doc_id = i as u32;
        let tf = (i * 10) as u32;
        let delta = (i * 100) as u32;
        doc_ids.push(doc_id);
        tfs.push(tf);
        deltas.push(delta);
        offsets.push(now_offset);
        now_offset += delta;
        writer.add_item_3(doc_id, tf, delta);
    }
    writer.flush();
    (writer, doc_ids, tfs, deltas, offsets)
}

fn check_skips(
    reader: &mut SkipListReader,
    queries: &[u32],
    doc_ids: &[u32],
    deltas: &[u32],
    offsets: &[u32],
) {
    for &query in queries {
        let result = reader.skip_to(query).expect("skip_to");
        assert_eq!(result.doc_id, doc_ids[query as usize]);
        assert_eq!(result.offset, offsets[query as usize]);
        assert_eq!(result.delta, deltas[query as usize]);
    }
}

#[test]
fn skiplist_reader_byte_slice() {
    let (writer, doc_ids, _tfs, deltas, offsets) = init_skiplist_writer(SKIP_LIST_BUFFER_SIZE + 2);
    let format = SkipListFormat::for_doc(true, false);
    let total = writer.bytes().len();
    let queries: Vec<u32> = (0..doc_ids.len() as u32).collect();
    let step_queries: Vec<u32> = (0..doc_ids.len() as u32).step_by(3).collect();
    let mut varying = Vec::new();
    let mut q = 0u32;
    while (q as usize) < doc_ids.len() {
        varying.push(q);
        q += q % 7 + 1;
    }

    for queries in [&queries, &step_queries, &varying] {
        let mut reader = SkipListReader::new(&format);
        reader.load_byte_slice(writer.bytes(), 0, total);
        check_skips(&mut reader, queries, &doc_ids, &deltas, &offsets);
    }
}

#[test]
fn skiplist_reader_posting_byte_slice() {
    let (writer, doc_ids, _tfs, deltas, offsets) = init_skiplist_writer(SKIP_LIST_BUFFER_SIZE + 2);
    let format = SkipListFormat::for_doc(true, false);
    let queries: Vec<u32> = (0..doc_ids.len() as u32).collect();
    let step_queries: Vec<u32> = (0..doc_ids.len() as u32).step_by(3).collect();
    let mut varying = Vec::new();
    let mut q = 0u32;
    while (q as usize) < doc_ids.len() {
        varying.push(q);
        q += q % 7 + 1;
    }

    for queries in [&queries, &step_queries, &varying] {
        let mut reader = SkipListReader::new(&format);
        reader.load_posting_byte_slice(writer.slice());
        check_skips(&mut reader, queries, &doc_ids, &deltas, &offsets);
    }
}
