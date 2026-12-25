use super::*;
use crate::wal_entry::{WalCmd, WalRowId};
use tokio::fs::OpenOptions;

fn tempdir() -> std::io::Result<tempfile::TempDir> {
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/wal-manager");
    std::fs::create_dir_all(&parent)?;
    tempfile::tempdir_in(parent)
}

fn entry(txn_id: i64, commit_ts: u64) -> WalEntry {
    WalEntry::new(txn_id, commit_ts, vec![])
}

/// Bytes of one entry with `txn_id = 42`, `commit_ts = 7` and two commands
/// (`DELETE_V2` of `db1`/`t1` row `(1, 3)`, then `CHECKPOINT_V2(9)`),
/// transcribed by hand from `wal_entry_impl.cpp:2180-2211`:
///
/// ```text
/// 4b 00 00 00              size = 75 (whole entry)
/// 23 d1 aa 7a              CRC32IEEE with this field zeroed
/// 2a 00 00 00 00 00 00 00  txn_id = 42
/// 07 00 00 00 00 00 00 00  commit_ts = 7
/// 02 00 00 00              cmd_count = 2
/// 19                       WalCommandType::DELETE_V2
/// 03 00 00 00 "db1"        db_name
/// 00 00 00 00              db_id
/// 02 00 00 00 "t1"         table_name
/// 00 00 00 00              table_id
/// 01 00 00 00              one row id
/// 03 00 00 00  01 00 00 00  RowID segment_offset = 3, segment_id = 1
///                          (`row_id.h:36-47`: the union's `u64` value is
///                          written little-endian, so offset comes first)
/// 68                       WalCommandType::CHECKPOINT_V2
/// 09 00 00 00 00 00 00 00  max_commit_ts = 9 (i64)
/// 4b 00 00 00              size = 75 again
/// ```
///
/// The checksum is the literal value `zlib.crc32` (== CRC-32/IEEE) yields
/// for these bytes with the field zeroed, so this also pins the CRC
/// algorithm.
const GOLDEN_ENTRY: [u8; 75] = [
    0x4b, 0x00, 0x00, 0x00, 0x23, 0xd1, 0xaa, 0x7a, 0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x19, 0x03, 0x00, 0x00,
    0x00, 0x64, 0x62, 0x31, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x74, 0x31, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x68, 0x09,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4b, 0x00, 0x00, 0x00,
];

fn golden_entry() -> WalEntry {
    WalEntry::new(
        42,
        7,
        vec![
            WalCmd::Delete {
                db_name: "db1".to_string(),
                db_id: String::new(),
                table_name: "t1".to_string(),
                table_id: String::new(),
                row_ids: vec![WalRowId::new(1, 3)],
            },
            WalCmd::Checkpoint { max_commit_ts: 9 },
        ],
    )
}

#[tokio::test]
async fn rotated_wal_retains_checkpoint_and_active_wal_frontier() {
    let dir = tempdir().unwrap();
    let mut wal = WalManager::open(dir.path().join("wal.log")).await.unwrap();
    let create = WalCmd::CreateDatabase {
        db_name: "db".into(),
        db_id: "1".into(),
        db_comment: String::new(),
    };
    wal.append(&WalEntry::new(1, 2, vec![create.clone()]))
        .await
        .unwrap();

    wal.append(&WalEntry::new(
        2,
        4,
        vec![WalCmd::Checkpoint { max_commit_ts: 3 }],
    ))
    .await
    .unwrap();
    wal.rotate(4).await.unwrap();
    wal.append(&WalEntry::new(3, 6, vec![create]))
        .await
        .unwrap();
    WalManager::sync_handle_to_disk(wal.sync_handle().unwrap())
        .await
        .unwrap();
    assert_eq!(wal.appended_ts(), 6);
    let sealed = WalManager::read_all(dir.path().join("wal.log.4"))
        .await
        .unwrap();
    assert_eq!(sealed.len(), 2);
    assert!(matches!(
        sealed[1].cmds.as_slice(),
        [WalCmd::Checkpoint { max_commit_ts: 3 }]
    ));
    let active = WalManager::read_all(wal.path()).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].commit_ts, 6);
}

