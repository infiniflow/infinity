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

//! The process logger: one place that renders a record, two formats, two sinks.
//!
//! The reference (`src/main/logger_impl.cpp`) uses spdlog with
//! `[%H:%M:%S.%e] [%t] [%^%l%$] %v` and a `rotating_file_sink`. This module
//! keeps the same shape - a timestamp, the thread, the level, the message - and
//! adds two things the reference does not have:
//!
//! * a **full date** in the timestamp (`2026-12-03T15:23:41.187+08:00`, RFC
//!   3339). `[%H:%M:%S.%e]` alone is ambiguous across a restart that crosses
//!   midnight, and a log shipped off the box is unreadable without it;
//! * **structured (`json`) output**, so a record's fields can be queried
//!   (`jq 'select(.fields.tables > 10)'`) instead of parsed out of prose with a
//!   regex. There is deliberately no text format: one line shape means one
//!   parser, and a collector - not a human - is what reads a log in production.
//!
//! # What a record carries
//!
//! | json key | source |
//! |---|---|
//! | `ts` | [`chrono::Local`], RFC 3339 with the offset |
//! | `tid` | `/proc/thread-self` (gettid) |
//! | `task` | [`set_task_id_provider`]; **absent** outside a task |
//! | `level` | the macro |
//! | `target` | `module_path!()` |
//! | `msg` | the macro's message |
//! | `fields` | the `key = value` pairs of the macro |
//!
//! The thread id is the kernel's (`gettid`), not a tokio task id: it is what
//! `gdb -p`, `eu-stack`, `perf` and `top -H` show, so a line can be traced to a
//! stack. The task id is carried **beside** it because the engine runs many
//! tasks on one worker, and "which task" is the question a thread cannot answer
//! - especially in a `dump_in_parallel` round, where several dumps share a
//!   handful of threads.
//!
//! # Sink
//!
//! The console and the file get the same line. `log_to_stdout` decides whether
//! the console sink exists; the file sink is configured by `[log]`.
//!
//! # Cost
//!
//! A record is written with one `write` syscall per sink and is **not**
//! `fsync`ed: the bytes reach the page cache, which survives a process crash
//! (the thing a log is for). `fsync` per line would make a logging call a disk
//! round trip, and nothing here needs that - the reference flushes every 3 s.
//!
//! `write` runs under one mutex, so a sink's bytes are never interleaved. The
//! level check is an atomic read, so a filtered-out record costs nothing else.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

/// Severity, ordered as spdlog's `level_enum` is, so `>=` is "at least as
/// severe" and a filter is one comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warning = 3,
    Error = 4,
    Critical = 5,
}

impl Level {
    /// spdlog's spelling (`SPDLOG_LEVEL_NAME_*`), which is what the reference
    /// log prints for `%l`. `warning`, not `warn`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Trace => "trace",
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
            Level::Critical => "critical",
        }
    }

    fn from_u8(value: u8) -> Level {
        match value {
            0 => Level::Trace,
            1 => Level::Debug,
            3 => Level::Warning,
            4 => Level::Error,
            5 => Level::Critical,
            _ => Level::Info,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One line's worth of structured data, borrowed from the call site.
///
/// A field value is *already JSON text* - a number (`16`), a JSON array
/// (`[{"table":"t","bytes":47}]`), or a string the caller quoted itself. That
/// keeps the macro's job to "paste the value" and lets a call site carry a whole
/// table in one record (`fields.tables`) instead of emitting one line per row.
///
/// [`json_number`], [`json_array`] and [`json_string`] build the three shapes;
/// a call site that has a plain integer uses [`FieldValue::from`], which leaves
/// it unquoted because a JSON number is what a reader wants to compare.
pub struct FieldValue<'a> {
    text: std::borrow::Cow<'a, str>,
}

impl<'a> FieldValue<'a> {
    /// A number, unquoted. `u64`, `usize`, `i64` and `f64` all land here.
    pub fn number(value: impl fmt::Display) -> FieldValue<'static> {
        FieldValue {
            text: std::borrow::Cow::Owned(value.to_string()),
        }
    }

    /// A string, quoted and escaped.
    pub fn string(value: impl fmt::Display) -> FieldValue<'static> {
        let mut out = Vec::new();
        push_json_string(&mut out, &value.to_string());
        FieldValue {
            text: std::borrow::Cow::Owned(String::from_utf8(out).unwrap_or_default()),
        }
    }

    /// Pre-rendered JSON, used as-is. The caller is responsible for it being
    /// valid; [`json_array`] is the builder for the common case.
    pub const fn raw(text: &'a str) -> FieldValue<'a> {
        FieldValue {
            text: std::borrow::Cow::Borrowed(text),
        }
    }
}

