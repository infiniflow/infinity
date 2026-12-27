//! Ports of `ConfigTest` (`src/unit_test/main/config_ut.cpp`).

use super::*;

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../test/data/config")
        .join(name)
}

/// C++: `ConfigTest.test1`.
#[test]
fn defaults() {
    let mut config = Config::default();
    config.init(None).unwrap();
    assert_eq!(config.version(), "0.7.5");
    assert_eq!(config.time_zone(), "UTC");
    assert_eq!(config.time_zone_bias(), 8);
    assert_eq!(
        config.cpu_limit(),
        std::thread::available_parallelism().unwrap().get() as u32
    );
    assert_eq!(config.server_address(), "0.0.0.0");
    assert_eq!(config.postgres_port(), 5432);
    assert_eq!(config.http_port(), 23820);
    assert_eq!(config.client_port(), 23817);
    assert_eq!(config.peer_retry_delay(), 1000);
    assert_eq!(config.peer_retry_count(), 2);
    assert_eq!(config.peer_connect_timeout(), 2000);
    assert_eq!(config.peer_recv_timeout(), 0);
    assert_eq!(config.peer_send_timeout(), 0);
    assert_eq!(config.log_file_name(), "infinity.log");
    assert_eq!(config.log_dir(), "/var/infinity/log");
    assert_eq!(config.log_file_path(), "/var/infinity/log/infinity.log");
    assert!(!config.log_to_stdout());
    assert_eq!(config.log_file_max_size(), 100 * 1024 * 1024);
    assert_eq!(config.log_file_rotate_count(), 8);
    assert_eq!(config.log_level(), LogLevel::Info);
    assert_eq!(config.data_dir(), "/var/infinity/data");
    assert_eq!(config.wal_dir(), "/var/infinity/wal");
    assert_eq!(config.storage_type(), StorageType::Local);
    assert_eq!(config.lru_num(), 7);
    assert_eq!(config.temp_dir(), "/var/infinity/tmp");
    assert_eq!(config.checkpoint_interval(), 20);
    assert_eq!(config.optimize_interval, 30);
    assert_eq!(config.cleanup_interval(), 60);
    assert_eq!(config.compact_interval(), 10);
    assert_eq!(config.result_cache(), "off");
    assert_eq!(config.cache_result_num(), 10000);
}

/// The reference's BufferManager budget keeps its meaning: the port has no
/// BufferManager, but the same number bounds the decoded HNSW chunks and
/// the block map, so the parsed value has to survive into the engine
/// instead of being dropped.
#[test]
fn buffer_manager_size_is_carried() {
    let mut config = Config::default();
    config
        .apply_toml("[buffer]\nbuffer_manager_size = \"3GB\"\n")
        .unwrap();
    assert_eq!(config.buffer_manager_size(), 3 * 1024 * 1024 * 1024);
    assert_eq!(config.lru_num(), 7);
}

/// A bare value is seconds, and `0` really does disable the interval.
///
/// `compact_interval = 0` (no suffix) used to be rejected by
/// `parse_time_info`, the loader then reported the line as an *unknown*
/// entry, and the 120 s default applied - an operator who wrote "0" to turn
/// compaction off got compaction every two minutes.
#[test]
fn a_bare_interval_is_seconds_and_zero_disables() {
    assert_eq!(parse_time_info("0").unwrap(), 0);
    assert_eq!(parse_time_info("30").unwrap(), 30);
    assert_eq!(parse_time_info("30s").unwrap(), 30);
    assert_eq!(parse_time_info("2m").unwrap(), 120);
    assert_eq!(parse_time_info("1h").unwrap(), 3600);
    assert_eq!(parse_time_info(" 45 ").unwrap(), 45);
    // Anything that is not a number is still an error, so a typo does not
    // silently become "off".
    assert!(parse_time_info("").is_err());
    assert!(parse_time_info("s").is_err());
    assert!(parse_time_info("abc").is_err());
    assert!(parse_time_info("1.5m").is_err());
    assert_eq!(
        parse_time_info("9223372036854775807s").unwrap(),
        i64::MAX as u64
    );
    assert!(parse_time_info("9223372036854775808s").is_err());
    assert!(parse_time_info("153722867280912931m").is_err());

    let mut config = Config::default();
    config
        .apply_toml("[storage]\ncompact_interval = 0\n")
        .unwrap();
    assert_eq!(config.compact_interval(), 0);
    assert!(
        config.warnings.is_empty(),
        "a bare 0 is a known value, not an unknown entry: {:?}",
        config.warnings
    );
}