/// The writer must produce the reference's bytes, not merely something the
/// Rust reader understands, and the reader must accept those bytes.
#[tokio::test]
async fn writer_emits_the_reference_bytes_and_reader_accepts_them() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    w.append(&golden_entry()).await.unwrap();
    drop(w);

    assert_eq!(std::fs::read(&path).unwrap(), GOLDEN_ENTRY);
    assert_eq!(
        WalManager::read_all(&path).await.unwrap(),
        vec![golden_entry()]
    );
}

/// Check 3 (`wal_entry_impl.cpp:2239`): a payload byte that does not match
/// the checksum makes `ReadAdv` reject the entry, so replay stops there.
#[tokio::test]
async fn a_corrupt_byte_fails_the_checksum() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut bytes = GOLDEN_ENTRY.to_vec();
    bytes[33] ^= 0xFF; // inside the `db1` string
    std::fs::write(&path, &bytes).unwrap();
    assert!(WalManager::read_all(&path).await.unwrap().is_empty());
}

/// Damage in the **middle** of a log is an error, not a shorter log.
///
/// A torn tail is normal: nothing follows it, so the decoded prefix is the
/// whole log. A record that fails to decode while **more log follows it** is
/// a different thing - the commits behind it are lost if the reader calls
/// the prefix "everything" - so `read_all` must report it.
#[tokio::test]
async fn a_corrupt_record_in_the_middle_is_reported() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let second = entry(43, 8);
    let mut bytes = GOLDEN_ENTRY.to_vec();
    second.write_adv(&mut bytes);
    let beyond = bytes.len() - GOLDEN_ENTRY.len();
    // Damage the first record's payload, leaving the second intact.
    bytes[33] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();
    let err = WalManager::read_all(&path).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("offset 0"),
        "error should name the offset: {msg}"
    );
    assert!(
        msg.contains(&format!("{beyond} byte(s) of log lie beyond it")),
        "error should say how much log the damage hides: {msg}"
    );
}

/// An impossible size in a header is damage when a record follows it.
///
/// A negative size, or one smaller than the header itself, describes no
/// record at all; treating it as a tail ended the walk `Ok` and dropped the
/// intact records behind it. Size `0` stays a tail: that is a zero-filled
/// page, not a record to lose.
#[tokio::test]
async fn an_impossible_size_with_bytes_behind_it_is_damage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut bytes = Vec::new();
    for bad in [-1i32, 1, 23] {
        bytes.clear();
        bytes.extend_from_slice(&bad.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 20]); // rest of a 24-byte header
        bytes.extend_from_slice(&GOLDEN_ENTRY); // an intact record behind it
        std::fs::write(&path, &bytes).unwrap();
        let err = match WalManager::read_all(&path).await {
            Ok(entries) => panic!("size {bad} should be damage, got {} entries", entries.len()),
            Err(err) => err,
        };
        assert!(err.to_string().contains("corrupt at offset 0"), "{err}");
    }
    // `0` is the zero-filled tail a crash can leave: recoverable.
    bytes.clear();
    bytes.extend_from_slice(&0i32.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 20]);
    std::fs::write(&path, &bytes).unwrap();
    assert!(WalManager::read_all(&path).await.unwrap().is_empty());
}

/// Opening a WAL that ends in a torn record cuts it back, so the next
/// append cannot turn the tear into mid-log damage.
///
/// Appends go to the end of the file. Leaving the torn bytes there put the
/// next commit behind a record whose declared end matches nothing, and the
/// following recovery reported corruption instead of opening.
#[tokio::test]
async fn opening_repairs_a_torn_tail_before_appending() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut bytes = GOLDEN_ENTRY.to_vec();
    // A record whose declared size reaches past the end of the file.
    bytes.extend_from_slice(&200i32.to_le_bytes());
    bytes.extend_from_slice(&[0x11u8; 40]);
    std::fs::write(&path, &bytes).unwrap();

    let mut wal = WalManager::open(&path).await.unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap().len(),
        GOLDEN_ENTRY.len(),
        "the torn tail must be cut before the first append"
    );
    // The next commit lands right after the last whole record, and the file
    // decodes cleanly - no mid-log damage.
    wal.append(&entry(43, 8)).await.unwrap();
    drop(wal);
    let records = WalManager::read_all(&path).await.unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].commit_ts, 8);
}

