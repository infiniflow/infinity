// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Engine configuration (`Config`).
//!
//! C++: `Config` (`src/main/config.cppm`). Defaults and the TOML overrides used
//! by `src/unit_test/main/config_ut.cpp`; validation returns the reference's
//! error categories (version, time zone, IP, byte size, log level, time info).

use std::net::IpAddr;
use std::path::Path;

/// The version this build reports and the one a config file must name.
///
/// C++: `VERSION` (`src/common/default_values.cppm`). Kept as a constant so the
/// default, the check in `Config::validate` and the accessor cannot disagree.
pub const BUILD_VERSION: &str = common::INFINITY_VERSION;

pub const DEFAULT_CHECKPOINT_INTERVAL_SECS: u64 = 20;
pub const DEFAULT_OPTIMIZE_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_CLEANUP_INTERVAL_SECS: u64 = 60;

pub fn default_buffer_manager_size(cgroup_memory: Option<u64>) -> u64 {
    buffer_size_for_memory(storage::physical_memory_bytes(), cgroup_memory)
}

fn buffer_size_for_memory(physical_memory: Option<u64>, cgroup_memory: Option<u64>) -> u64 {
    let Some(bytes) = physical_memory
        .into_iter()
        .chain(cgroup_memory)
        .filter(|bytes| *bytes > 0)
        .min()
    else {
        return 8 * 1024 * 1024 * 1024;
    };
    bytes / 10 * 9 + bytes % 10 * 9 / 10
}

/// C++: `ErrorCode` subset used by `Config::Init`.
///
/// The variants keep the reference's names verbatim, which is why every one
/// shares the `Invalid` prefix.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    InvalidConfig,
    InvalidTimezone,
    InvalidByteSize,
    InvalidLogLevel,
    InvalidTimeInfo,
}

/// Why `Config::set` refused one entry.
///
/// `Unknown` and `Invalid` are handled differently on purpose: an unknown key
/// is an operator using an older or newer spelling and is only worth a warning,
/// while a known key with a malformed value is a real mistake in a setting the
/// engine will use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetError {
    /// This build has no knob by that name (an old or a newer spelling).
    Unknown,
    /// A known knob whose value it cannot take.
    Invalid,
}

impl From<ConfigError> for SetError {
    fn from(_: ConfigError) -> Self {
        SetError::Invalid
    }
}

/// C++: `LogLevel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warning,
    Error,
    Critical,
}

/// The same levels as the logger's own enum, so the config's spelling and the
/// filter agree by construction rather than by two `match`es being kept in sync.
impl From<LogLevel> for common::log::Level {
    fn from(level: LogLevel) -> common::log::Level {
        match level {
            LogLevel::Trace => common::log::Level::Trace,
            LogLevel::Debug => common::log::Level::Debug,
            LogLevel::Info => common::log::Level::Info,
            LogLevel::Warning => common::log::Level::Warning,
            LogLevel::Error => common::log::Level::Error,
            LogLevel::Critical => common::log::Level::Critical,
        }
    }
}

/// C++: `StorageType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageType {
    #[default]
    Local,
    Minio,
}

impl StorageType {
    /// The spelling `[storage] storage_type` accepts.
    pub fn as_str(self) -> &'static str {
        match self {
            StorageType::Local => "local",
            StorageType::Minio => "minio",
        }
    }
}

/// C++: `Config`.
#[derive(Debug, Clone)]
pub struct Config {
    version: String,
    time_zone: String,
    time_zone_bias: i32,
    cpu_limit: u32,

    server_address: String,
    postgres_port: u16,
    postgres_autocommit_writes: bool,
    http_port: u16,
    client_port: u16,
    connection_pool_size: u32,
    peer_retry_delay: u64,
    peer_retry_count: u64,
    peer_connect_timeout: u64,
    peer_recv_timeout: u64,
    peer_send_timeout: u64,

    log_filename: String,
    log_dir: String,
    log_to_stdout: bool,
    log_file_max_size: i64,
    log_file_rotate_count: u32,
    log_level: LogLevel,

    data_dir: String,
    /// `[storage] catalog_dir`: where the catalog's RocksDB lives. Empty means
    /// `<data root>/catalog`, the reference's relative default.
    catalog_dir: String,
    wal_dir: String,
    storage_type: StorageType,
    object_storage_url: String,
    object_storage_bucket: String,
    object_storage_access_key: String,
    object_storage_secret_key: String,
    object_storage_https: bool,
    optimize_interval: u64,
    cleanup_interval: u64,
    compact_interval: u64,
    mem_index_capacity: u64,
    /// `[storage] flush_dumps_mem_index`: `FLUSH DATA` also dumps every memory
    /// index into its chunk. Off by default, because the reference's flush is a
    /// bare checkpoint and the cross-engine byte gate compares directories after
    /// `flush_data()`.
    flush_dumps_mem_index: bool,
    snapshot_dir: String,