#[test]
fn buffer_size_uses_nine_tenths_of_the_effective_memory() {
    assert_eq!(buffer_size_for_memory(Some(101), None), 90);
    assert_eq!(buffer_size_for_memory(Some(100), Some(60)), 54);
    assert_eq!(buffer_size_for_memory(Some(60), Some(100)), 54);
    assert_eq!(buffer_size_for_memory(None, Some(60)), 54);
}

/// An empty filename must not leave the logger with **no sink**.
///
/// `log_filename = ""` is how the reference says "console only", but
/// `log_to_stdout` defaults to `false` (the value for a file sink). Taking
/// the two at face value yields neither a file nor a console, and the
/// logger drops every record - including the startup diagnostics.
#[test]
fn an_empty_log_filename_still_logs_to_the_console() {
    let config = Config {
        log_filename: String::new(),
        ..Config::default()
    };
    assert!(!config.log_to_stdout(), "the default is still file-only");
    let settings = config.log_settings();
    assert!(settings.file.is_none(), "no file sink for an empty name");
    assert!(settings.to_console, "console-only needs the console sink");

    // A configured filename keeps the documented file-only behaviour.
    let config = Config {
        log_filename: "infinity.log".to_string(),
        ..Config::default()
    };
    let settings = config.log_settings();
    assert!(settings.file.is_some());
    assert!(
        !settings.to_console,
        "a file sink does not silently add a console sink"
    );
}

/// C++: `ConfigTest.test2`.
#[test]
fn full_config_file() {
    let mut config = Config::default();
    config.init(Some(&fixture("infinity_conf.toml"))).unwrap();
    assert_eq!(config.version(), "0.7.5");
    assert_eq!(config.time_zone(), "UTC");
    assert_eq!(config.time_zone_bias(), -8);
    assert_eq!(config.cpu_limit(), 2);
    assert_eq!(config.server_address(), "127.0.0.1");
    assert_eq!(config.postgres_port(), 25432);
    assert_eq!(config.http_port(), 24821);
    assert_eq!(config.client_port(), 24817);
    assert_eq!(config.peer_retry_delay(), 1000);
    assert_eq!(config.peer_retry_count(), 2);
    assert_eq!(config.peer_connect_timeout(), 2000);
    assert_eq!(config.peer_recv_timeout(), 2000);
    assert_eq!(config.peer_send_timeout(), 2000);
    assert!(!config.log_to_stdout());
    assert_eq!(config.log_file_max_size(), 2 * 1024 * 1024 * 1024);
    assert_eq!(config.log_file_rotate_count(), 3);
    assert_eq!(config.log_level(), LogLevel::Trace);
    assert_eq!(config.object_storage_url(), "0.0.0.0:9000");
    assert_eq!(config.object_storage_bucket(), "infinity");
    assert_eq!(config.object_storage_access_key(), "minioadmin");
    assert_eq!(config.object_storage_secret_key(), "minioadmin");
    assert!(!config.object_storage_https());
    assert_eq!(config.lru_num(), 8);
    assert_eq!(config.result_cache(), "off");
}

/// `[storage] flush_dumps_mem_index` is off by default and comes back as a
/// bool, so the server reads it from `Config` rather than re-parsing text.
#[test]
fn flush_dumps_mem_index_is_a_config_bool() {
    assert!(!Config::default().flush_dumps_mem_index());
    let mut on = Config::default();
    on.apply_text("[storage]\nflush_dumps_mem_index = true\n")
        .unwrap();
    assert!(on.flush_dumps_mem_index());
}

#[test]
fn negative_mem_index_capacity_keeps_the_configured_capacity() {
    let mut config = Config::default();
    config
        .apply_text("[storage]\nmem_index_capacity = -1\n")
        .unwrap();
    assert_eq!(config.mem_index_capacity(), 65_536);
    assert!(config
        .warnings()
        .iter()
        .any(|w| w.contains("mem_index_capacity")));

    config
        .apply_text("[storage]\nmem_index_capacity = 0\n")
        .unwrap();
    assert_eq!(config.mem_index_capacity(), 0);
}

