use super::*;
use tempfile::tempdir;

fn payload_string(len: usize, byte: char) -> String {
    std::iter::repeat_n(byte, len).collect()
}

fn all_slice_bytes(list: &ByteSliceList) -> Vec<u8> {
    let mut out = Vec::with_capacity(list.total_size());
    for slice in list.slices() {
        out.extend_from_slice(slice.data());
    }
    out
}

/// C++ `ByteSliceReaderWriterTest::CheckList`.
fn check_list_i16(list: &ByteSliceList, num_elem: usize) {
    assert_eq!(num_elem * 2, list.total_size());
    let bytes = all_slice_bytes(list);
    let mut n = 0;
    for i in 0..num_elem {
        let value = i16::from_le_bytes([bytes[n], bytes[n + 1]]);
        assert_eq!(value, i as i16);
        n += 2;
    }
}

/// C++: `byte_slice_write_read_ut.cpp:77` (`test1`).
#[test]
fn byte_slice_writer_tracks_size() {
    let mut writer = ByteSliceWriter::new();
    let mut size = 0usize;

    writer.write_byte(12);
    size += 1;
    assert_eq!(size, writer.get_size());

    writer.write_int16(120);
    size += 2;
    assert_eq!(size, writer.get_size());

    writer.write_int32(12);
    size += 4;
    assert_eq!(size, writer.get_size());

    writer.write_uint32(21);
    size += 4;
    assert_eq!(size, writer.get_size());
}

/// C++: `byte_slice_write_read_ut.cpp:103` (`test2`).
#[test]
fn byte_slice_writer_int16_roundtrip() {
    let mut writer = ByteSliceWriter::new();
    for i in 0..10000i16 {
        writer.write_int16(i);
    }
    assert_eq!(10000 * 2, writer.get_size());
    check_list_i16(writer.slice_list(), 10000);
}

/// C++: `byte_slice_write_read_ut.cpp:114` (`test3`).
#[test]
fn byte_slice_writer_string_roundtrip() {
    let mut writer = ByteSliceWriter::new();
    let text = payload_string(16000, 'x');
    writer.write(text.as_bytes());
    assert_eq!(text.len(), writer.get_size());
    let bytes = all_slice_bytes(writer.slice_list());
    assert_eq!(bytes.len(), 16000);
    assert!(bytes.iter().all(|b| *b == b'x'));
}

/// C++: `byte_slice_write_read_ut.cpp:123` (`test4`).
#[test]
fn byte_slice_writer_vint_roundtrip() {
    let mut writer = ByteSliceWriter::new();
    for i in 0..10000u32 {
        writer.write_vint(i);
    }
    let list = writer.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    for i in 0..10000i32 {
        assert_eq!(reader.read_vint32().unwrap(), i);
    }
}

/// C++: `byte_slice_write_read_ut.cpp:138` (`test5`).
#[test]
fn byte_slice_writer_vlong_roundtrip() {
    let mut writer = ByteSliceWriter::new();
    for i in 0..10000u64 {
        writer.write_vlong(i);
    }
    let list = writer.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    for i in 0..10000u64 {
        assert_eq!(reader.read_vuint64().unwrap(), i);
    }
}

/// C++: `byte_slice_write_read_ut.cpp:153` (`test6`).
#[test]
fn byte_slice_writer_dump_and_load() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test001.txt");

    let mut writer = ByteSliceWriter::new();
    for i in 0..1000i16 {
        writer.write_int16(i);
    }
    let size = writer.get_size();
    assert_eq!(1000 * 2, size);

    let mut file_writer = FileWriter::new(&path, 128000).unwrap();
    writer.dump(&mut file_writer).unwrap();
    file_writer.sync().unwrap();

    writer.reset();
    let mut file_reader = FileReader::new(&path, 128000).unwrap();
    writer.load(&mut file_reader, 1000 * 2).unwrap();

    let list = writer.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    for i in 0..1000i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }
}

