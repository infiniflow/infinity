// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Standalone large-scale SPANN/HNSW validation harness (public Engine API).
//
// Modes (same data dir for build then measure = process restart):
//   SV_MODE=build   SV_DIR=/tmp/sv SV_ROWS=100000 SV_DIM=512 ...
//   SV_MODE=measure SV_DIR=/tmp/sv SV_ROWS=100000 SV_DIM=512 ...
//
// Env:
//   SV_INDEX=spann|hnsw (default spann), SV_METRIC=l2|cosine (default l2)
//   SV_CENTERS=2048, SV_BUFFER_MB=128, SV_PENDING_MB=64
//   SV_MAX_PARTITION=128, SV_CENTROIDS=64, SV_HNSW_M=16, SV_HNSW_EFC=200
//   SV_QUERIES=40, SV_PROBES=5, SV_TOPN=10, SV_NPROBE=128
//   SV_MEM_LIMIT_MB=0, SV_CLEANUP=0
//
// This is a diagnostic binary; it deliberately samples process RSS and walks
// the data directory. It does not mutate user tables other than SV_DIR.

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use executor::{Engine, Literal, QueryResult};

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_str(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn rss_mb() -> f64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    out.ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|kb| kb as f64 / 1024.0)
        .unwrap_or(0.0)
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dir_bytes(&path),
                _ => entry.metadata().map(|m| m.len()).unwrap_or(0),
            }
        })
        .sum()
}

fn idx_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|ext| ext == "idx") {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn unit(a: u64, b: u64) -> f32 {
    let mut x = a
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((b + 1).wrapping_mul(0xFF51_AFD7_ED55_8CCD));
    x ^= x >> 33;
    x = x.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    x ^= x >> 29;
    (x % 100_000) as f32 / 100_000.0
}

fn value(i: usize, d: usize, centers: usize) -> f32 {
    let centre = (i % centers.max(1)) as u64;
    let spread = 20.0;
    let raw = unit(centre, d as u64) * spread
        + (unit(centre ^ 0x5DEE_CE66, (d as u64) * 31 + i as u64) - 0.5) * 0.6;
    // The text literal is written/parsed to 3 decimals; make the generator's
    // values match what the engine stores so the exact truth is exact.
    (raw * 1000.0).round() / 1000.0
}

fn vector_text(i: usize, dim: usize, centers: usize) -> String {
    let body: Vec<String> = (0..dim)
        .map(|d| format!("{:.3}", value(i, d, centers)))
        .collect();
    format!("[{}]", body.join(","))
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime")
    })
}

async fn run(e: &Engine, sql: &str) -> Result<Vec<QueryResult>, String> {
    e.execute(sql).await.map_err(|err| format!("{sql}: {err}"))
}

async fn rows_text(e: &Engine, sql: &str) -> Result<Vec<Vec<String>>, String> {
    for result in run(e, sql).await? {
        if let QueryResult::Rows { .. } = result {
            return Ok(result.rows_text());
        }
    }
    Ok(Vec::new())
}

fn field<'a>(info: &'a str, name: &str) -> &'a str {
    info.split(',')
        .find_map(|part| part.trim().strip_prefix(&format!("{name} = ")))
        .unwrap_or("n/a")
}