/// C++: `ConfigTest.TestWrongParamNames`.
#[test]
fn wrong_parameter_names() {
    // Every key in that fixture is a misspelling (`versi0n`, `time_z0ne`,
    // ...). They are skipped with a warning each and the defaults stand:
    // refusing the file would mean an operator cannot start a server
    // because a config carries one knob this build dropped.
    let mut config = Config::default();
    config
        .init(Some(&fixture("test_conf_invalid_param.toml")))
        .expect("a misspelled key is a warning, not a failure");
    assert_eq!(config.version(), "0.7.5", "the default stands");
    assert!(
        !config.warnings().is_empty(),
        "each ignored key has to be reported"
    );
    for warning in config.warnings() {
        // A misspelled section and a misspelled key are both "unknown",
        // and both have to say so.
        assert!(
            warning.contains("unknown config"),
            "the warning names the reason: {warning}"
        );
    }
}

/// C++: `ConfigTest.TestConfInvalidValues`.
///
/// Each fixture carries one knob with a value it cannot take. The loader
/// reports it and keeps the default; the file still loads. This differs
/// from the reference, which refuses the file - the port's rule is that a
/// single bad line must not stop a server from starting, so the operator
/// sees the warning and the engine runs on what it understood.
#[test]
fn invalid_values() {
    for name in [
        "test_conf_invalid_version.toml",
        "test_conf_invalid_timezone.toml",
        "test_conf_invalid_server_address.toml",
        "test_conf_invalid_bytesize.toml",
        "test_conf_invalid_log_level.toml",
        "test_conf_invalid_timeinfo.toml",
    ] {
        let mut config = Config::default();
        let result = config.init(Some(&fixture(name)));
        assert!(
            result.is_ok(),
            "{name}: an unusable value is skipped, not fatal"
        );
        assert!(
            !config.warnings().is_empty(),
            "{name}: the skipped value has to be reported"
        );
    }
}

/// C++: `ConfigTest.TestOutofRangeValues`.
///
/// Same policy as `invalid_values`: the offending entry is skipped with a
/// warning and the default stays, so one out-of-range number does not keep
/// the server from starting.
#[test]
fn out_of_range_values() {
    for name in [
        "test_conf_out_of_bound_bytesize.toml",
        "test_conf_out_of_bound_number.toml",
        "test_conf_out_of_bound_timeinfo.toml",
        "test_conf_out_of_bound_timezone.toml",
        "test_conf_out_of_bound_walflush.toml",
    ] {
        let mut config = Config::default();
        let result = config.init(Some(&fixture(name)));
        assert!(
            result.is_ok(),
            "{name}: an out-of-range value is skipped, not fatal"
        );
        assert!(
            !config.warnings().is_empty(),
            "{name}: the skipped value has to be reported"
        );
    }
}

/// C++: `ConfigTest.TestValidValues`.
#[test]
fn valid_values() {
    let mut config = Config::default();
    config
        .init(Some(&fixture("test_conf_valid_value.toml")))
        .unwrap();
    assert_eq!(config.version(), "0.7.5");
    assert_eq!(config.time_zone(), "UTC");
    assert_eq!(config.time_zone_bias(), -8);
    assert_eq!(config.cpu_limit(), 2);
    assert_eq!(config.server_address(), "0.0.0.0");
    assert_eq!(config.postgres_port(), 5432);
    assert_eq!(config.http_port(), 23820);
    assert_eq!(config.client_port(), 23817);
    assert_eq!(config.connection_pool_size(), 128);
    assert_eq!(config.peer_retry_delay(), 100);
    assert_eq!(config.peer_retry_count(), 1);
    assert_eq!(config.peer_connect_timeout(), 200);
    assert_eq!(config.peer_recv_timeout(), 200);
    assert_eq!(config.peer_send_timeout(), 200);
    assert_eq!(config.log_file_max_size(), 1024 * 1024 * 1024);
    assert_eq!(config.log_file_rotate_count(), 10);
    assert_eq!(config.log_level(), LogLevel::Info);
    assert_eq!(config.optimize_index_interval(), 10);
    assert_eq!(config.cleanup_interval(), 60);
    assert_eq!(config.compact_interval(), 120);
    assert_eq!(config.mem_index_capacity(), 1048576);
    assert_eq!(config.snapshot_dir(), "/var/infinity/snapshot");
    assert_eq!(config.lru_num(), 7);
    assert_eq!(config.checkpoint_interval(), 86400);
    assert_eq!(config.wal_compact_threshold(), 1024 * 1024 * 1024);
    assert_eq!(config.resource_path(), "/usr/share/infinity/resource");
    assert_eq!(config.persistence_dir(), "/var/infinity/persistence");
}

