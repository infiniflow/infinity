use super::*;

#[test]
fn level_ordering_matches_spdlog() {
    assert!(Level::Trace < Level::Debug);
    assert!(Level::Debug < Level::Info);
    assert!(Level::Info < Level::Warning);
    assert!(Level::Warning < Level::Error);
    assert!(Level::Error < Level::Critical);
    assert_eq!(Level::Warning.as_str(), "warning");
}

/// A non-finite float has no JSON spelling and must not break the record.
///
/// `f64::NAN` formats as `NaN` and the infinities as `inf`/`-inf`; a JSON
/// parser rejects all three, so one such field used to make the whole log
/// line unreadable.
#[test]
fn a_nonfinite_float_field_is_null() {
    assert_eq!(f64::NAN.into_field_value().text, "null");
    assert_eq!(f64::INFINITY.into_field_value().text, "null");
    assert_eq!(f32::NEG_INFINITY.into_field_value().text, "null");
    // A finite value keeps its digits.
    assert_eq!(1.5f64.into_field_value().text, "1.5");
}

/// A filtered record must not evaluate its arguments.
///
/// Rust evaluates a call's arguments before entering the callee, so a macro
/// that just forwards to `emit_with` still runs `format_args!` and every
/// `from_value` - which allocates for a string - at a level that will
/// discard the record. The engine logs several such calls per seal, on the
/// write path. The macro checks `enabled` first instead.
#[test]
fn a_filtered_record_does_not_build_its_fields() {
    // Default level is `Info`, so a debug record is filtered.
    assert!(!enabled(Level::Debug));
    let built = std::cell::Cell::new(0);
    let value = || {
        built.set(built.get() + 1);
        FieldValue::string("never rendered")
    };
    log_debug!("filtered"; field = value());
    assert_eq!(
        built.get(),
        0,
        "the field was converted for a dropped record"
    );
    log_at!(Level::Debug, "filtered {}", value().text);
    // A level that passes still builds everything.
    log_at!(Level::Critical, "kept"; field = value());
    assert_eq!(built.get(), 1);
}

/// A rotation that cannot move the live file must not truncate it.
///
/// `rotate` renames `infinity.log` to `infinity.1.log` and then creates the
/// live file anew - which truncates. Ignoring a failed rename therefore
/// deleted the very records the rotation was moving aside.
#[test]
fn a_failed_live_rename_keeps_the_log() {
    let dir = std::env::temp_dir().join(format!("inflog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("infinity.log");
    std::fs::write(&path, b"the only record\n").unwrap();
    // `infinity.1.log` exists as a **directory**, so the rename fails.
    std::fs::create_dir(dir.join("infinity.1.log")).unwrap();

    let settings = FileSettings {
        path: path.clone(),
        max_size: 1024,
        // One slot: `infinity.1.log` is the final target, so the loop never
        // moves it aside and the rename below is the one that must fail.
        rotate_count: 1,
    };
    let mut writer = RotatingFile::open(&settings).unwrap();
    assert!(writer.size > 0, "the existing record was measured");
    // Past the limit, so this write rotates first.
    let err = writer.write_record(&vec![b'x'; 2048]);
    assert!(
        err.is_err(),
        "the rotation should have reported the failure"
    );
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(
        kept.contains("the only record"),
        "the live log was truncated: {kept:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rotated_names_follow_spdlog() {
    let path = Path::new("/var/log/infinity.log");
    assert_eq!(
        rotated_name(path, 0),
        PathBuf::from("/var/log/infinity.log")
    );
    assert_eq!(
        rotated_name(path, 1),
        PathBuf::from("/var/log/infinity.1.log")
    );
    assert_eq!(
        rotated_name(path, 7),
        PathBuf::from("/var/log/infinity.7.log")
    );
}

#[test]
fn rotated_names_without_extension() {
    assert_eq!(
        rotated_name(Path::new("/tmp/log"), 2),
        PathBuf::from("/tmp/log.2")
    );
}

#[test]
fn json_escapes_the_bytes_rfc8259_requires() {
    let mut out = Vec::new();
    push_json_string(&mut out, "a\"b\\c\nd\te\u{1}");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\"a\\\"b\\\\c\\nd\\te\\u0001\""
    );
}

/// Rotation is the one behaviour a wrong implementation shows up in only
/// under size, so it is exercised directly: three files, each forced to roll
/// twice.
#[test]
fn rotation_walks_the_numbered_names_and_drops_the_oldest() {
    let dir = std::env::temp_dir().join(format!("infinity-log-rot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("infinity.log");
    let mut file = RotatingFile::open(&FileSettings {
        path: path.clone(),
        max_size: 20,
        rotate_count: 2,
    })
    .unwrap();

    // Each record is 10 bytes; a third would exceed 20 and roll.
    for index in 0..6 {
        file.write_record(
            format!(
                "record-{index:03}
"
            )
            .as_bytes(),
        )
        .unwrap();
    }
    file.flush().unwrap();

    assert!(path.exists(), "the live file is always there");
    assert!(dir.join("infinity.1.log").exists(), "one rotation happened");
    assert!(
        dir.join("infinity.2.log").exists(),
        "two rotations happened"
    );
    assert!(
        !dir.join("infinity.3.log").exists(),
        "rotate_count=2 keeps two, not three"
    );
    // Six 11-byte records against a 20-byte cap roll before records 1..5,
    // i.e. five rotations. With two kept, the live file holds the newest,
    // `.1` the one before it, and `.2` the one before that - and the first
    // two records have aged out, which is what "kept" means.
    let live = std::fs::read_to_string(&path).unwrap();
    assert!(live.contains("record-005"), "{live}");
    let one = std::fs::read_to_string(dir.join("infinity.1.log")).unwrap();
    assert!(one.contains("record-004"), "{one}");
    let two = std::fs::read_to_string(dir.join("infinity.2.log")).unwrap();
    assert!(two.contains("record-003"), "{two}");
    assert!(
        !two.contains("record-000"),
        "the oldest record is dropped, not shifted forever: {two}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `rotate_count = 0` truncates in place rather than keeping history.
#[test]
fn rotation_with_no_history_truncates() {
    let dir = std::env::temp_dir().join(format!("infinity-log-rot0-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("infinity.log");
    let mut file = RotatingFile::open(&FileSettings {
        path: path.clone(),
        max_size: 12,
        rotate_count: 0,
    })
    .unwrap();
    for index in 0..4 {
        file.write_record(format!("record-{index:03}\n").as_bytes())
            .unwrap();
    }
    file.flush().unwrap();
    assert!(!dir.join("infinity.1.log").exists());
    let live = std::fs::read_to_string(&path).unwrap();
    assert!(live.contains("record-003"), "{live}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_render_is_one_object_with_nested_fields() {
    let mut out = Vec::new();
    let stamp = Timestamp(chrono::Local::now());
    render_json(
        &mut out,
        &stamp,
        42,
        None,
        Level::Warning,
        "executor::reclaim",
        format_args!("unsealed {}", 476),
        &[("tables", from_value(16u64))],
    );
    let line = String::from_utf8(out).unwrap();
    assert!(line.starts_with('{') && line.ends_with('}'), "{line}");
    assert!(line.contains("\"level\":\"warning\""), "{line}");
    assert!(line.contains("\"msg\":\"unsealed 476\""), "{line}");
    assert!(line.contains("\"fields\":{\"tables\":16}"), "{line}");
    // No task key when there is no task: an absent field, not a null one.
    assert!(!line.contains("\"task\""), "{line}");
}