/// C++: `byte_slice_write_read_ut.cpp:185` (`test7`).
#[test]
fn byte_slice_writer_merge_and_partial_copy() {
    let mut writer1 = ByteSliceWriter::new();
    for i in 500..1000i16 {
        writer1.write_int16(i);
    }
    assert_eq!(writer1.get_size(), 500 * 2);

    let mut writer2 = ByteSliceWriter::new();
    for i in 1000..1500i16 {
        writer2.write_int16(i);
    }
    assert_eq!(writer2.get_size(), 500 * 2);

    // head --> writer2's data --> writer1's data --> tail
    writer2.write_list(&mut writer1);
    assert_eq!(writer1.get_size(), 0);
    assert_eq!(writer2.get_size(), 1000 * 2);

    let list = writer2.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    for i in 1000..1500i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }
    for i in 500..1000i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }

    let mut writer3 = ByteSliceWriter::new();
    for i in 1500..2000i16 {
        writer3.write_int16(i);
    }
    assert_eq!(writer3.get_size(), 500 * 2);

    // head --> writer3's data --> writer2's first half + 100 bytes
    writer3.write_range(&writer2, 0, writer2.get_size() as u32 / 2 + 100);

    let list = writer3.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    for i in 1500..2000i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }
    for i in 1000..1500i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }
    for i in 500..550i16 {
        assert_eq!(reader.read_int16().unwrap(), i);
    }

    let mut list = writer3.slice_list().clone();
    assert_eq!(list.update_total_size(), (500 + 500 + 50) * 2);

    let mut iter = ByteSliceListIterator::new(&list);
    iter.seek_slice(0);
    let mut slices = 0;
    while iter.has_next(list.total_size()) {
        let (_data, _size) = iter.next().expect("slice");
        slices += 1;
    }
    assert!(slices > 0);
}

/// C++: `byte_slice_write_read_ut.cpp:263` (`TestDataConsistency`).
#[test]
fn byte_slice_reader_writer_data_consistency() {
    let mut writer = ByteSliceWriter::new();
    writer.write_byte(255);
    writer.write_int16(-12345);
    writer.write_int32(123456789);
    writer.write_uint32(987654321);

    let list = writer.slice_list().clone();
    let mut reader = ByteSliceReader::new(&list).unwrap();
    assert_eq!(reader.read_byte().unwrap(), 255);
    assert_eq!(reader.read_int16().unwrap(), -12345);
    assert_eq!(reader.read_int32().unwrap(), 123456789);
    assert_eq!(reader.read_uint32().unwrap(), 987654321);
}

/// C++: `file_write_read_ut.cpp:36` (`test1`).
#[test]
fn file_writer_read_prefix() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file1.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    for _ in 0..128 {
        writer.write(b"abc").unwrap();
    }
    writer.flush().unwrap();
    assert_eq!(writer.file_size().unwrap(), 128 * 3);
    assert_eq!(writer.total_written_bytes(), 128 * 3);

    let mut reader = FileReader::new(&path, 128).unwrap();
    let mut read = [0u8; 4];
    reader.read(&mut read).unwrap();
    assert_eq!(&read, b"abca");
    assert!(!reader.finished());
}

/// C++: `file_write_read_ut.cpp:58` (`test2`).
#[test]
fn file_writer_vint_roundtrip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file2.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    for i in 0..128u32 {
        writer.write_vint(i as i32).unwrap();
    }
    writer.flush().unwrap();

    let mut reader = FileReader::new(&path, 128).unwrap();
    for i in 0..128u32 {
        assert_eq!(reader.read_vint().unwrap(), i as i32);
    }
}

/// C++: `file_write_read_ut.cpp:76` (`test3`).
#[test]
fn file_writer_mixed_vint_and_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file3.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    for i in 0..128u32 {
        writer.write_vint(i as i32).unwrap();
    }
    for _ in 0..3 {
        writer.write(b"abc").unwrap();
    }
    for i in 0..128u32 {
        writer.write_vint(i as i32).unwrap();
    }
    writer.flush().unwrap();

    let mut reader = FileReader::new(&path, 128).unwrap();
    for i in 0..128u32 {
        assert_eq!(reader.read_vint().unwrap(), i as i32);
    }
    let mut read = [0u8; 9];
    reader.read(&mut read).unwrap();
    assert_eq!(&read, b"abcabcabc");
    for i in 0..128u32 {
        assert_eq!(reader.read_vint().unwrap(), i as i32);
    }
}

/// C++: `file_write_read_ut.cpp:109` (`TestExceedWriterTotalSize`).
#[test]
fn file_writer_exceed_total_size() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file_write_bytes.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    for i in 0..1024i32 {
        writer.write_int(i).unwrap();
    }
    writer.write(b"abcabcabc").unwrap();
    writer.sync().unwrap();

    let mut reader = FileReader::new(&path, 128).unwrap();
    for i in 0..1024i32 {
        assert_eq!(reader.read_int().unwrap(), i);
    }
    let mut read = [0u8; 9];
    reader.read(&mut read).unwrap();
    assert_eq!(&read, b"abcabcabc");

    assert_eq!(writer.file_size().unwrap(), 4 * 1024 + 9);
    assert_eq!(writer.total_written_bytes(), 4 * 1024 + 9);
}