/// Every ignored setting is reported on **one** line, with a count.
///
/// A config written against another release can have many, and a startup
/// log is skimmed: four separate `warning:` lines read as four unrelated
/// failures, while one line says "this file was not fully understood" and
/// still carries every reason.
#[test]
fn ignored_settings_are_reported_on_one_line() {
    let text = r#"
[general]
version = "3.0.0"
[unknown_section]
foo = "bar"
[log]
typo_key = "x"
[wal]
wal_flush = "bogus_mode"
"#;
    let mut config = Config::default();
    config.apply_text(text).expect("a bad entry is a warning");

    // Four problems: the section, the unknown key, the bad wal_flush value
    // and the version mismatch.
    assert_eq!(config.warnings().len(), 4, "{:?}", config.warnings());
    let line = config.warnings_line().expect("there were warnings");
    assert!(!line.contains('\n'), "the report is one line: {line:?}");
    assert!(
        line.starts_with("4 config setting(s) ignored: "),
        "the count leads: {line}"
    );
    for reason in [
        "unknown config section",
        "unknown config entry",
        "invalid value",
        "version",
    ] {
        assert!(line.contains(reason), "{reason} is missing from {line}");
    }

    // A clean load has nothing to report.
    let mut clean = Config::default();
    clean.apply_text("[log]\nlog_level = \"info\"\n").unwrap();
    assert_eq!(clean.warnings_line(), None);
}

/// The text `configure_server` hands to `Config::apply_text`.
#[test]
fn the_served_config_text_resolves() {
    let text = r#"
[log]
log_level = "debug"
[storage]
cleanup_interval = "30s"
catalog_dir = "/tmp/x/mycatalog"
[wal]
checkpoint_interval = "86400s"
[buffer]
result_cache = "on"
cache_result_capacity = 4096
[wal]
wal_flush = "only_write"
"#;
    // Split by section so a failure names the section that broke.
    for (name, chunk) in [
            ("log", "[log]\nlog_level = \"debug\"\n"),
            (
                "storage",
                "[storage]\ncleanup_interval = \"30s\"\ncatalog_dir = \"/tmp/x/mycatalog\"\n[wal]\ncheckpoint_interval = \"86400s\"\n",
            ),
            (
                "buffer",
                "[buffer]\nresult_cache = \"on\"\ncache_result_capacity = 4096\n",
            ),
            ("wal_flush", "[wal]\nwal_flush = \"only_write\"\n"),
        ] {
            let mut c = Config::default();
            let r = c.apply_text(chunk);
            assert!(r.is_ok(), "section {name} must resolve: {:?}", r.err());
        }
    let mut c = Config::default();
    let r = c.apply_text(text);
    assert!(
        r.is_ok(),
        "configure_server's text must resolve: {:?}",
        r.err()
    );
    assert_eq!(c.wal_flush(), "only_write");
    assert_eq!(c.log_level(), LogLevel::Debug);
}

/// An absent `buffer_manager_size` resolves to 90% of physical memory.
///
/// It used to be reachable only through a config file, and every shipped
/// file pinned `4GB` - so a 30 GiB host ran with an eighth of its memory.
/// The machine-derived ceiling is what this pins.
#[test]
fn the_buffer_budget_is_derived_when_the_file_names_none() {
    let config = Config::default();
    assert_eq!(
        config.buffer_manager_size(),
        default_buffer_manager_size(executor::memory::cgroup_memory_limit_bytes()) as i64,
        "no entry means the machine-derived ceiling"
    );

    // A file that pins the buffer keeps it.
    let mut config = Config::default();
    config
        .apply_text("[buffer]\nbuffer_manager_size = \"8GB\"\n")
        .unwrap();
    assert_eq!(config.buffer_manager_size(), 8 * 1024 * 1024 * 1024);
}

/// The startup dump names every setting the engine acts on, derived values
/// included.
#[test]
fn the_startup_dump_covers_the_settings_that_are_derived() {
    let config = Config::default();
    let dump: std::collections::HashMap<_, _> = config.resolved_settings().into_iter().collect();

    for key in [
        "buffer_manager_size",
        "wal_flush",
        "catalog_dir",
        "storage_type",
        "log_level",
    ] {
        assert!(dump.contains_key(key), "{key} is missing from the dump");
    }
    // Rendered with a unit, so it can be compared against `free` directly.
    assert!(
        dump["buffer_manager_size"].ends_with("GiB")
            || dump["buffer_manager_size"].ends_with("MiB"),
        "{}",
        dump["buffer_manager_size"]
    );
    assert_eq!(
        dump["storage_type"], "local",
        "spelled as the config takes it"
    );
    assert_eq!(dump["log_level"], "info", "spelled as the config takes it");
}