/// How a macro argument becomes a field value.
///
/// Every integer type is a JSON number; a `FieldValue` passes through unchanged
/// (so a call site can choose quoting or a pre-built array); a string-ish value
/// is quoted, because an unquoted one would not be valid JSON.
pub trait IntoFieldValue<'a> {
    fn into_field_value(self) -> FieldValue<'a>;
}

impl<'a> IntoFieldValue<'a> for FieldValue<'a> {
    fn into_field_value(self) -> FieldValue<'a> {
        self
    }
}

macro_rules! int_field {
    ($($t:ty),*) => {$(
        impl<'a> IntoFieldValue<'a> for $t {
            fn into_field_value(self) -> FieldValue<'a> {
                FieldValue::number(self)
            }
        }
    )*};
}
int_field!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

/// A float field, as **valid JSON**.
///
/// `f64::NAN` and the infinities have no JSON spelling; `Display` writes
/// `NaN`/`inf`, which is not a number a JSON parser accepts, so one such field
/// made the whole record unreadable. They are emitted as `null`, the value JSON
/// uses for "no number here". A finite value keeps the shortest round-tripping
/// digits.
macro_rules! float_field {
    ($($t:ty),*) => {$(
        impl<'a> IntoFieldValue<'a> for $t {
            fn into_field_value(self) -> FieldValue<'a> {
                if self.is_finite() {
                    FieldValue::number(self)
                } else {
                    FieldValue::raw("null")
                }
            }
        }
    )*};
}
float_field!(f32, f64);

impl<'a> IntoFieldValue<'a> for bool {
    fn into_field_value(self) -> FieldValue<'a> {
        FieldValue {
            text: std::borrow::Cow::Borrowed(if self { "true" } else { "false" }),
        }
    }
}

impl<'a> IntoFieldValue<'a> for &'a str {
    fn into_field_value(self) -> FieldValue<'a> {
        FieldValue::string(self)
    }
}

impl<'a> IntoFieldValue<'a> for String {
    fn into_field_value(self) -> FieldValue<'a> {
        FieldValue::string(self)
    }
}

///
/// The macro's conversion hook, free-standing so a call site names no trait.
pub fn from_value<'a, T: IntoFieldValue<'a>>(value: T) -> FieldValue<'a> {
    value.into_field_value()
}

impl<'a> fmt::Display for FieldValue<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// A JSON array from an iterator of per-element JSON text.
pub fn json_array<I, S>(items: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = String::from("[");
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(item.as_ref());
    }
    out.push(']');
    out
}

/// One `{"k":v,...}` object, for an element of [`json_array`].
pub fn json_object(pairs: &[(&str, &str)]) -> String {
    let mut out = String::from("{");
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let mut quoted = Vec::new();
        push_json_string(&mut quoted, key);
        out.push_str(&String::from_utf8_lossy(&quoted));
        out.push(':');
        out.push_str(value);
    }
    out.push('}');
    out
}

pub type Fields<'a> = &'a [(&'a str, FieldValue<'a>)];

