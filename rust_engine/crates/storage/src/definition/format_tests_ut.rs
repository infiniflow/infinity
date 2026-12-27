use super::*;

#[test]
fn directory_sync_does_not_hold_up_unrelated_creates() {
    use std::sync::mpsc;
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent");
    let child = parent.join("child");
    let sibling = root.path().join("sibling");
    std::thread::scope(|scope| {
        let (syncing, started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let parent_writer = scope.spawn(|| {
            create_dir_synced(&parent, &move |path| {
                if path.ends_with("parent") {
                    syncing.send(()).unwrap();
                    resume.recv().unwrap();
                }
                sync_parent(path)
            })
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (created, done) = mpsc::channel();
        let sibling = &sibling;
        scope.spawn(move || created.send(create_dir_all_synced(sibling)).unwrap());
        let sibling_result = done.recv_timeout(Duration::from_secs(5));
        let (created, done) = mpsc::channel();
        let child = &child;
        scope.spawn(move || created.send(create_dir_all_synced(child)).unwrap());
        let child_result = done.recv_timeout(Duration::from_millis(100));
        release.send(()).unwrap();

        parent_writer.join().unwrap().unwrap();
        sibling_result.unwrap().unwrap();
        assert!(matches!(child_result, Err(mpsc::RecvTimeoutError::Timeout)));
        done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
}

#[test]
fn directory_sync_is_retried_after_failure() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("parent");
    // A directory left behind by a previous process still needs a barrier.
    std::fs::create_dir(&path).unwrap();
    let fail_sync = |path: &Path| {
        if path.ends_with("parent") {
            return Err(std::io::Error::other("directory sync failed"));
        }
        sync_parent(path)
    };
    assert!(create_dir_synced(&path, &fail_sync).is_err());
    assert!(path.is_dir());
    assert!(create_dir_synced(&path.join("child"), &fail_sync).is_err());
    assert!(!path.join("child").exists());
    create_dir_all_synced(&path.join("child")).unwrap();
}

#[test]
fn directory_sync_follows_parent_components_after_creating_missing_directories() {
    let root = tempfile::tempdir().unwrap();
    create_dir_all_synced(&root.path().join("new/../persistence")).unwrap();
    assert!(root.path().join("new").is_dir());
    assert!(root.path().join("persistence").is_dir());
}

#[test]
fn directory_sync_accepts_an_existing_root_below_a_traversal_only_parent() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("storage");
    std::fs::create_dir(&storage).unwrap();
    let sync = |path: &Path| {
        if path.ends_with("storage") || path.ends_with("new") {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        sync_parent(path)
    };
    assert!(create_dir_synced(&storage.join("data"), &sync).is_ok());
    let path = root.path().join("new");
    assert_eq!(
        create_dir_synced(&path, &sync).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!path.exists());
}

#[test]
fn data_file_header_and_trailer() {
    let body = vec![1u8, 2, 3, 4, 5];
    let file = encode_data_file(&body);
    // 8 (magic) + 8 (size_t buffer_size) + 5 (body) + 8 (checksum)
    assert_eq!(file.len(), 8 + 8 + 5 + 8);
    assert_eq!(&file[0..8], &DATA_FILE_MAGIC.to_le_bytes());
    assert_eq!(&file[8..16], &5u64.to_le_bytes());
    assert_eq!(&file[16..21], &body[..]);
    assert_eq!(&file[21..29], &0u64.to_le_bytes());
    assert_eq!(decode_data_file(&file).unwrap(), body);
}

/// A block's files are rewritten in place when a commit re-publishes its
/// rows, and a reader may hold an `mmap` of one (`MappedFile`). Writing
/// through a temp file and a rename keeps the old inode alive for that
/// mapping; truncating in place would fault it with SIGBUS (measured: the
/// checkpoint died inside `MappedBlock::column` while a client's
/// `ADD COLUMN` rewrote the block).
#[test]
fn a_rewrite_keeps_a_live_mapping_valid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("0.col");
    write_synced(&path, b"first").unwrap();
    let mapped = crate::buffer::mapped::MappedFile::open(&path).unwrap();
    write_synced(&path, b"second-and-longer").unwrap();
    assert_eq!(&*mapped, b"first");
    assert_eq!(std::fs::read(&path).unwrap(), b"second-and-longer");
    // The temp file is gone, not left next to the block.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["0.col".to_string()]);
}

#[test]
fn a_failed_stream_keeps_the_published_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    write_synced_direct(&path, b"original").unwrap();

    let error = write_synced_stream(&path, &mut |out| {
        out.write_all(b"partial replacement")?;
        out.flush()?;
        Err(std::io::Error::other("chunk encoder failed"))
    })
    .unwrap_err();

    assert_eq!(error.to_string(), "chunk encoder failed");
    assert_eq!(std::fs::read(path).unwrap(), b"original");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn data_file_rejects_bad_magic_and_truncation() {
    let mut file = encode_data_file(b"abc");
    file[0] ^= 0xff;
    assert!(matches!(
        decode_data_file(&file),
        Err(FormatError::BadMagic(_))
    ));
    assert!(matches!(
        decode_data_file(&file[..10]),
        Err(FormatError::Truncated { .. })
    ));
}

#[test]
fn block_version_file_layout() {
    // Two appends (3 then 2 rows) into an 8-row block, row 1 deleted at 30.
    let mut v = BlockVersionFile::new(&[(10, 3), (20, 2)], 8);
    v.delete(1, 30);
    let bytes = v.encode();

    // u16 create_size
    assert_eq!(&bytes[0..2], &2u16.to_le_bytes());
    // (u64 create_ts, i64 cumulative_row_count) × 2
    assert_eq!(&bytes[2..10], &10u64.to_le_bytes());
    assert_eq!(&bytes[10..18], &3i64.to_le_bytes());
    assert_eq!(&bytes[18..26], &20u64.to_le_bytes());
    assert_eq!(&bytes[26..34], &5i64.to_le_bytes());
    // u16 capacity
    assert_eq!(&bytes[34..36], &8u16.to_le_bytes());
    // u64 delete_ts × capacity
    assert_eq!(bytes.len(), 36 + 8 * 8);
    assert_eq!(&bytes[36..44], &0u64.to_le_bytes());
    assert_eq!(&bytes[44..52], &30u64.to_le_bytes());

    assert_eq!(BlockVersionFile::decode(&bytes).unwrap(), v);
}

#[test]
fn block_version_roundtrip_empty() {
    let v = BlockVersionFile::new(&[], DEFAULT_BLOCK_CAPACITY);
    let bytes = v.encode();
    assert_eq!(bytes.len(), 2 + 2 + 8 * DEFAULT_BLOCK_CAPACITY);
    assert_eq!(BlockVersionFile::decode(&bytes).unwrap(), v);
}

#[test]
fn column_body_pads_data_and_sets_null_bits() {
    // capacity 4, slot 4 bytes, 3 rows with row 1 NULL.
    let data = [1u8, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0];
    let body = ColumnBody::build(4, 4, &data, &[true, false, true]).unwrap();
    assert_eq!(body.data.len(), 16); // padded to capacity * slot
    assert_eq!(ColumnBody::null_bitmap_len(4), 1);
    assert_eq!(body.null_bitmap, vec![0b1111_1101]);
    assert!(body.is_valid(0));
    assert!(!body.is_valid(1));
    assert!(body.is_valid(2));
    // The bits past the last appended row stay set: the reference ORs in
    // whole bytes, so a padding slot is not "NULL" in the bitmap.
    assert!(body.is_valid(3));

    let encoded = body.encode();
    assert_eq!(encoded.len(), 16 + 1);
    // data region first, then the bitmap
    assert_eq!(&encoded[16..17], &[0b1111_1101]);
}

#[test]
fn column_body_rejects_oversized_data() {
    let data = vec![0u8; 20];
    assert!(ColumnBody::build(4, 4, &data, &[true, true, true, true]).is_err());
}

#[test]
fn path_layout_matches_cpp() {
    assert_eq!(block_dir(1, 2, 3, 4), "db_1/tbl_2/seg_3/blk_4");
    assert_eq!(column_file(0), "0.col");
    assert_eq!(column_file(12), "12.col");
    assert_eq!(column_outline_file(12), "col_12_out");
    assert_eq!(VERSION_FILE, "version");
    assert_eq!(segment_index_dir(1, 2, 5, 3), "db_1/tbl_2/idx_5/seg_3");
    assert_eq!(chunk_index_file(7), "chunk_7.idx");
    assert_eq!(fulltext_base_name(0x1f, None), "ft_000000000000001f");
    assert_eq!(
        fulltext_base_name(0x1f, Some(0x2a)),
        "ft_000000000000001f_2a"
    );
    assert_eq!(
        fulltext_files("ft_000000000000001f"),
        [
            "ft_000000000000001f.pos".to_string(),
            "ft_000000000000001f.dic".to_string(),
            "ft_000000000000001f.len".to_string()
        ]
    );
}

#[test]
fn block_roundtrip_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let id = BlockId {
        db_id: 1,
        table_id: 2,
        segment_id: 3,
        block_id: 4,
    };
    // A 4-byte-slot int column with 3 rows (row 1 NULL) and a varchar column
    // whose payload lives in the outline file.
    let ints: Vec<u8> = [7i32, 0, 9].iter().flat_map(|v| v.to_le_bytes()).collect();
    let int_body = ColumnBody::build(8192, 4, &ints, &[true, false, true]).unwrap();
    let varchar = ColumnBody {
        data: {
            // Two 16-byte slots: word0 = length (| prefix), word1 = offset.
            let mut d = Vec::new();
            for (payload, off) in [(b"hello".as_slice(), 0u64), (b"ab".as_slice(), 5u64)] {
                let mut word0 = payload.len() as u64;
                for (i, b) in payload.iter().take(5).enumerate() {
                    word0 |= (*b as u64) << (24 + 8 * i);
                }
                d.extend_from_slice(&word0.to_le_bytes());
                d.extend_from_slice(&off.to_le_bytes());
            }
            d
        },
        null_bitmap: vec![0b0000_0011],
    };
    let columns = vec![
        BlockColumn {
            column_id: 0,
            body: int_body,
            outline: Vec::new(),
        },
        BlockColumn {
            column_id: 1,
            body: varchar,
            outline: b"helloab".to_vec(),
        },
    ];
    let mut version = BlockVersionFile::new(&[(10, 3)], DEFAULT_BLOCK_CAPACITY);
    version.delete(1, 20);

    let dir = write_block(tmp.path(), id, &columns, &version).unwrap();
    // `version` written last, and the outline exists only for the varchar col.
    assert!(dir.join("0.col").exists());
    assert!(dir.join("1.col").exists());
    assert!(dir.join("col_1_out").exists());
    assert!(!dir.join("col_0_out").exists());
    assert!(dir.join(VERSION_FILE).exists());

    let (got_version, got_columns) = read_block(tmp.path(), id).unwrap();
    assert_eq!(got_version, version);
    assert_eq!(got_columns.len(), 2);

    // The int column's body is `[data_region][null_bitmap]`.
    let split = split_body(&got_columns[0].body, 8192, 4);
    assert_eq!(&split.data[..12], &ints[..]);
    // The reference fills every bit of the appended bytes; only row 1's
    // own bit is cleared (`pack_*` tests below cover the same rule).
    assert_eq!(split.null_bitmap[0], 0b1111_1101);
    assert!(got_columns[0].outline.is_empty());

    // The varchar column points into the raw outline file.
    assert_eq!(got_columns[1].outline, b"helloab");
    let w0 = u64::from_le_bytes(got_columns[1].body[0..8].try_into().unwrap());
    let off = u64::from_le_bytes(got_columns[1].body[8..16].try_into().unwrap());
    assert_eq!(w0 & 0x00ff_ffff, 5); // length
    assert_eq!(&w0.to_le_bytes()[3..8], b"hello"); // inlined prefix
    assert_eq!(off, 0); // outline offset of the first row
}

#[test]
fn read_block_rejects_bad_version_file() {
    let tmp = tempfile::tempdir().unwrap();
    let id = BlockId {
        db_id: 0,
        table_id: 0,
        segment_id: 0,
        block_id: 0,
    };
    let dir = write_block(tmp.path(), id, &[], &BlockVersionFile::new(&[], 4)).unwrap();
    std::fs::write(dir.join(VERSION_FILE), b"\x01").unwrap();
    let err = read_block(tmp.path(), id).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn column_layout_widths_match_cpp() {
    assert_eq!(column_layout(0), Some(ColumnLayout::CompactBit)); // Boolean
    assert_eq!(column_layout(3), Some(ColumnLayout::Fixed(4))); // Integer
    assert_eq!(column_layout(4), Some(ColumnLayout::Fixed(8))); // BigInt
    assert_eq!(column_layout(7), Some(ColumnLayout::Fixed(2))); // Float16
    assert_eq!(column_layout(9), Some(ColumnLayout::VarLen(16))); // Varchar
    assert_eq!(column_layout(22), Some(ColumnLayout::VarLen(16))); // Json
    assert_eq!(column_layout(255), None);
}

#[test]
fn pack_fixed_column_lays_values_and_nulls() {
    let a = 7i32.to_le_bytes();
    let c = 9i32.to_le_bytes();
    let (body, outline) = pack_column(3, &[Some(&a), None, Some(&c)], 4).unwrap();
    assert!(outline.is_empty());
    assert_eq!(body.data.len(), 16); // padded to capacity * 4
    assert_eq!(&body.data[0..4], &a);
    assert_eq!(&body.data[4..8], &[0, 0, 0, 0]); // NULL slot is zeroed
    assert_eq!(&body.data[8..12], &c);
    assert_eq!(body.null_bitmap[0], 0b1111_1101);
}

#[test]
fn pack_fixed_column_rejects_wrong_slot_width() {
    // A 2-byte value in a 4-byte slot is a caller bug.
    let bytes = 1i16.to_le_bytes();
    assert!(pack_column(3, &[Some(&bytes)], 4).is_err());
}

#[test]
fn pack_bit_column() {
    let (body, _) = pack_column(0, &[Some(b"true"), Some(b"false"), None, Some(b"1")], 4).unwrap();
    assert_eq!(body.data.len(), 1); // (capacity + 7) / 8
    assert_eq!(body.data[0], 0b0000_1001); // rows 0 and 3 are true
    assert_eq!(body.null_bitmap[0], 0b1111_1011); // row 2 is NULL
}

#[test]
fn pack_varchar_column_inlines_short_and_outlines_long() {
    // ≤ `VARCHAR_INLINE_LENGTH` (13) bytes stay in the slot; a longer payload
    // is appended to the outline and the slot records only its offset.
    let long = b"this string is definitely longer than thirteen bytes";
    let (body, outline) =
        pack_column(9, &[Some(b"hello"), None, Some(b"ab"), Some(long)], 4).unwrap();
    assert_eq!(outline, long); // only the long payload is outlined
    assert_eq!(body.data.len(), 64); // capacity * 16
    let word = |row: usize| -> (u64, u64) {
        let at = row * 16;
        (
            u64::from_le_bytes(body.data[at..at + 8].try_into().unwrap()),
            u64::from_le_bytes(body.data[at + 8..at + 16].try_into().unwrap()),
        )
    };
    // row 0: "hello" inlined (24-bit length | 5 prefix bytes).
    let (w0, off0) = word(0);
    assert_eq!(w0 & 0x00ff_ffff, 5);
    assert_eq!(&w0.to_le_bytes()[3..8], b"hello");
    assert_eq!(off0, 0);
    assert_eq!(word(1), (0, 0)); // NULL slot is all zero
                                 // row 2: "ab" inlined too.
    let (w2, off2) = word(2);
    assert_eq!(w2 & 0x00ff_ffff, 2);
    assert_eq!(&w2.to_le_bytes()[3..5], b"ab");
    assert_eq!(off2, 0);
    // row 3: the long payload sits in the outline at 0. The slot's prefix
    // stays zero, as the reference leaves it.
    let (w3, off3) = word(3);
    assert_eq!(w3 & 0x00ff_ffff, long.len() as u64);
    assert_eq!(&w3.to_le_bytes()[3..8], &[0u8; 5]);
    assert_eq!(off3, 0);
    assert_eq!(body.null_bitmap[0], 0b1111_1101);
}

#[test]
fn pack_column_rejects_unsupported_types() {
    // Arrays need an element count the byte-level API does not have.
    assert!(pack_column(21, &[Some(b"")], 4).is_err());
    assert!(pack_column(13, &[Some(b"")], 4).is_err());
}

#[test]
fn tensor_text_parsing() {
    assert_eq!(
        parse_nested_f64("[[1,2],[3,4]]"),
        vec![vec![1.0, 2.0], vec![3.0, 4.0]]
    );
    // A flat vector is one row.
    assert_eq!(parse_nested_f64("[1,2,3]"), vec![vec![1.0, 2.0, 3.0]]);
    assert!(parse_nested_f64("[]").is_empty());
    assert_eq!(
        parse_tensorarray_f64("[[[1,2],[3,4]],[[5,6]]]"),
        vec![vec![vec![1.0, 2.0], vec![3.0, 4.0]], vec![vec![5.0, 6.0]]]
    );
    assert_eq!(parse_tensorarray_f64("[[[9]]]"), vec![vec![vec![9.0]]]);
}

#[test]
fn tensor_body_pads_to_dimension() {
    let body = pack_tensor_body(
        &[vec![1.0, 2.0], vec![3.0]],
        3,
        6, // Float32
    );
    assert_eq!(body.len(), 24); // 2 vectors * dim 3 * 4 bytes
    let vals: Vec<f32> = body
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    // The short vector is zero-padded to the declared dimension.
    assert_eq!(vals, vec![1.0, 2.0, 0.0, 3.0, 0.0, 0.0]);
}

#[test]
fn varlen_slot_encodings() {
    // `u64 { count : 16; file_offset : 48 }`.
    let slot = varlen_count_offset_slot(3, 40);
    assert_eq!(u64::from_le_bytes(slot), 3 | (40 << 16));
    assert_eq!(slot.len(), 8);
    let max = varlen_count_offset_slot(0xffff, (1u64 << 48) - 1);
    assert_eq!(u64::from_le_bytes(max), u64::MAX);
    // Sparse: i64 nnz + i64 offset.
    let sparse = sparse_slot(5, 1234);
    assert_eq!(i64::from_le_bytes(sparse[..8].try_into().unwrap()), 5);
    assert_eq!(u64::from_le_bytes(sparse[8..].try_into().unwrap()), 1234);
}

#[test]
fn embedding_element_roundtrip() {
    for (code, values) in [
        (1, vec![1.0, 255.0]),    // UInt8
        (3, vec![-5.0, 300.0]),   // Int16
        (4, vec![-5.0, 70000.0]), // Int32
        (6, vec![1.5, -2.25]),    // Float32
        (7, vec![1.5, -2.25]),    // Float64
        (8, vec![1.5, -2.25]),    // Float16
    ] {
        let mut bytes = Vec::new();
        for v in &values {
            push_embedding_element(&mut bytes, code, *v);
        }
        let width = element_width(code);
        assert_eq!(bytes.len(), values.len() * width, "code {code}");
        for (i, v) in values.iter().enumerate() {
            let got = read_embedding_element(&bytes[i * width..(i + 1) * width], code).unwrap();
            // int8/int16/int32 truncate to the element width; f16 rounds.
            let expect = match code {
                1 => v.rem_euclid(256.0),
                3 => (*v as i16) as f64,
                4 => (*v as i32) as f64,
                8 => (*v as f32) as f64,
                _ => *v,
            };
            if code == 8 {
                assert!(
                    (got - expect).abs() < 0.01,
                    "code {code} got {got} want {expect}"
                );
            } else {
                assert_eq!(got, expect, "code {code}");
            }
        }
    }
}

#[cfg(test)]
mod deleted_slots_tests {
    use super::*;

    /// A mapped `version` answers exactly what the owned one does.
    ///
    /// This is the property the whole change rests on: the delete section
    /// stays in the mapping and is read in place, so every slot must come
    /// back identical - and via `stamp`, not `get`, which cannot return a
    /// reference to a mapped slot.
    #[test]
    fn a_mapped_version_answers_like_an_owned_one() {
        let mut version = BlockVersionFile::new(&[(10, 4), (20, 4)], 8);
        version.delete(1, 77);
        version.delete(6, 91);
        let bytes = version.encode();

        let owned = BlockVersionFile::decode(&bytes).unwrap();
        let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> =
            std::sync::Arc::new(bytes.clone());
        let mapped = BlockVersionFile::decode_mapped(&bytes, backing).unwrap();

        assert_eq!(
            owned.created.len(),
            mapped.created.len(),
            "create record count agrees"
        );
        for index in 0..owned.created.len() {
            assert_eq!(
                owned.created.get(index),
                mapped.created.get(index),
                "create record {index} differs"
            );
        }
        assert_eq!(owned.created.last(), mapped.created.last());
        assert_eq!(owned.deleted.len(), mapped.deleted.len());
        assert_eq!(
            mapped.deleted.nonzero_count(),
            2,
            "both tombstones are readable through the mapping"
        );
        for slot in 0..8 {
            assert_eq!(
                owned.deleted.stamp(slot),
                mapped.deleted.stamp(slot),
                "slot {slot} differs"
            );
        }
        // Past the end reads as live through `stamp`, for both forms.
        assert_eq!(owned.deleted.stamp(8), 0);
        assert_eq!(mapped.deleted.stamp(8), 0);
        // Re-encoding a mapped version reproduces the file.
        assert_eq!(mapped.encode(), bytes);
        // And a mapped version allocates nothing: both sections are windows
        // into the mapping. This is what a cached block relies on - its whole
        // charge is mapping, not heap.
        assert_eq!(mapped.heap_bytes(), 0, "a mapped version holds no heap");
        assert!(
            owned.heap_bytes() > mapped.heap_bytes(),
            "the owned form still owns its slots: {} vs {}",
            owned.heap_bytes(),
            mapped.heap_bytes()
        );
    }

    /// A file shorter than its declared capacity is refused, not zero-filled.
    #[test]
    fn a_truncated_delete_section_is_an_error() {
        let version = BlockVersionFile::new(&[(10, 4)], 8);
        let mut bytes = version.encode();
        bytes.truncate(bytes.len() - 8);
        let backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> =
            std::sync::Arc::new(bytes.clone());
        assert!(
            BlockVersionFile::decode_mapped(&bytes, backing).is_err(),
            "a short delete section must not decode"
        );
    }
}

#[cfg(test)]
mod f16_tests {
    use ::common::fp16::f16_bits_to_f32;

    /// Subnormals widen to the right value, and the ordinary cases still hold.
    ///
    /// `0x0001` is the smallest positive subnormal, 2^-24 = 5.9604645e-8; the
    /// old form returned exactly half of that, and the WAL decoder returned 0.
    #[test]
    fn f16_subnormals_widen_correctly() {
        assert_eq!(f16_bits_to_f32(0x0000), 0.0);
        assert_eq!(f16_bits_to_f32(0x8000), -0.0);
        assert!((f16_bits_to_f32(0x0001) - 5.9604645e-8).abs() < 1e-15);
        assert!((f16_bits_to_f32(0x03ff) - 6.097555e-5).abs() < 1e-10);
        // Normals, infinity and NaN.
        assert_eq!(f16_bits_to_f32(0x3c00), 1.0);
        assert_eq!(f16_bits_to_f32(0xc000), -2.0);
        assert!(f16_bits_to_f32(0x7c00).is_infinite());
        assert!(f16_bits_to_f32(0x7c01).is_nan());
    }
}