    lru_num: usize,
    temp_dir: String,
    /// `[buffer] buffer_manager_size`, or `None` when the file does not name it.
    ///
    /// `None` is not "unlimited": it means the ceiling is 90% of this machine's
    /// physical memory (`default_buffer_manager_size`), which is what a server
    /// started without a config gets. A shipped file that pinned `4GB` made
    /// that default unreachable, and on a 30 GiB host it capped ingest at an
    /// eighth of the RAM nobody asked it to cap.
    buffer_manager_size: Option<i64>,
    checkpoint_interval: u64,
    wal_compact_threshold: i64,
    wal_flush: String,

    result_cache: String,
    cache_result_capacity: u64,
    resource_dir: String,
    persistence_dir: String,

    /// Entries this parser ignored while loading, each with the reason.
    ///
    /// A config file is written by an operator against whatever version they
    /// had, so it routinely carries a knob this build dropped or renamed. That
    /// is not a reason to refuse to start - the engine can run on the settings
    /// it does understand - but it must not be silent either, or the operator
    /// spends an afternoon wondering why their change had no effect. The
    /// caller drains this into the log (`configure_server`).
    warnings: Vec<String>,
}

impl Default for Config {
    /// C++: `Config` defaults (`config_ut.cpp::test1`).
    fn default() -> Self {
        Self {
            version: "0.7.5".into(),
            time_zone: "UTC".into(),
            time_zone_bias: 8,
            cpu_limit: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1),
            server_address: "0.0.0.0".into(),
            postgres_port: 5432,
            postgres_autocommit_writes: false,
            http_port: 23820,
            client_port: 23817,
            connection_pool_size: 128,
            peer_retry_delay: 1000,
            peer_retry_count: 2,
            peer_connect_timeout: 2000,
            peer_recv_timeout: 0,
            peer_send_timeout: 0,
            log_filename: "infinity.log".into(),
            log_dir: "/var/infinity/log".into(),
            log_to_stdout: false,
            log_file_max_size: 100 * 1024 * 1024,
            log_file_rotate_count: 8,
            log_level: LogLevel::Info,
            data_dir: "/var/infinity/data".into(),
            catalog_dir: "/var/infinity/catalog".into(),
            wal_dir: "/var/infinity/wal".into(),
            storage_type: StorageType::Local,
            object_storage_url: "0.0.0.0:9000".into(),
            object_storage_bucket: "infinity".into(),
            object_storage_access_key: "minioadmin".into(),
            object_storage_secret_key: "minioadmin".into(),
            object_storage_https: false,
            optimize_interval: DEFAULT_OPTIMIZE_INTERVAL_SECS,
            cleanup_interval: DEFAULT_CLEANUP_INTERVAL_SECS,
            compact_interval: 10,
            mem_index_capacity: 65536,
            flush_dumps_mem_index: false,
            snapshot_dir: "/var/infinity/snapshot".into(),
            lru_num: 7,
            temp_dir: "/var/infinity/tmp".into(),
            buffer_manager_size: None,
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL_SECS,
            wal_compact_threshold: 1024 * 1024 * 1024,
            wal_flush: txn::DEFAULT_WAL_FLUSH.as_str().into(),
            result_cache: "off".into(),
            cache_result_capacity: 10000,
            resource_dir: "/usr/share/infinity/resource".into(),
            persistence_dir: "/var/infinity/persistence".into(),
            warnings: Vec::new(),
        }
    }
}

/// Section name used internally for entries under a section this build has no
/// knowledge of, so they are skipped without a second warning each.
const UNUSED_SECTION: &str = "\u{0}unused";

// The accessors in this impl mirror the reference `Config` API one-to-one. The
// binary reads the fields it needs through `apply_text`/`resolved_settings` and
// the typed helpers (`log_settings`, `buffer_manager_size`, …); the rest exist
// so the config unit tests can assert the parsed value the way
// `config_ut.cpp` does. The allow is scoped to this impl rather than the file,
// so a genuinely unused item elsewhere is still reported.
fn config_string(raw: &str) -> String {
    raw.trim_matches('"').to_string()
}

fn config_integer(raw: &str) -> Result<i64, ConfigError> {
    raw.parse::<i64>().map_err(|_| ConfigError::InvalidConfig)
}

fn config_boolean(raw: &str) -> Result<bool, ConfigError> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ConfigError::InvalidConfig),
    }
}

#[allow(dead_code)]
impl Config {
    /// C++: `Config::Init(path, nullptr)`.
    pub fn init(&mut self, path: Option<&Path>) -> Result<(), ConfigError> {
        if let Some(path) = path {
            let text = std::fs::read_to_string(path).map_err(|_| ConfigError::InvalidConfig)?;
            self.apply_toml(&text)?;
        }
        self.validate()
    }

