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

//! `infinity write-bench` — how fast the **engine** ingests, with no client in
//! the way.
//!
//! The load harness talks Thrift, so its rate is `min(engine, clients)`: a
//! Python or Go client that cannot push rows faster than the engine accepts
//! them reports the client's ceiling, and an index that *slows* ingest can look
//! free or even faster because the client was the limit. This driver calls
//! `Engine::insert_literals` directly, in this process, exactly as
//! `fulltext-bench` does - so the rate is the engine's.
//!
//! What varies is the table's **shape**: the same rows and batch size, with a
//! different set of indexes. The per-shape totals then say which index costs the
//! write path what, and `getrusage`'s user time divided by wall time says how
//! many cores the engine actually used while doing it.
//!
//! Usage:
//!   infinity write-bench <dir> <rows> <batch> <lang:en|zh> <shape>[,<shape>...]
//!
//! Shapes: `base` (no index), `ft1`/`ft3` (one/three `rag-coarse` full-text
//! indexes), `hnsw` (one 32-d HNSW), `all` (ft3 + hnsw), `sec` (three secondary
//! indexes). Each shape gets its own table and a clean directory is *not*
//! required - tables are dropped before use.

use std::path::Path;
use std::time::Instant;

use common::Result;
use executor::Engine;
use parser::Literal;

/// The columns every shape declares. `v` is small on purpose: the vector
/// index's cost per row is what is being measured, so the dimension should not
/// be so large that its arithmetic hides the graph's.
const DIM: usize = 32;

/// A row's text. Repeating one sentence is enough: the analyzer's cost depends
/// on the term count, not on the meaning, and a fixed string keeps every shape's
/// input byte-identical.
const EN_TEXT: &str = "Anarchism is a political philosophy and movement that is \
                        sceptical of authority and rejects all involuntary \
                        coercive forms of hierarchy.";

/// A second language's text, so a run can exercise the CJK analyser path too
/// (`rag-*` dispatches to a different tokenizer per script).
const ZH_TEXT: &str = "无政府主义是一种政治哲学与运动，它怀疑权威并拒绝一切非自愿的强制等级制度。";

struct Shape {
    name: &'static str,
    /// `CREATE INDEX` statements; `{t}` is the table name.
    ddl: &'static [&'static str],
}

const SHAPES: &[Shape] = &[
    Shape { name: "base", ddl: &[] },
    Shape {
        name: "ft1",
        ddl: &["CREATE INDEX ft_a ON {t} (a) USING FULLTEXT WITH (analyzer='rag-coarse');"],
    },
    Shape {
        name: "ft3",
        ddl: &[
            "CREATE INDEX ft_a ON {t} (a) USING FULLTEXT WITH (analyzer='rag-coarse');",
            "CREATE INDEX ft_b ON {t} (b) USING FULLTEXT WITH (analyzer='rag-coarse');",
            "CREATE INDEX ft_c ON {t} (c) USING FULLTEXT WITH (analyzer='rag-coarse');",
        ],
    },
    Shape {
        name: "hnsw",
        ddl: &["CREATE INDEX v_idx ON {t} (v) USING HNSW WITH (M=16, ef_construction=100, metric='l2');"],
    },
    Shape {
        name: "all",
        ddl: &[
            "CREATE INDEX ft_a ON {t} (a) USING FULLTEXT WITH (analyzer='rag-coarse');",
            "CREATE INDEX ft_b ON {t} (b) USING FULLTEXT WITH (analyzer='rag-coarse');",
            "CREATE INDEX ft_c ON {t} (c) USING FULLTEXT WITH (analyzer='rag-coarse');",
            "CREATE INDEX v_idx ON {t} (v) USING HNSW WITH (M=16, ef_construction=100, metric='l2');",
        ],
    },
    Shape {
        name: "sec",
        ddl: &[
            "CREATE INDEX sec_a ON {t} (a) USING SECONDARY;",
            "CREATE INDEX sec_b ON {t} (b) USING SECONDARY;",
            "CREATE INDEX sec_c ON {t} (c) USING SECONDARY;",
        ],
    },
];

/// CPU seconds this process has used so far: user + system.
///
/// Read from `/proc/self/stat` fields 14 and 15 (utime, stime in clock ticks),
/// which is how `time -v` and every sampler get the figure. The delta across a
/// shape divided by its wall time is the **core count it ran on**: a
/// single-threaded write path shows ~1.0 however many cores the box has, which
/// is the question this driver exists to answer. A platform without
/// `/proc/self/stat` returns 0 and the caller prints `n/a` rather than a
/// fabricated number.
fn cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The second field (`comm`) is parenthesised and may contain spaces, so the
    // split has to start **after** the closing `)`: fields 3.. follow it.
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // `rest` starts at field 3 (`state`), so utime (14) is index 11 and stime
    // (15) is index 12.
    let utime: f64 = f.get(11)?.parse().ok()?;
    let stime: f64 = f.get(12)?.parse().ok()?;
    // `sysconf(_SC_CLK_TCK)` is 100 on every Linux this runs on; the value is
    // the kernel's USER_HZ, fixed at compile time for the architecture, so a
    // wrong guess would be systematic, not noisy.
    const HZ: f64 = 100.0;
    Some((utime + stime) / HZ)
}

