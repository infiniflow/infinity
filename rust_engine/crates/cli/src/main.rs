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

//! `infinity` — the engine's single binary.
//!
//! The reference's surface is reproduced as-is: with no subcommand,
//! `infinity [-f <config>] [-m]` starts the Thrift, HTTP and PostgreSQL front
//! ends on one engine (C++ `src/bin/infinity_main.cpp`). Everything below is the rewrite's
//! extension — drivers used for byte-alignment and benchmarks — and is not part
//! of the reference CLI.
//!
//! Extensions (`infinity <command> <dir> [args...]`):
//!   serve            Thrift + HTTP front ends on <dir>
//!   query            run SQL against <dir>
//!   create-table, list-tables, put, get, recover, dump-catalog, smoke
//!   import-csv, bench, knn-bench, fulltext-bench, conformance

#![forbid(unsafe_code)]

mod config;
mod fulltext_bench;
mod write_bench;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use catalog::Catalog;
use executor::{Engine, QueryResult};

// The process allocator. Linking one of these two crates is what selects it;
// nothing in this file names it, so an `use` keeps the linker from dropping the
// dependency as unused.
#[cfg(feature = "jemalloc-prof")]
use alloc_jemalloc as _;
#[cfg(feature = "shipped-allocator")]
use alloc_mimalloc as _;
use storage::{MetaStore, RocksMetaStore};
use txn::TxnManager;

fn catalog_dir(dir: &Path) -> PathBuf {
    dir.join("catalog")
}
fn wal_path(dir: &Path) -> PathBuf {
    dir.join("wal").join("wal.log")
}

/// Opens the catalog's RocksDB.
///
/// Blocking on purpose - it opens files and replays a log - so it runs on the
/// blocking pool instead of a runtime worker (§7.8).
async fn open_catalog(dir: PathBuf) -> common::Result<Catalog> {
    executor::scheduler()
        .spawn_blocking(move || Catalog::open(catalog_dir(&dir)))
        .await
}

/// Opens the transaction manager: one RocksDB for the catalog and every other
/// record, like the engine. Blocking for the same reason as [`open_catalog`].
async fn open_txn(dir: PathBuf) -> common::Result<(TxnManager, Arc<dyn MetaStore>)> {
    // No `spawn_blocking`: the WAL open is async now, so there is no long
    // blocking call left to move. The catalog's RocksDB open and one
    // `create_dir_all` stay synchronous - both are the reference's own
    // `KVInstance::Init`, and a `mkdir` is a single syscall.
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(catalog_dir(&dir))?);
    std::fs::create_dir_all(dir.join("wal")).map_err(|e| common::Error::Io {
        path: dir.join("wal"),
        source: e,
    })?;
    let m = TxnManager::open(wal_path(&dir), store.clone()).await?;
    Ok((m, store))
}

/// The rewrite's extensions. Anything else on the command line is the
/// reference's own surface (`[-f <config>] [-m]`) and starts the servers.
const SUBCOMMANDS: &[&str] = &[
    "serve",
    "query",
    "put",
    "get",
    "recover",
    "dump-catalog",
    "import-csv",
    "bench",
    "write-bench",
    "knn-bench",
    "fulltext-bench",
    "conformance",
    "create-table",
    "list-tables",
    "smoke",
];

/// The three commands that exist to poke at a directory **without** starting a
/// server: create a table, list what a catalog holds, and run the end-to-end
/// self check.
///
/// They are this port's own, with no counterpart in the C++ tree, so they are
/// listed apart from the engine's surface rather than presented as features.
/// They touch nothing the engine does not: `create-table` and `list-tables`
/// open the same `Catalog`, and `smoke` drives `TxnManager` exactly as a host
/// does - which is what makes them useful when a table "exists but cannot be
/// read" and starting a server to ask would be the slow way round.
const DEBUG_SUBCOMMANDS: &[&str] = &["create-table", "list-tables", "smoke"];

fn usage_text() -> String {
    let engine = SUBCOMMANDS
        .iter()
        .filter(|c| !DEBUG_SUBCOMMANDS.contains(c))
        .copied()
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "usage: infinity [-f <config>] [-m]\n       infinity <{engine}> <dir> [args...]\n\
         \n       debug, no server: infinity <{}> <dir> [args...]",
        DEBUG_SUBCOMMANDS.join("|")
    )
}

fn usage() -> ! {
    // Not a log record: this is the command's own help, printed for the person
    // who typed it, and it has to appear even when `log_to_stdout = false`.
    eprintln!("{}", usage_text());
    std::process::exit(2);
}

/// Reads `key = "value"` out of a TOML text without pulling in a parser.
///
/// A trailing `# comment` is dropped, and only outside a quoted string: an
/// operator who writes `buffer_manager_size = "512MB" # container budget`
/// means the size, and the stricter validation below would otherwise reject the
/// whole line and refuse to start. A `#` inside the quotes stays part of the
/// value.
fn toml_value(text: &str, key: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(key) && l[key.len()..].trim_start().starts_with('='))?;
    let (_, value) = line.split_once('=')?;
    Some(
        strip_toml_comment(value)
            .trim()
            .trim_matches('"')
            .to_string(),
    )
}

/// Everything before an unquoted `#`, with a quoted run kept verbatim.
fn strip_toml_comment(value: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (at, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &value[..at],
            _ => {}
        }
    }
    value
}