fn index_summary(e: &Engine, index: &str) -> String {
    e.show_index_info("bench", index)
        .map(|i| i.other_parameters)
        .unwrap_or_else(|| "no index info".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn build(
    dir: &Path,
    rows: usize,
    dim: usize,
    centers: usize,
    index: &str,
    metric: &str,
    buffer_mb: usize,
    pending_mb: usize,
    max_partition: usize,
    centroids: usize,
    hnsw_m: usize,
    hnsw_efc: usize,
) {
    if dir.exists() {
        std::fs::remove_dir_all(dir).expect("clear SV_DIR");
    }
    std::fs::create_dir_all(dir).expect("create SV_DIR");
    let e = Engine::open_async(dir, Default::default())
        .await
        .expect("open engine");
    e.set_buffer_budget(buffer_mb * 1024 * 1024);
    e.set_pending_budget(pending_mb * 1024 * 1024);
    run(
        &e,
        &format!("CREATE TABLE bench (id INT, v EMBEDDING(FLOAT,{dim}));"),
    )
    .await
    .expect("create table");

    let batch = (2_000_000 / dim.max(1)).clamp(500, 10_000);
    let started = Instant::now();
    let mut written = 0usize;
    let mut peak_rss = rss_mb();
    while written < rows {
        let end = (written + batch).min(rows);
        let literal_rows: Vec<Vec<Literal>> = (written..end)
            .map(|i| {
                vec![
                    Literal::Int(i as i64),
                    Literal::Str(vector_text(i, dim, centers)),
                ]
            })
            .collect();
        e.insert_literals("default_db.bench", None, literal_rows)
            .await
            .expect("insert batch");
        written = end;
        peak_rss = peak_rss.max(rss_mb());
        if (written / batch) % 10 == 0 || written == rows {
            println!("insert {written}/{rows} rss {:.0} MiB", rss_mb());
        }
    }
    let load = started.elapsed();
    e.flush().await.expect("flush load");
    let load_with_flush = started.elapsed();
    let rss_after_load = rss_mb();
    peak_rss = peak_rss.max(rss_after_load);
    let build_started = Instant::now();
    let ddl = if index.eq_ignore_ascii_case("hnsw") {
        format!(
            "CREATE INDEX bench_i ON bench (v) USING HNSW WITH \
             (metric='{metric}', M={hnsw_m}, ef_construction={hnsw_efc});"
        )
    } else {
        format!(
            "CREATE INDEX bench_i ON bench (v) USING SPANN WITH \
             (min_rows=1, metric='{metric}', max_partition_size={max_partition}, num_centroids={centroids});"
        )
    };
    run(&e, &ddl).await.expect("create index");
    let build_elapsed = build_started.elapsed();
    let dump_started = Instant::now();
    e.flush().await.expect("flush index");
    let dump = dump_started.elapsed();
    let rss_after_dump = rss_mb();
    peak_rss = peak_rss.max(rss_after_dump);
    let info = index_summary(&e, "bench_i");
    let total_disk = dir_bytes(dir) as f64 / (1024.0 * 1024.0);
    let index_bytes = idx_bytes(dir) as f64 / (1024.0 * 1024.0);
    println!(
        "BUILD rows={rows} dim={dim} index={index} metric={metric} buffer_mb={buffer_mb} pending_mb={pending_mb}\n  \
         load={load:?} load+flush={load_with_flush:?} build={build_elapsed:?} dump={dump:?}\n  \
         rss_load={rss_after_load:.0}MiB rss_dump={rss_after_dump:.0}MiB peak={peak_rss:.0}MiB disk={total_disk:.1}MiB idx={index_bytes:.1}MiB\n  \
         file_backed={} mem_bytes={} directory_bytes={} chunks={} partitions={} height={}\n  \
         {}",
        field(&info, "spann_file_backed"),
        field(&info, "spann_mem_bytes"),
        field(&info, "spann_directory_bytes"),
        field(&info, "spann_chunks"),
        field(&info, "spann_partitions"),
        field(&info, "spann_height"),
        info,
    );
}

#[allow(clippy::too_many_arguments)]
async fn measure(
    dir: &Path,
    rows: usize,
    dim: usize,
    centers: usize,
    index: &str,
    metric: &str,
    buffer_mb: usize,
    pending_mb: usize,
    queries: usize,
    probes: usize,
    topn: usize,
    nprobe: usize,
    mem_limit_mb: usize,
    cleanup: bool,
) {
    let e = Engine::open_async(dir, Default::default())
        .await
        .expect("reopen engine");
    e.set_buffer_budget(buffer_mb * 1024 * 1024);
    e.set_pending_budget(pending_mb * 1024 * 1024);
    if mem_limit_mb > 0 {
        e.set_memory_limit((mem_limit_mb * 1024 * 1024) as u64);
    }
    let rss_open = rss_mb();
    let query = |i: usize| -> String {
        format!(
            "SELECT id FROM bench SEARCH MATCH VECTOR (v, {}, 'float', '{metric}', {topn}) \
             WITH (nprobe = {nprobe});",
            vector_text(i, dim, centers)
        )
    };
    let first_started = Instant::now();
    let got = rows_text(&e, &query(0)).await.expect("first query");
    assert_eq!(got.len(), topn);
    let first_query = first_started.elapsed();
    let rss_after_first = rss_mb();
    let mut peak_rss = rss_mb();
    let mut timings: Vec<Duration> = Vec::with_capacity(queries);
    for q in 0..queries {
        let probe = q * 37 % rows;
        let t0 = Instant::now();
        let got = rows_text(&e, &query(probe)).await.expect("query");
        assert_eq!(got.len(), topn, "covered table must return {topn} rows");
        timings.push(t0.elapsed());
        if q % 10 == 0 {
            peak_rss = peak_rss.max(rss_mb());
        }
    }
    timings.sort();
    let p50 = timings[timings.len() / 2];
    let p95 = timings[timings.len() * 95 / 100];

    // Exact top-n over the generator for a few probes (no stored copy).
    let mut hits = 0usize;
    let mut wanted = 0usize;
    for q in 0..probes {
        let probe = (q * 97) % rows;
        let target: Vec<f32> = (0..dim).map(|d| value(probe, d, centers)).collect();
        let mut truth: Vec<(f32, usize)> = (0..rows)
            .map(|i| {
                let dist: f32 = (0..dim)
                    .map(|d| {
                        let diff = value(i, d, centers) - target[d];
                        diff * diff
                    })
                    .sum();
                (dist, i)
            })
            .collect();
        truth.sort_by(|a, b| a.0.total_cmp(&b.0));
        let want: std::collections::HashSet<String> = truth
            .iter()
            .take(topn)
            .map(|(_, i)| i.to_string())
            .collect();
        let got: std::collections::HashSet<String> = rows_text(&e, &query(probe))
            .await
            .expect("recall query")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        wanted += want.len();
        hits += got.intersection(&want).count();
        peak_rss = peak_rss.max(rss_mb());
    }
    let recall = hits as f64 / wanted.max(1) as f64;
    let info = index_summary(&e, "bench_i");
    let total_disk = dir_bytes(dir) as f64 / (1024.0 * 1024.0);
    let index_bytes = idx_bytes(dir) as f64 / (1024.0 * 1024.0);
    println!(
        "MEASURE rows={rows} dim={dim} index={index} metric={metric} buffer_mb={buffer_mb} nprobe={nprobe} topn={topn} queries={queries}\n  \
         rss_open={rss_open:.0}MiB rss_first={rss_after_first:.0}MiB peak={peak_rss:.0}MiB first_query={first_query:?}\n  \
         p50={:.2}ms p95={:.2}ms recall@{}={recall:.3} ({} probes)\n  \
         disk={total_disk:.1}MiB idx={index_bytes:.1}MiB file_backed={} mem_bytes={} directory_bytes={} chunks={} partitions={} height={} layers={}\n  \
         {}",
        p50.as_secs_f64() * 1000.0,
        p95.as_secs_f64() * 1000.0,
        topn,
        probes,
        field(&info, "spann_file_backed"),
        field(&info, "spann_mem_bytes"),
        field(&info, "spann_directory_bytes"),
        field(&info, "spann_chunks"),
        field(&info, "spann_partitions"),
        field(&info, "spann_height"),
        field(&info, "spann_chain_layers"),
        info,
    );
    if cleanup {
        let rss_before_cleanup = rss_mb();
        e.cleanup().await.expect("cleanup");
        let rss_after_cleanup = rss_mb();
        let info = index_summary(&e, "bench_i");
        println!(
            "CLEANUP rss_before={rss_before_cleanup:.0}MiB rss_after={rss_after_cleanup:.0}MiB \
             mapped_bytes={} pages_released={}",
            field(&info, "spann_mapped_bytes"),
            field(&info, "spann_pages_released")
        );
    }
}

fn main() {
    let mode = env_str("SV_MODE", "build");
    let dir = PathBuf::from(env_str("SV_DIR", "/tmp/spann_validate"));
    let rows = env_usize("SV_ROWS", 100_000);
    let dim = env_usize("SV_DIM", 512);
    let centers = env_usize("SV_CENTERS", 2048);
    let index = env_str("SV_INDEX", "spann");
    let metric = env_str("SV_METRIC", "l2");
    let buffer_mb = env_usize("SV_BUFFER_MB", 128);
    let pending_mb = env_usize("SV_PENDING_MB", 64);
    let queries = env_usize("SV_QUERIES", 40);
    let probes = env_usize("SV_PROBES", 5);
    let topn = env_usize("SV_TOPN", 10);
    let nprobe = env_usize("SV_NPROBE", 128);
    let max_partition = env_usize("SV_MAX_PARTITION", 128);
    let centroids = env_usize("SV_CENTROIDS", 64);
    let hnsw_m = env_usize("SV_HNSW_M", 16);
    let hnsw_efc = env_usize("SV_HNSW_EFC", 200);
    let mem_limit_mb = env_usize("SV_MEM_LIMIT_MB", 0);
    let cleanup = std::env::var("SV_CLEANUP").is_ok_and(|v| v == "1" || v == "true");

    rt().block_on(async {
        match mode.as_str() {
            "build" => {
                build(
                    &dir,
                    rows,
                    dim,
                    centers,
                    &index,
                    &metric,
                    buffer_mb,
                    pending_mb,
                    max_partition,
                    centroids,
                    hnsw_m,
                    hnsw_efc,
                )
                .await
            }
            "measure" => {
                measure(
                    &dir,
                    rows,
                    dim,
                    centers,
                    &index,
                    &metric,
                    buffer_mb,
                    pending_mb,
                    queries,
                    probes,
                    topn,
                    nprobe,
                    mem_limit_mb,
                    cleanup,
                )
                .await
            }
            other => panic!("unknown SV_MODE {other:?} (build|measure)"),
        }
    });
}