    /// Parses `text` into this config, for a caller that already has the
    /// contents and not a path (`configure_server`).
    ///
    /// It is the same parser `Config::init` runs, so the values the server
    /// reports are the ones the config tests check.
    pub fn apply_text(&mut self, text: &str) -> Result<(), ConfigError> {
        self.apply_toml(text)?;
        // `init` runs the whole-file checks after the entries; a caller that
        // has the text rather than a path needs the same pass, or a value the
        // per-entry parser accepts but the combination cannot (a version from
        // another release, an address that is not an IP) would go unreported.
        self.validate()
    }

    /// Everything the loader ignored, one entry per problem.
    ///
    /// Empty for a clean load. Callers that log use [`Self::warnings_line`]
    /// instead of joining this themselves, so the message has one shape.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Every warning as a **single** line, or `None` when there was nothing to
    /// report.
    ///
    /// One line per ignored entry made a config written against a different
    /// release produce a wall of text, and startup logs are skimmed. Folding
    /// them keeps the signal ("your config was not fully understood") while the
    /// detail stays: the count first, then each reason, so a long line can still
    /// be read for the part that matters.
    ///
    /// The wording stays stable for tests: `N config setting(s) ignored:`.
    pub fn warnings_line(&self) -> Option<String> {
        if self.warnings.is_empty() {
            return None;
        }
        Some(format!(
            "{} config setting(s) ignored: {}",
            self.warnings.len(),
            self.warnings.join("; ")
        ))
    }

    /// `[wal] wal_flush`, resolved (the file's entry or the engine default).
    pub fn wal_flush(&self) -> &str {
        &self.wal_flush
    }