/// The reference's default invocation: `infinity [-f <config>] [-m]` starts the
/// A `[storage]` path knob, or `None` when the config leaves it empty.
///
/// `catalog_dir` and `snapshot_dir` are the two settings whose default is
/// positional (under the data root) rather than a value in the table, so an
/// absent or blank entry has to stay distinguishable from an explicit path.
fn configured_path(text: &str, key: &str) -> Option<PathBuf> {
    toml_value(text, key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Thrift and HTTP front ends on one engine. The data root is the parent of
/// `persistence_dir`; with no config the reference's built-in defaults apply.
/// Starts the three front ends on the engine's runtime.
///
/// **Async**, like everything the CLI runs. The engine is opened through
/// `open_async`, so the startup recovery (WAL replay, block hydration, the
/// startup checkpoint) awaits instead of parking a thread, and the Thrift front
/// end is awaited in place rather than entered through a `block_on_runtime`.
async fn serve_from_config(path: Option<&str>, maintenance: bool) -> common::Result<()> {
    let text = match path {
        Some(path) => std::fs::read_to_string(path).map_err(|e| common::Error::Io {
            path: PathBuf::from(path),
            source: e,
        })?,
        None => String::new(),
    };
    let persistence =
        toml_value(&text, "persistence_dir").unwrap_or_else(|| "/var/infinity/persistence".into());
    let root = Path::new(&persistence)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/var/infinity"));
    for sub in ["catalog", "persistence", "wal", "log", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).map_err(|e| common::Error::Io {
            path: root.join(sub),
            source: e,
        })?;
    }
    let host = toml_value(&text, "server_address").unwrap_or_else(|| "0.0.0.0".into());
    let client_port = toml_value(&text, "client_port").unwrap_or_else(|| "23817".into());
    let http_port = toml_value(&text, "http_port").unwrap_or_else(|| "23820".into());
    let addr = std::env::var("INFINITY_BIND").unwrap_or_else(|_| format!("{host}:{client_port}"));
    let http_addr =
        std::env::var("INFINITY_HTTP_BIND").unwrap_or_else(|_| format!("{host}:{http_port}"));
    // `storage_type = "minio"`: the C++-format data files live in the bucket and
    // are downloaded before recovery, then kept in sync at every checkpoint.
    let storage_type = toml_value(&text, "storage_type").unwrap_or_default();
    let object_store = if storage_type.eq_ignore_ascii_case("minio") {
        let endpoint = toml_value(&text, "url").unwrap_or_default();
        let bucket = toml_value(&text, "bucket_name").unwrap_or_default();
        let https = toml_value(&text, "enable_https").unwrap_or_default();
        if endpoint.is_empty() || bucket.is_empty() {
            eprintln!("object store: url/bucket_name missing; keeping data local");
            None
        } else {
            let client = storage::s3::S3Client::new(storage::s3::S3Config {
                endpoint,
                bucket,
                access_key: toml_value(&text, "access_key").unwrap_or_default(),
                secret_key: toml_value(&text, "secret_key").unwrap_or_default(),
                https: https.eq_ignore_ascii_case("true"),
            });
            match client.ensure_bucket() {
                Ok(()) => Some(Arc::new(client)),
                Err(e) => {
                    common::log_warn!("object store: {e}; keeping data local");
                    None
                }
            }
        }
    } else {
        None
    };
    if let Some(client) = &object_store {
        // Every tree the checkpoints upload has to come back, not only the
        // C++-format `data/`: the catalog holds the tables, so restoring `data/`
        // alone opens an empty engine in which the block files have nothing to
        // belong to.
        for (dir, prefix) in [("data", "data"), ("catalog", "catalog")] {
            match storage::s3::restore_tree(client, &root.join(dir), prefix) {
                Ok(n) if n > 0 => println!("object store: restored {n} {prefix} file(s) from s3"),
                Ok(_) => {}
                Err(e) => common::log_error!("object store: restoring {prefix} failed: {e}"),
            }
        }
    }
    // `[storage] persistence_format = "reference"`: publish the data files the
    // way the reference's `PersistenceManager` does (`pm|object|` records plus
    // one packed object under `persistence_dir`), and materialise them again on
    // open. That is the layout a bucket holds, so a directory written this way
    // is what the other engine reads from its object store.
    let object_dir = if toml_value(&text, "persistence_format")
        .unwrap_or_default()
        .eq_ignore_ascii_case("reference")
    {
        Some(root.join("persistence"))
    } else {
        None
    };
    // `[storage] snapshot_dir`: one directory per snapshot name
    // (`Config::SnapshotDir()`).
    let snapshot_dir = configured_path(&text, "snapshot_dir");
    let options = executor::EngineOptions {
        object_dir,
        snapshot_dir,
        catalog_dir: configured_path(&text, "catalog_dir"),
        ..Default::default()
    };
    let engine = Arc::new(Engine::open_async(&root, options).await?);
    if let Some(client) = object_store {
        engine.set_object_store(client);
    }
    configure_server(&engine, &text, maintenance).await?;
    // The reference starts both front ends on the same storage
    // (`infinity_main.cpp`: `http_server.Start(...)` next to `StartThriftServer()`).
    // All three front ends share **one** runtime (the engine's), so the process
    // runs one worker pool instead of four: each front end is a task, an idle
    // connection is a future, and the statements run on the engine's scheduler.
    let http = server::http::HttpServer::bind(&http_addr, engine.clone())?;
    // The readiness handshake stays on stdout **and** goes to the log: a
    // supervisor and the soak scripts watch stdout for it (`grep -q "serving
    // on"`), while an operator reads it in the log file. `log_to_stdout = false`
    // must not take the handshake away, so this is a `println!` beside the
    // record rather than instead of it.
    let http_addr = http.local_addr()?;
    println!("http listening on {http_addr}");
    common::log_info!("http listening on {http_addr}");
    executor::scheduler().spawn_task(http.serve());
    // The reference serves the PostgreSQL wire protocol too
    // (`pg_server.Run()` on `[network] postgres_port`). A port already taken by
    // a real PostgreSQL must not take the engine down, so a failed bind only
    // disables this front end.
    let pg_port = toml_value(&text, "postgres_port").unwrap_or_else(|| "5432".into());
    let pg_addr = std::env::var("INFINITY_PG_BIND").unwrap_or_else(|_| format!("{host}:{pg_port}"));
    match server::pg::PgServer::bind(&pg_addr, engine.clone()) {
        Ok(pg) => {
            let pg_addr = pg.local_addr()?;
            println!("postgres listening on {pg_addr}");
            common::log_info!("postgres listening on {pg_addr}");
            executor::scheduler().spawn_task(pg.serve());
        }
        Err(e) => common::log_warn!("postgres front end disabled: {e}"),
    }
    let server = server::Server::bind_with_engine(&addr, engine.clone())?;
    let serving_addr = server.local_addr()?;
    println!("serving on {serving_addr}");
    common::log_info!("serving on {serving_addr}");
    // The Thrift front end is awaited **in place**: this future is the main
    // task, so its accept loop and the other two front ends share the workers
    // without a second entry into the runtime. `select!` rather than a bare
    // `.await`: SIGTERM's default disposition kills the process before anything
    // after the await could run, so the signal has to stop the accept loop for
    // the shutdown below to be reachable at all.
    tokio::select! {
        _ = server.serve() => {}
        _ = shutdown_signal() => {}
    }
    // The embedded host's shutdown, which a server did not have
    // (`docs/checkpoint.md` §5 item 6). Without it a stopped server's last
    // writes stay in memory: the next open replays them from the WAL and
    // rebuilds them into every index, and a table the periodic checkpoint never
    // happened to seal carries the whole session's gap.
    if engine.has_work_since_checkpoint().await {
        engine.set_flush_dumps_mem_index(true);
        if let Err(e) = engine.flush().await {
            common::log_error!("shutdown: final checkpoint failed: {e}");
        }
    }
    // The secondary tails, always: writing one reads no row, and sealing it is
    // what lets the next open skip a scan of the whole table.
    engine.dump_secondary_indexes().await;
    // `WalManager::Cleanup` is the only path that removes a sealed segment, and
    // normally the background trigger runs it. Stopping is the other moment it
    // matters: without it the log keeps every segment it ever wrote.
    if let Err(e) = engine.cleanup().await {
        common::log_error!("shutdown: final cleanup failed: {e}");
    }
    common::log::flush();
    Ok(())
}

/// Resolves on SIGINT or SIGTERM, whichever arrives first.
///
/// A supervisor stops a server with SIGTERM, and the default disposition ends
/// the process immediately - which is why the shutdown dump was unreachable.
/// The handler is installed when this future is first polled, i.e. after the
/// front ends are bound.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            // Without a handler the process keeps the default behaviour, which
            // is exactly what it did before this function existed.
            return std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn configure_server(
    engine: &Arc<Engine>,
    text: &str,
    maintenance: bool,
) -> common::Result<()> {
    // One pass through `Config` first: it is the parser that owns the key set,
    // the defaults and the validation, so the values `SHOW CONFIGS` reports are
    // the ones this file actually resolved rather than a second set of literals
    // maintained beside it. `Config::init` on the same text is what the tests
    // exercise, so a config that loads there is the one that reports here.
    let mut resolved = config::Config::default();
    resolved
        .apply_text(text)
        .map_err(|e| common::Error::Invalid(format!("config: {e:?}")))?;
    // The logger is installed before anything else reports: every record after
    // this point carries the configured level, format and sink, and the warnings
    // this function emits below land in the file too.
    install_logger(&resolved);
    // An entry this build does not know, or a value it cannot take, was skipped
    // while loading rather than failing the startup - an operator's config is
    // written against whichever version they had, and refusing to boot over a
    // dropped knob is worse than running without it. It must be audible though:
    // otherwise the setting silently does nothing. One line covers all of them,
    // because a config from another release can produce many.
    if let Some(line) = resolved.warnings_line() {
        common::log_warn!("{line}");
    }
    engine.seed_config(resolved.config_values());
    // `[wal] wal_flush` / `flush_method_at_commit`: `Config` already validated it
    // while loading and restored the default for a bad entry, so this parse
    // cannot fail - but it is a `Result`, and unwrapping at startup is worse than
    // falling back, which also keeps the policy above ("skip the bad line") true
    // for the one setting that is read here rather than from the map.
    let wal_flush = txn::WalFlush::parse(resolved.wal_flush()).unwrap_or(txn::DEFAULT_WAL_FLUSH);
    engine.set_wal_flush(wal_flush);
    // `[buffer] buffer_manager_size`, already resolved by `Config`: the file's
    // value, or 90% of physical memory when it names none. Always a number -
    // the reclaimer compares the process's resident size against it, so a
    // config-less server must still be governed (that is what the shipped
    // configs pinning 4GB on a 30 GiB host used to prevent).
    let buffer_size = resolved.buffer_manager_size();
    engine.set_buffer_budget(usize::try_from(buffer_size).unwrap_or(usize::MAX));
    engine.set_memory_limit(buffer_size as u64);
    // `[storage] mem_index_capacity` — rows an in-memory index holds before it
    // is dumped into a sealed chunk (the reference defaults to 65536 rows).
    let capacity = toml_value(text, "mem_index_capacity")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(64 * 1024);
    engine.set_memindex_capacity(capacity);
    // `[storage] flush_dumps_mem_index` — `FLUSH DATA` also dumps every memory
    // index into its chunk. Off by default: the reference's flush is a bare
    // checkpoint, and the cross-engine byte gates compare directories after
    // `flush_data()`.
    let flush_dumps = matches!(
        toml_value(text, "flush_dumps_mem_index")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "true" | "1" | "on" | "yes"
    );
    engine.set_flush_dumps_mem_index(flush_dumps);
    let checkpoint = configured_interval(text, "checkpoint_interval")?
        .unwrap_or(config::DEFAULT_CHECKPOINT_INTERVAL_SECS);
    let cleanup = configured_interval(text, "cleanup_interval")?
        .unwrap_or(config::DEFAULT_CLEANUP_INTERVAL_SECS);
    // The same value `SHOW CONFIGS` reports: `Config` owns the default (120 s,
    // matching the shipped configs). Reading the text directly fell back to 0
    // when the file named no interval, which means "compaction off" to the
    // scheduler while the resolved-settings line still printed 120 s - a
    // config-less server silently never compacted and said otherwise.
    let compact = resolved.compact_interval();
    let optimize = configured_interval(text, "optimize_interval")?
        .unwrap_or(config::DEFAULT_OPTIMIZE_INTERVAL_SECS);
    if !maintenance {
        engine
            .start_background_tasks(
                std::time::Duration::from_secs(checkpoint),
                std::time::Duration::from_secs(cleanup),
                std::time::Duration::from_secs(compact),
                std::time::Duration::from_secs(optimize),
            )
            .await;
    }
    // The settings in force, once, at info level. Everything above has been
    // applied by now, so these are the numbers the process will act on - not
    // the file's text. It matters most for the two that are derived when the
    // file omits them: a deployment that inherits a memory ceiling it did not
    // ask for can see that here instead of inferring it from an OOM kill.
    //
    // `maintenance` skips the background loops above, so its line says so.
    let mode = if maintenance {
        "maintenance"
    } else {
        "serving"
    };
    // One line. The dump is something an operator greps out of a log or pastes
    // into a bug report, and 34 lines of prose is neither: a single JSON object
    // survives a copy-paste intact and a reader can pick a key out of it.
    log_info(&format!(
        "starting in {mode} mode; configuration in effect: {}",
        config::settings_json(&resolved.resolved_settings())
    ));
    // `vm.max_map_count` bounds how many files the mapping table may hold at
    // once. Coming in under it does not fail anything at startup - it fails a
    // wide scan later, as an `ENOMEM` on `mmap`, which reads as a query error
    // rather than the resource question it is. Elasticsearch's documented value
    // is 1048576; warn below that so the operator sees it in the log they
    // already read, not in a stack trace.
    if let Some(kernel) = storage::mapped::kernel_max_map_count() {
        const RECOMMENDED: usize = 1_048_576;
        if kernel < RECOMMENDED {
            common::log_warn!(
                "vm.max_map_count is {kernel}; a scan wide enough to map more \
                 files than that will fail with ENOMEM. {RECOMMENDED} is recommended \
                 (`sysctl -w vm.max_map_count={RECOMMENDED}`)";
                current = kernel as u64,
                recommended = RECOMMENDED as u64,
            );
        }
    }
    Ok(())
}

/// One `info` line.
///
/// The engine now has a logger (`common::log`), so this is a thin alias kept for
/// the start-up calls below: they run before `Config` is resolved, and a
/// `log_info!` there is simpler than a local subscriber. The level filter and
/// the format come from `[log]`, applied by [`install_logger`].
fn log_info(message: &str) {
    common::log_info!("{message}");
}

/// Applies `[log]` and installs the task-id source.
///
/// The task id is registered here because `common` cannot depend on tokio: the
/// engine hands it a closure that reads `tokio::task::try_id()`. Without the
/// runtime no task id exists, which is the `None` the record then omits.
///
/// A log file that cannot be opened is not fatal - the console sink may still
/// work, and refusing to boot over a log path is worse than logging to the
/// terminal.
fn install_logger(config: &config::Config) {
    common::log::set_task_id_provider(|| {
        // `Id` has no public accessor for its integer, but it `Display`s as one.
        tokio::task::try_id().and_then(|id| id.to_string().parse().ok())
    });
    if let Err(error) = common::log::init(config.log_settings()) {
        common::log_warn!(
            "cannot open the log file {}: {error}; logging to the console only",
            config.log_file_path()
        );
    }
}

/// `SELECT ROW_ID() FROM <table> SEARCH MATCH VECTOR (...)` — the statement
/// `knn_query_benchmark` issues (`topn_ = topk`, `ef` as an option).
fn knn_sql(table: &str, query: &[f32], topk: usize, ef: u64) -> String {
    let vec = query
        .iter()
        .map(|x| format!("{x:.6}"))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "SELECT ROW_ID() FROM {table} SEARCH MATCH VECTOR (col1, [{vec}], 'float', 'l2', {topk}) WITH (ef = {ef});"
    )
}