/// The dump is one JSON object on one line, and it parses.
///
/// One line per entry read as 34 unrelated log lines; a single object is
/// what an operator can paste into a report. A path with a quote in it must
/// not break the object, which is why the escaping is not optional.
#[test]
fn the_startup_dump_is_one_parseable_json_line() {
    let config = Config::default();
    let line = settings_json(&config.resolved_settings());

    assert!(!line.contains('\n'), "one line: {line:?}");
    assert!(line.starts_with('{') && line.ends_with('}'), "{line}");

    let parsed: serde_json::Value =
        serde_json::from_str(&line).expect("the dump must be valid JSON");
    let object = parsed.as_object().expect("a JSON object");
    assert_eq!(
        object.len(),
        config.resolved_settings().len(),
        "every setting is serialised once"
    );
    // The derived values are the reason the dump exists; they have to be in it.
    assert!(
        object["buffer_manager_size"]
            .as_str()
            .expect("a string")
            .contains("iB"),
        "the ceiling carries its unit"
    );
    assert_eq!(object["wal_flush"], "flush_per_second");

    // A value containing a quote and a backslash still yields valid JSON.
    let awkward = vec![("temp_dir", r#"/var/a"b\c"#.to_string())];
    let line = settings_json(&awkward);
    let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["temp_dir"], r#"/var/a"b\c"#);
}

/// Every shipped config must load, not just the one the round-trip test
/// happens to name.
///
/// `conf/infinity_conf.toml` carries `[storage] catalog_dir`, which this
/// parser did not know - so `Config::init` returned `InvalidConfig` for the
/// very file that ships with the engine. The test above only exercised
/// `test/data/config/infinity_conf.toml`, whose key set differs, which is
/// why nothing caught it.
#[test]
fn every_shipped_config_loads() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../conf");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("conf/ is readable") {
        let path = entry.expect("a directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let mut config = Config::default();
        let result = config.init(Some(&path));
        assert!(
            result.is_ok(),
            "conf/{name} is shipped with the engine and must load: {:?}",
            result.err()
        );
        checked += 1;
    }
    assert!(checked > 0, "conf/ holds configs to check");
}

/// `[wal] wal_flush` takes each of the engine's three modes; anything else
/// is skipped with a warning and the default stands.
///
/// This list used to read `only_write | flush | append`: it rejected
/// `flush_per_second` (the shipped default) and accepted two words
/// `WalFlush::parse` mapped to `flush_at_once`, so a config could validate
/// and mean something else. The validation now delegates to that one parser,
/// and the outcome here is "kept" or "ignored with a warning".
#[test]
fn wal_flush_accepts_the_engine_modes_and_refuses_the_rest() {
    for mode in ["only_write", "flush_at_once", "flush_per_second"] {
        let mut config = Config::default();
        assert!(
            config
                .apply_toml(&format!("[wal]\nwal_flush = \"{mode}\"\n"))
                .is_ok(),
            "{mode} is an engine mode and must load"
        );
        assert_eq!(config.wal_flush, mode);
        assert!(
            config.warnings().is_empty(),
            "{mode} is valid and must not warn"
        );
    }
    for bad in ["flush", "append", "only-write", "flush_every_second"] {
        let mut config = Config::default();
        assert!(
            config
                .apply_toml(&format!("[wal]\nwal_flush = \"{bad}\"\n"))
                .is_ok(),
            "{bad} is skipped, not a load failure"
        );
        assert_eq!(
            config.wal_flush,
            txn::DEFAULT_WAL_FLUSH.as_str(),
            "{bad} leaves the default in place"
        );
        assert!(
            config
                .warnings()
                .iter()
                .any(|w| w.contains("invalid value") && w.contains("wal_flush")),
            "{bad} has to be reported: {:?}",
            config.warnings()
        );
    }
}

/// `"2B"` is two bytes, not an unparseable value: the end-to-end reclaim
/// test sets it to force a drain on the first batch.
#[test]
fn a_bare_byte_suffix_is_a_factor_of_one() {
    assert_eq!(parse_byte_size("2B").unwrap(), 2);
    assert_eq!(parse_byte_size("2b").unwrap(), 2);
    assert_eq!(parse_byte_size("4096").unwrap(), 4096);
    assert_eq!(parse_byte_size("1KB").unwrap(), 1024);
    assert_eq!(parse_byte_size("2MB").unwrap(), 2 * 1024 * 1024);
    assert!(parse_byte_size("1TB").is_err());
    assert!(parse_byte_size("lots").is_err());
}
