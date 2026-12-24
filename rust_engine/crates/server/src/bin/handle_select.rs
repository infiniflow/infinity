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

//! Reads a Thrift `Select` CALL from stdin, runs `SELECT * FROM <table>` against
//! the engine (after a small fixture), and writes a `SelectResponse` REPLY to
//! stdout — a real query over the wire:
//!   cargo run -q -p infinity-server --bin handle-select < call.bin > reply.bin
use std::io::Write;

use executor::{Engine, QueryResult};
use server::{read_select_call, select_response_from, write_select_response, SelectResponseWire};

fn main() {
    executor::scheduler().block_on_runtime(run());
}

async fn run() {
    let dir = std::env::temp_dir().join(format!("infinity-select-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open_async(&dir, Default::default())
        .await
        .expect("open engine");

    let mut stdin = std::io::stdin();
    let (seq, req) = read_select_call(&mut stdin).expect("decode Select call");
    let t = &req.table_name;

    // fixture so the query returns data
    let _ = engine
        .execute(&format!("CREATE TABLE {t} (id INT, name VARCHAR);"))
        .await;
    let _ = engine
        .execute(&format!("INSERT INTO {t} VALUES (1, 'a');"))
        .await;
    let _ = engine
        .execute(&format!("INSERT INTO {t} VALUES (2, 'b');"))
        .await;

    let display = req.to_sql();
    let resp = match (engine.execute_parsed(vec![req.into_statement()], &display)).await {
        Ok(rs) => match rs.into_iter().next() {
            Some(QueryResult::Rows { columns, rows, .. }) => {
                let text: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|v| v.to_slt_string()).collect())
                    .collect();
                select_response_from(&columns, &text)
            }
            other => SelectResponseWire {
                error_code: 1,
                error_msg: format!("unexpected result: {other:?}"),
                column_defs: vec![],
                column_fields: vec![],
                extra_result: String::new(),
            },
        },
        Err(e) => SelectResponseWire {
            error_code: 1,
            error_msg: e.to_string(),
            column_defs: vec![],
            column_fields: vec![],
            extra_result: String::new(),
        },
    };
    let _ = (engine.flush()).await;

    let mut out = std::io::stdout().lock();
    write_select_response(&mut out, seq, &resp).expect("write reply");
    out.flush().expect("flush");
}