/// Reads an `fvecs` file: per record a `i32` dimension then that many `f32`.
fn read_fvecs(path: &str) -> common::Result<Vec<Vec<f32>>> {
    let bytes = std::fs::read(path).map_err(|e| common::Error::Io {
        path: PathBuf::from(path),
        source: e,
    })?;
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 4 <= bytes.len() {
        let dim = i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        if at + 4 * dim > bytes.len() {
            break;
        }
        let mut row = Vec::with_capacity(dim);
        for i in 0..dim {
            row.push(f32::from_le_bytes(
                bytes[at + 4 * i..at + 4 * i + 4].try_into().unwrap(),
            ));
        }
        at += 4 * dim;
        out.push(row);
    }
    Ok(out)
}

/// Reads an `ivecs` file (the SIFT ground truth): `i32` dimension then `i32`s.
fn read_ivecs(path: &str) -> common::Result<Vec<Vec<i32>>> {
    let bytes = std::fs::read(path).map_err(|e| common::Error::Io {
        path: PathBuf::from(path),
        source: e,
    })?;
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 4 <= bytes.len() {
        let dim = i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        if at + 4 * dim > bytes.len() {
            break;
        }
        let mut row = Vec::with_capacity(dim);
        for i in 0..dim {
            row.push(i32::from_le_bytes(
                bytes[at + 4 * i..at + 4 * i + 4].try_into().unwrap(),
            ));
        }
        at += 4 * dim;
        out.push(row);
    }
    Ok(out)
}