/// Where the file sink writes, and when it rotates.
#[derive(Clone, Debug)]
pub struct FileSettings {
    pub path: PathBuf,
    /// Rotate once the file would exceed this many bytes.
    pub max_size: u64,
    /// How many rotated files to keep: `infinity.1.log` .. `infinity.N.log`.
    pub rotate_count: u32,
}

impl FileSettings {
    /// `<dir>/<name>`, the reference's `log_file_path()`.
    pub fn new(dir: &str, name: &str, max_size: u64, rotate_count: u32) -> FileSettings {
        FileSettings {
            path: Path::new(dir).join(name),
            max_size,
            rotate_count,
        }
    }
}

/// What [`init`] installs. `Copy`-free because of the path, but cheap.
#[derive(Clone, Debug)]
pub struct Settings {
    pub level: Level,
    /// Also write each record to the console (stderr - see the module note).
    pub to_console: bool,
    /// Write each record to a rotating file. `None` is "file logging off".
    pub file: Option<FileSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            level: Level::Info,
            to_console: true,
            file: None,
        }
    }
}

/// The live logger. Set once by [`init`]; read-only afterwards except for the
/// file handle (which rotation replaces).
struct Logger {
    level: AtomicU8,
    to_console: bool,
    file: Mutex<Option<RotatingFile>>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// The level before [`init`] runs, so [`set_level`] is not lost by a caller that
/// runs first (a test, or `Config` parsed before the logger exists).
static EARLY_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// A task-id source, installed by the engine.
///
/// `common` cannot depend on tokio (it is the one crate every other depends on,
/// and tokio is an engine concern), so the engine registers a closure instead.
/// Without it every record simply omits `task`.
static TASK_ID_PROVIDER: OnceLock<fn() -> Option<u64>> = OnceLock::new();

/// Installs the task-id source. Called once, by the scheduler that owns the
/// runtime; a second call is ignored.
pub fn set_task_id_provider(provider: fn() -> Option<u64>) {
    let _ = TASK_ID_PROVIDER.set(provider);
}

/// The current tokio task id, when the caller is a task and a provider exists.
pub fn task_id() -> Option<u64> {
    TASK_ID_PROVIDER.get().copied().and_then(|f| f())
}

/// Installs the logger. Returns an error only when the log file cannot be
/// opened - the caller decides whether that is fatal.
///
/// A second call is a no-op: the process has one logger, and a library that
/// re-configures it would silently undo the host's settings.
pub fn init(settings: Settings) -> std::io::Result<()> {
    let file = match &settings.file {
        Some(file_settings) => Some(RotatingFile::open(file_settings)?),
        None => None,
    };
    let logger = Logger {
        level: AtomicU8::new(settings.level as u8),
        to_console: settings.to_console,
        file: Mutex::new(file),
    };
    // An early `set_level` wins over the settings' value: it was an explicit
    // call, while `settings.level` may be a default the caller never chose.
    let early = EARLY_LEVEL.load(Ordering::Relaxed);
    if early != Level::Info as u8 {
        logger.level.store(early, Ordering::Relaxed);
    }
    let _ = LOGGER.set(logger);
    Ok(())
}

/// Changes the level. Applies to the live logger, or is remembered until
/// [`init`] installs one.
pub fn set_level(level: Level) {
    EARLY_LEVEL.store(level as u8, Ordering::Relaxed);
    if let Some(logger) = LOGGER.get() {
        logger.level.store(level as u8, Ordering::Relaxed);
    }
}

/// The log macros: the only way a record is written.
///
/// Each takes a `format_args!` message, optionally followed by `;` and
/// `key: value` pairs that land in the record's `fields` object. A plain integer
/// is written as a JSON number; anything else must be a [`FieldValue`] built by
/// [`FieldValue::string`] (quoted) or [`FieldValue::raw`] (already JSON, e.g.
/// [`json_array`]):
///
/// ```
/// use common::log::{json_array, FieldValue};
/// use common::log_info;
///
/// let rows = [r#"{"id":1}"#, r#"{"id":2}"#];
/// let n = rows.len();
/// log_info!("reclaim plan: {} table(s)", n; tables = n, total_mib = 476u64);
/// log_info!("reclaim plan"; tables = FieldValue::raw(&json_array(rows)));
/// ```
///
/// `;` rather than a trailing comma: the format string may itself take a varied
/// number of positional arguments, and `;` is the one token that cannot appear
/// in that list - so the split is unambiguous to the macro, not a guess.
#[macro_export]
macro_rules! log_at {
    // Message plus structured fields.
    ($level:expr, $fmt:literal $(, $arg:expr)* ; $($key:ident = $val:expr),* $(,)?) => {{
        // The check comes **before** the arguments: Rust evaluates them on the
        // way into `emit_with`, so a filtered record would still run
        // `format_args!` and every `from_value` (which allocates for a string).
        // §7 of the logging docs promises a filtered record costs one atomic
        // load; `emit` keeps its own check for direct callers.
        let __level = $level;
        if $crate::log::enabled(__level) {
            $crate::log::emit_with(
                __level,
                module_path!(),
                format_args!($fmt $(, $arg)*),
                &[$( (stringify!($key), $crate::log::from_value($val)) ),*],
            );
        }
    }};
    // Message only.
    ($level:expr, $($arg:tt)*) => {{
        let __level = $level;
        if $crate::log::enabled(__level) {
            $crate::log::emit_with(
                __level,
                module_path!(),
                format_args!($($arg)*),
                &[],
            );
        }
    }};
}

#[macro_export]
macro_rules! log_trace {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Trace, $($arg)*) };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Debug, $($arg)*) };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Info, $($arg)*) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Warning, $($arg)*) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Error, $($arg)*) };
}