/// A record's own bytes inside a row payload do not change the verdict.
///
/// An `AppendV2` carries opaque column data, so a table can legitimately
/// store the exact image of a whole `WalEntry` (as a `UInt8` embedding, for
/// one) - checksum included, since the CRC is over the frame. A reader that
/// scanned the payload for "the next frame" would find that image and call
/// this torn tail mid-log damage, refusing a directory the reference
/// recovers. The verdict comes from the header: the declared size reaches
/// past the end of the file, so nothing lies beyond the break.
#[tokio::test]
async fn an_embedded_frame_does_not_change_the_verdict() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    // An outer record whose payload holds the golden entry's bytes and then
    // a partial fill; the crash cut it before the declared size.
    let mut bytes: Vec<u8> = Vec::new();
    bytes.extend_from_slice(&200i32.to_le_bytes()); // declared size, more than follows
    bytes.extend_from_slice(&0u32.to_le_bytes()); // checksum
    bytes.extend_from_slice(&7i64.to_le_bytes()); // txn id
    bytes.extend_from_slice(&9u64.to_le_bytes()); // commit ts
    bytes.extend_from_slice(&1i32.to_le_bytes()); // one command
    bytes.push(24); // APPEND_V2
    bytes.extend_from_slice(&GOLDEN_ENTRY); // the "row data"
    bytes.extend_from_slice(&[0xA5u8; 40]); // the rest of that row data
    std::fs::write(&path, &bytes).unwrap();
    assert!(
        WalManager::read_all(&path).await.unwrap().is_empty(),
        "a complete frame inside a payload must not be mistaken for a boundary"
    );
}

/// The same bytes with the damage in the **last** record still decode to
/// the intact prefix: that is a torn tail, not corruption.
#[tokio::test]
async fn a_corrupt_last_record_keeps_the_prefix() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut bytes = GOLDEN_ENTRY.to_vec();
    entry(43, 8).write_adv(&mut bytes);
    let tail = bytes.len();
    // Inside the second record's `txn_id`: the CRC covers it, and no frame
    // follows, so this is a torn tail.
    bytes[tail - 20] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        WalManager::read_all(&path).await.unwrap(),
        vec![golden_entry()]
    );
}

/// Check 2 (`wal_entry_impl.cpp:2233`): the trailing `i32` must repeat the
/// leading size.
#[tokio::test]
async fn a_mismatched_trailing_size_is_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut bytes = GOLDEN_ENTRY.to_vec();
    let wrong = 74i32;
    bytes[71..75].copy_from_slice(&wrong.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    assert!(WalManager::read_all(&path).await.unwrap().is_empty());
}

/// Check 1 (`wal_entry_impl.cpp:2229`): the leading size may not exceed the
/// bytes handed to `ReadAdv` — a torn tail is not an entry.
#[tokio::test]
async fn a_truncated_entry_is_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    std::fs::write(&path, &GOLDEN_ENTRY[..71]).unwrap();
    assert!(WalManager::read_all(&path).await.unwrap().is_empty());
}

#[tokio::test]
async fn rotation_seals_the_active_log() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    w.append(&entry(1, 1)).await.unwrap();
    w.rotate(1).await.unwrap();
    w.append(&entry(2, 2)).await.unwrap();
    assert!(dir.path().join("wal.log.1").exists());
    assert_eq!(WalManager::read_all(&path).await.unwrap().len(), 1);
    assert_eq!(
        WalManager::read_all(dir.path().join("wal.log.1"))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn recovered_size_rotation_and_poisoned_sync() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    w.append(&entry(1, 6)).await.unwrap();
    w.append(&entry(2, 4)).await.unwrap();
    drop(w);
    let mut w = WalManager::open(&path).await.unwrap();
    assert!(!w.rotate_for_checkpoint().await.unwrap());
    assert!(w.rotate_if_large(1).await.unwrap());
    assert!(dir.path().join("wal.log.6").exists());
    w.rotate_poisoned = true;
    assert!(w.sync().await.is_err());
}