/// Parses a duration like `1s`, `500ms`, `1.5s` or `0s` into whole seconds.
///
/// `None` is an unparseable value or a positive one that rounds to zero: `"250ms"`
/// is a legitimate request for a sub-second sweep, and turning it into `0` would
/// silently disable the sweep instead. Zero itself stays `Some(0)` - it is the
/// explicit off switch.
fn parse_interval_secs(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return Some(0);
    }
    let (num, scale) = if let Some(v) = t.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = t.strip_suffix('s') {
        (v, 1.0)
    } else if let Some(v) = t.strip_suffix('m') {
        (v, 60.0)
    } else {
        (t, 1.0)
    };
    let value: f64 = num.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let secs = (value * scale).round() as u64;
    if secs == 0 && value > 0.0 {
        return None;
    }
    Some(secs)
}

/// The same for a duration setting.
fn configured_interval(text: &str, key: &str) -> common::Result<Option<u64>> {
    match toml_value(text, key) {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => parse_interval_secs(&raw).map(Some).ok_or_else(|| {
            common::Error::Invalid(format!(
                "[buffer] {key}: '{raw}' is not a duration (expected e.g. \"30s\", \"1m\" or \"0s\" to disable)"
            ))
        }),
    }
}

/// `[general] cpu_limit` from the `-f/--config` file, resolved before the
/// runtime exists.
///
/// `main` starts the process-wide scheduler before any config is parsed, and
/// the worker count is fixed when it does, so the one setting that sizes that
/// pool has to be read here first. Only an explicit, positive entry caps the
/// count: the built-in default is the CPU topology, which the scheduler already
/// applies, and a missing entry must not change it.
fn args_cpu_limit(args: &[String]) -> Option<usize> {
    let mut path = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(rest) = a.strip_prefix("--config=") {
            path = Some(rest.to_string());
        } else if a == "-f" || a == "--config" {
            if let Some(p) = args.get(i + 1) {
                path = Some(p.clone());
                i += 1;
            }
        }
        i += 1;
    }
    let text = std::fs::read_to_string(path?).ok()?;
    toml_value(&text, "cpu_limit")?
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `[general] cpu_limit`: the worker count is fixed when the scheduler
    // starts below, and the config is read only after that, so the limit is
    // resolved here first (M-`TaskScheduler::Init`: `min(cores, CPULimit)`).
    if let Some(limit) = args_cpu_limit(&args) {
        executor::set_worker_limit(limit);
    }
    // The process enters its runtime **exactly once**, here, and every command
    // below is a future driven by it. Nothing inside awaits a `block_on`: the
    // engine's runtime is the process's only one, and a nested `block_on` on it
    // panics ("Cannot start a runtime from within a runtime").
    //
    // `block_on_runtime` rather than `Runtime::block_on`: it enables the reactor
    // and the timer, which the protocol front ends need (`TcpListener::from_std`
    // and `tokio::time`).
    let code = executor::scheduler().block_on_runtime(async move {
        // `infinity [-f <config>] [-m]` is the reference's surface: no
        // subcommand, the servers start. A known subcommand selects the
        // rewrite's extension.
        match args.first().map(String::as_str) {
            Some(first) if SUBCOMMANDS.contains(&first) => run(&args).await,
            Some(first) if !first.starts_with('-') => usage(),
            _ => {
                let (config, maintenance) = match parse_serve_args(&args) {
                    Ok(v) => v,
                    Err(e) => {
                        common::log_error!("{e}");
                        usage();
                    }
                };
                serve_from_config(config.as_deref(), maintenance).await
            }
        }
    });
    // Stop the process-wide runtime **before** it would be left to static
    // destruction, and give its tasks a bounded time to finish.
    //
    // The front ends spawn a task per connection on this scheduler, so a
    // connection can still own the last `Arc<Engine>` when `serve_from_config`
    // returns; dropping that engine during static destruction calls
    // `rocksdb_close` after RocksDB's own statics are gone, which locks a
    // destroyed mutex and aborts (`pthread lock: Invalid argument`). Stopping
    // here cancels those tasks while everything they touch is still alive. The
    // wait is short: the engine's checkpoint and cleanup already ran above.
    executor::scheduler().shutdown(std::time::Duration::from_secs(5));
    if let Err(e) = code {
        common::log_error!("{e}");
        std::process::exit(1);
    }
}

/// `-f/--config <path>`, `--config=<path>`, `-m/--maintenance`, `-h/--help` —
/// the options `infinity_main.cpp` declares through CLI11.
fn parse_serve_args(args: &[String]) -> Result<(Option<String>, bool), String> {
    let mut config = None;
    let mut maintenance = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-f" | "--config" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| format!("{a} needs a config file path"))?;
                config = Some(path.clone());
            }
            "-m" | "--maintenance" => maintenance = true,
            "-h" | "--help" => {
                println!("{}", usage_text());
                std::process::exit(0);
            }
            _ if a.starts_with("--config=") => {
                config = Some(a["--config=".len()..].to_string());
            }
            _ => return Err(format!("unrecognised argument: {a}")),
        }
        i += 1;
    }
    Ok((config, maintenance))
}

/// Splits `serve`'s own arguments into its positionals and the `-f/--config`
/// value.
///
/// `parse_serve_args` only understands the flag set of the no-subcommand form:
/// it rejects anything that is not a flag, and `serve` carries `<dir>` and an
/// optional `host:port` in front of its options. So `serve` needs its own
/// walker, and it has to be **one** pass over both kinds: taken separately,
/// `serve /data -f c.toml 127.0.0.1:23817` would read `-f` as the address.
///
/// `-m/--maintenance` is accepted and has no effect here - `serve` starts the
/// servers unconditionally, which is what the flag selects in the reference.
fn parse_serve_subcommand(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut positionals = Vec::new();
    let mut config = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-f" | "--config" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    config = Some(path.clone());
                }
            }
            "-m" | "--maintenance" => {}
            _ if a.starts_with("--config=") => {
                config = Some(a["--config=".len()..].to_string());
            }
            _ => positionals.push(args[i].clone()),
        }
        i += 1;
    }
    (positionals, config)
}

