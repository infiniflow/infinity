use super::*;

fn member(id: u64, dims: usize) -> Member {
    Member {
        id,
        code: Code {
            norm: id as f32 + 0.5,
            raw_norm: id as f32 * 2.0,
            sum: id as f32 * 3.0,
            error: id as f32 * 0.25,
            bits: vec![id as u8; quantize::code_bytes(dims)],
        },
    }
}

#[test]
fn a_region_survives_a_round_trip() {
    let dir = std::env::temp_dir().join(format!("spool_rt_{}", std::process::id()));
    let path = dir.join("a.spool");
    std::fs::create_dir_all(&dir).unwrap();
    let mut spool = Spool::create(&path, 64).unwrap();
    let rows: Vec<Member> = (0..17).map(|i| member(i, 64)).collect();
    spool.append(7, &rows).unwrap();
    spool.append(8, &rows[..3]).unwrap();

    assert_eq!(spool.count(7), Some(17));
    let back = spool.read(7).unwrap();
    assert_eq!(back.len(), 17);
    for (i, m) in back.iter().enumerate() {
        assert_eq!(m.id, i as u64);
        assert_eq!(m.code.norm, i as f32 + 0.5);
        assert_eq!(m.code.error, i as f32 * 0.25);
        assert_eq!(m.code.bits, vec![i as u8; 8]);
    }

    // Streaming copy must produce the same bytes as the structured read.
    let mut streamed = Vec::new();
    let mut push = |bytes: &[u8]| {
        streamed.extend_from_slice(bytes);
        Ok(())
    };
    let count = spool.copy_into(7, &mut push).unwrap();
    assert_eq!(count, 17);
    assert_eq!(streamed.len(), 17 * slot_bytes(64));

    spool.release(8);
    assert_eq!(spool.count(8), None);
    assert!(spool.read(8).unwrap().is_empty());
    spool.discard();
    assert!(!path.exists());
}