/// C++: `file_write_read_ut.cpp:136` (`TestFilePointerSeek`).
#[test]
fn file_reader_file_pointer_seek() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file_write_bytes.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    for i in 0..1024i32 {
        writer.write_int(i).unwrap();
    }
    writer.sync().unwrap();

    let mut reader = FileReader::new(&path, 128).unwrap();
    let mut mark = 0u64;
    for i in 0..1024i32 {
        if i == 254 {
            mark = reader.file_pointer();
        }
        assert_eq!(reader.read_int().unwrap(), i);
    }
    assert!(reader.finished());
    assert_eq!(mark, 254 * 4);

    reader.seek(mark);
    let mut expected = 254i32;
    while !reader.finished() {
        assert_eq!(reader.read_int().unwrap(), expected);
        expected += 1;
    }
    assert_eq!(expected, 1024);
}

/// C++: `file_write_read_ut.cpp:165` (`TestFileReadOverflowBuffer`).
#[test]
fn file_reader_read_overflow_buffer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file_write_bytes.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    let text = "abc".repeat(1000);
    writer.write(text.as_bytes()).unwrap();
    writer.sync().unwrap();

    let mut read = vec![0u8; text.len()];
    let mut reader = FileReader::new(&path, 128).unwrap();
    reader.read(&mut read).unwrap();
    assert_eq!(read, text.as_bytes());
}

/// C++: `file_write_read_ut.cpp:186` (`TestFileIODataTypes`).
#[test]
fn file_reader_io_data_types() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_io_alltypes.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    writer.write_byte(b'a').unwrap();
    writer.write_int(4).unwrap();
    writer.write_vint(23).unwrap();
    writer.write_long(4566).unwrap();
    writer.write_vlong(45639).unwrap();
    writer.write_short(328).unwrap();
    let text = b"linelineline";
    writer.write(text).unwrap();
    writer.sync().unwrap();

    let mut reader = FileReader::new(&path, 128).unwrap();
    assert_eq!(reader.read_byte().unwrap(), b'a');
    assert_eq!(reader.read_int().unwrap(), 4);
    assert_eq!(reader.read_vint().unwrap(), 23);
    assert_eq!(reader.read_long().unwrap(), 4566);
    assert_eq!(reader.read_vlong().unwrap(), 45639);
    assert_eq!(reader.read_short().unwrap(), 328);
}

/// C++: `local_file_ut.cpp:36` (`test1`).
#[test]
fn local_file_read_write_mmap() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_local_file.txt");
    let mut handle = VirtualStore::open(&path, FileAccessMode::Write).unwrap();
    handle.append(b"abcdefghijklmnopqrstuvwxyz").unwrap();
    handle.seek(0).unwrap();

    let first = handle.read(26).unwrap();
    assert_eq!(first.len(), 26);
    for (i, byte) in first.iter().enumerate() {
        assert_eq!(*byte, b'a' + i as u8);
    }

    handle.seek(0).unwrap();
    let read = handle.read(26).unwrap();
    assert_eq!(read.len(), 26);
    for (i, byte) in read.iter().enumerate() {
        assert_eq!(*byte, b'a' + i as u8);
    }

    // Both are no-ops in the reference build too.
    let mmap_path = dir.path().join("test_mmap.txt");
    handle.mmap_read(&mmap_path).unwrap();
    handle.unmmap(&mmap_path).unwrap();
}

/// C++: `stream_reader_ut.cpp:23` (`TestBasicStreamIO`).
#[test]
fn stream_reader_reads_lines() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_streamio.abc");
    let mut writer = FileWriter::new(&path, 128).unwrap();
    let lines = [
        "hahahahha",
        "xixixixiix",
        "huhuhuhu",
        "xuxuxuxuxxu",
        "ddddd",
    ];
    for line in lines {
        writer.write(line.as_bytes()).unwrap();
        writer.write(b"\n").unwrap();
    }
    writer.sync().unwrap();

    let mut stream = StreamReader::new(&path).unwrap();
    let mut line = String::new();
    let mut i = 0;
    while stream.read_line(&mut line).unwrap() {
        assert_eq!(line, lines[i]);
        i += 1;
    }
    assert_eq!(i, 5);
}