/// The name the catalog stored for a table it just created.
///
/// The C++ key space records it **qualified** (`default_db.t`), while
/// `create_table` echoes the argument it was handed. Printing the argument made
/// `create-table` say `t1` and `list-tables` say `default_db.t1` about the same
/// table; both now report what a later read would.
fn stored_table_name(catalog: &Catalog, requested: &str, created: &str) -> String {
    catalog
        .get_table_by_name(requested)
        .ok()
        .flatten()
        .map(|meta| meta.name)
        .unwrap_or_else(|| created.to_string())
}

async fn run(args: &[String]) -> common::Result<()> {
    let cmd = args[0].as_str();
    let dir = PathBuf::from(&args[1]);
    match cmd {
        "create-table" => {
            let name = args.get(2).cloned().unwrap_or_else(|| "t".into());
            let cols_csv = args.get(3).cloned().unwrap_or_else(|| "c0".into());
            let columns: Vec<String> = cols_csv
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let c = open_catalog(dir.clone()).await?;
            let t = c.create_table(&name, &columns)?;
            c.flush()?;
            let stored = stored_table_name(&c, &name, &t.name);
            println!(
                "created table id={} name={stored} columns={:?}",
                t.id, t.columns
            );
            Ok(())
        }
        "list-tables" => {
            let c = open_catalog(dir.clone()).await?;
            for t in c.list_tables()? {
                println!("{} {} {:?}", t.id, t.name, t.columns);
            }
            Ok(())
        }
        "put" => {
            let k = args.get(2).cloned().unwrap_or_else(|| "k".into());
            let v = args.get(3).cloned().unwrap_or_else(|| "v".into());
            let (m, _) = open_txn(dir.clone()).await?;
            let mut t = m.begin();
            t.put(k.clone().into_bytes(), v.clone().into_bytes());
            let ts = m.commit(t).await?;
            m.flush()?;
            println!("committed {k}={v} at ts={ts}");
            Ok(())
        }
        "get" => {
            let k = args.get(2).cloned().unwrap_or_else(|| "k".into());
            let (_, store) = open_txn(dir.clone()).await?;
            match store.get(k.as_bytes())? {
                Some(v) => println!("{k}={}", String::from_utf8_lossy(&v)),
                None => println!("{k}=(none)"),
            }
            Ok(())
        }
        "recover" => {
            let (m, store) = open_txn(dir.clone()).await?;
            let n = m.recover(0).await?;
            println!("replayed {n} WAL record(s)");
            for (k, v) in store.scan_prefix(b"")? {
                println!(
                    "{}={}",
                    String::from_utf8_lossy(&k),
                    String::from_utf8_lossy(&v)
                );
            }
            Ok(())
        }
        "dump-catalog" => {
            // Raw `key<tab>hex` for every pair in the catalog store. The
            // reference's `SHOW CATALOG 'all'` renders a binary value through
            // the Postgres text protocol, which turns the `fast_rough_filter`
            // records into an empty string; the byte gate needs the actual
            // bytes, and this command is the one place that yields them.
            let store = storage::open_store(&catalog_dir(&dir))?;
            let filter = args.get(2).cloned();
            for (k, v) in store.scan_prefix(b"")? {
                let key = String::from_utf8_lossy(&k);
                if let Some(f) = &filter {
                    if !key.contains(f.as_str()) {
                        continue;
                    }
                }
                let mut hex = String::with_capacity(v.len() * 2);
                for b in &v {
                    use std::fmt::Write;
                    let _ = write!(hex, "{b:02x}");
                }
                println!("{key}\t{hex}");
            }
            Ok(())
        }
        "query" => {
            let sql = args[2..].join(" ");
            let e = Engine::open_async(&dir, Default::default()).await?;
            for r in e.execute(&sql).await? {
                print_result(&r);
            }
            let t_flush = Instant::now();
            e.flush().await?;
            if std::env::var_os("INFINITY_PROFILE_IMPORT").is_some() {
                eprintln!("flush profile: {:?}", t_flush.elapsed());
            }
            Ok(())
        }
        "serve" => {
            // Extension: `infinity serve <dir> [host:port] [-f <path>]` — the
            // engine opened with the settings from `-f`, or its defaults when
            // there is none, plus both front ends (what the old
            // `infinity-server` binary did).
            //
            // The config has to be threaded through: this arm used to pass an
            // empty string to `configure_server`, so `-f` was accepted by the
            // argument parser and then silently ignored - every `[wal]`,
            // `[buffer]` and `[storage]` setting was lost on this entry point,
            // while the no-subcommand form honoured it.
            //
            // The address comes from the positionals rather than `args[2]`, so
            // `-f` written before `host:port` is not read as the address.
            let (positionals, config_path) = parse_serve_subcommand(&args[1..]);
            let addr = positionals
                .get(1)
                .cloned()
                .unwrap_or_else(|| "0.0.0.0:23817".into());
            let http_addr =
                std::env::var("INFINITY_HTTP_BIND").unwrap_or_else(|_| "0.0.0.0:23820".into());
            let text = match config_path {
                Some(path) => std::fs::read_to_string(&path).map_err(|e| common::Error::Io {
                    path: PathBuf::from(&path),
                    source: e,
                })?,
                None => String::new(),
            };
            let options = executor::EngineOptions {
                snapshot_dir: configured_path(&text, "snapshot_dir"),
                catalog_dir: configured_path(&text, "catalog_dir"),
                ..Default::default()
            };
            let engine = std::sync::Arc::new(executor::Engine::open_async(&dir, options).await?);
            configure_server(&engine, &text, false).await?;
            let http = server::http::HttpServer::bind(&http_addr, engine.clone())?;
            println!("http listening on {}", http.local_addr()?);
            executor::scheduler().spawn_task(http.serve());

            // PostgreSQL wire front end, ported from the C++ server's
            // `src/network/pg_protocol_handler.cppm`. Same scope as upstream:
            // startup handshake plus the simple query protocol, so `psql` can
            // run SQL, but no extended query protocol, no SSL, no auth.
            //
            // Unlike upstream, a bind failure is not fatal: the Thrift and HTTP
            // front ends stay usable when 5432 is already taken by a local
            // PostgreSQL instance.
            let pg_addr =
                std::env::var("INFINITY_PG_BIND").unwrap_or_else(|_| "0.0.0.0:5432".into());
            match server::pg::PgServer::bind(&pg_addr, engine.clone()) {
                Ok(pg) => {
                    println!("pg listening on {}", pg.local_addr()?);
                    executor::scheduler().spawn_task(pg.serve());
                }
                Err(e) => println!("pg disabled, cannot bind {pg_addr}: {e:?}"),
            }

            let server = server::Server::bind_with_engine(&addr, engine)?;
            println!("serving on {}", server.local_addr()?);
            server.serve().await;
            std::process::exit(0);
        }
        "bench" => {
            let n: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2000);
            let e = Engine::open_async(&dir, Default::default()).await?;
            // Gate E runs the driver twice over the same directory and compares
            // the two runs, so each one must start from an empty table: without
            // the drop, the second run selects twice as many rows.
            let _ = e.execute("DROP TABLE IF EXISTS t;").await;
            let _ = e.execute("CREATE TABLE t (id INT, name VARCHAR);").await;
            let t0 = Instant::now();
            let mut i = 0;
            while i < n {
                let batch = (n - i).min(100); // batched durable commits
                let vals: Vec<String> = (0..batch)
                    .map(|j| {
                        let id = i + j;
                        format!("({id}, 'v{id}')")
                    })
                    .collect();
                e.execute(&format!("INSERT INTO t VALUES {};", vals.join(", ")))
                    .await?;
                i += batch;
            }
            let ins = t0.elapsed();
            let t1 = Instant::now();
            let r = e.execute("SELECT * FROM t;").await?;
            let sel = t1.elapsed();
            e.flush().await?;
            let rows = match &r[0] {
                QueryResult::Rows { rows, .. } => rows.len(),
                _ => 0,
            };
            println!(
                "insert: {n} rows in {:?} ({:.0} rows/s)",
                ins,
                n as f64 / ins.as_secs_f64()
            );
            println!("select: {rows} rows in {:?}", sel);
            // Machine-readable lines consumed by
            // `tools/ci_tools/check_benchmark_result.py` (Gate E).
            println!("Total cost : {:.6} s", ins.as_secs_f64());
            println!("Total cost : {:.6} s", sel.as_secs_f64());
            Ok(())
        }
        // `infinity knn-bench <dir> <query.fvecs> <groundtruth.ivecs> <ef> [topk] [table]`:
        // the query half of the CI benchmark (`knn_query_benchmark`), run in
        // process so the numbers are the engine's and not the wire's. The table
        // defaults to `sift`; pass `gist` for the 960-dimension GIST table.
        "write-bench" => {
            // `infinity write-bench <dir> [rows] [batch] [lang] [shapes]`.
            // In-process on purpose: a wire client's rate is min(engine,
            // client), and the question here is the engine's.
            let rows: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20_000);
            let batch: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(64);
            let lang = args.get(4).cloned().unwrap_or_else(|| "en".into());
            let shapes = args.get(5).cloned().unwrap_or_else(|| "all-shapes".into());
            write_bench::run(&dir, rows, batch.max(1), &lang, &shapes).await
        }
        "knn-bench" => {
            let query_path = args
                .get(2)
                .cloned()
                .unwrap_or_else(|| "sift_query.fvecs".into());
            let truth_path = args.get(3).cloned().unwrap_or_default();
            let ef: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(200);
            let topk: usize = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(100);
            let table = args.get(6).map(String::as_str).unwrap_or("sift");
            let queries = read_fvecs(&query_path)?;
            let truth = if truth_path.is_empty() {
                Vec::new()
            } else {
                read_ivecs(&truth_path)?
            };
            let e = Engine::open_async(&dir, Default::default()).await?;
            // `knn_query_benchmark` runs two warm-up loops before it times.
            let warm = queries.iter().take(5);
            for q in warm {
                let _ = e.execute(&knn_sql(table, q, topk, ef)).await?;
            }
            let mut latencies = Vec::with_capacity(queries.len());
            let mut hits = 0usize;
            let mut total = 0usize;
            for (qi, q) in queries.iter().enumerate() {
                let t0 = Instant::now();
                let out = e.execute(&knn_sql(table, q, topk, ef)).await?;
                latencies.push(t0.elapsed().as_secs_f64());
                if let Some(want) = truth.get(qi) {
                    let mut got: Vec<u64> = Vec::new();
                    if let Some(QueryResult::Rows { rows, .. }) = out.first() {
                        for row in rows {
                            if let Some(v) = row.first() {
                                if let Ok(id) = v.to_slt_string().parse::<u64>() {
                                    got.push(id);
                                }
                            }
                        }
                    }
                    let want: std::collections::HashSet<u64> =
                        want.iter().map(|id| *id as u64).collect();
                    hits += got.iter().filter(|id| want.contains(id)).count();
                    total += want.len();
                }
            }
            let mut sorted = latencies.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let sum: f64 = latencies.iter().sum();
            let recall = if total > 0 {
                hits as f64 / total as f64
            } else {
                0.0
            };
            println!("knn-bench: {} queries, topk {topk}, ef {ef}", queries.len());
            println!("Total cost : {sum:.6} s");
            println!("qps: {:.2}", queries.len() as f64 / sum);
            println!("lat p50: {:.3} ms", sorted[sorted.len() / 2] * 1000.0);
            println!(
                "lat p95: {:.3} ms",
                sorted[(sorted.len() as f64 * 0.95) as usize] * 1000.0
            );
            println!("recall@{topk}: {recall:.4}");
            Ok(())
        }
        "import-csv" => {
            let table = args.get(2).cloned().unwrap_or_else(|| "t".into());
            let file = args.get(3).cloned().unwrap_or_default();
            if file.is_empty() {
                return Err(common::Error::Invalid(
                    "import-csv needs a file path".into(),
                ));
            }
            let text = std::fs::read_to_string(&file).map_err(|e| common::Error::io(&file, e))?;
            let mut lines = text.lines().filter(|l| !l.trim().is_empty());
            let header: Vec<String> = lines
                .next()
                .ok_or_else(|| common::Error::Invalid("empty csv".into()))?
                .split(',')
                .map(|s| s.trim().to_string())
                .collect();
            let e = Engine::open_async(&dir, Default::default()).await?;
            // create the table if it does not exist (all columns VARCHAR)
            let cols: Vec<String> = header.iter().map(|c| format!("{c} VARCHAR")).collect();
            let _ = e
                .execute(&format!("CREATE TABLE {table} ({});", cols.join(", ")))
                .await;

            let mut total = 0usize;
            let mut batch: Vec<String> = Vec::new();
            // An async closure: every batch is a statement the engine awaits.
            let flush = async |e: &Engine, batch: &mut Vec<String>| -> common::Result<usize> {
                if batch.is_empty() {
                    return Ok(0);
                }
                let sql = format!("INSERT INTO {table} VALUES {};", batch.join(", "));
                let n = batch.len();
                e.execute(&sql).await?;
                batch.clear();
                Ok(n)
            };
            for line in lines {
                let vals: Vec<String> = line
                    .split(',')
                    .map(|v| format!("'{}'", v.trim().replace('\'', "''")))
                    .collect();
                batch.push(format!("({})", vals.join(", ")));
                if batch.len() >= 100 {
                    total += flush(&e, &mut batch).await?;
                }
            }
            total += flush(&e, &mut batch).await?;
            e.flush().await?;
            println!("imported {total} row(s) into {table} from {file}");
            Ok(())
        }
        // `infinity fulltext-bench <dir> <mode> <corpus.jsonl> [batch]`: the
        // reference's `fulltext_benchmark` (insert/import/merge/query).
        "fulltext-bench" => {
            let mode = args.get(2).cloned().unwrap_or_else(|| "query".into());
            let corpus = args.get(3).cloned().unwrap_or_default();
            if corpus.is_empty() {
                return Err(common::Error::Invalid(
                    "fulltext-bench needs a corpus.jsonl path".into(),
                ));
            }
            let batch: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(500);
            fulltext_bench::run(&dir, &mode, &corpus, batch).await
        }
        "conformance" => {
            let slt_dir = dir.to_string_lossy().to_string();
            run_conformance(&slt_dir).await
        }
        "smoke" => run_smoke(&dir).await,
        _ => usage(),
    }
}