fn text_for(lang: &str) -> &'static str {
    match lang {
        "zh" => ZH_TEXT,
        _ => EN_TEXT,
    }
}

/// One deterministic vector per row index. Cheap and spread out, so the graph
/// has to do real work rather than collapsing onto one node.
fn vector_for(row: usize) -> Vec<f64> {
    (0..DIM)
        .map(|d| {
            let x = (row * 31 + d * 17) as f64;
            ((x * 12.9898).sin() * 43758.5453).fract()
        })
        .collect()
}

fn batch_rows(start: usize, n: usize, text: &str) -> Vec<Vec<Literal>> {
    (start..start + n)
        .map(|i| {
            vec![
                Literal::Int(i as i64),
                Literal::Str(text.to_string()),
                Literal::Str(text.to_string()),
                Literal::Str(text.to_string()),
                Literal::Vector(vector_for(i)),
            ]
        })
        .collect()
}

fn select_shapes(shapes: &str) -> Vec<&'static Shape> {
    if shapes == "all-shapes" {
        SHAPES.iter().collect()
    } else {
        shapes
            .split(',')
            .filter_map(|n| SHAPES.iter().find(|s| s.name == n.trim()))
            .collect()
    }
}

pub async fn run(dir: &Path, rows: usize, batch: usize, lang: &str, shapes: &str) -> Result<()> {
    // An empty run has no interval to divide by, so the rate would print `NaN`.
    // It also measures nothing, so refuse it rather than reporting a figure.
    if rows == 0 {
        return Err(common::Error::Invalid(
            "write-bench: rows must be greater than 0".into(),
        ));
    }
    // Same startup the server performs. Without `start_background_tasks` the
    // engine has **no bottom pool**, and every commit's index work runs inline
    // on the statement's own thread (`run_commit_bottom`'s fallback): a run
    // would then measure the single-threaded shape the server never has, and the
    // cross-index fan-out could not show up at all. The periodic triggers are
    // the reason this looks heavier than a plain open; they are set to `ZERO`
    // below so nothing fires during the measurement.
    let e = std::sync::Arc::new(Engine::open_default_async(dir).await?);
    e.start_background_tasks(
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
    )
    .await;
    let text = text_for(lang);
    let cols: Vec<String> = ["id", "a", "b", "c", "v"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    let wanted = select_shapes(shapes);
    if wanted.is_empty() {
        return Err(common::Error::Invalid(format!(
            "write-bench: no shape in '{shapes}' (have: base, ft1, ft3, hnsw, all, sec)"
        )));
    }

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!(
        "write-bench: dir={} rows={rows} batch={batch} lang={lang} cores={cores}",
        dir.display()
    );
    println!(
        "{:<6} {:>9} {:>10} {:>9} {:>7}",
        "shape", "rows/s", "wall_s", "cpu_s", "cores"
    );

    for shape in wanted {
        let table = format!("wb_{}", shape.name);
        let _ = e.execute(&format!("DROP TABLE IF EXISTS {table};")).await;
        e.execute(&format!(
            "CREATE TABLE {table} (id INT, a VARCHAR, b VARCHAR, c VARCHAR, \
             v EMBEDDING(FLOAT,{DIM}));"
        ))
        .await?;
        for ddl in shape.ddl {
            e.execute(&ddl.replace("{t}", &table)).await?;
        }

        // DDL and the first batch's catalog work are not part of the rate, but
        // the index build **is** - it happens inside the inserts, which is
        // exactly what the load test pays too.
        //
        // Only the insert is timed. `batch_rows` allocates three strings and 32
        // sines per row, which is input generation rather than engine work;
        // building the next batch between two timed inserts keeps that cost out
        // of the rate and the core figure without holding every batch at once.
        // CPU is sampled around each insert, not once around the loop: the
        // generation between two inserts is this process's CPU too, and a
        // single outer pair would count it as engine work. Each interval is a
        // whole batch of inserts, so the clock tick granularity (~10 ms) is
        // small next to it.
        let mut next = batch_rows(0, batch.min(rows), text);
        let mut wall = 0.0f64;
        let mut cpu = 0.0f64;
        let mut cpu_known = true;
        let mut i = 0usize;
        while i < rows {
            let n = next.len();
            let qualified = format!("default_db.{table}");
            let current = std::mem::take(&mut next);
            i += n;
            let c0 = cpu_seconds();
            let started = Instant::now();
            e.insert_literals(&qualified, Some(&cols), current).await?;
            wall += started.elapsed().as_secs_f64();
            match (c0, cpu_seconds()) {
                (Some(a), Some(b)) => cpu += b - a,
                _ => cpu_known = false,
            }
            if i < rows {
                next = batch_rows(i, batch.min(rows - i), text);
            }
        }
        if !cpu_known {
            cpu = 0.0;
        }
        let cores = if cpu > 0.0 {
            format!("{:.2}", cpu / wall)
        } else {
            "n/a".to_string()
        };
        println!(
            "{:<6} {:>9.0} {:>10.2} {:>9.2} {:>7}",
            shape.name,
            rows as f64 / wall,
            wall,
            cpu,
            cores
        );
    }
    e.flush().await?;
    Ok(())
}