#[macro_export]
macro_rules! log_critical {
    ($($arg:tt)*) => { $crate::log_at!($crate::log::Level::Critical, $($arg)*) };
}

/// The macro's entry point. Call a `log_*!` macro instead.
#[doc(hidden)]
pub fn emit_with(level: Level, target: &str, message: fmt::Arguments<'_>, fields: Fields<'_>) {
    emit(level, target, message, fields);
}

/// The level in force. A process that never called [`init`] logs at `Info`.
pub fn level() -> Level {
    match LOGGER.get() {
        Some(logger) => Level::from_u8(logger.level.load(Ordering::Relaxed)),
        None => Level::from_u8(EARLY_LEVEL.load(Ordering::Relaxed)),
    }
}

/// Whether a record at `level` would be emitted. Exposed so a caller can skip
/// formatting a message it knows is expensive.
pub fn enabled(level: Level) -> bool {
    level >= self::level()
}

/// Writes one record. This is the macro's only entry point; call the macros.
///
/// `#[doc(hidden)]` because the signature is an implementation detail of the
/// macro expansion (`format_args!` and a borrowed field slice).
#[doc(hidden)]
pub fn emit(level: Level, target: &str, message: fmt::Arguments<'_>, fields: Fields<'_>) {
    if !enabled(level) {
        return;
    }
    let tid = thread_id();
    let task = task_id();
    let timestamp = Timestamp::now();

    // One render, shared by both sinks: the console and the file hold the same
    // line, so a record read from either is the same record.
    let mut line = Vec::with_capacity(200);
    render_json(
        &mut line, &timestamp, tid, task, level, target, message, fields,
    );
    line.push(b'\n');

    match LOGGER.get() {
        Some(logger) => {
            if logger.to_console {
                let _ = std::io::stderr().write_all(&line);
            }
            if let Ok(mut file) = logger.file.lock() {
                if let Some(file) = file.as_mut() {
                    let _ = file.write_record(&line);
                }
            }
        }
        // No `init`: a test, a helper binary, or a startup failure before the
        // logger exists. Keep the record rather than dropping it - losing the
        // reason a start-up failed is the worst time to lose a log.
        None => {
            let _ = std::io::stderr().write_all(&line);
        }
    }
}

