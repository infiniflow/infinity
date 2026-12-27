use super::*;
use tempfile::tempdir;

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i + 1) as u8).collect()
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:37` (`TestAppend`).
#[test]
fn append_then_delete() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file2.abc");
    let mut handle = VirtualStore::open(&path, FileAccessMode::Write).unwrap();
    handle.append(&payload(10)).unwrap();
    handle.sync().unwrap();
    VirtualStore::delete_file(&path).unwrap();
    assert!(!VirtualStore::exists(&path));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:57` (`TestDir`).
#[test]
fn dir_create_and_remove() {
    let dir = tempdir().unwrap();
    let dir = dir.path().join("unit_test");
    let path = dir.join("test_file.test");
    VirtualStore::make_directory(&dir).unwrap();

    let mut handle = VirtualStore::open(&path, FileAccessMode::Write).unwrap();
    handle.append(&payload(10)).unwrap();
    handle.sync().unwrap();

    assert!(VirtualStore::exists(&path));
    assert!(VirtualStore::exists(&dir));

    VirtualStore::remove_directory(&dir).unwrap();
    assert!(!VirtualStore::exists(&path));
    assert!(!VirtualStore::exists(&dir));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:85` (`TestRead`).
#[test]
fn write_then_read() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file_read.abc");
    let mut write = VirtualStore::open(&path, FileAccessMode::Write).unwrap();
    write.append(&payload(10)).unwrap();
    write.sync().unwrap();
    drop(write);

    let mut read = VirtualStore::open(&path, FileAccessMode::Read).unwrap();
    let data = read.read(10).unwrap();
    assert_eq!(data, payload(10));
    VirtualStore::delete_file(&path).unwrap();
    assert!(!VirtualStore::exists(&path));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:119` (`TestRename`).
#[test]
fn rename_moves_the_file() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("test_file_old.abc");
    let new_path = dir.path().join("test_file_new.abc");
    let mut handle = VirtualStore::open(&old_path, FileAccessMode::Write).unwrap();
    handle.append(&payload(10)).unwrap();
    handle.sync().unwrap();
    drop(handle);

    VirtualStore::rename(&old_path, &new_path).unwrap();
    assert!(!VirtualStore::exists(&old_path));
    assert!(VirtualStore::exists(&new_path));

    VirtualStore::delete_file(&new_path).unwrap();
    assert!(!VirtualStore::exists(&new_path));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:147` (`TestTruncate`).
#[test]
fn truncate_cuts_the_tail() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test_file_truncate.abc");
    let mut handle = VirtualStore::open(&path, FileAccessMode::Write).unwrap();
    handle.append(&payload(20)).unwrap();
    handle.sync().unwrap();
    drop(handle);

    VirtualStore::truncate(&path, 10).unwrap();
    let mut read = VirtualStore::open(&path, FileAccessMode::Read).unwrap();
    let data = read.read(10).unwrap();
    assert_eq!(data, payload(10));
    VirtualStore::delete_file(&path).unwrap();
    assert!(!VirtualStore::exists(&path));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:184` (`TestMerge`).
#[test]
fn merge_appends_src_to_dst() {
    let dir = tempdir().unwrap();
    let dst_path = dir.path().join("test_file_append_dst.abc");
    let src_path = dir.path().join("test_file_append_src.abc");

    let mut src = VirtualStore::open(&src_path, FileAccessMode::Write).unwrap();
    src.append(&payload(10)).unwrap();
    src.sync().unwrap();
    drop(src);

    let dst_data: Vec<u8> = (0..5).map(|i| (i + 10) as u8).collect();
    let mut dst = VirtualStore::open(&dst_path, FileAccessMode::Write).unwrap();
    dst.append(&dst_data).unwrap();
    dst.sync().unwrap();
    drop(dst);

    VirtualStore::merge(&dst_path, &src_path).unwrap();

    let mut read = VirtualStore::open(&dst_path, FileAccessMode::Read).unwrap();
    let combined = read.read(15).unwrap();
    assert_eq!(combined.len(), 15);
    assert_eq!(&combined[..5], &dst_data[..]);
    assert_eq!(&combined[5..], &payload(10)[..]);

    VirtualStore::delete_file(&src_path).unwrap();
    VirtualStore::delete_file(&dst_path).unwrap();
    assert!(!VirtualStore::exists(&src_path));
    assert!(!VirtualStore::exists(&dst_path));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:240` (`TestCleanDir`).
#[test]
fn cleanup_directory_keeps_the_directory() {
    let dir = tempdir().unwrap();
    let dir = dir.path().join("cleanup_test_dir");
    let file1 = dir.join("file1.txt");
    let file2 = dir.join("file2.txt");
    VirtualStore::make_directory(&dir).unwrap();

    let mut h1 = VirtualStore::open(&file1, FileAccessMode::Write).unwrap();
    h1.append(&payload(10)).unwrap();
    h1.sync().unwrap();
    drop(h1);

    let mut h2 = VirtualStore::open(&file2, FileAccessMode::Write).unwrap();
    h2.append(&payload(20)).unwrap();
    h2.sync().unwrap();
    drop(h2);

    VirtualStore::cleanup_directory(&dir).unwrap();
    assert!(!VirtualStore::exists(&file1));
    assert!(!VirtualStore::exists(&file2));
    assert!(VirtualStore::exists(&dir));

    VirtualStore::remove_directory(&dir).unwrap();
    assert!(!VirtualStore::exists(&dir));
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:362` (`TestStorageType`).
#[test]
fn storage_type_conversions() {
    assert_eq!(string_to_storage_type("local"), StorageType::Local);
    assert_eq!(string_to_storage_type("minio"), StorageType::Minio);
    for name in ["aws_s3", "azure_blob", "gcs", "oss", "cos", "hdfs", "nfs"] {
        assert_eq!(string_to_storage_type(name), StorageType::Local);
    }
    assert_eq!(StorageType::AwsS3.as_str(), "aws s3");
    assert_eq!(StorageType::AzureBlob.as_str(), "azure blob");
    assert_eq!(StorageType::Gcs.as_str(), "google cloud storage");
    assert_eq!(StorageType::Oss.as_str(), "aliyun object storage service");
    assert_eq!(StorageType::Cos.as_str(), "tencent cloud object storage");
    assert_eq!(StorageType::Obs.as_str(), "huawei object storage service");
    assert_eq!(StorageType::Hdfs.as_str(), "hadoop file system");
    assert_eq!(StorageType::Nfs.as_str(), "network file system");
}

/// C++: `src/unit_test/storage/io/virtual_store_ut.cpp:400` (`TestFileCompress`).
#[test]
fn file_compress_writes_a_record() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("test_compress.txt");
    let content: String = ('a'..='z').map(|c| format!("{c} ")).collect();
    std::fs::write(&file_path, &content).unwrap();

    let mut compressor = VirtualStore::begin_compress(dir.path().join("compressed")).unwrap();
    VirtualStore::add_file_compress(&mut compressor, &file_path).unwrap();
    let compressed_path = compressor.path().to_path_buf();
    VirtualStore::end_compress(compressor).unwrap();

    let bytes = std::fs::read(&compressed_path).unwrap();
    let name_len = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
    let mut off = 8 + name_len;
    let raw_len = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()) as usize;
    off += 8;
    assert_eq!(raw_len, content.len());
    assert_eq!(&bytes[off..off + 16], &md5_bytes(content.as_bytes()));
    off += 16;
    let comp_len = i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    let raw = lz4_flex::block::decompress(&bytes[off..off + comp_len], raw_len).unwrap();
    assert_eq!(raw, content.as_bytes());
}