fn print_result(r: &QueryResult) {
    match r {
        QueryResult::CreatedTable { id, name } => println!("CREATE TABLE {name} (id={id})"),
        QueryResult::CreatedDatabase { name } => println!("CREATE DATABASE {name}"),
        QueryResult::DroppedDatabase { name } => println!("DROP DATABASE {name}"),
        QueryResult::CreatedIndex {
            name,
            table,
            column,
        } => {
            println!("CREATE INDEX {name} ON {table}({column})")
        }
        QueryResult::DroppedTable { name, existed } => {
            println!("DROP TABLE {name} (existed={existed})")
        }
        QueryResult::DroppedIndex { name, existed } => {
            println!("DROP INDEX {name} (existed={existed})")
        }
        QueryResult::Inserted { count } => println!("INSERT {count} row(s)"),
        QueryResult::Deleted { count } => println!("DELETE {count} row(s)"),
        QueryResult::Updated { count } => println!("UPDATE {count} row(s)"),
        QueryResult::Rows { columns, rows } => {
            if !columns.is_empty() {
                println!("{}", columns.join(" | "));
            }
            for row in rows {
                let cells: Vec<String> = row.iter().map(|v| v.to_slt_string()).collect();
                println!("{}", cells.join(" | "));
            }
            println!("({} row(s))", rows.len());
        }
    }
}