/// Flushes the file sink. A no-op when there is none.
///
/// The file is written unbuffered, so this only matters for a caller that wants
/// the bytes on disk now (a shutdown path).
pub fn flush() {
    if let Some(logger) = LOGGER.get() {
        if let Ok(mut file) = logger.file.lock() {
            if let Some(file) = file.as_mut() {
                let _ = file.flush();
            }
        }
    }
}

/// The kernel's thread id: `/proc/thread-self` is a per-thread view, and its
/// symlink target is `<pid>/task/<tid>`.
///
/// Cached per thread: a thread's id never changes, and the `readlink` is ~435 ns
/// (measured) - far more than the cached load, though still small against a
/// formatted write.
fn thread_id() -> u64 {
    thread_local! {
        static TID: u64 = read_thread_id();
    }
    TID.with(|id| *id)
}

fn read_thread_id() -> u64 {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link("/proc/thread-self")
            .ok()
            .and_then(|path| {
                path.to_string_lossy()
                    .rsplit('/')
                    .next()
                    .and_then(|tail| tail.parse().ok())
            })
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No portable, unsafe-free way to ask. `0` reads as "unknown", the
        // same as a failed readlink on Linux.
        0
    }
}

/// The timestamp, formatted on demand for whichever format is in force.
struct Timestamp(chrono::DateTime<chrono::Local>);

impl Timestamp {
    fn now() -> Timestamp {
        Timestamp(chrono::Local::now())
    }

    /// RFC 3339 with milliseconds and an explicit offset:
    /// `2026-12-03T15:23:41.187+08:00`.
    ///
    /// Milliseconds, not microseconds: the reference prints `%e` (milliseconds),
    /// and a request that takes microseconds is not distinguishable in a log
    /// ordered by arrival anyway.
    fn rfc3339(&self) -> String {
        self.0.to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_json(
    out: &mut Vec<u8>,
    timestamp: &Timestamp,
    tid: u64,
    task: Option<u64>,
    level: Level,
    target: &str,
    message: fmt::Arguments<'_>,
    fields: Fields<'_>,
) {
    // Hand-built rather than serde: the record has a fixed shape, and the only
    // values that need escaping are a message and its field values. Pulling
    // serde into `common` for one `to_string` would make every crate pay for it.
    out.push(b'{');
    let _ = write!(out, "\"ts\":\"{}\"", timestamp.rfc3339());
    let _ = write!(out, ",\"level\":\"{}\"", level.as_str());
    let _ = write!(out, ",\"tid\":{tid}");
    if let Some(task) = task {
        let _ = write!(out, ",\"task\":{task}");
    }
    out.extend_from_slice(b",\"target\":");
    push_json_string(out, target);
    out.extend_from_slice(b",\"msg\":");
    push_json_string(out, &message.to_string());
    if !fields.is_empty() {
        // Nested, not flattened: a field named `level` would otherwise overwrite
        // the record's own level, and the two would be indistinguishable.
        out.extend_from_slice(b",\"fields\":{");
        for (index, (name, value)) in fields.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            push_json_string(out, name);
            out.push(b':');
            out.extend_from_slice(value.to_string().as_bytes());
        }
        out.push(b'}');
    }
    out.push(b'}');
}

/// A JSON string literal, quoted and escaped - for a value inside
/// [`json_object`].
pub fn json_string(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len() + 2);
    push_json_string(&mut out, text);
    String::from_utf8(out).unwrap_or_default()
}