    fn apply_toml(&mut self, text: &str) -> Result<(), ConfigError> {
        let mut section = String::new();
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_ascii_lowercase();
                if !matches!(
                    section.as_str(),
                    "general"
                        | "network"
                        | "log"
                        | "storage"
                        | "storage.object_storage"
                        | "buffer"
                        | "wal"
                        | "resource"
                ) {
                    // A whole section this build does not have: every entry
                    // under it is unusable, so skip the section rather than
                    // complaining once per line.
                    self.warnings.push(format!(
                        "ignoring unknown config section [{name}]; this build has no such section"
                    ));
                    section = UNUSED_SECTION.to_string();
                    continue;
                }
                continue;
            }
            let (key, value) = line.split_once('=').ok_or(ConfigError::InvalidConfig)?;
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if section == UNUSED_SECTION {
                continue; // already reported with its section
            }
            match self.set(&section, &key, value) {
                Ok(()) => {}
                // An old or a newer spelling: the rest of the file still
                // applies, so this is a warning and not a failure.
                Err(SetError::Unknown) => self.warnings.push(format!(
                    "ignoring unknown config entry [{section}] {key} = {value}"
                )),
                // A known knob with a value it cannot take. Also ignored, for
                // the same reason - one bad line should not take the server
                // down - but the message says the knob was recognised, which is
                // what an operator needs to fix it.
                Err(SetError::Invalid) => self.warnings.push(format!(
                    "ignoring invalid value for [{section}] {key}: {value}"
                )),
            }
        }
        Ok(())
    }

    /// Applies one entry. `Ok` means it was stored (or deliberately accepted
    /// and ignored); `Err(UnknownKey)` means this build has no such knob, while
    /// any other error is a known knob with a value it cannot take.
    fn set(&mut self, section: &str, key: &str, raw: &str) -> Result<(), SetError> {
        match section {
            "general" => self.set_general(key, raw),
            "network" => self.set_network(key, raw),
            "log" => self.set_log(key, raw),
            "storage" => self.set_storage(key, raw),
            "storage.object_storage" => self.set_object_storage(key, raw),
            "buffer" => self.set_buffer(key, raw),
            "wal" => self.set_wal(key, raw),
            "resource" => self.set_resource(key, raw),
            _ => Err(SetError::Unknown),
        }
    }

    fn set_general(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            "version" => self.version = config_string(raw),
            "time_zone" => {
                let (name, bias) = parse_time_zone(&config_string(raw))?;
                self.time_zone = name;
                self.time_zone_bias = bias;
            }
            "cpu_limit" => self.cpu_limit = config_integer(raw)? as u32,
            // Raft cluster settings (`standalone` / `leader` / `follower` /
            // `learner` and the peer address it dials). Accepted and ignored:
            // this port runs standalone only.
            "server_mode" => {}
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    fn set_network(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        if self.set_network_address(key, raw)? {
            return Ok(());
        }
        if self.set_network_peer(key, raw)? {
            return Ok(());
        }
        Err(SetError::Unknown)
    }

    fn set_network_address(&mut self, key: &str, raw: &str) -> Result<bool, SetError> {
        match key {
            "server_address" => self.server_address = config_string(raw),
            "postgres_port" => self.postgres_port = config_integer(raw)? as u16,
            "postgres_autocommit_writes" => self.postgres_autocommit_writes = config_boolean(raw)?,
            "http_port" => self.http_port = config_integer(raw)? as u16,
            "client_port" => self.client_port = config_integer(raw)? as u16,
            "connection_pool_size" => self.connection_pool_size = config_integer(raw)? as u32,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_network_peer(&mut self, key: &str, raw: &str) -> Result<bool, SetError> {
        match key {
            "peer_ip" => {}
            "peer_port" => {}
            "peer_retry_delay" => self.peer_retry_delay = config_integer(raw)? as u64,
            "peer_retry_count" => self.peer_retry_count = config_integer(raw)? as u64,
            "peer_connect_timeout" => self.peer_connect_timeout = config_integer(raw)? as u64,
            "peer_recv_timeout" => self.peer_recv_timeout = config_integer(raw)? as u64,
            "peer_send_timeout" => self.peer_send_timeout = config_integer(raw)? as u64,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_log(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            "log_filename" => self.log_filename = config_string(raw),
            "log_dir" => self.log_dir = config_string(raw),
            "log_to_stdout" => self.log_to_stdout = config_boolean(raw)?,
            "log_file_max_size" => self.log_file_max_size = parse_byte_size(&config_string(raw))?,
            "log_file_rotate_count" => self.log_file_rotate_count = config_integer(raw)? as u32,
            "log_level" => self.log_level = parse_log_level(&config_string(raw))?,
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    fn set_storage(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        if self.set_storage_paths(key, raw)? {
            return Ok(());
        }
        if self.set_storage_policy(key, raw)? {
            return Ok(());
        }
        Err(SetError::Unknown)
    }

    fn set_storage_paths(&mut self, key: &str, raw: &str) -> Result<bool, SetError> {
        match key {
            "data_dir" => self.data_dir = config_string(raw),
            "persistence_dir" => self.persistence_dir = config_string(raw),
            "catalog_dir" => self.catalog_dir = config_string(raw),
            "snapshot_dir" => self.snapshot_dir = config_string(raw),
            "flush_dumps_mem_index" => self.flush_dumps_mem_index = config_boolean(raw)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_storage_policy(&mut self, key: &str, raw: &str) -> Result<bool, SetError> {
        match key {
            "optimize_interval" => self.optimize_interval = parse_time_info(&config_string(raw))?,
            "cleanup_interval" => self.cleanup_interval = parse_time_info(&config_string(raw))?,
            "compact_interval" => self.compact_interval = parse_time_info(&config_string(raw))?,
            "mem_index_capacity" => {
                self.mem_index_capacity = raw.parse().map_err(|_| ConfigError::InvalidConfig)?;
            }
            "storage_type" => {
                self.storage_type = match config_string(raw).to_ascii_lowercase().as_str() {
                    "local" => StorageType::Local,
                    "minio" => StorageType::Minio,
                    _ => return Err(SetError::Invalid),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_object_storage(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            "url" => self.object_storage_url = config_string(raw),
            "bucket_name" => self.object_storage_bucket = config_string(raw),
            "access_key" => self.object_storage_access_key = config_string(raw),
            "secret_key" => self.object_storage_secret_key = config_string(raw),
            "enable_https" => self.object_storage_https = config_boolean(raw)?,
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    fn set_buffer(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            // The reference's BufferManager budget. The port maps sealed blocks
            // and keeps no BufferManager, but the same number is the ceiling on
            // the decoded HNSW chunks and the block map.
            "buffer_manager_size" => {
                let bytes = parse_byte_size(&config_string(raw))?;
                if bytes > 0 {
                    self.buffer_manager_size = Some(bytes);
                }
            }
            "lru_num" => self.lru_num = config_integer(raw)? as usize,
            "temp_dir" => self.temp_dir = config_string(raw),
            "result_cache" => self.result_cache = config_string(raw),
            "cache_result_capacity" => self.cache_result_capacity = config_integer(raw)? as u64,
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    fn set_wal(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            "wal_dir" => self.wal_dir = config_string(raw),
            "checkpoint_interval" => {
                self.checkpoint_interval = parse_time_info(&config_string(raw))?
            }
            "wal_compact_threshold" => {
                self.wal_compact_threshold = parse_byte_size(&config_string(raw))?
            }
            // The reference's older spelling (`flush_method_at_commit`), which
            // `configure_server` also honoured. Both names carry the same value.
            "flush_method_at_commit" | "wal_flush" => {
                let value = config_string(raw);
                // Delegate to the one parser the engine also uses, so the
                // accepted spellings cannot drift apart again.
                txn::WalFlush::parse(&value).map_err(|_| ConfigError::InvalidConfig)?;
                self.wal_flush = value;
            }
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    fn set_resource(&mut self, key: &str, raw: &str) -> Result<(), SetError> {
        match key {
            "resource_dir" => self.resource_dir = config_string(raw),
            _ => return Err(SetError::Unknown),
        }
        Ok(())
    }

    /// Checks the values as a whole, after every entry was applied.
    ///
    /// A check here is a property of the *combination* (a version the build does
    /// not know, an address that is not an IP), not of one line's syntax, so it
    /// cannot be caught while parsing. The policy is still "keep running": a
    /// failing check restores the default for that knob and reports it, rather
    /// than refusing to start. The reference refuses the file instead; the port
    /// runs on what it understood, which is what an operator recovering from a
    /// config written for another version needs.
    ///
    /// `invalid_values()`/`out_of_range_values()` cover each of these.
    fn validate(&mut self) -> Result<(), ConfigError> {
        // The reference compares against its build-time VERSION constant; the
        // merged tree carries 0.7.5 (upstream's release bump). A config from a
        // different release is the common case for this check - it is a stale
        // file, not a broken one - so the version falls back to the build's and
        // the rest of the settings still apply.
        if self.version != BUILD_VERSION {
            let found = std::mem::replace(&mut self.version, BUILD_VERSION.to_string());
            self.warnings.push(format!(
                "config version '{found}' does not match this build ({BUILD_VERSION}); using {BUILD_VERSION}"
            ));
        }
        if self.server_address.parse::<IpAddr>().is_err() {
            let found = std::mem::replace(&mut self.server_address, "0.0.0.0".to_string());
            self.warnings
                .push(format!("invalid server_address '{found}'; using 0.0.0.0"));
        }
        if self.connection_pool_size > u16::MAX as u32 {
            let found = std::mem::take(&mut self.connection_pool_size);
            self.warnings.push(format!(
                "connection_pool_size {found} exceeds {}; using the default 128",
                u16::MAX
            ));
            self.connection_pool_size = 128;
        }
        // `log_file_max_size` must cover at least 1 MiB; `ParseByteSize`
        // rejects the unsupported TB unit.
        if self.log_file_max_size < 1024 * 1024 {
            let found = std::mem::replace(&mut self.log_file_max_size, 1024 * 1024 * 1024);
            self.warnings.push(format!(
                "log_file_max_size {found} is below 1 MiB; using 1 GiB"
            ));
        }
        if self.optimize_interval > 720 * 3600 {
            let found =
                std::mem::replace(&mut self.optimize_interval, DEFAULT_OPTIMIZE_INTERVAL_SECS);
            self.warnings.push(format!(
                "optimize_interval {found}s exceeds 720h; using {DEFAULT_OPTIMIZE_INTERVAL_SECS}s"
            ));
        }
        Ok(())
    }

    // C++ accessors below (`Config::Version()` …).
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn time_zone(&self) -> &str {
        &self.time_zone
    }
    pub fn time_zone_bias(&self) -> i32 {
        self.time_zone_bias
    }
    pub fn cpu_limit(&self) -> u32 {
        self.cpu_limit
    }
    pub fn server_address(&self) -> &str {
        &self.server_address
    }
    pub fn postgres_port(&self) -> u16 {
        self.postgres_port
    }
    pub fn http_port(&self) -> u16 {
        self.http_port
    }
    pub fn client_port(&self) -> u16 {
        self.client_port
    }
    pub fn connection_pool_size(&self) -> u32 {
        self.connection_pool_size
    }
    pub fn peer_retry_delay(&self) -> u64 {
        self.peer_retry_delay
    }
    pub fn peer_retry_count(&self) -> u64 {
        self.peer_retry_count
    }
    pub fn peer_connect_timeout(&self) -> u64 {
        self.peer_connect_timeout
    }
    pub fn peer_recv_timeout(&self) -> u64 {
        self.peer_recv_timeout
    }
    pub fn peer_send_timeout(&self) -> u64 {
        self.peer_send_timeout
    }
    pub fn log_file_name(&self) -> &str {
        &self.log_filename
    }
    pub fn log_dir(&self) -> &str {
        &self.log_dir
    }
    pub fn log_file_path(&self) -> String {
        format!("{}/{}", self.log_dir, self.log_filename)
    }
    /// The logger settings this file describes.
    ///
    /// The file sink is omitted when `log_filename` is empty: that is the
    /// reference's way of saying "console only", and creating a file named by an
    /// empty path would fail at startup instead.
    pub fn log_settings(&self) -> common::log::Settings {
        let file = if self.log_filename.trim().is_empty() {
            None
        } else {
            Some(common::log::FileSettings::new(
                self.log_dir(),
                self.log_file_name(),
                self.log_file_max_size as u64,
                self.log_file_rotate_count,
            ))
        };
        // An empty filename means console-only, so the console sink is
        // forced on there: `log_to_stdout` defaults to `false` (the reference's
        // value for a file sink), and honouring it with no file would leave the
        // logger with no sink at all - every record, including the converted
        // startup diagnostics, silently discarded.
        common::log::Settings {
            level: self.log_level.into(),
            to_console: self.log_to_stdout || file.is_none(),
            file,
        }
    }
    pub fn log_to_stdout(&self) -> bool {
        self.log_to_stdout
    }
    pub fn log_file_max_size(&self) -> i64 {
        self.log_file_max_size
    }
    pub fn log_file_rotate_count(&self) -> u32 {
        self.log_file_rotate_count
    }
    pub fn log_level(&self) -> LogLevel {
        self.log_level
    }
    pub fn data_dir(&self) -> &str {
        &self.data_dir
    }
    /// `[storage] catalog_dir`. Empty means `<data root>/catalog`.
    pub fn catalog_dir(&self) -> &str {
        &self.catalog_dir
    }
    pub fn wal_dir(&self) -> &str {
        &self.wal_dir
    }
    pub fn storage_type(&self) -> StorageType {
        self.storage_type
    }
    pub fn object_storage_url(&self) -> &str {
        &self.object_storage_url
    }
    pub fn object_storage_bucket(&self) -> &str {
        &self.object_storage_bucket
    }
    pub fn object_storage_access_key(&self) -> &str {
        &self.object_storage_access_key
    }
    pub fn object_storage_secret_key(&self) -> &str {
        &self.object_storage_secret_key
    }
    pub fn object_storage_https(&self) -> bool {
        self.object_storage_https
    }
    pub fn optimize_index_interval(&self) -> u64 {
        self.optimize_interval
    }
    pub fn cleanup_interval(&self) -> u64 {
        self.cleanup_interval
    }
    pub fn compact_interval(&self) -> u64 {
        self.compact_interval
    }
    pub fn mem_index_capacity(&self) -> u64 {
        self.mem_index_capacity
    }
    pub fn flush_dumps_mem_index(&self) -> bool {
        self.flush_dumps_mem_index
    }
    pub fn snapshot_dir(&self) -> &str {
        &self.snapshot_dir
    }
    pub fn lru_num(&self) -> usize {
        self.lru_num
    }
    pub fn temp_dir(&self) -> &str {
        &self.temp_dir
    }
    /// `[buffer] buffer_manager_size` in bytes.
    /// `[buffer] buffer_manager_size` in bytes.
    ///
    /// When the file does not name it the ceiling is 90% of this machine's
    /// physical memory, the same figure a config-less start uses. That is a
    /// value, not "unlimited": the memory governance compares the process's
    /// resident size against it, so leaving it unset must still produce a
    /// number the reclaimer can act on.
    pub fn buffer_manager_size(&self) -> i64 {
        self.buffer_manager_size.unwrap_or_else(|| {
            default_buffer_manager_size(executor::memory::cgroup_memory_limit_bytes()) as i64
        })
    }
    pub fn checkpoint_interval(&self) -> u64 {
        self.checkpoint_interval
    }
    pub fn wal_compact_threshold(&self) -> i64 {
        self.wal_compact_threshold
    }
    pub fn result_cache(&self) -> &str {
        &self.result_cache
    }
    pub fn cache_result_num(&self) -> u64 {
        self.cache_result_capacity
    }
    pub fn resource_path(&self) -> &str {
        &self.resource_dir
    }
    pub fn persistence_dir(&self) -> &str {
        &self.persistence_dir
    }

    /// Every knob `SHOW CONFIGS` reports, in the engine's own spelling.
    ///
    /// This is the one list of what is queryable: the values are the ones this
    /// config resolved (a file entry overrides the default above), and
    /// `configure_server` seeds the engine's config map from it, so `SET CONFIG`
    /// and `[..]` entries end up in the same place and a getter reads one map
    /// instead of reconstructing a default. Adding a knob here is what makes it
    /// both settable and visible.
    ///
    /// Integer knobs stay integers in the JSON response (`config_is_numeric`
    /// decides that from the name), so they are rendered here without padding.
    pub fn config_values(&self) -> Vec<(&'static str, String)> {
        executor::QUERYABLE_CONFIG_KEYS
            .iter()
            .filter_map(|key| {
                let value = match *key {
                    "cache_result_capacity" => self.cache_result_capacity.to_string(),
                    "checkpoint_interval" => self.checkpoint_interval.to_string(),
                    "cleanup_interval" => self.cleanup_interval.to_string(),
                    "compact_interval" => self.compact_interval.to_string(),
                    "log_level" => self.log_level.as_str().to_string(),
                    "optimize_interval" => self.optimize_index_interval().to_string(),
                    "result_cache" => self.result_cache.clone(),
                    // `wal_flush` is reported from the live transaction manager
                    // (`Engine::config_get`), because `SET CONFIG` cannot change
                    // it; leaving it out here keeps a single source for it.
                    _ => return None,
                };
                Some((*key, value))
            })
            .collect()
    }

    /// Every setting this engine acts on, with the value in force.
    ///
    /// `config_values` is the `SHOW CONFIGS` contract (what a client may read
    /// and `SET CONFIG` may write); this is the diagnostics list, printed once
    /// at startup. The two differ on purpose: this one includes the settings
    /// that only a file can set (`buffer_manager_size`, the WAL directory, the
    /// derived quota) and the ones a deployment most often gets wrong, so an
    /// operator can see what the process actually decided instead of
    /// reconstructing it from a file whose defaults may have changed.
    ///
    /// Values are rendered with their unit where they have one
    /// (`buffer_manager_size = 27GiB`), because the point of the line is to be
    /// comparable against `ps` and `free`.
    pub fn resolved_settings(&self) -> Vec<(&'static str, String)> {
        vec![
            ("version", self.version.clone()),
            (
                "time_zone",
                format!("{} (bias {})", self.time_zone, self.time_zone_bias),
            ),
            ("cpu_limit", self.cpu_limit.to_string()),
            ("server_address", self.server_address.clone()),
            ("postgres_port", self.postgres_port.to_string()),
            (
                "postgres_autocommit_writes",
                self.postgres_autocommit_writes.to_string(),
            ),
            ("http_port", self.http_port.to_string()),
            ("client_port", self.client_port.to_string()),
            (
                "connection_pool_size",
                self.connection_pool_size.to_string(),
            ),
            ("data_dir", self.data_dir.clone()),
            ("catalog_dir", self.catalog_dir().to_string()),
            ("wal_dir", self.wal_dir.clone()),
            ("snapshot_dir", self.snapshot_dir.clone()),
            ("persistence_dir", self.persistence_dir.clone()),
            ("storage_type", self.storage_type.as_str().to_string()),
            (
                "buffer_manager_size",
                bytes_human(self.buffer_manager_size()),
            ),
            ("mem_index_capacity", self.mem_index_capacity.to_string()),
            ("lru_num", self.lru_num.to_string()),
            ("temp_dir", self.temp_dir.clone()),
            ("log_level", self.log_level.as_str().to_string()),
            ("log_dir", self.log_dir.clone()),
            ("log_filename", self.log_filename.clone()),
            ("log_to_stdout", self.log_to_stdout.to_string()),
            // Both are read by the file sink; leaving them out of the start-up
            // line made a rotation that never fired look like a missing setting.
            ("log_file_max_size", bytes_human(self.log_file_max_size)),
            (
                "log_file_rotate_count",
                self.log_file_rotate_count.to_string(),
            ),
            (
                "optimize_interval",
                format!("{}s", self.optimize_index_interval()),
            ),
            ("cleanup_interval", format!("{}s", self.cleanup_interval)),
            ("compact_interval", format!("{}s", self.compact_interval)),
            (
                "checkpoint_interval",
                format!("{}s", self.checkpoint_interval),
            ),
            (
                "wal_compact_threshold",
                bytes_human(self.wal_compact_threshold),
            ),
            ("wal_flush", self.wal_flush.clone()),
            ("result_cache", self.result_cache.clone()),
            (
                "cache_result_capacity",
                self.cache_result_capacity.to_string(),
            ),
            ("resource_dir", self.resource_dir.clone()),
        ]
    }
}

/// The settings in the startup dump as one JSON object.
///
/// One line, not one per entry: the dump is meant to be grepped out of a log or
/// pasted into a bug report as a single value, and a 34-line block is neither.
/// Values stay strings (`"27GiB"`) even where they are numeric, because they
/// carry their unit and `free`/`ps` show the same scale - a client that wants
/// the number can parse it, and one that wants the line does not have to know
/// which keys are numeric.
pub fn settings_json(settings: &[(&'static str, String)]) -> String {
    let body = settings
        .iter()
        .map(|(key, value)| format!("\"{}\":\"{}\"", json_escape(key), json_escape(value)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

/// RFC 8259 string escaping for the dump.
///
/// A path can carry a quote or a backslash (`temp_dir = "/var/a\\b"`), and a
/// bare `"` in the middle of the object makes it unparseable. The server has
/// its own copy for the HTTP body; this is the same rule, kept local because
/// `cli` does not depend on `server`'s private helpers.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

/// A byte count as an operator reads it (`27GiB`, `512MiB`, `0B`).
///
/// Binary units with one decimal below a GiB, none above: the numbers this
/// prints are compared against `ps`/`free`, which report the same scale.
fn bytes_human(bytes: i64) -> String {
    const GIB: i64 = 1024 * 1024 * 1024;
    const MIB: i64 = 1024 * 1024;
    if bytes >= GIB {
        format!("{}GiB", bytes / GIB)
    } else if bytes >= MIB {
        format!("{}MiB", bytes / MIB)
    } else {
        format!("{bytes}B")
    }
}

/// C++: `Config::ParseTimeZoneStr`: `utc±N` → canonical name and hour bias.
fn parse_time_zone(text: &str) -> Result<(String, i32), ConfigError> {
    let lower = text.trim().to_ascii_lowercase();
    if lower == "utc" || lower == "gmt" {
        return Ok(("UTC".to_string(), 0));
    }
    let rest = lower
        .strip_prefix("utc")
        .or_else(|| lower.strip_prefix("gmt"))
        .ok_or(ConfigError::InvalidTimezone)?;
    let bias: i32 = rest.parse().map_err(|_| ConfigError::InvalidTimezone)?;
    if bias.abs() > 14 {
        return Err(ConfigError::InvalidConfig);
    }
    Ok(("UTC".to_string(), bias))
}

/// C++: `Config::ParseByteSize`: `KB`/`MB`/`GB` suffixes; `TB` is rejected.
///
/// `B` is accepted as a factor of one (`"2B"` is two bytes), which is the
/// spelling the reclaim tests use to force a drain on the first batch.
fn parse_byte_size(text: &str) -> Result<i64, ConfigError> {
    let lower = text.trim().to_ascii_lowercase();
    let (number, factor) = if let Some(v) = lower.strip_suffix("kb") {
        (v, 1024i64)
    } else if let Some(v) = lower.strip_suffix("mb") {
        (v, 1024 * 1024)
    } else if let Some(v) = lower.strip_suffix("gb") {
        (v, 1024 * 1024 * 1024)
    } else if lower.ends_with("tb") {
        return Err(ConfigError::InvalidByteSize);
    } else if let Some(v) = lower.strip_suffix('b') {
        (v, 1)
    } else {
        (lower.as_str(), 1)
    };
    let number: i64 = number.parse().map_err(|_| ConfigError::InvalidByteSize)?;
    number
        .checked_mul(factor)
        .ok_or(ConfigError::InvalidByteSize)
}

/// C++: `Config::ParseTimeInfo`: `s`/`m`/`h` suffixes.
///
/// A **bare number** is seconds too, and `0` in particular is the documented
/// "disable this interval". The reference rejects `"0"` (`info_size == 1` is
/// `InvalidTimeInfo`), but its loader then applies the default, so a config
/// that says `compact_interval = 0` compacts every 120 s either way. Operators
/// write that value expecting compaction off (the engine treats 0 as "off"
/// everywhere else), and here it was worse than the reference: the value
/// failed to parse, the line was reported as an *unknown* entry and the 120 s
/// default silently took over.
fn parse_time_info(text: &str) -> Result<u64, ConfigError> {
    let lower = text.trim().to_ascii_lowercase();
    let (number, factor) = if let Some(v) = lower.strip_suffix('s') {
        (v, 1u64)
    } else if let Some(v) = lower.strip_suffix('m') {
        (v, 60)
    } else if let Some(v) = lower.strip_suffix('h') {
        (v, 3600)
    } else {
        // No suffix: seconds. Anything that is not a number (including an
        // empty value) is still rejected.
        (lower.as_str(), 1)
    };
    if number.is_empty() {
        return Err(ConfigError::InvalidTimeInfo);
    }
    let number: u64 = number.parse().map_err(|_| ConfigError::InvalidTimeInfo)?;
    number
        .checked_mul(factor)
        .filter(|&seconds| i64::try_from(seconds).is_ok())
        .ok_or(ConfigError::InvalidTimeInfo)
}

/// C++: `LogLevel` parsing.
fn parse_log_level(text: &str) -> Result<LogLevel, ConfigError> {
    match text.trim().to_ascii_lowercase().as_str() {
        "trace" => Ok(LogLevel::Trace),
        "debug" => Ok(LogLevel::Debug),
        "info" => Ok(LogLevel::Info),
        "warning" => Ok(LogLevel::Warning),
        "error" => Ok(LogLevel::Error),
        "critical" => Ok(LogLevel::Critical),
        _ => Err(ConfigError::InvalidLogLevel),
    }
}

impl LogLevel {
    /// The spelling `parse_log_level` accepts, so a round trip is lossless and
    /// `SHOW CONFIGS` reports what the config file said.
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warning => "warning",
            LogLevel::Error => "error",
            LogLevel::Critical => "critical",
        }
    }
}

#[cfg(test)]
#[path = "config_tests_ut.rs"]
mod tests;