/// One pass over the whole write path without starting a server: create a
/// table, commit rows through the txn pipeline, reopen, and replay the WAL into
/// a fresh store.
///
/// Every step goes through the same objects a host uses (`Catalog`,
/// `TxnManager::recover`), so a failure here is a failure an embedded caller
/// would hit - and it says which step, which a server log does not.
async fn run_smoke(dir: &Path) -> common::Result<()> {
    // 1. create tables
    {
        let c = open_catalog(dir.to_path_buf()).await?;
        c.create_table("my_table", &["id".to_string(), "name".to_string()])?;
        c.flush()?;
    }
    // 2. commit some kv through the txn pipeline
    {
        let (m, _) = open_txn(dir.to_path_buf()).await?;
        for i in 0..3u64 {
            let mut t = m.begin();
            t.put(
                format!("row{i}").into_bytes(),
                format!("val{i}").into_bytes(),
            );
            m.commit(t).await?;
        }
        m.flush()?;
    }
    // 3. "restart": reopen catalog and replay WAL into a *fresh* kv to prove recovery
    let c = open_catalog(dir.to_path_buf()).await?;
    let tables = c.list_tables()?;
    println!("[smoke] tables after restart: {tables:?}");

    let fresh: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.join("kv_recovered"))?);
    let m = TxnManager::open(wal_path(dir), fresh.clone()).await?;
    let n = m.recover(0).await?;
    println!("[smoke] replayed {n} WAL record(s) into fresh store");
    let rows = fresh.scan_prefix(b"row")?;
    for (k, v) in &rows {
        println!(
            "[smoke]   {}={}",
            String::from_utf8_lossy(k),
            String::from_utf8_lossy(v)
        );
    }
    assert_eq!(tables.len(), 1, "expected 1 table");
    assert_eq!(rows.len(), 3, "expected 3 recovered rows");
    println!("[smoke] OK");
    Ok(())
}

fn walk_slt(dir: &Path, out: &mut Vec<PathBuf>) {
    // A single `.slt` file is accepted directly, which makes it easy to focus
    // the conformance report on one file while iterating.
    if dir.is_file() {
        if dir.extension().and_then(|s| s.to_str()) == Some("slt") {
            out.push(dir.to_path_buf());
        }
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut es: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        es.sort_by_key(|e| e.path());
        for e in es {
            let p = e.path();
            if p.is_dir() {
                walk_slt(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("slt") {
                out.push(p);
            }
        }
    }
}

/// One connection (the default one) for the crate's runner.
struct OneConnection(Option<SltDb>);

impl sqllogictest::MakeConnection for OneConnection {
    type Conn = SltDb;
    type MakeFuture = std::future::Ready<Result<SltDb, common::Error>>;

    fn make(&mut self) -> Self::MakeFuture {
        std::future::ready(Ok(self
            .0
            .take()
            .expect("the suite opens exactly one connection")))
    }
}

/// The database side of the suite: the crate parses and validates, this runs
/// the SQL.
struct SltDb {
    engine: Engine,
}

impl sqllogictest::DB for SltDb {
    type Error = common::Error;
    type ColumnType = sqllogictest::DefaultColumnType;

    /// `sqllogictest::DB::run` is a **synchronous** trait method - the crate
    /// calls it from its own loop, so there is no `async` form to implement.
    /// The engine's statement chain is async, so this enters the engine's
    /// runtime for the one statement; [`run_conformance`] already dispatches the
    /// whole suite to the blocking pool, so the parked thread is a pool thread
    /// and never a runtime worker (AGENTS.md §7.3, item 4).
    fn run(
        &mut self,
        sql: &str,
    ) -> Result<sqllogictest::DBOutput<Self::ColumnType>, common::Error> {
        let results = executor::scheduler().block_on_runtime(self.engine.execute(sql))?;
        let Some(last) = results.into_iter().last() else {
            return Ok(sqllogictest::DBOutput::StatementComplete(0));
        };
        Ok(match last {
            QueryResult::Rows { columns, rows } => sqllogictest::DBOutput::Rows {
                // The crate's default column validator does not compare kinds;
                // text is what the wire renders anyway.
                types: vec![sqllogictest::DefaultColumnType::Text; columns.len().max(1)],
                rows: rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            // The reference's runner writes an empty value as
                            // "(empty)"; a blank line cannot express it in .slt.
                            .map(|v| {
                                let text = v.to_slt_string();
                                if text.is_empty() {
                                    "(empty)".to_string()
                                } else {
                                    text
                                }
                            })
                            .collect()
                    })
                    .collect(),
            },
            QueryResult::Inserted { count }
            | QueryResult::Deleted { count }
            | QueryResult::Updated { count } => {
                sqllogictest::DBOutput::StatementComplete(count as u64)
            }
            _ => sqllogictest::DBOutput::StatementComplete(0),
        })
    }

    fn engine_name(&self) -> &str {
        "infinity"
    }
}

/// Runs the reference's .slt suite against the Rust engine.
///
/// The parser, the record semantics (statement ok/error, query <types>
/// [rowsort], the directives) and the validator all come from
/// sqllogictest-rs, the crate the reference's own runner is built from, so
/// there is one implementation of the format. Each file gets a fresh engine in
/// its own temporary directory; any failure makes the command exit non-zero.
/// Runs the `.slt` suite.
///
/// The suite driver is synchronous (`sqllogictest::Runner::run_file` calls
/// `DB::run` in its own loop), so the whole run is dispatched to the **blocking
/// pool**: a plain thread there is off the runtime's task context, which is
/// what makes the `block_on` inside `SltDb::run` a plain call instead of a
/// panic.
async fn run_conformance(slt_dir: &str) -> common::Result<()> {
    let slt_dir = slt_dir.to_string();
    executor::scheduler()
        .spawn_blocking(move || run_conformance_blocking(&slt_dir))
        .await
}