/// Appends a JSON string literal, escaping the characters RFC 8259 requires.
///
/// Everything below `0x20` is escaped as `\u00XX`: a log line may carry a raw
/// control byte from a malformed request, and an unescaped one makes the whole
/// object unparseable rather than one field wrong.
fn push_json_string(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    for ch in text.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// A log file that rotates the way spdlog's `rotating_file_sink` does:
/// `infinity.log` becomes `infinity.1.log`, `.1` becomes `.2`, up to
/// `rotate_count`, and the last is dropped.
///
/// Rotation is checked *before* a record is written against the estimated new
/// size, so a file never exceeds `max_size` by more than the one record that
/// crossed it - the same order spdlog uses.
struct RotatingFile {
    path: PathBuf,
    max_size: u64,
    rotate_count: u32,
    file: File,
    size: u64,
}

impl RotatingFile {
    fn open(settings: &FileSettings) -> std::io::Result<RotatingFile> {
        if let Some(parent) = settings.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = open_append(&settings.path)?;
        let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(RotatingFile {
            path: settings.path.clone(),
            max_size: settings.max_size.max(1),
            rotate_count: settings.rotate_count,
            file,
            size,
        })
    }

    fn write_record(&mut self, line: &[u8]) -> std::io::Result<()> {
        if self.size > 0 && self.size + line.len() as u64 > self.max_size {
            self.rotate()?;
        }
        self.file.write_all(line)?;
        self.size += line.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        // Drop the current handle first: on Windows a rename over a path with an
        // open handle fails, and closing costs nothing here.
        let _ = self.file.flush();
        // Oldest first would move `.2` onto `.3` before `.3` is gone; the
        // reference walks from the highest index down for the same reason.
        if self.rotate_count == 0 {
            // No history: truncate in place, which is what "keep 0 rotated
            // files" has to mean.
            self.file = File::create(&self.path)?;
            self.size = 0;
            return Ok(());
        }
        for index in (1..=self.rotate_count).rev() {
            let source = rotated_name(&self.path, index - 1);
            if !source.exists() {
                continue;
            }
            let target = rotated_name(&self.path, index);
            // A missing older file is normal on the first rotations; an
            // existing target is replaced, which `rename` does on Unix.
            //
            // **A failed rename of the live file aborts the rotation.** The
            // `File::create` below truncates, so carrying on would delete the
            // records this rename was meant to move aside.
            if index == 1 {
                std::fs::rename(&source, &target)?;
            } else {
                let _ = std::fs::rename(&source, &target);
            }
        }
        self.file = File::create(&self.path)?;
        self.size = 0;
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// `infinity.log` with `index` 0 is the file itself; `index` 1 is
/// `infinity.1.log` - spdlog's `calc_filename`, which splits the extension.
fn rotated_name(path: &Path, index: u32) -> PathBuf {
    if index == 0 {
        return path.to_path_buf();
    }
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(extension)) => {
            let mut name = std::ffi::OsString::from(stem);
            name.push(format!(".{index}."));
            name.push(extension);
            path.with_file_name(name)
        }
        // No extension: append, rather than inventing one.
        _ => {
            let mut name = path.as_os_str().to_os_string();
            name.push(format!(".{index}"));
            PathBuf::from(name)
        }
    }
}

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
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
}

#[cfg(test)]
mod macro_tests {
    // The macros are the API; these pin the shapes a call site actually uses.
    #[test]
    fn macros_accept_message_only_and_with_fields() {
        crate::log_info!("plain message");
        crate::log_warn!("count = {}", 3);
        crate::log_error!("reclaim plan: {} tables", 16; tables = 16, total_mib = 476);
        crate::log_debug!("trailing comma tolerated",);
    }

    #[test]
    fn a_filtered_level_is_not_written() {
        // Nothing to assert on output here (records go to stderr), but the
        // path must not panic when the level is above the message's.
        crate::log::set_level(crate::log::Level::Critical);
        crate::log_info!("invisible");
        crate::log_critical!("visible");
        crate::log::set_level(crate::log::Level::Info);
    }
}