#[tokio::test]
async fn rotation_refuses_to_overwrite_an_existing_seal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    w.append(&entry(1, 1)).await.unwrap();
    assert!(w.rotate(1).await.unwrap(), "first seal must advance");
    assert!(
        !w.rotate(1).await.unwrap(),
        "a second rotation at the same seal timestamp must be skipped"
    );
    let sealed = dir.path().join("wal.log.2");
    std::fs::write(&sealed, b"keep-me").unwrap();
    w.append(&entry(2, 1)).await.unwrap();
    let error = w.rotate(2).await.unwrap_err();
    assert!(
        error.to_string().contains("already exists"),
        "unexpected error: {error}"
    );
    assert_eq!(std::fs::read(&sealed).unwrap(), b"keep-me");
    assert!(!w.rotate(1).await.unwrap());
    assert_eq!(std::fs::read(&sealed).unwrap(), b"keep-me");
}

#[tokio::test]
async fn streaming_truncate_keeps_only_newer_records() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    for ts in 1..=10u64 {
        w.append(&entry(ts as i64, ts)).await.unwrap();
    }
    assert_eq!(w.truncate_up_to_streaming(6).await.unwrap(), 4);
    let recs = WalManager::read_all(&path).await.unwrap();
    assert_eq!(
        recs.iter().map(|r| r.commit_ts).collect::<Vec<_>>(),
        vec![7, 8, 9, 10]
    );
    // the append handle points at the rewritten file
    w.append(&entry(11, 11)).await.unwrap();
    assert_eq!(WalManager::read_all(&path).await.unwrap().len(), 5);
}

#[tokio::test]
async fn a_rejected_append_preserves_the_next_frame_boundary() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut wal = WalManager::open(&path).await.unwrap();
    wal.append(&WalEntry::new(1, 10, vec![])).await.unwrap();
    let length = wal.file_size;
    let writable = std::mem::replace(&mut wal.file, Arc::new(std::fs::File::open(&path).unwrap()));
    assert!(wal.append(&WalEntry::new(2, 20, vec![])).await.is_err());
    assert_eq!(wal.file_size, length);

    wal.file = writable;
    assert_eq!(
        wal.append(&WalEntry::new(3, 30, vec![])).await.unwrap(),
        length
    );
    let frames = WalManager::read_all(&path).await.unwrap();
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.commit_ts)
            .collect::<Vec<_>>(),
        [10, 30]
    );
}

#[tokio::test]
async fn append_and_read_roundtrip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    w.append(&WalEntry::new(1, 10, vec![])).await.unwrap();
    w.append(&WalEntry::new(
        2,
        20,
        vec![WalCmd::Checkpoint { max_commit_ts: 9 }],
    ))
    .await
    .unwrap();

    let recs = WalManager::read_all(&path).await.unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0], WalEntry::new(1, 10, vec![]));
    assert_eq!(
        recs[1],
        WalEntry::new(2, 20, vec![WalCmd::Checkpoint { max_commit_ts: 9 }])
    );
}

#[tokio::test]
async fn torn_tail_is_ignored() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    {
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&entry(1, 10)).await.unwrap();
    }
    // simulate a crash mid-append: a header claiming more bytes than exist
    {
        let mut f = OpenOptions::new().append(true).open(&path).await.unwrap();
        f.write_all(&4096i32.to_le_bytes()).await.unwrap();
        f.write_all(&0u32.to_le_bytes()).await.unwrap();
        f.write_all(&0u64.to_le_bytes()).await.unwrap();
        f.write_all(&0u64.to_le_bytes()).await.unwrap();
        f.sync_data().await.unwrap();
    }
    let recs = WalManager::read_all(&path).await.unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].txn_id, 1);
}

#[tokio::test]
async fn replay_since_filters_by_commit_ts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    for i in 1..=5u64 {
        w.append(&entry(i as i64, i)).await.unwrap();
    }
    drop(w);
    let mut seen = vec![];
    let n = WalManager::replay_since(&path, 3, |r| {
        seen.push(r.txn_id);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(n, 2);
    assert_eq!(seen, vec![4, 5]);
}

#[tokio::test]
async fn truncate_keeps_tail() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut w = WalManager::open(&path).await.unwrap();
    for i in 1..=5u64 {
        w.append(&entry(i as i64, i)).await.unwrap();
    }
    drop(w);
    let kept = WalManager::truncate_up_to_ts(&path, 3).await.unwrap();
    assert_eq!(kept, 2);
    let recs = WalManager::read_all(&path).await.unwrap();
    assert_eq!(
        recs.iter().map(|r| r.txn_id).collect::<Vec<_>>(),
        vec![4, 5]
    );
}