fn run_conformance_blocking(slt_dir: &str) -> common::Result<()> {
    // Fixture data (/var/infinity/test_data/...) resolves under test/data.
    // Walk parent directories so a single-file run still finds the fixtures.
    let mut probe = Path::new(slt_dir).parent();
    while let Some(p) = probe {
        let data = p.join("data");
        if data.is_dir() {
            std::env::set_var("INFINITY_DATA_DIR", &data);
            break;
        }
        probe = p.parent();
    }
    let mut files = Vec::new();
    walk_slt(Path::new(slt_dir), &mut files);
    if files.is_empty() {
        return Err(common::Error::Invalid(format!(
            "no .slt file under {slt_dir}"
        )));
    }
    let mut failures = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let dir = std::env::temp_dir().join(format!("infconf-{}-{index}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = match Engine::open_blocking(&dir, Default::default()) {
            Ok(engine) => engine,
            Err(e) => {
                failures.push(format!("{}: open failed: {e}", file.display()));
                continue;
            }
        };
        let mut runner = sqllogictest::Runner::new(OneConnection(Some(SltDb { engine })));
        if let Err(e) = runner.run_file(file) {
            failures.push(format!("{}: {e}", file.display()));
        }
        runner.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
    println!("{} file(s), {} failed", files.len(), failures.len());
    if failures.is_empty() {
        return Ok(());
    }
    for failure in &failures {
        common::log_error!("{failure}");
    }
    Err(common::Error::Invalid(format!(
        "{} .slt file(s) failed",
        failures.len()
    )))
}

#[cfg(test)]
mod config_parse_tests {
    use super::*;

    /// The usage text keeps the debug commands in their own line.
    ///
    /// They are this port's own, so presenting them beside `serve` and
    /// `conformance` would read as if the reference had them; a reader who
    /// deletes one group by mistake has this test to tell them.
    #[test]
    fn usage_lists_the_debug_commands_separately() {
        let text = usage_text();
        let (engine, debug) = text
            .split_once("debug, no server:")
            .unwrap_or_else(|| panic!("no debug section in:\n{text}"));
        for name in DEBUG_SUBCOMMANDS {
            assert!(debug.contains(name), "{name} is not under the debug line");
            assert!(
                !engine.contains(name),
                "{name} is listed as an engine command"
            );
        }
        // A real engine command stays out of the debug line.
        assert!(engine.contains("serve"));
        assert!(!debug.contains("serve"));
    }

    /// `create-table` reports the name the catalog stored, not the argument.
    ///
    /// A bare argument is recorded qualified (`default_db.t`), so echoing what
    /// the user typed made `create-table` and `list-tables` disagree about the
    /// same table.
    #[test]
    fn create_table_reports_the_stored_name() {
        let dir = std::env::temp_dir().join(format!("infcli-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = Catalog::open(&dir).unwrap();

        // A bare argument: the returned record already names it the way a later
        // read will. `create_table` qualifies a bare name to `default_db`
        // before it allocates the id, so the echo and the stored record are the
        // same string and cannot disagree.
        let t = c.create_table("t1", &["a".to_string()]).unwrap();
        assert_eq!(t.name, "default_db.t1");
        assert_eq!(stored_table_name(&c, "t1", &t.name), "default_db.t1");

        // A qualified argument stays as given.
        let t2 = c.create_table("default_db.t2", &["x".to_string()]).unwrap();
        assert_eq!(
            stored_table_name(&c, "default_db.t2", &t2.name),
            "default_db.t2"
        );

        // Both names match what `list-tables` prints.
        let listed: Vec<String> = c
            .list_tables()
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(listed, vec!["default_db.t1", "default_db.t2"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A positive value a whole-second interval cannot express is refused, not
    /// turned into `0` (which is the explicit off switch). An operator who
    /// wrote `"250ms"` asked for a sub-second sweep, and silently disabling it
    /// is the opposite of that.
    #[test]
    fn a_sub_second_interval_is_rejected_not_zeroed() {
        assert_eq!(parse_interval_secs("0s"), Some(0));
        assert_eq!(parse_interval_secs("30s"), Some(30));
        assert_eq!(parse_interval_secs("1.5s"), Some(2));
        assert_eq!(parse_interval_secs("250ms"), None);
        assert_eq!(parse_interval_secs("abc"), None);
        assert_eq!(parse_interval_secs("-5s"), None);
    }

    /// The error names the field, so an operator can find it in the file.
    ///
    /// The byte-size settings go through `config::Config`, which reports a bad
    /// value by name; this covers the duration one still read here.
    #[test]
    fn an_invalid_interval_names_its_field() {
        let text = "cleanup_interval = \"250ms\"\n";
        let err = configured_interval(text, "cleanup_interval")
            .unwrap_err()
            .to_string();
        assert!(err.contains("cleanup_interval"), "{err}");
    }

    /// An inline comment after a quoted value is not part of the value.
    ///
    /// The shipped config documents each key with a trailing comment, and the
    /// stricter validation would otherwise reject the size and stop startup.
    #[test]
    fn an_inline_comment_is_not_part_of_the_value() {
        let text = "buffer_manager_size = \"512MB\" # container budget\n";
        assert_eq!(
            toml_value(text, "buffer_manager_size").as_deref(),
            Some("512MB")
        );
        // A `#` inside the quotes is part of the value.
        let text = "temp_dir = \"/var/inf#inity/tmp\"\n";
        assert_eq!(
            toml_value(text, "temp_dir").as_deref(),
            Some("/var/inf#inity/tmp")
        );
        // No comment at all still works, and a bare number survives.
        assert_eq!(
            toml_value("cleanup_interval = 25\n", "cleanup_interval").as_deref(),
            Some("25")
        );
    }

    /// `serve <dir> [host:port] [-f <path>]` finds its config without
    /// mistaking a positional for one, wherever the option sits.
    ///
    /// The `serve` arm used to pass an empty string to `configure_server`, so a
    /// `-f` the operator wrote was parsed and then dropped: every `[wal]`
    /// setting in the file was ignored on that entry point. The address was
    /// read from `args[2]`, so `-f` before `host:port` became the address.
    #[test]
    fn serve_finds_its_config_among_the_positionals() {
        let argv = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let serve = |s: &[&str]| {
            let (positionals, config) = parse_serve_subcommand(&argv(s)[1..]);
            (positionals, config)
        };

        // The option after the address.
        let (p, config) = serve(&["serve", "/data", "127.0.0.1:23817", "-f", "c.toml"]);
        assert_eq!(p, ["/data", "127.0.0.1:23817"]);
        assert_eq!(config.as_deref(), Some("c.toml"));

        // The option between the positionals: `-f` must not become the address.
        let (p, config) = serve(&["serve", "/data", "-f", "c.toml", "127.0.0.1:23817"]);
        assert_eq!(p, ["/data", "127.0.0.1:23817"]);
        assert_eq!(config.as_deref(), Some("c.toml"));

        let (p, config) = serve(&["serve", "/data", "--config=c.toml"]);
        assert_eq!(p, ["/data"]);
        assert_eq!(config.as_deref(), Some("c.toml"));

        // No flag: the engine's own defaults, not a missing-file error.
        let (p, config) = serve(&["serve", "/data"]);
        assert_eq!(p, ["/data"]);
        assert_eq!(config, None);

        // A positional that merely contains the letters is not the flag, and
        // `-m` is accepted without becoming one.
        let (p, config) = serve(&["serve", "/data", "host-f:23817", "-m"]);
        assert_eq!(p, ["/data", "host-f:23817"]);
        assert_eq!(config, None);
    }
}
