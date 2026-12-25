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

//! Minimal HTTP/1.1 JSON front-end seed (plan §2.5 / M4). Hand-rolled (no
//! framework dependency) so it builds offline; a production front-end will use a
//! real HTTP stack (axum/hyper) per the plan's dependency table.
//!
//! Routes mirror `src/network/http_server_impl.cpp` (§4249-4357): the
//! database/table/column/index/docs families, `SHOW SEGMENTS`/`SHOW BLOCKS`,
//! `/configs`, `/snapshots/*`, `/variables/*`, `/instance/*` and `/admin/*`.
//! A route whose data has no engine accessor yet answers with the reference's
//! error envelope and error code 3032 (`kNotSupported`) instead of a
//! fabricated value.
//!
//!   `GET  /health`  -> `ok`
//!   `POST /query`   body `{"sql": "..."}` -> `{"columns":[...],"rows":[[...]]}` or `{"error":"..."}`

use std::net::TcpListener;
use std::sync::Arc;

use common::LogicalType;
use executor::{Engine, Literal, QueryResult};
use parser::{
    BoolOp, ExprAst, MatchClause, OrderKey, Predicate, SearchClause, SelectItem, Statement,
};

use crate::peer::{NodeRole, PeerManager};
use crate::{Error, Result, SHOW_BLOCKS_COLUMNS, SHOW_SEGMENTS_COLUMNS};

/// A tiny HTTP server that runs SQL against an [`Engine`].
pub struct HttpServer {
    listener: TcpListener,
    engine: Arc<Engine>,
    /// Cluster state behind `/admin/node*` (C++ `AdminShowCurrentNodeHandler`
    /// &co). A standalone HTTP front end is the leader of an empty cluster,
    /// the same node `Server::bind` registers for `SHOW CURRENT NODE`.
    peer: Arc<PeerManager>,
}

impl HttpServer {
    pub fn bind(addr: &str, engine: Arc<Engine>) -> Result<Self> {
        // Same trap as the Thrift port: macOS lets the wildcard bind coexist
        // with another process's `127.0.0.1` listener and sends every local REST
        // client there (see `reject_taken_loopback`).
        crate::reject_taken_loopback(addr)?;
        let listener = TcpListener::bind(addr).map_err(|e| Error::io(addr, e))?;
        let bound = listener.local_addr().map_err(|e| Error::io(addr, e))?;
        let peer = Arc::new(PeerManager::new(
            "leader",
            bound.ip().to_string(),
            i64::from(bound.port()),
        ));
        Ok(Self {
            listener,
            engine,
            peer,
        })
    }

    /// The peer/cluster registry the admin routes report.
    pub fn peer(&self) -> Arc<PeerManager> {
        Arc::clone(&self.peer)
    }

    pub fn local_addr(&self) -> Result<String> {
        Ok(self
            .listener
            .local_addr()
            .map_err(|e| Error::io("<addr>", e))?
            .to_string())
    }

    /// Serves HTTP on the **caller's** runtime.
    ///
    /// One task per connection; the request body is decoded on the reactor and
    /// the SQL runs on the engine's scheduler, so a slow query never blocks the
    /// accept loop. The front end no longer owns a runtime: it is a task on the
    /// one the caller spawned it on.
    pub async fn serve(self) {
        self.listener
            .set_nonblocking(true)
            .expect("set the http listener non-blocking");
        let listener =
            tokio::net::TcpListener::from_std(self.listener).expect("adopt the http listener");
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            let engine = Arc::clone(&self.engine);
            let peer = Arc::clone(&self.peer);
            // Per connection, on the engine's runtime: one place owns every
            // task and its shutdown, so a connection cannot outlive it.
            executor::scheduler().spawn_task(async move {
                let _ = handle_async(stream, engine, peer).await;
            });
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // RFC 8259 forbids a raw U+0000..=U+001F in a string, and a `/query`
            // answer can carry one: `SELECT '\u{1}'` returns the control
            // character in a cell. Writing it through produced a body no client
            // could parse.
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

fn rows_json(columns: &[String], rows: &[Vec<String>]) -> String {
    let cols = columns
        .iter()
        .map(|c| format!("\"{}\"", json_escape(c)))
        .collect::<Vec<_>>()
        .join(",");
    let rs = rows
        .iter()
        .map(|r| {
            let cells = r
                .iter()
                .map(|v| format!("\"{}\"", json_escape(v)))
                .collect::<Vec<_>>()
                .join(",");
            format!("[{cells}]")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"columns\":[{cols}],\"rows\":[{rs}]}}")
}

/// Extracts the `sql` field from a JSON object like `{"sql":"..."}`.
///
/// Goes through the real JSON reader instead of scanning for the closing quote
/// itself. The hand-rolled scanner treated `\` as "copy the next character
/// verbatim", which is wrong for every escape that is not a single character:
/// a client that sends `\u00fa` (Python's `json.dumps` default for a non-ASCII
/// character) had the backslash dropped and the field stored the literal text
/// `u00fa` — the whole enwiki body corrupted that way, 12 characters longer per
/// non-ASCII code point. Parsing the document keeps `\uXXXX`, the surrogate
/// pairs and the ordinary escapes on the one code path that already handles
/// them.
/// The string-valued `sql` field of an already-parsed document.
///
/// Separate from `parse_json` so the route can tell "this body is not JSON"
/// from "this JSON has no `sql` string" - `parse_json` now also fails on an
/// unpaired surrogate, which is a malformed body rather than a missing field.
fn sql_of(doc: Json) -> Option<String> {
    match doc {
        Json::Obj(fields) => {
            fields
                .into_iter()
                .find(|(k, _)| k == "sql")
                .and_then(|(_, v)| match v {
                    Json::Str(s) => Some(s),
                    _ => None,
                })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// JSON (a small recursive-descent reader: the REST front-end only sees plain
// JSON documents, so a full serde dependency is unnecessary)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// A JSON number, kept as its source text: a 64-bit integer has to keep
    /// every digit (the reference reads `raw_json()`), which `f64` cannot.
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => n.parse().ok(),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }
    fn as_obj(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Obj(o) => Some(o),
            _ => None,
        }
    }
}

fn parse_json(text: &str) -> Option<Json> {
    /// RFC 8259 whitespace: space, tab, line feed, carriage return. Not
    /// `char::is_whitespace`, which also accepts vertical tab and form feed -
    /// those are not JSON whitespace, so a body ending with `\x0b` would have
    /// passed the end-of-input check.
    fn skip(s: &[u8], i: &mut usize) {
        while *i < s.len() && matches!(s[*i], b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        }
    }
    /// The deepest nesting `value` descends into before giving up.
    ///
    /// `value` recurses per object member and array element; without a limit a
    /// body of tens of thousands of nested arrays in a field `sql_of` later
    /// ignores overflows the serving thread's stack, and a Rust stack overflow
    /// aborts the process instead of failing the request. 128 is far past
    /// anything the REST front-end uses and far below what a stack holds.
    const MAX_DEPTH: u32 = 128;
    fn value(s: &[u8], i: &mut usize, depth: u32) -> Option<Json> {
        if depth > MAX_DEPTH {
            return None;
        }
        skip(s, i);
        if *i >= s.len() {
            return None;
        }
        match s[*i] {
            b'{' => {
                *i += 1;
                let mut out = Vec::new();
                skip(s, i);
                if *i < s.len() && s[*i] == b'}' {
                    *i += 1;
                    return Some(Json::Obj(out));
                }
                loop {
                    skip(s, i);
                    let key = string(s, i)?;
                    skip(s, i);
                    if *i >= s.len() || s[*i] != b':' {
                        return None;
                    }
                    *i += 1;
                    let v = value(s, i, depth + 1)?;
                    out.push((key, v));
                    skip(s, i);
                    if *i < s.len() && s[*i] == b',' {
                        *i += 1;
                        continue;
                    }
                    break;
                }
                skip(s, i);
                if *i >= s.len() || s[*i] != b'}' {
                    return None;
                }
                *i += 1;
                Some(Json::Obj(out))
            }
            b'[' => {
                *i += 1;
                let mut out = Vec::new();
                skip(s, i);
                if *i < s.len() && s[*i] == b']' {
                    *i += 1;
                    return Some(Json::Arr(out));
                }
                loop {
                    let v = value(s, i, depth + 1)?;
                    out.push(v);
                    skip(s, i);
                    if *i < s.len() && s[*i] == b',' {
                        *i += 1;
                        continue;
                    }
                    break;
                }
                skip(s, i);
                if *i >= s.len() || s[*i] != b']' {
                    return None;
                }
                *i += 1;
                Some(Json::Arr(out))
            }
            b'"' => Some(Json::Str(string(s, i)?)),
            b't' if s.len() >= *i + 4 && &s[*i..*i + 4] == b"true" => {
                *i += 4;
                Some(Json::Bool(true))
            }
            b'f' if s.len() >= *i + 5 && &s[*i..*i + 5] == b"false" => {
                *i += 5;
                Some(Json::Bool(false))
            }
            b'n' if s.len() >= *i + 4 && &s[*i..*i + 4] == b"null" => {
                *i += 4;
                Some(Json::Null)
            }
            _ => {
                let start = *i;
                while *i < s.len()
                    && matches!(s[*i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                {
                    *i += 1;
                }
                let text = std::str::from_utf8(&s[start..*i]).ok()?;
                // `parse::<f64>` is not a grammar check: it accepts `007` and
                // `1.`, neither of which JSON allows, so a malformed body would
                // reach `engine.execute` through the `/query` validation. The
                // grammar is small enough to check directly.
                if !is_json_number(text) {
                    return None;
                }
                Some(Json::Num(text.to_string()))
            }
        }
    }
    /// Reads the four hex digits of a `\uXXXX` escape and advances `i`.
    fn hex4(s: &[u8], i: &mut usize) -> Option<u32> {
        let digits = s.get(*i..*i + 4)?;
        let mut cp = 0u32;
        for &d in digits {
            cp = (cp << 4) | u32::from((d as char).to_digit(16)? as u8);
        }
        *i += 4;
        Some(cp)
    }
    fn string(s: &[u8], i: &mut usize) -> Option<String> {
        if *i >= s.len() || s[*i] != b'"' {
            return None;
        }
        *i += 1;
        let mut out: Vec<u8> = Vec::new();
        while *i < s.len() {
            let c = s[*i];
            *i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    if *i >= s.len() {
                        return None;
                    }
                    let e = s[*i];
                    *i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let cp = hex4(s, i)?;
                            // A character below the BMP is escaped as a UTF-16
                            // surrogate pair (`\ud83d\ude00` for U+1F600), and
                            // neither half is a `char` on its own. Decoding them
                            // one by one wrote two U+FFFD and stored `��` where
                            // the client sent `😀`. RFC 8259 requires the pair;
                            // an unpaired half is rejected rather than silently
                            // replaced, so a bad escape never becomes data.
                            let cp = match cp {
                                0xD800..=0xDBFF => {
                                    // High surrogate: the low half must follow
                                    // immediately as another `\uXXXX` escape.
                                    if s.get(*i..*i + 2)? != b"\\u" {
                                        return None;
                                    }
                                    *i += 2;
                                    let lo = hex4(s, i)?;
                                    if !(0xDC00..=0xDFFF).contains(&lo) {
                                        return None;
                                    }
                                    0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00)
                                }
                                // A lone low surrogate is not a character.
                                0xDC00..=0xDFFF => return None,
                                cp => cp,
                            };
                            let ch = char::from_u32(cp)?;
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        // The escaping characters, which is all RFC 8259
                        // allows. Anything else is not a JSON escape: copying
                        // the byte through (the old `other => out.push(other)`)
                        // turned `\q` into `q` and handed the caller a body
                        // that was never valid.
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        _ => return None,
                    }
                }
                // RFC 8259 requires U+0000..=U+001F inside a string to be an
                // escape. Copying one through (`out.push(c)`) accepted a body
                // that is not JSON, and `/query` then executed its SQL.
                c if c < 0x20 => return None,
                _ => out.push(c),
            }
        }
        None
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let v = value(bytes, &mut i, 0)?;
    // The whole body has to be the document. Without this, `{"sql":"SELECT 1;"}junk`
    // parsed as the object and the rest was silently ignored, so a malformed
    // body reached the engine instead of being answered with `bad json`.
    skip(bytes, &mut i);
    if i != bytes.len() {
        return None;
    }
    Some(v)
}

/// RFC 8259 number grammar: `-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?`.
///
/// Written out rather than delegated to `str::parse::<f64>` so the caller can
/// tell "not a number" from "a number JSON does not spell that way": the
/// parser accepts `007`, `+1`, `1.` and `.5`, and a `/query` body carrying any
/// of them in an unused field is malformed, not merely unusual.
fn is_json_number(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0usize;
    if i < b.len() && b[i] == b'-' {
        i += 1;
    }
    match b.get(i) {
        // A leading zero stands alone; any other digit may open the integer.
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        }
        _ => return false,
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == b.len()
}

/// Restricts a list of identifiers to the ones we accept as names.
fn safe_ident(name: &str) -> Option<&str> {
    // Identifiers start with a letter and contain letters, digits and `_`.
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .map(|c| c.is_ascii_alphabetic())
        .unwrap_or(false);
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    if first_ok && rest_ok {
        Some(name)
    } else {
        None
    }
}

/// Validates an identifier and normalises it to lower case (the catalog keeps
/// canonical lower-case names).
fn ident(name: &str) -> Option<String> {
    safe_ident(name).map(|n| n.to_ascii_lowercase())
}

/// The reference's `ParseColumnType` (`http_server_impl.cpp`) maps the REST
/// spelling onto a `DataType` and rejects what it cannot represent; the SQL
/// grammar is laxer (it accepts `EMBEDDING(bool,3)`), so the check has to run
/// here, on the API boundary, exactly where the reference has it.
fn column_type_error(ty: &str) -> Option<(i64, String)> {
    // `ParseColumnDefs` lower-cases the type and splits it on commas, with no
    // bracket handling: a type that carries a stray `(` — `SPARSE(`, `vector(` —
    // lands in the head token, matches no branch below, and would otherwise be
    // stored verbatim, only to be re-parsed (and indexed into) by the executor.
    let parts: Vec<&str> = ty.split(',').map(|s| s.trim()).collect();
    let head = parts.first().copied().unwrap_or("").to_ascii_lowercase();
    if head.contains(['(', ')']) {
        return Some((3013, format!("{} isn't supported.", parts[0])));
    }
    match head.as_str() {
        "vector" | "multivector" | "tensor" | "tensorarray" => {
            if parts.len() != 3 {
                return Some((
                    3013,
                    "vector / multivector / tensor / tensorarray type syntax error".into(),
                ));
            }
            let etype = parts[2].to_ascii_lowercase();
            let ok = matches!(
                etype.as_str(),
                "int"
                    | "integer"
                    | "int32"
                    | "uint8"
                    | "int8"
                    | "tinyint"
                    | "float"
                    | "float32"
                    | "double"
                    | "float64"
                    | "float16"
                    | "bfloat16"
                    | "bit"
            );
            if !ok {
                return Some((3057, format!("Invalid embedding data type: {}.", parts[2])));
            }
        }
        "sparse" => {
            if parts.len() != 4 {
                return Some((3013, "sparse type syntax error".into()));
            }
            let dtype = parts[2].to_ascii_lowercase();
            let d_ok = matches!(
                dtype.as_str(),
                "integer" | "int" | "int32" | "float" | "float32" | "double" | "float64"
            );
            let itype = parts[3].to_ascii_lowercase();
            let i_ok = matches!(
                itype.as_str(),
                "tinyint"
                    | "int8"
                    | "smallint"
                    | "int16"
                    | "integer"
                    | "int"
                    | "int32"
                    | "bigint"
                    | "int64"
            );
            if !d_ok {
                return Some((3057, format!("Invalid embedding data type: {}.", parts[2])));
            }
            if !i_ok {
                return Some((3057, format!("Invalid embedding data type: {}.", parts[3])));
            }
        }
        "array" => return column_type_error(&parts[1..].join(",")),
        _ => {}
    }
    None
}

/// `vector,4,float` (the REST spelling) -> `Embedding(float,4)`.
fn type_to_sql(ty: &str) -> String {
    let parts: Vec<&str> = ty.split(',').map(|s| s.trim()).collect();
    let head = parts.first().copied().unwrap_or("").to_ascii_lowercase();
    match head.as_str() {
        "integer" => "INTEGER".into(),
        "int" => "INTEGER".into(),
        "tinyint" => "TINYINT".into(),
        "smallint" => "SMALLINT".into(),
        "bigint" => "BIGINT".into(),
        "float" => "FLOAT".into(),
        "double" => "DOUBLE".into(),
        "varchar" => "VARCHAR".into(),
        "boolean" => "BOOLEAN".into(),
        "vector" => format!(
            "Embedding({},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "tensor" => format!(
            "Tensor({},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "tensorarray" => format!(
            "TensorArray({},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "multivector" => format!(
            "MultiVector({},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "sparse" => format!(
            "Sparse({},{},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(3).copied().unwrap_or("int8"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "array" => {
            let inner = parts[1..].join(",");
            format!("Array({})", type_to_sql(&inner))
        }
        "json" => "JSON".into(),
        _ => ty.to_ascii_uppercase(),
    }
}

/// A declared type whose cells are floating point.
fn is_float_type(upper_type: &str) -> bool {
    upper_type.starts_with("FLOAT") || upper_type.starts_with("DOUBLE")
}

/// Converts one JSON cell into the literal the executor takes, the job the
/// reference's `InsertHandler` does when it builds a `ConstantExpr`
/// (`http_server_impl.cpp:955-1350`). No SQL text is produced: the literal
/// vector goes straight to `Engine::insert_literals_inner`.
///
/// `ty` is the target column's declared type, which only decides how an
/// object/array is read (a `JSON` column keeps the JSON text, a `SPARSE` one
/// takes `{index: value}` pairs).
/// `Ok(None)` when the JSON number cannot be represented in the target column.
///
/// The old text path let the lexer apply this check: it read the cell text and
/// failed with `bad int` on a value beyond `i64`. Building the literal
/// directly means the check has to happen here, or the value is silently
/// wrapped.
fn insert_literal(v: &Json, ty: &str) -> std::result::Result<Literal, (u16, String)> {
    let up = ty.to_ascii_uppercase();
    Ok(match v {
        Json::Null => Literal::Null,
        // The reference records `kBoolean`; the literal form the insert path
        // and the reference's stored text agree on is `true`/`false`.
        Json::Bool(b) => Literal::Str(if *b { "true" } else { "false" }.into()),
        Json::Num(n) => match n.parse::<i64>() {
            Ok(i) => Literal::Int(i),
            // Not an `i64`: a fraction/exponent (a float literal), or a u64 the
            // wire allowed. A u64 above `i64::MAX` must not be cast to `i64` —
            // `18446744073709551615` would land as `-1`. For a floating-point
            // column the value survives as a float; anywhere else it cannot be
            // represented, which is what the old text path reported (`bad int`).
            Err(_) => match n.parse::<u64>() {
                Ok(u) if is_float_type(&up) => Literal::Float(u as f64),
                Ok(_) => {
                    return Err(err_response(
                        3013,
                        &format!("parse error: bad int {n} for a column of type '{ty}'"),
                    ))
                }
                Err(_) => Literal::Float(n.parse::<f64>().unwrap_or_default()),
            },
        },
        Json::Str(s) => Literal::Str(s.clone()),
        // A `JSON` column stores the document's own text; any other array
        // column keeps its elements as source text, which is what the
        // encoder's `[a,b,c]` reader consumes for a dense vector or tensor.
        Json::Arr(_) if up.starts_with("JSON") => Literal::Str(render_json(v)),
        Json::Arr(items) => Literal::Array(items.iter().map(array_item_text).collect()),
        Json::Obj(map) if up.starts_with("SPARSE") => Literal::Array(
            map.iter()
                .map(|(k, v)| match v {
                    Json::Num(n) => format!("{k}:{n}"),
                    Json::Str(s) => format!("{k}:{s}"),
                    _ => format!("{k}:0"),
                })
                .collect(),
        ),
        // A JSON column stores the document's own text, whatever its shape.
        // This arm has to come before the sparse/FDE ones: a JSON column takes
        // an object just as it takes an array, and the fallback below is only
        // meant for the object-as-function-expression case.
        Json::Obj(_) if up.starts_with("JSON") => Literal::Str(render_json(v)),
        Json::Obj(_)
            if v.get("function")
                .and_then(Json::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("fde")) =>
        {
            let invalid = || {
                err_response(
                    3013,
                    "FDE expects a rectangular numeric tensor and an integer target dimension",
                )
            };
            let rows = v
                .get("tensor_data")
                .and_then(Json::as_arr)
                .ok_or_else(invalid)?;
            let width = rows
                .first()
                .and_then(Json::as_arr)
                .ok_or_else(invalid)?
                .len();
            let size = rows
                .len()
                .checked_mul(width)
                .filter(|n| (1..=100_000).contains(n))
                .ok_or_else(invalid)?;
            let Some(Json::Num(target)) = v.get("target_dimension") else {
                return Err(invalid());
            };
            let target = target.parse::<i64>().map_err(|_| invalid())?;
            let mut data = Vec::with_capacity(size);
            for row in rows {
                let row = row
                    .as_arr()
                    .filter(|row| row.len() == width)
                    .ok_or_else(invalid)?;
                for value in row {
                    data.push(value.as_f64().ok_or_else(invalid)?);
                }
            }
            Literal::Vector(crate::encode_fde(&data, target).map_err(|e| engine_err(&e))?)
        }
        Json::Obj(_) => {
            return Err(err_response(
                3013,
                "unsupported object value for this column",
            ))
        }
    })
}

/// One element of a [`Literal::Array`], as the text the executor's array and
/// tensor encoders read back. A nested array keeps its brackets; a string
/// element is bare text, because this literal is built directly rather than
/// re-read from SQL (the parser would have stripped the quotes).
fn array_item_text(v: &Json) -> String {
    match v {
        // The text the SQL round-trip used to produce: `NULL` arrived as a bare
        // identifier, so it kept its upper-case spelling.
        Json::Null => "NULL".into(),
        Json::Bool(b) => b.to_string(),
        Json::Num(n) => n.clone(),
        Json::Str(s) => s.clone(),
        Json::Arr(items) => format!(
            "[{}]",
            items
                .iter()
                .map(array_item_text)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Json::Obj(_) => render_json(v),
    }
}

/// The option string a fusion dictionary becomes, with the REST spelling of a
/// fused MaxSim query translated to the executor's.
///
/// The SDK's `fusion_params` names the three tensor fields `field`,
/// `query_tensor` and `element_type`; `fuse_match_tensor` reads
/// `column_name`, `search_tensor` and `tensor_data_type` - the names the Thrift
/// front end already writes (`read_fusion_expr`). Passing them through
/// unchanged made `FUSION('match_tensor')` fail with
/// "no column '' for match_tensor". Both entries that can carry a fusion (the
/// `search` array and the top-level `fusion` key) go through here, so the two
/// cannot drift.
fn fusion_param_pairs(params: Option<&Json>) -> std::result::Result<Vec<String>, (u16, String)> {
    let mut parts: Vec<String> = Vec::new();
    match params {
        None | Some(Json::Null) => {}
        Some(Json::Str(s)) if !s.is_empty() => parts.push(s.clone()),
        // An empty string is "no parameters", the same as an absent key.
        Some(Json::Str(_)) => {}
        Some(Json::Obj(o)) => {
            for (k, v) in o {
                let text = v
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| render_json(v));
                let key = match k.as_str() {
                    "field" => "column_name",
                    "query_tensor" => "search_tensor",
                    "element_type" => "tensor_data_type",
                    _ => k.as_str(),
                };
                parts.push(format!("{key}={text}"));
            }
        }
        // A scalar or an array is not a parameter set. The executor reads only
        // `key=value` tokens and silently skips anything else, so passing the
        // value through ran the query with **default** fusion settings and
        // answered rows for a request the client never made.
        Some(_) => {
            return Err(err_response(
                3013,
                "fusion params must be an object of key/value pairs or a non-empty string",
            ))
        }
    }
    Ok(parts)
}

fn render_json(v: &Json) -> String {
    match v {
        Json::Null => "null".into(),
        Json::Bool(b) => b.to_string(),
        Json::Num(n) => n.clone(),
        Json::Str(s) => format!("\"{}\"", json_escape(s)),
        Json::Arr(a) => format!(
            "[{}]",
            a.iter().map(render_json).collect::<Vec<_>>().join(",")
        ),
        Json::Obj(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("\"{}\":{}", json_escape(k), render_json(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn err_response(code: i64, msg: &str) -> (u16, String) {
    (
        500,
        format!(
            "{{\"error_code\":{code},\"error_msg\":\"{}\"}}",
            json_escape(msg)
        ),
    )
}

/// The catalog id of `column` on `table`, as `ShowIndex` reports it.
///
/// C++ `TableIndexMeta::GetTableIndexInfo` prints
/// `column_def->id_` (`index_column_ids_`), not the column's position. The port
/// keeps the ids in `TableMeta::ids`; a table whose record has no ids (an older
/// directory) reports an empty string rather than a fabricated number.
fn column_id_of(engine: &Engine, table: &str, column: &str) -> String {
    let Some(meta) = engine.catalog().get_table_by_name(table).ok().flatten() else {
        return String::new();
    };
    let Some(at) = meta.columns.iter().position(|c| c == column) else {
        return String::new();
    };
    meta.ids
        .get(at)
        .map(|id| id.to_string())
        .unwrap_or_default()
}

/// 3032 `kNotSupported` (`src/common/status.cppm:83`).
const NOT_SUPPORTED: i64 = 3032;

/// The reference's error envelope for a route this build cannot serve: the
/// value would have to be fabricated, so the route says what data it needs
/// instead. `needs` names the engine accessor that would make it real.
fn not_supported(route: &str, needs: &str) -> (u16, String) {
    (
        501,
        format!(
            "{{\"error_code\":{NOT_SUPPORTED},\"error_msg\":\"{} is not supported in this build: needs {}\"}}",
            json_escape(route),
            json_escape(needs)
        ),
    )
}

/// The configuration knobs `SHOW CONFIGS` reports when nothing has set them.
///
/// `Engine::seed_config` fills the map from the resolved config file at startup,
/// so in a served process these are already present; the list stays because a
/// query front end may also be used on a bare engine (`cargo test`, the
/// embedded FFI), where no file was read. It is the executor's own list rather
/// than a copy here, so a knob cannot be queryable in one front end only.
const CONFIG_KEYS: &[&str] = &executor::QUERYABLE_CONFIG_KEYS;

/// `ShowConfigsHandler`: `{"<config>": "<value>", …, "error_code": 0}`.
/// The reference's `IntegerOption`s are rendered as JSON numbers (the SDK
/// hands `config_value` to the caller as an `int`), everything else as strings.
pub(crate) fn config_is_numeric(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cleanup_interval"
            | "checkpoint_interval"
            | "compact_interval"
            | "optimize_interval"
            | "cache_result_capacity"
            | "mem_index_capacity"
            | "buffer_manager_size"
            | "memindex_memory_quota"
            | "lru_num"
            | "wal_compact_threshold"
            | "log_file_max_size"
            | "log_file_rotate_count"
    )
}

fn config_value_json(name: &str, value: &str) -> String {
    match (config_is_numeric(name), value.trim().parse::<u64>()) {
        (true, Ok(number)) => number.to_string(),
        _ => format!("\"{}\"", json_escape(value)),
    }
}

fn configs_json(engine: &Engine) -> String {
    let mut pairs: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for &key in CONFIG_KEYS {
        if let Some(v) = engine.config_get(key) {
            pairs.insert(key.to_string(), v);
        }
    }
    for (k, v) in engine.config_all() {
        pairs.insert(k, v);
    }
    let body = pairs
        .iter()
        .map(|(k, v)| format!("\"{}\":{}", json_escape(k), config_value_json(k, v)))
        .collect::<Vec<_>>()
        .join(",");
    if body.is_empty() {
        "{\"error_code\":0}".to_string()
    } else {
        format!("{{{body},\"error_code\":0}}")
    }
}

/// The single-field body of `POST /configs` (`SetConfigHandler`): the name and
/// its JSON literal, or the reference's 3076 "No config will be set".
/// The one `(name, value)` pair of a request body, with the value as text.
///
/// The value is **not** SQL-quoted: the caller hands it to
/// [`Statement::SetConfig`], which takes the setting's own spelling.
fn single_field(doc: &Json) -> Option<(String, String)> {
    let obj = doc.as_obj()?;
    if obj.len() != 1 {
        return None;
    }
    let (name, value) = &obj[0];
    let value = match value {
        Json::Str(s) => s.clone(),
        Json::Num(n) => n.clone(),
        Json::Bool(b) => b.to_string(),
        _ => return None,
    };
    Some((name.clone(), value))
}

/// `NodeInfo` as the reference's node objects (`AdminListAllNodesHandler`).
fn node_json(node: &crate::peer::NodeInfo) -> String {
    format!(
        "{{\"name\":\"{}\",\"role\":\"{}\",\"status\":\"{}\",\"address\":\"{}:{}\",\"last_update\":\"{}\",\"heartbeat\":{}}}",
        json_escape(node.node_name()),
        json_escape(&node.node_role().to_string()),
        json_escape(&node.node_status().to_string()),
        json_escape(node.node_ip()),
        node.node_port(),
        node.update_ts(),
        node.heartbeat_count()
    )
}

/// Maps the `role` field of `POST /admin/node/current` onto a [`NodeRole`].
fn parse_role(text: &str) -> Option<NodeRole> {
    match text.to_ascii_lowercase().as_str() {
        "admin" => Some(NodeRole::Admin),
        "standalone" => Some(NodeRole::Standalone),
        "leader" => Some(NodeRole::Leader),
        "follower" => Some(NodeRole::Follower),
        "learner" => Some(NodeRole::Learner),
        _ => None,
    }
}

fn engine_err(e: &Error) -> (u16, String) {
    err_response(e.status_code(), &e.to_string())
}

/// The declared types of a table's columns.
///
/// Reads the catalog record the `SHOW TABLE … COLUMNS` statement would have
/// reported, instead of running that statement: the caller already holds the
/// name, so the statement would only round-trip through the parser.
fn column_types(engine: &Engine, table: &str) -> Vec<(String, String)> {
    match engine.catalog().get_table_by_name(table) {
        Ok(Some(meta)) => meta
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.clone(), meta.types.get(i).cloned().unwrap_or_default()))
            .collect(),
        _ => Vec::new(),
    }
}

/// A JSON cell for a result value, typed from the declared column type.
fn cell_json(value: &str, ty: &str) -> String {
    let up = ty.to_ascii_uppercase();
    if value.eq_ignore_ascii_case("null") {
        return "null".to_string();
    }
    let numeric = up.is_empty()
        || up.starts_with("INT")
        || up.starts_with("UINT")
        || up.starts_with("TINYINT")
        || up.starts_with("SMALLINT")
        || up.starts_with("BIGINT")
        || up.starts_with("FLOAT")
        || up.starts_with("DOUBLE")
        || up.starts_with("DECIMAL");
    if numeric {
        if let Ok(n) = value.parse::<i64>() {
            return n.to_string();
        }
        if let Ok(f) = value.parse::<f64>() {
            return format!("{f}");
        }
    }
    format!("\"{}\"", json_escape(value))
}

/// The REST spelling of a declared type (`Integer` -> `integer`).
#[allow(dead_code)]
fn rest_type_name(decl: &str) -> String {
    let up = decl.to_ascii_uppercase();
    for (prefix, name) in [
        ("TINYINT", "tinyint"),
        ("SMALLINT", "smallint"),
        ("BIGINT", "bigint"),
        ("INTEGER", "integer"),
        ("INT", "int"),
        ("FLOAT16", "float16"),
        ("BFLOAT16", "bfloat16"),
        ("FLOAT", "float"),
        ("DOUBLE", "double"),
        ("BOOLEAN", "boolean"),
        ("VARCHAR", "varchar"),
        ("JSON", "json"),
    ] {
        if up.starts_with(prefix) {
            return name.to_string();
        }
    }
    decl.to_string()
}

/// `[[{"col": v, "col_bitmap": true}, …], …]`
/// The result type of a projected expression the engine names after itself
/// (`trunc(c1, 14)` yields text). Unknown expressions stay untyped.
fn expr_result_type(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    let f = n.split('(').next().unwrap_or("");
    match f {
        "trunc"
        | "truncate"
        | "upper"
        | "lower"
        | "substr"
        | "substring"
        | "trim"
        | "ltrim"
        | "rtrim"
        | "reverse"
        | "md5"
        | "concat"
        | "json_extract"
        | "json_extract_string"
        | "json_keys" => "Varchar".to_string(),
        _ => String::new(),
    }
}

fn output_json(columns: &[String], types: &[String], rows: &[Vec<String>]) -> String {
    let rows_json = rows
        .iter()
        .map(|r| {
            let cells = r
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let name = columns.get(i).cloned().unwrap_or_default();
                    let ty = types.get(i).cloned().unwrap_or_default();
                    format!(
                        "{{\"{}\":{},\"{}_bitmap\":{}}}",
                        json_escape(&name),
                        cell_json(v, &ty),
                        json_escape(&name),
                        !v.eq_ignore_ascii_case("null")
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("[{cells}]")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{rows_json}]")
}

/// Builds a [`parser::ColumnDef`] from one REST `fields` entry.
///
/// The executor reads `type_text` (and `comment`/`default`/`not_null`); `ty`
/// mirrors what the SQL parser would have produced so the AST is the same
/// shape either way.
fn column_def(
    name: &str,
    ty: &str,
    comment: Option<&str>,
    default: Option<&Json>,
    not_null: bool,
) -> std::result::Result<parser::ColumnDef, (u16, String)> {
    let text = type_to_sql(ty);
    let head = text
        .split(['(', ','])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let logical = match head.as_str() {
        "BOOLEAN" | "BOOL" => LogicalType::Boolean,
        "TINYINT" => LogicalType::TinyInt,
        "SMALLINT" => LogicalType::SmallInt,
        "INTEGER" | "INT" => LogicalType::Integer,
        "BIGINT" => LogicalType::BigInt,
        "FLOAT" => LogicalType::Float,
        "DOUBLE" => LogicalType::Double,
        "VARCHAR" | "TEXT" => LogicalType::Varchar,
        _ => LogicalType::Invalid,
    };
    let default = match default {
        Some(Json::Str(s)) => Some(Literal::Str(s.clone())),
        Some(other) => Some(insert_literal(other, &text)?),
        None => None,
    };
    Ok(parser::ColumnDef {
        name: name.to_ascii_lowercase(),
        ty: logical,
        type_text: text.to_ascii_uppercase(),
        default,
        not_null,
        comment: comment.map(str::to_string),
        sparse_store: None,
    })
}

/// Parses a REST `filter` string as **one** predicate.
///
/// The fragment is client text, so it is parsed here and never concatenated
/// into a statement: `parse_predicate` rejects anything after the expression,
/// which is what stops `c1 = 1; DROP TABLE t` from being two statements.
///
/// Only an **empty** string means "no filter", which is what the text path did:
/// a whitespace-only one used to reach `parse` and fail, and treating it as
/// "match everything" turns a malformed DELETE/UPDATE into a whole-table one.
///
/// The text is not rewritten here. `rewrite_pseudo` (`_score` → `score()`)
/// substitutes on the raw text and would also hit those spellings inside a
/// string literal, so `label = '_score'` would match the wrong rows. The query
/// path applies it where it was always applied — see `docs_select`.
fn parse_filter(text: &str) -> std::result::Result<Option<Predicate>, (u16, String)> {
    if text.is_empty() {
        return Ok(None);
    }
    parser::parse_predicate(text)
        .map(Some)
        .map_err(|e| err_response(3063, &format!("Invalid filter expression: {text} ({e})")))
}

fn create_option_sql(body: &Json) -> std::result::Result<(bool, bool), (u16, String)> {
    match body.get("create_option") {
        None => Ok((false, false)),
        Some(v) => match v.as_str().unwrap_or("") {
            "error" => Ok((false, false)),
            "ignore_if_exists" => Ok((true, false)),
            // The reference does not implement replace yet.
            "replace_if_exists" => Err(err_response(3032, "not supported: replace_if_exists")),
            other => Err(err_response(
                3074,
                &format!("invalid create option: {other}"),
            )),
        },
    }
}

fn drop_option_sql(body: &Json) -> std::result::Result<bool, (u16, String)> {
    match body.get("drop_option") {
        None => Ok(false),
        Some(v) => match v.as_str().unwrap_or("") {
            "error" => Ok(false),
            "ignore_if_not_exists" => Ok(true),
            other => Err(err_response(3075, &format!("invalid drop option: {other}"))),
        },
    }
}

/// Accepts either a bare string (`"c1"`, `"c1,c2"`) or an array of strings.
fn str_list(v: &Json) -> Vec<String> {
    match v {
        Json::Str(s) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        Json::Arr(a) => a
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Builds the `SELECT` a `GET …/docs` request describes.
///
/// The request fields are assembled into a [`Statement::Select`] directly. The
/// previous version rendered them to SQL text, which meant a `filter` string
/// the client sent went through the parser as text: `c1 = 1; DROP TABLE t`
/// filtered nothing and dropped `t`. Parsing the fragment on its own (with
/// [`parser::parse_predicate`]) and handing the AST to the engine keeps the
/// fragment a fragment.
fn docs_select(
    body: &Json,
    db: &str,
    table: &str,
) -> std::result::Result<Statement, (u16, String)> {
    let output: Vec<String> = body
        .get("output")
        .and_then(Json::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(Json::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_else(|| vec!["*".to_string()]);
    let named: Vec<String> = output.iter().map(|o| named_output(o)).collect();
    // `SELECT … AS c2_sub … WHERE c2_sub = …`: the Thrift path substitutes the
    // projection aliases into WHERE/HAVING (`SelectReq::to_sql`), so mirror it
    // here — the engine itself resolves WHERE against table columns only.
    let aliases: Vec<(String, String)> = named.iter().filter_map(|n| split_alias(n)).collect();

    let err = |e: common::Error| err_response(3013, &e.to_string());
    let mut items: Vec<SelectItem> = Vec::with_capacity(named.len());
    let mut out_aliases: Vec<Option<String>> = Vec::with_capacity(named.len());
    for n in &named {
        // The REST DSL puts the alias in the projection text (`expr AS name`),
        // so it is split off and re-attached after the item is parsed.
        let (expr, alias) = match split_alias(n) {
            Some((alias, expr)) => (expr, Some(alias)),
            None => (n.clone(), None),
        };
        let (item, parsed_alias) = parser::parse_select_item(&expr).map_err(err)?;
        items.push(item);
        out_aliases.push(alias.or(parsed_alias));
    }

    let mut highlight = Vec::new();
    if let Some(h) = body.get("highlight").and_then(Json::as_arr) {
        highlight = h
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_string)
            .collect();
    }

    let mut search = None;
    if let Some(list) = body.get("search").and_then(Json::as_arr) {
        let mut clause = SearchClause::default();
        for e in list {
            // A fusion entry travels **inside** the search array: the SDK
            // appends `{fusion_method, topn, params}` there (`infinity_http.py`)
            // and the reference reads it from the same place
            // (`http_search_impl.cpp:800-813`). Reading only the top-level
            // `fusion` key ignored every SDK request and silently degraded a
            // multi-match query to a weighted sum.
            if let Some(m) = e.get("fusion_method").and_then(Json::as_str) {
                // The executor reads `fusion_params` (`fuse_matches` parses
                // `topn=…`, per-child `weights`, `column_name` out of it), so
                // the entry has to carry its own `topn` and parameter dict into
                // that string. Dropping them answered the query with the
                // default topn and no weights — the fusion still ran, but on
                // different parameters than the client asked for.
                let mut parts: Vec<String> = Vec::new();
                let topn: i64 = match e.get("topn") {
                    None => 0,
                    Some(Json::Num(n)) => match n.parse::<f64>() {
                        Ok(v) if v.fract() == 0.0 && v >= 1.0 => v as i64,
                        _ => -1,
                    },
                    Some(_) => -1,
                };
                if topn != 0 {
                    parts.push(format!("topn={topn}"));
                }
                parts.extend(fusion_param_pairs(e.get("params"))?);
                let params = parts.join(";");
                clause.fusions.push((m.to_string(), params.clone()));
                clause.fusion = Some(m.to_string());
                clause.fusion_params = Some(params);
                continue;
            }
            let method = e.get("match_method").and_then(Json::as_str).unwrap_or("");
            // An integer topn ≥ 1; anything else becomes -1 so the engine
            // reports the reference's invalid-topn error.
            let topn: i64 = match e.get("topn") {
                None => 10,
                Some(Json::Num(n)) => match n.parse::<f64>() {
                    Ok(v) if v.fract() == 0.0 && v >= 1.0 => v as i64,
                    _ => -1,
                },
                Some(_) => -1,
            };
            // `params` is a dict in the SDK, but tests also send the raw
            // `topn=…` string (or a scalar); anything that is not a dict or a
            // string must be rejected by the engine, so it becomes an unknown
            // option.
            let params = match e.get("params") {
                None | Some(Json::Null) => String::new(),
                Some(Json::Str(s)) => s.clone(),
                Some(Json::Obj(o)) => o
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{k}={}",
                            v.as_str()
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| render_json(v))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(";"),
                Some(_) => "__invalid_param__".to_string(),
            };
            let mut opts = format!("topn={topn}");
            if !params.is_empty() {
                opts = format!("{opts};{params}");
            }
            // Options are a single-quoted literal in the reference's request,
            // so the text keeps its own quotes inside the string value.
            let text_lit = |s: &str| ExprAst::Literal(Literal::Str(s.to_string()));
            match method {
                "dense" => {
                    let field = e.get("fields").and_then(Json::as_str).unwrap_or("");
                    let vec = e
                        .get("query_vector")
                        .map(|v| ExprAst::Literal(Literal::Array(json_array_items(v))))
                        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
                    let elem = match e.get("element_type") {
                        None => "float".to_string(),
                        Some(Json::Str(s)) => s.clone(),
                        Some(_) => "__invalid__".to_string(),
                    };
                    let metric = e.get("metric_type").and_then(Json::as_str).unwrap_or("l2");
                    clause.matches.push(MatchClause {
                        kind: "VECTOR".into(),
                        column: field.to_string(),
                        args: vec![
                            vec,
                            text_lit(&elem),
                            text_lit(metric),
                            ExprAst::Literal(Literal::Int(topn)),
                            text_lit(&opts),
                        ],
                        filter: None,
                    });
                }
                "text" => {
                    let field = match e.get("fields") {
                        None => "",
                        Some(Json::Str(s)) => s,
                        // A non-string field list is invalid; the engine will
                        // report the unknown column.
                        Some(_) => "__invalid__",
                    };
                    let text = e.get("matching_text").and_then(Json::as_str).unwrap_or("");
                    clause.matches.push(MatchClause {
                        kind: "TEXT".into(),
                        column: field.to_string(),
                        args: vec![text_lit(text), text_lit(&opts)],
                        filter: None,
                    });
                }
                "sparse" => {
                    let field = e.get("fields").and_then(Json::as_str).unwrap_or("");
                    let qv = e
                        .get("query_vector")
                        .map(|v| ExprAst::Literal(Literal::Array(sparse_query_items(v))))
                        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
                    let metric = e.get("metric_type").and_then(Json::as_str).unwrap_or("ip");
                    clause.matches.push(MatchClause {
                        kind: "SPARSE".into(),
                        column: field.to_string(),
                        args: vec![
                            qv,
                            text_lit(metric),
                            ExprAst::Literal(Literal::Int(topn)),
                            text_lit(&opts),
                        ],
                        filter: None,
                    });
                }
                "tensor" => {
                    let field = e.get("field").and_then(Json::as_str).unwrap_or("");
                    let vec = e
                        .get("query_tensor")
                        .map(|v| ExprAst::Literal(Literal::Array(json_array_items(v))))
                        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
                    let elem = match e.get("element_type") {
                        None => "float".to_string(),
                        Some(Json::Str(s)) => s.clone(),
                        Some(_) => "__invalid__".to_string(),
                    };
                    // `MATCH TENSOR (col, vec, 'elem', 'options')`: the row count
                    // and the options share the trailing parameter string, so
                    // `topn` is carried in the bag (`args[3]`).
                    clause.matches.push(MatchClause {
                        kind: "TENSOR".into(),
                        column: field.to_string(),
                        args: vec![vec, text_lit(&elem), text_lit("maxsim"), text_lit(&opts)],
                        filter: None,
                    });
                }
                _ => {}
            }
        }
        if let Some(f) = body.get("fusion").and_then(Json::as_arr) {
            for e in f {
                let m = e
                    .get("fusion_method")
                    .and_then(Json::as_str)
                    .unwrap_or("rrf");
                // Same as the in-`search` form above: `topn` and the parameter
                // dict belong in `fusion_params`, which is what the executor
                // parses.
                let mut parts: Vec<String> = Vec::new();
                if let Some(Json::Num(n)) = e.get("topn") {
                    if let Ok(v) = n.parse::<f64>() {
                        if v.fract() == 0.0 && v >= 1.0 {
                            parts.push(format!("topn={}", v as i64));
                        }
                    }
                }
                parts.extend(fusion_param_pairs(e.get("params"))?);
                let params = parts.join(";");
                clause.fusions.push((m.to_string(), params.clone()));
                clause.fusion_params = Some(params);
            }
            if let Some((m, _)) = clause.fusions.last() {
                clause.fusion = Some(m.clone());
            }
        }
        if !clause.matches.is_empty() {
            // More than one match with no fusion is ambiguous, and the
            // reference rejects it rather than picking a default
            // (`search_expr.cpp:70-77`). A silent weighted sum would answer a
            // query the client never asked.
            if clause.matches.len() > 1 && clause.fusion.is_none() {
                return Err(err_response(
                    3075,
                    "more than one match expression requires a fusion method",
                ));
            }
            search = Some(Box::new(clause));
        }
    }

    let where_pred = match body.get("filter").and_then(Json::as_str) {
        Some(f) if !f.is_empty() => {
            let f = crate::substitute_aliases(&rewrite_pseudo(f), &aliases);
            Some(parser::parse_predicate(&f).map_err(err)?)
        }
        _ => None,
    };

    let mut group_by = Vec::new();
    if let Some(g) = body.get("group_by") {
        for c in str_list(g) {
            group_by.push(parser::parse_expr(&rewrite_pseudo(&c)).map_err(err)?);
        }
    }

    let having = match body.get("having") {
        Some(h) => {
            let preds = str_list(h);
            if preds.is_empty() {
                None
            } else {
                let mut acc: Option<Predicate> = None;
                for p in preds {
                    let p = crate::substitute_aliases(&rewrite_pseudo(&p), &aliases);
                    let pred = parser::parse_predicate(&p).map_err(err)?;
                    acc = Some(match acc {
                        Some(a) => Predicate::Bool(Box::new(a), BoolOp::And, Box::new(pred)),
                        None => pred,
                    });
                }
                acc.map(Box::new)
            }
        }
        None => None,
    };

    let mut order_by = Vec::new();
    if let Some(s) = body.get("sort").and_then(Json::as_arr) {
        for x in s {
            // `[col, "asc"]` (thrift-like) or `{col: "asc"}` (the REST SDK)
            let (col, dir) = if let Some(a) = x.as_arr() {
                let col = a.first().and_then(Json::as_str).unwrap_or("");
                let dir = a.get(1).and_then(Json::as_str).unwrap_or("asc");
                (col, dir)
            } else {
                match x.as_obj().and_then(|o| o.first()) {
                    Some((col, dir)) => (col.as_str(), dir.as_str().unwrap_or("asc")),
                    None => continue,
                }
            };
            let col = rewrite_pseudo(col);
            let expr = parser::parse_expr(&col).map_err(err)?;
            order_by.push(OrderKey {
                column: col,
                asc: !dir.eq_ignore_ascii_case("desc"),
                expr: Some(expr),
            });
        }
    }

    let limit = body.get("limit").and_then(|l| {
        l.as_f64()
            .map(|n| n as i64)
            .or_else(|| l.as_str().and_then(|s| s.parse().ok()))
    });
    let offset = body.get("offset").and_then(|o| {
        o.as_f64()
            .map(|n| n as i64)
            .or_else(|| o.as_str().and_then(|s| s.parse().ok()))
    });

    // An offset without a limit means "every row after n": the REST request
    // carries the two as independent fields, and the text path spelled out an
    // unbounded LIMIT so the SQL grammar (which insists on one) accepted it.
    // The tree has no such restriction, so the unbounded limit is written here.
    let limit = limit.or_else(|| offset.map(|_| i64::MAX));
    // `SEARCH` is the one clause the parser refuses to combine with `ORDER BY`
    // (`parser.y:1546`); building the tree skips that reduction, so it is
    // checked here.
    if search.is_some() && !order_by.is_empty() {
        return Err(err_response(
            3013,
            "parse error: SEARCH cannot be combined with ORDER BY",
        ));
    }

    Ok(Statement::Select {
        items,
        from: Some(format!("{db}.{table}")),
        join: None,
        where_pred,
        group_by,
        aliases: out_aliases,
        having,
        order_by,
        limit: limit.map(|n| n.max(0) as u64),
        offset: offset.map(|n| n.max(0) as u64),
        search,
        distinct: false,
        highlight,
        ctes: Vec::new(),
        cross_tables: Vec::new(),
        limit_expr: None,
        offset_expr: None,
    })
}

/// A JSON array as the `Literal::Array` items the executor's vector readers
/// take. A tensor query is a list of sub-vectors, so nesting is preserved.
fn json_array_items(v: &Json) -> Vec<String> {
    match v {
        Json::Arr(items) => items.iter().map(array_item_text).collect(),
        _ => Vec::new(),
    }
}

/// A sparse query `{index: value}` as `index:value` items.
fn sparse_query_items(v: &Json) -> Vec<String> {
    match v {
        Json::Obj(map) => map
            .iter()
            .map(|(k, v)| match v {
                Json::Num(n) => format!("{k}:{n}"),
                Json::Str(s) => format!("{k}:{s}"),
                _ => format!("{k}:0"),
            })
            .collect(),
        Json::Arr(_) => json_array_items(v)
            .into_iter()
            .map(|i| format!("{i}:1"))
            .collect(),
        _ => Vec::new(),
    }
}

/// The REST DSL's pseudo-columns and the functions they stand for.
const PSEUDO_COLUMNS: [(&str, &str); 4] = [
    // The reference rewrites all four to their function spelling
    // (`HTTPSearch::ParseOutput`, `http_search_impl.cpp:656-670`), and the
    // response column is then the **function's** name - `ROW_ID`, not the
    // `_row_id` the request wrote. Treating `_row_id` as a plain column made
    // the REST result carry `_row_id` while the same query over Thrift answered
    // `ROW_ID`; the reference has one name for both transports.
    ("_row_id", "row_id()"),
    ("_score", "score()"),
    ("_distance", "distance()"),
    ("_similarity", "similarity()"),
];

/// Replaces `_row_id`/`_score`/… inside a filter/sort/group expression.
fn rewrite_pseudo(text: &str) -> String {
    let mut out = text.to_string();
    for (alias, expr) in PSEUDO_COLUMNS {
        let mut from = 0usize;
        while let Some(pos) = out[from..].find(alias) {
            let start = from + pos;
            let end = start + alias.len();
            let before_ok = start == 0
                || !out.as_bytes()[start - 1].is_ascii_alphanumeric()
                    && out.as_bytes()[start - 1] != b'_';
            let after_ok = end >= out.len()
                || !out.as_bytes()[end].is_ascii_alphanumeric() && out.as_bytes()[end] != b'_';
            if before_ok && after_ok {
                out.replace_range(start..end, expr);
                from = start + expr.len();
            } else {
                from = end;
            }
        }
    }
    out
}

/// Wraps a bare arithmetic expression so the engine names it `(a + b)`, as
/// the reference does (`(c1 + c2)`).
fn named_output(o: &str) -> String {
    let t = o.trim();
    // The REST DSL names the pseudo-columns with a leading underscore.
    for (alias, expr) in PSEUDO_COLUMNS {
        if t.eq_ignore_ascii_case(alias) {
            return expr.to_string();
        }
    }
    if t.starts_with('(') || t == "*" || t == "count(*)" {
        return t.to_string();
    }
    let has_op = [" + ", " - ", " * ", " / ", " % "]
        .iter()
        .any(|op| t.contains(op));
    if has_op {
        format!("({t})")
    } else {
        t.to_string()
    }
}

/// `expr AS alias` -> `(expr, alias)`; `None` when the projection has no
/// trailing alias.
fn split_alias(projection: &str) -> Option<(String, String)> {
    let lower = projection.to_ascii_lowercase();
    let at = lower.rfind(" as ")?;
    let expr = projection[..at].trim();
    let alias = projection[at + 4..].trim();
    if expr.is_empty() || alias.is_empty() {
        return None;
    }
    if !alias.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((alias.to_string(), expr.to_string()))
}

fn rows_of(results: Vec<QueryResult>) -> (Vec<String>, Vec<Vec<String>>) {
    let mut cols = Vec::new();
    let mut rows = Vec::new();
    for r in results {
        if let QueryResult::Rows {
            columns, rows: rs, ..
        } = r
        {
            cols = columns;
            rows = rs
                .iter()
                .map(|r| r.iter().map(|v| v.to_slt_string()).collect())
                .collect();
        }
    }
    (cols, rows)
}

fn count_of(results: Vec<QueryResult>) -> i64 {
    let mut n = 0i64;
    for r in results {
        match r {
            QueryResult::Deleted { count } | QueryResult::Inserted { count } => n += count as i64,
            _ => {}
        }
    }
    n
}

/// Routes a request to `(status, body)`.
pub fn route<'a>(
    engine: &'a Arc<Engine>,
    peer: &'a PeerManager,
    method: &'a str,
    path: &'a str,
    body: &'a str,
) -> impl std::future::Future<Output = (u16, String)> + Send + 'a {
    // The dispatcher includes every endpoint's statement future. Keep its
    // state off caller stacks, including calls made directly by embedders.
    Box::pin(route_inner(engine, peer, method, path, body))
}

async fn route_inner(
    engine: &Arc<Engine>,
    peer: &PeerManager,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    if method == "GET" && path == "/health" {
        return (200, "ok".to_string());
    }
    if method == "POST" && path == "/query" {
        // Two different faults, two different messages: a body that is not JSON
        // at all (which now includes an unpaired surrogate, since `parse_json`
        // rejects those) and a well-formed document without a string `sql`
        // field. Reporting "missing sql" for the first sent the client looking
        // for a field it had already sent.
        let doc = match parse_json(body) {
            Some(doc) => doc,
            None => return (400, "{\"error\":\"bad json\"}".to_string()),
        };
        return match sql_of(doc) {
            None => (400, "{\"error\":\"missing sql\"}".to_string()),
            Some(sql) => match engine.execute(&sql).await {
                Ok(results) => {
                    let (cols, rows) = rows_of(results);
                    (200, rows_json(&cols, &rows))
                }
                Err(e) => err_response(e.status_code(), &e.to_string()),
            },
        };
    }

    if std::env::var_os("INF_DEBUG_SQL").is_some() {
        eprintln!("[HTTP] {method} {path} {body}");
    }
    let doc = if body.trim().is_empty() {
        Json::Obj(Vec::new())
    } else {
        match parse_json(body) {
            Some(j) => j,
            None => return (400, "{\"error\":\"bad json\"}".to_string()),
        }
    };
    let path_only = path.split('?').next().unwrap_or(path);
    let parts: Vec<&str> = path_only
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();

    // The router is a task, so a statement must be awaited: `execute_blocking`
    // parks the calling thread and a statement's completion can need the very
    // worker it parked (verified by its own assertion, which the HTTP suite hit
    // as `DROP TABLE` killed the connection).
    //
    match parts.first().copied() {
        Some("databases") => route_databases(engine, peer, method, parts.as_slice(), &doc).await,
        Some("configs") => route_configs(engine, peer, method, parts.as_slice(), &doc).await,
        Some("variables") => route_variables(engine, peer, method, parts.as_slice(), &doc).await,
        Some("snapshots") => route_snapshots(engine, peer, method, parts.as_slice(), &doc).await,
        Some("instance") => route_instance(engine, peer, method, parts.as_slice(), &doc).await,
        Some("admin") => route_admin(engine, peer, method, parts.as_slice(), &doc).await,
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// Runs statements the handler built itself.
///
/// Every route that used to `format!` a statement out of request fields
/// goes through here instead. The formatted text was re-tokenised by the
/// parser, so a request field the caller controls (a REST `filter`, a
/// config name) could carry `;` and run a second statement the route never
/// authored. Building the AST directly removes the text layer entirely.
async fn run_ast(
    engine: &Engine,
    stmt: Statement,
    text: &str,
) -> std::result::Result<Vec<QueryResult>, (u16, String)> {
    engine
        .execute_parsed(vec![stmt], text)
        .await
        .map_err(|e| engine_err(&e))
}

/// `/databases*`: the database-level routes, plus a dispatch into the
/// router that owns the resource named by the segment after the table.
async fn route_databases(
    engine: &Arc<Engine>,
    peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["databases"]) => {
            let names: Vec<String> = engine.catalog().list_databases().unwrap_or_default();
            let list = names
                .iter()
                .map(|n| format!("\"{}\"", json_escape(n)))
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"databases\":[{list}]}}"),
            )
        }
        ("POST", ["databases", db]) => {
            let Some(db) = ident(db) else {
                return (404, String::new());
            };
            let (ignore, replace) = match create_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if replace {
                let _ = engine
                    .execute_parsed(
                        vec![Statement::DropDatabase {
                            name: db.clone(),
                            if_exists: true,
                        }],
                        "",
                    )
                    .await;
            }
            let stmt = Statement::CreateDatabase {
                name: db.clone(),
                if_not_exists: ignore,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("DELETE", ["databases", db]) => {
            let Some(db) = ident(db) else {
                return (404, String::new());
            };
            let if_exists = match drop_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            match run_ast(
                engine,
                Statement::DropDatabase {
                    name: db,
                    if_exists,
                },
                "",
            )
            .await
            {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("GET", ["databases", db]) => {
            let Some(db) = ident(db) else {
                return (404, String::new());
            };
            let exists = engine
                .catalog()
                .list_databases()
                .unwrap_or_default()
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&db));
            if !exists {
                return err_response(3021, &format!("database '{db}' does not exist"));
            }
            (
                200,
                format!(
                    "{{\"error_code\":0,\"error_msg\":\"OK\",\"database_name\":\"{}\"}}",
                    json_escape(&db)
                ),
            )
        }
        // Everything under `tables` belongs to one table; dispatch on the
        // segment after its name.
        (_, ["databases", _db, "tables", _table, "columns", ..]) => {
            route_columns(engine, peer, method, parts, doc).await
        }
        (_, ["databases", _db, "tables", _table, "indexes", ..]) => {
            route_indexes(engine, peer, method, parts, doc).await
        }
        (_, ["databases", _db, "tables", _table, "docs", ..]) => {
            route_docs(engine, peer, method, parts, doc).await
        }
        (_, ["databases", _db, "tables", _table, "segments", ..]) => {
            route_segments(engine, peer, method, parts, doc).await
        }
        // The table and everything that hangs off it: the collection
        // (`/tables`), the table itself, the singular `table` alias, and the
        // table-scoped verbs (`meta`, `rename`, `compact`, `optimize`).
        (_, ["databases", _db, "tables", ..]) | (_, ["databases", _db, "table", ..]) => {
            route_tables(engine, peer, method, parts, doc).await
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// O
#[allow(clippy::too_many_arguments)]
async fn route_tables(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        // ---- tables ----
        ("POST", ["databases", db, "tables", table]) => {
            let Some(db) = ident(db) else {
                return err_response(3003, "invalid database name");
            };
            let Some(table) = ident(table) else {
                return err_response(3004, "invalid table name");
            };
            let fields = doc.get("fields").and_then(Json::as_arr).unwrap_or(&[]);
            if fields.is_empty() {
                return err_response(3048, "no column defined");
            }
            let mut cols: Vec<parser::ColumnDef> = Vec::new();
            for f in fields {
                let name = f.get("name").and_then(Json::as_str).unwrap_or("");
                let ty = f.get("type").and_then(Json::as_str).unwrap_or("varchar");
                if name.is_empty() {
                    return err_response(3042, "empty column name");
                }
                if safe_ident(name).is_none() {
                    return err_response(3005, &format!("invalid column name '{name}'"));
                }
                if let Some((code, msg)) = column_type_error(ty) {
                    return err_response(code, &msg);
                }
                let mut not_null = false;
                if let Some(cs) = f.get("constraints").and_then(Json::as_arr) {
                    for c in cs.iter().filter_map(Json::as_str) {
                        if c.eq_ignore_ascii_case("not null") {
                            not_null = true;
                        }
                    }
                }
                cols.push(
                    match column_def(
                        name,
                        ty,
                        f.get("comment").and_then(Json::as_str),
                        f.get("default"),
                        not_null,
                    ) {
                        Ok(c) => c,
                        Err(e) => return e,
                    },
                );
            }
            let (ignore, replace) = match create_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let full = format!("{db}.{table}");
            if replace {
                let _ = run_ast(
                    engine,
                    Statement::DropTable {
                        name: full.clone(),
                        if_exists: true,
                    },
                    "",
                )
                .await;
            }
            // `ignore_if_exists` is carried into the statement and decided by
            // the executor inside the DDL lock. Looking the name up here was a
            // check outside that lock: a concurrent create could commit between
            // the lookup and the statement and answer 3017 for an `Ignore`.
            let stmt = Statement::CreateTable {
                name: full,
                columns: cols,
                opts: Vec::new(),
                if_not_exists: ignore,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("DELETE", ["databases", db, "tables", table]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let if_exists = match drop_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let stmt = Statement::DropTable {
                name: format!("{db}.{table}"),
                if_exists,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("GET", ["databases", db, "tables"]) => {
            let Some(db) = ident(db) else {
                return (404, String::new());
            };
            let prefix = format!("{db}.");
            let tables: Vec<String> = engine
                .catalog()
                .list_tables()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| t.name.starts_with(&prefix))
                .map(|t| t.name.trim_start_matches(&prefix).to_string())
                .collect();
            let names = tables
                .iter()
                .map(|t| format!("\"{}\"", json_escape(t)))
                .collect::<Vec<_>>()
                .join(",");
            let objs = tables
                .iter()
                .map(|t| {
                    format!(
                        "{{\"name\":\"{}\",\"table_name\":\"{}\"}}",
                        json_escape(t),
                        json_escape(t)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!(
                    "{{\"error_code\":0,\"error_msg\":\"OK\",\"tables\":[{objs}],\"table_names\":[{names}]}}"
                ),
            )
        }
        ("GET", ["databases", db, "tables", table]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            match engine.catalog().get_table_by_name(&full) {
                Ok(Some(meta)) => {
                    let rows = engine.row_count(&full).unwrap_or(0);
                    // A table that has not been written to has no segment yet
                    // (the reference reports 0 here too).
                    // Only the count is reported, so the in-memory segment map
                    // answers it: `show_segments_rows` would walk the mirror
                    // tree and stat every file just to build cells this drops.
                    let segments = engine.segments(&full).len();
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"error_msg\":\"OK\",\"database_name\":\"{}\",\"table_name\":\"{}\",\"storage_directory\":\"\",\"column_count\":{},\"segment_count\":{segments},\"row_count\":{rows}}}",
                            json_escape(&db),
                            json_escape(&table),
                            meta.columns.len()
                        ),
                    )
                }
                _ => err_response(3022, &format!("table '{table}' does not exist")),
            }
        }
        ("GET", ["databases", db, "tables", table, "meta"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let explain = match doc.get("explain_type").and_then(Json::as_str) {
                Some(t) => t.to_ascii_uppercase(),
                None => "PHYSICAL".into(),
            };
            let output: Vec<String> = doc
                .get("output")
                .and_then(Json::as_arr)
                .map(|a| {
                    a.iter()
                        .filter_map(Json::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_else(|| vec!["*".into()]);
            // The inner SELECT is built from the request the client sent, so
            // every clause explain can forward -- search, group_by, having,
            // sort, limit, offset -- reaches the plan. Passing only `output`
            // and `filter` silently explained a plain table scan, so a
            // match_dense query explained without its KNN SCAN operator.
            let mut inner_body = match doc {
                Json::Obj(entries) => entries.clone(),
                _ => Vec::new(),
            };
            inner_body.retain(|(k, _)| k != "output" && k != "explain_type");
            inner_body.push((
                "output".into(),
                Json::Arr(output.into_iter().map(Json::Str).collect()),
            ));
            let inner = match docs_select(&Json::Obj(inner_body), &db, &table) {
                Ok(s) => s,
                Err(e) => return e,
            };
            let kind = match explain.as_str() {
                "LOGICAL" | "OPT" | "UNOPT" => parser::ExplainKind::Logical,
                _ => parser::ExplainKind::Physical,
            };
            let stmt = Statement::Explain {
                kind,
                inner: Box::new(inner),
            };
            match run_ast(engine, stmt, "").await {
                Ok(results) => {
                    let (cols, rows) = rows_of(results);
                    // A plan is one row per line, and the SDK joins every row
                    // under its column name, so emit them all. Sending only
                    // rows.first() truncated the plan to its header line, which
                    // is why a match_dense explain never showed its KNN SCAN.
                    let mut out: Vec<String> = Vec::with_capacity(rows.len());
                    for row in &rows {
                        let mut entry = String::new();
                        for (i, v) in row.iter().enumerate() {
                            let name = cols.get(i).cloned().unwrap_or_else(|| "explain".into());
                            if i > 0 {
                                entry.push(',');
                            }
                            entry.push_str(&format!(
                                "{{\"{}\":\"{}\"}}",
                                json_escape(&name),
                                json_escape(v)
                            ));
                        }
                        out.push(entry);
                    }
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"error_msg\":\"OK\",\"output\":[{}]}}",
                            out.join(",")
                        ),
                    )
                }
                Err(e) => e,
            }
        }
        // ---- import / export / rename / compact / optimize ----
        ("PUT", ["databases", db, "tables", table]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let path_text = doc
                .get("file_path")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            // `ImportHandler` lower-cases the type and accepts only the four it
            // knows about; anything else is `kNotSupported` before the engine is
            // even reached (the Thrift adapter rejects the same set client-side).
            let file_type = doc
                .get("file_type")
                .and_then(Json::as_str)
                .unwrap_or("csv")
                .to_ascii_lowercase();
            let format = match file_type.as_str() {
                "csv" | "json" | "jsonl" | "fvecs" => file_type.to_ascii_uppercase(),
                _ => return err_response(3032, &format!("Not supported file type {file_type}")),
            };
            let delim = doc.get("delimiter").and_then(Json::as_str).unwrap_or(",");
            if format == "CSV" && delim.chars().count() != 1 {
                return err_response(3032, &format!("Not supported delimiter: {delim}"));
            }
            let header = doc
                .get("header")
                .and_then(|v| match v {
                    Json::Bool(b) => Some(*b),
                    _ => None,
                })
                .unwrap_or(false);
            let stmt = Statement::Copy {
                table: format!("{db}.{table}"),
                from: true,
                path: path_text,
                opts: vec![
                    ("DELIMITER".into(), delim.to_string()),
                    ("FORMAT".into(), format.clone()),
                    ("HEADER".into(), header.to_string()),
                ],
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("GET", ["databases", db, "table", table]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let file = doc
                .get("file_path")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            let format = doc
                .get("file_type")
                .and_then(Json::as_str)
                .unwrap_or("csv")
                .to_ascii_uppercase();
            let delim = doc.get("delimiter").and_then(Json::as_str).unwrap_or(",");
            let header = doc
                .get("header")
                .and_then(|v| match v {
                    Json::Bool(b) => Some(*b),
                    _ => None,
                })
                .unwrap_or(false);
            let num =
                |key: &str| -> i64 { doc.get(key).and_then(Json::as_f64).unwrap_or(0.0) as i64 };
            let offset = num("offset");
            // The SDK sends the projection it was given as `columns`; the
            // Thrift `Export` path forwards the same list as a `COLUMNS`
            // option, which `copy_to` applies. Without it a REST export of a
            // subset wrote every column of the table.
            let columns: Vec<String> = doc
                .get("columns")
                .and_then(Json::as_arr)
                .map(|list| {
                    list.iter()
                        .filter_map(Json::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            // `limit` is the total number of rows, `row_limit` the size of one
            // part: the reference writes the first `row_limit` rows to the file
            // and the rest to `<file>.part1`, `.part2`, …
            let total = (num("limit") > 0).then(|| num("limit"));
            let part = (num("row_limit") > 0).then(|| num("row_limit"));
            let mut written = 0i64;
            let mut index = 0i64;
            loop {
                let remaining = total.map(|t| t - written);
                if remaining.is_some_and(|r| r <= 0) {
                    break;
                }
                let take = match (part, remaining) {
                    (Some(p), Some(r)) => p.min(r),
                    (Some(p), None) => p,
                    (None, Some(r)) => r,
                    (None, None) => 0,
                };
                let path = if index == 0 {
                    file.clone()
                } else {
                    format!("{file}.part{index}")
                };
                let mut opts = vec![
                    ("DELIMITER".into(), delim.to_string()),
                    ("FORMAT".into(), format.clone()),
                    ("HEADER".into(), header.to_string()),
                    ("OFFSET".into(), (offset + written).to_string()),
                ];
                if take > 0 {
                    opts.push(("LIMIT".into(), take.to_string()));
                }
                if !columns.is_empty() {
                    opts.push(("COLUMNS".into(), columns.join(",")));
                }
                let stmt = Statement::Copy {
                    table: format!("{db}.{table}"),
                    from: false,
                    path,
                    opts,
                };
                let n = match run_ast(engine, stmt, "").await {
                    Ok(results) => results
                        .into_iter()
                        .map(|r| match r {
                            QueryResult::Inserted { count } => count as i64,
                            _ => 0,
                        })
                        .max()
                        .unwrap_or(0),
                    Err(e) => return e,
                };
                written += n;
                if n == 0 || part.is_none() {
                    break;
                }
                index += 1;
            }
            (200, ok_json())
        }
        ("POST", ["databases", db, "tables", table, "rename"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let new_name = doc
                .get("new_table_name")
                .and_then(Json::as_str)
                .unwrap_or("");
            // Same check the SQL path applies to a rename target: `123` is a
            // number, not a name.
            let new_name = match crate::rename_target(new_name) {
                Ok(n) => n,
                Err(e) => return err_response(3013, &e),
            };
            let stmt = Statement::RenameTable {
                table: format!("{db}.{table}"),
                new_name,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("PUT", ["databases", db, "tables", table, "compact"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            // `COMPACT TABLE …` parses to the no-op `Statement::Utility`; the
            // Thrift `Compact` request calls the engine entry point instead, and
            // the REST front end has to do the same.
            match engine.compact_table(&format!("{db}.{table}")).await {
                Ok(()) => (200, ok_json()),
                Err(e) => engine_err(&e),
            }
        }
        ("PUT", ["databases", db, "tables", table, "optimize"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let _ = (db, table);
            match engine.optimize_indexes_async().await {
                Ok(()) => (200, ok_json()),
                Err(e) => engine_err(&e),
            }
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// A
#[allow(clippy::too_many_arguments)]
async fn route_columns(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("POST", ["databases", db, "tables", table, "columns"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let fields = match doc.get("fields").and_then(Json::as_arr) {
                Some(f) if !f.is_empty() => f,
                _ => return err_response(3013, "syntax: no column definition"),
            };
            let mut cols = Vec::new();
            for f in fields {
                let name = f.get("name").and_then(Json::as_str).unwrap_or("");
                let ty = f.get("type").and_then(Json::as_str).unwrap_or("varchar");
                if safe_ident(name).is_none() {
                    return err_response(3013, "syntax: invalid column name");
                }
                if let Some((code, msg)) = column_type_error(ty) {
                    return err_response(code, &msg);
                }
                // `constraints: ["not null"]` is part of the column definition.
                let not_null = f
                    .get("constraints")
                    .and_then(Json::as_arr)
                    .map(|cs| {
                        cs.iter().any(|c| {
                            c.as_str()
                                .map(|s| s.eq_ignore_ascii_case("not null") || s == "not_null")
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                cols.push(
                    match column_def(
                        name,
                        ty,
                        None,
                        // A declared default must be applied to the rows already
                        // stored.
                        f.get("default"),
                        not_null,
                    ) {
                        Ok(c) => c,
                        Err(e) => return e,
                    },
                );
            }
            let stmt = Statement::AlterTableAdd {
                table: format!("{db}.{table}"),
                columns: cols,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("DELETE", ["databases", db, "tables", table, "columns"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let names: Vec<&str> = doc
                .get("column_names")
                .and_then(Json::as_arr)
                .map(|a| a.iter().filter_map(Json::as_str).collect())
                .unwrap_or_default();
            let resp = ok_json();
            for n in names {
                if safe_ident(n).is_none() {
                    return err_response(3003, "invalid column name");
                }
                let stmt = Statement::AlterTableDropColumn {
                    table: format!("{db}.{table}"),
                    column: n.to_ascii_lowercase(),
                };
                match run_ast(engine, stmt, "").await {
                    Ok(_) => {}
                    Err(e) => return e,
                }
            }
            (200, resp)
        }
        ("GET", ["databases", db, "tables", table, "columns"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let stmt = Statement::ShowTableColumns {
                table: format!("{db}.{table}"),
            };
            match run_ast(engine, stmt, "").await {
                Ok(results) => {
                    let (_, rows) = rows_of(results);
                    let cols = rows
                        .iter()
                        .map(|r| {
                            format!(
                                "{{\"name\":\"{}\",\"type\":\"{}\",\"column_name\":\"{}\",\"column_type\":\"{}\",\"default\":{},\"comment\":{},\"constraints\":[]}}",
                                json_escape(r.first().map(String::as_str).unwrap_or("")),
                                json_escape(r.get(1).map(String::as_str).unwrap_or("")),
                                json_escape(r.first().map(String::as_str).unwrap_or("")),
                                json_escape(r.get(1).map(String::as_str).unwrap_or("")),
                                match r.get(2).map(String::as_str).unwrap_or("") {
                                    "" | "null" | "(empty)" => "null".to_string(),
                                    d => format!("\"{}\"", json_escape(d)),
                                },
                                // SHOW renders an absent comment as "(empty)";
                                // the SDK expects an empty string.
                                match r.get(3).map(String::as_str).unwrap_or("") {
                                    "" | "(empty)" => "\"\"".to_string(),
                                    c => format!("\"{}\"", json_escape(c)),
                                }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    (
                        200,
                        format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"columns\":[{cols}]}}"),
                    )
                }
                Err(e) => e,
            }
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// A
#[allow(clippy::too_many_arguments)]
async fn route_indexes(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        // ---- index ----
        ("POST", ["databases", db, "tables", table, "indexes", index]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            // Identifiers are case-insensitive; the catalog keeps the
            // canonical lower-case spelling (as the Thrift `CreateIndex` does).
            let index = index.to_ascii_lowercase();
            let full = format!("{db}.{table}");
            let (ignore, _) = match create_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let comment = doc
                .get("comment")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            // The REST body is `{fields: [target], index: {type, …params}}`.
            let column = doc
                .get("fields")
                .and_then(Json::as_arr)
                .and_then(|a| a.first())
                .and_then(Json::as_str)
                .or_else(|| doc.get("column_name").and_then(Json::as_str))
                .unwrap_or("");
            let info = doc.get("index").cloned().unwrap_or(Json::Null);
            // A functional secondary index shares the SECONDARY kind (the Thrift
            // `IndexType` enum maps 5 onto 4 as well); the expression in
            // `fields` is what makes it functional.
            let kind = match info.get("type").and_then(Json::as_str).unwrap_or("") {
                k if k.eq_ignore_ascii_case("SECONDARYFUNCTIONAL") => "SECONDARY",
                k => k,
            };
            let mut raw: Vec<(String, String)> = Vec::new();
            if let Some(map) = info.as_obj() {
                for (k, v) in map {
                    if k.eq_ignore_ascii_case("type") {
                        continue;
                    }
                    // The reference lower-cases parameter names *and* values at
                    // the API boundary (`Infinity::CreateIndex`), so over REST
                    // `ANALYZER='STANDARD'` means `analyzer='standard'` too.
                    let value = v
                        .as_str()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| render_json(v))
                        .to_lowercase();
                    raw.push((k.to_ascii_uppercase(), value));
                }
            }
            // A tree, not a statement string: `index`, `column` and every
            // option come from the request body. The target still gets the same
            // validation the SQL parser applied when it read `(column)`.
            let column = match crate::index_target(column) {
                Ok(c) => c,
                Err(e) => return err_response(3013, &e),
            };
            let stmt = Statement::CreateIndex {
                name: index.clone(),
                table: full.clone(),
                column,
                index_type: kind.to_string(),
                opts: crate::index_params(&raw),
                if_not_exists: ignore,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => {
                    // `SHOW INDEX` reports this back, as in the reference.
                    engine.set_index_comment(&full, &index, &comment);
                    (200, ok_json())
                }
                Err(e) => e,
            }
        }
        // `ALTER INDEX … SET (topk=…)` only tunes a runtime hint; accept it
        // (after checking the index exists) without changing the mirror.
        ("PUT", ["databases", db, "tables", table, "indexes", index]) => {
            let (Some(_db), Some(table), Some(index)) = (ident(db), ident(table), ident(index))
            else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            let exists = engine
                .catalog()
                .index_by_name(&full, &index)
                .map(|i| i.is_some())
                .unwrap_or(false);
            if !exists {
                return err_response(3023, &format!("index '{index}' does not exist"));
            }
            (200, ok_json())
        }
        ("DELETE", ["databases", db, "tables", table, "indexes", index]) => {
            let (Some(db), Some(table), Some(index)) = (ident(db), ident(table), ident(index))
            else {
                return (404, String::new());
            };
            let drop_ignore = match drop_option_sql(doc) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let stmt = Statement::DropIndex {
                name: index.clone(),
                table: Some(format!("{db}.{table}")),
                if_exists: drop_ignore,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        // `DumpIndex` flushes the memory index into on-disk chunks; the Thrift
        // request of the same name calls the very same entry point.
        ("PUT", ["databases", db, "tables", table, "indexes", index, "dump"]) => {
            let (Some(db), Some(table), Some(index)) = (ident(db), ident(table), ident(index))
            else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            match engine.dump_index_transaction(&full, &index).await {
                Ok(()) => (200, ok_json()),
                Err(e) => engine_err(&e),
            }
        }
        ("GET", ["databases", db, "tables", table, "indexes"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            let names: Vec<String> = engine
                .catalog()
                .indexes_of_table(&full)
                .unwrap_or_default()
                .into_iter()
                .map(|i| i.name)
                .collect();
            let list = names
                .iter()
                .map(|n| format!("\"{}\"", json_escape(n)))
                .collect::<Vec<_>>()
                .join(",");
            // The reference's `ListTableIndexesHandler` fills `index_name`,
            // `index_type` and `index_column_names`; the list route used to
            // emit only the first, which left the GUI's Indexes page with two
            // blank columns.
            let metas = engine.catalog().indexes_of_table(&full).unwrap_or_default();
            let objs = metas
                .iter()
                .map(|i| {
                    format!(
                        "{{\"index_name\":\"{}\",\"index_type\":\"{}\",\"index_column_names\":\"{}\"}}",
                        json_escape(&i.name),
                        json_escape(&i.index_type),
                        json_escape(&i.column)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!(
                    "{{\"error_code\":0,\"error_msg\":\"OK\",\"indexes\":[{objs}],\"index_names\":[{list}]}}"
                ),
            )
        }
        ("GET", ["databases", db, "tables", table, "indexes", index]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            let found = engine
                .catalog()
                .indexes_of_table(&full)
                .unwrap_or_default()
                .into_iter()
                .find(|i| i.name.eq_ignore_ascii_case(index));
            match found {
                Some(i) => {
                    // The same three fields `ShowIndex` reports over Thrift:
                    // they are what a caller uses to confirm the encoding,
                    // build type and LSG config an index was created with.
                    let info = engine.show_index_info(&full, &i.name);
                    let (other, store_dir, seg_count) = match &info {
                        Some(info) => (
                            json_escape(&info.other_parameters),
                            json_escape(&info.store_dir),
                            info.segment_index_count.to_string(),
                        ),
                        None => (String::new(), String::new(), String::new()),
                    };
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"error_msg\":\"OK\",\"database_name\":\"{}\",\"table_name\":\"{}\",\"index_name\":\"{}\",\"index_comment\":\"{}\",\"index_type\":\"{}\",\"index_column_names\":\"{}\",\"index_column_ids\":\"{}\",\"index_function_info\":\"\",\"other_parameters\":\"{}\",\"store_dir\":\"{}\",\"segment_index_count\":\"{}\"}}",
                            json_escape(&db),
                            json_escape(&table),
                            json_escape(&i.name),
                            json_escape(&engine.index_comment(&full, &i.name).unwrap_or_default()),
                            json_escape(&i.index_type),
                            json_escape(&i.column),
                            json_escape(&column_id_of(engine, &full, &i.column)),
                            other,
                            store_dir,
                            seg_count
                        ),
                    )
                }
                None => err_response(3023, &format!("index '{index}' does not exist")),
            }
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// A
#[allow(clippy::too_many_arguments)]
async fn route_docs(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        // ---- docs: insert / delete / update / search ----
        ("POST", ["databases", db, "tables", table, "docs"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            let rows = match &doc {
                Json::Arr(rs) => rs.clone(),
                Json::Obj(_) => vec![doc.clone()],
                _ => Vec::new(),
            };
            if rows.is_empty() {
                return err_response(3013, "insert without values");
            }
            // The reference rejects one INSERT batch above a block's worth of
            // rows (the Thrift handler reports the same text).
            if rows.len() > 8192 {
                return err_response(3014, "Insert batch row limit shouldn't more than 8193");
            }
            let meta = match engine.catalog().get_table_by_name(&full) {
                Ok(Some(meta)) => meta,
                Ok(None) => {
                    return err_response(3022, &format!("table '{full}' does not exist"));
                }
                Err(e) => return engine_err(&e),
            };
            let ty_of = |name: &str| -> String {
                meta.columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .and_then(|i| meta.types.get(i))
                    .cloned()
                    .unwrap_or_default()
            };
            let mut prepared: Vec<(Vec<String>, Vec<Literal>)> = Vec::with_capacity(rows.len());
            for row in &rows {
                let Some(fields) = row.as_obj() else {
                    return err_response(3013, "insert row must be an object");
                };
                // An empty row object is a syntax error in the reference, not a
                // no-op: the SDK's `insert([{}])` must raise (3013).
                if fields.is_empty() {
                    return err_response(3013, "insert row must not be empty");
                }
                // Column names are case-insensitive. The SQL path got the
                // canonical spelling from the lexer/lowercasing the parser
                // applied; here the key is the client's, so lower-case it —
                // `InsertHandler` does the same (`http_server_impl.cpp:950`) and
                // reports a repeat that only appears after folding
                // (`{"c1":1,"C1":2}`) as a duplicate column.
                let mut seen = std::collections::HashSet::with_capacity(fields.len());
                let mut cols: Vec<String> = Vec::with_capacity(fields.len());
                let mut vals: Vec<Literal> = Vec::with_capacity(fields.len());
                for (k, v) in fields {
                    let key = k.to_ascii_lowercase();
                    if !seen.insert(key.clone()) {
                        return err_response(3068, &format!("Duplicated column name: {key}"));
                    }
                    vals.push(match insert_literal(v, &ty_of(&key)) {
                        Ok(l) => l,
                        Err(e) => return e,
                    });
                    cols.push(key);
                }
                prepared.push((cols, vals));
            }
            // One statement for the whole request (`InsertHandler` runs one
            // `QueryStatement`), so the batch spends one transaction id. The
            // scope has to wrap the awaited inserts: they suspend on the WAL
            // and the allocator and resume on another worker, where a thread
            // local would no longer hold the id.
            let engine_ref = engine.clone();
            let full_ref = full.clone();
            let (n, failed) = executor::Engine::with_pending_txn(async move {
                engine_ref.begin_statement();
                // Rows that share a column list go in one call: the executor
                // takes one column list per batch, and the Thrift `Insert` RPC
                // groups the same way.
                let mut n = 0i64;
                let mut i = 0usize;
                let mut failed = None;
                while i < prepared.len() && failed.is_none() {
                    let cols = prepared[i].0.clone();
                    let mut batch: Vec<Vec<Literal>> = Vec::new();
                    while i < prepared.len() && prepared[i].0 == cols {
                        batch.push(std::mem::take(&mut prepared[i].1));
                        i += 1;
                    }
                    match engine_ref
                        .insert_literals_retrying(&full_ref, Some(&cols), batch)
                        .await
                    {
                        Ok(QueryResult::Inserted { count }) => n += count as i64,
                        Ok(_) => {}
                        Err(e) => {
                            failed = Some(engine_err(
                                &e.with_write_progress(n as usize, prepared.len()),
                            ));
                        }
                    }
                }
                engine_ref.end_statement();
                (n, failed)
            })
            .await;
            if let Some(e) = failed {
                return e;
            }
            (
                200,
                format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"inserted_rows\":{n}}}"),
            )
        }
        ("DELETE", ["databases", db, "tables", table, "docs"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let filter = doc.get("filter").and_then(Json::as_str).unwrap_or("");
            let where_pred = match parse_filter(filter) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let stmt = Statement::Delete {
                table: format!("{db}.{table}"),
                where_pred,
            };
            match run_ast(engine, stmt, "").await {
                Ok(results) => (
                    200,
                    format!(
                        "{{\"error_code\":0,\"error_msg\":\"OK\",\"deleted_rows\":{}}}",
                        count_of(results)
                    ),
                ),
                Err(e) => e,
            }
        }
        ("PUT", ["databases", db, "tables", table, "docs"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let filter = doc.get("filter").and_then(Json::as_str).unwrap_or("");
            let Some(update) = doc.get("update").and_then(Json::as_obj) else {
                return err_response(3013, "update needs values");
            };
            // An empty `SET` list was a syntax error in the text path, and the
            // executor's Update arm would otherwise delete and re-insert every
            // matching row, giving them new row ids for no change.
            if update.is_empty() {
                return err_response(3013, "update needs values");
            }
            let full = format!("{db}.{table}");
            let types = column_types(engine, &full);
            let mut assignments = Vec::with_capacity(update.len());
            for (k, v) in update {
                let ty = types
                    .iter()
                    .find(|(c, _)| c.eq_ignore_ascii_case(k))
                    .map(|(_, t)| t.clone())
                    .unwrap_or_default();
                let lit = match insert_literal(v, &ty) {
                    Ok(l) => l,
                    Err(e) => return e,
                };
                assignments.push((k.to_ascii_lowercase(), ExprAst::Literal(lit)));
            }
            let where_pred = match parse_filter(filter) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let stmt = Statement::Update {
                table: full,
                assignments,
                where_pred,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("GET", ["databases", db, "tables", table, "docs"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let full = format!("{db}.{table}");
            let types = column_types(engine, &full);
            let stmt = match docs_select(doc, &db, &table) {
                Ok(s) => s,
                Err(e) => return e,
            };
            let selected = stmt.clone();
            match run_ast(engine, stmt, "").await {
                Ok(results) => {
                    let (cols, rows) = rows_of(results);
                    let out_types: Vec<String> = cols
                        .iter()
                        .map(|c| {
                            types
                                .iter()
                                .find(|(n, _)| n.eq_ignore_ascii_case(c))
                                .map(|(_, t)| t.clone())
                                .unwrap_or_else(|| expr_result_type(c))
                        })
                        .collect();
                    let mut extra = String::new();
                    if let Some(opt) = doc.get("option") {
                        if opt
                            .get("total_hits_count")
                            .and_then(|v| match v {
                                Json::Bool(b) => Some(*b),
                                _ => None,
                            })
                            .unwrap_or(false)
                        {
                            // Count the rows the query would return without
                            // LIMIT/OFFSET/ORDER BY: the same statement with the
                            // projection replaced by `count(*)` and the tail
                            // dropped. It is rebuilt from the AST rather than by
                            // editing SQL text, so nothing the request carried
                            // reaches the parser twice.
                            let mut counting = selected.clone();
                            if let Statement::Select {
                                items,
                                aliases,
                                order_by,
                                limit,
                                offset,
                                limit_expr,
                                offset_expr,
                                ..
                            } = &mut counting
                            {
                                // `count(*)` parses to an aggregate with **no**
                                // arguments (the star is a flag, not an arg).
                                *items = vec![SelectItem::Aggregate(parser::SelectAgg {
                                    func: parser::AggFunc::Count,
                                    args: Vec::new(),
                                    arg_exprs: Vec::new(),
                                    distinct: false,
                                })];
                                *aliases = vec![Some("n".into())];
                                order_by.clear();
                                *limit = None;
                                *offset = None;
                                *limit_expr = None;
                                *offset_expr = None;
                            }
                            let total = match run_ast(engine, counting, "").await {
                                Ok(rs) => {
                                    let (_, rows) = rows_of(rs);
                                    rows.first()
                                        .and_then(|r| r.first())
                                        .and_then(|v| v.parse::<i64>().ok())
                                        .unwrap_or(0)
                                }
                                Err(_) => 0,
                            };
                            extra = format!(",\"total_hits_count\":{total}");
                        }
                    }
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"error_msg\":\"OK\",\"output\":{}{extra}}}",
                            output_json(&cols, &out_types, &rows)
                        ),
                    )
                }
                Err(e) => e,
            }
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// A
#[allow(clippy::too_many_arguments)]
async fn route_segments(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    _doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["databases", db, "tables", table, "segments"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            // `ShowSegmentsListHandler`: the `SHOW SEGMENTS` rows, plus the
            // table name.
            let rows =
                crate::show_segments_rows(std::sync::Arc::clone(engine), format!("{db}.{table}"))
                    .await;
            let items = rows
                .iter()
                .map(|row| {
                    let fields: Vec<String> = row
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            format!(
                                "\"{}\":\"{}\"",
                                json_escape(SHOW_SEGMENTS_COLUMNS[i]),
                                json_escape(v)
                            )
                        })
                        .collect();
                    format!("{{{}}}", fields.join(","))
                })
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!(
                    "{{\"error_code\":0,\"table_name\":\"{}\",\"segments\":[{}]}}",
                    json_escape(&table),
                    items
                ),
            )
        }
        ("GET", ["databases", db, "tables", table, "segments", seg, "blocks"]) => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let Ok(segment) = seg.parse::<u32>() else {
                return err_response(3037, "invalid segment id");
            };
            // `ShowBlocksListHandler`.
            let rows = crate::show_blocks_rows(
                std::sync::Arc::clone(engine),
                format!("{db}.{table}"),
                segment,
            )
            .await;
            let items = rows
                .iter()
                .map(|row| {
                    let fields: Vec<String> = row
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            format!(
                                "\"{}\":\"{}\"",
                                json_escape(SHOW_BLOCKS_COLUMNS[i]),
                                json_escape(v)
                            )
                        })
                        .collect();
                    format!("{{{}}}", fields.join(","))
                })
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!(
                    "{{\"error_code\":0,\"segment_id\":{segment},\"blocks\":[{}]}}",
                    items
                ),
            )
        }
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

async fn route_configs(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["configs"]) => (200, configs_json(engine)),
        ("GET", ["configs", name]) => match engine.config_get(name) {
            Some(value) => (
                200,
                format!(
                    "{{\"{}\":{},\"error_code\":0}}",
                    json_escape(name),
                    config_value_json(name, &value)
                ),
            ),
            None => err_response(1008, &format!("Option: {name} doesn't exist.")),
        },
        ("POST", ["configs"]) => {
            let Some((name, literal)) = single_field(doc) else {
                return err_response(3076, "No config will be set");
            };
            let lower = name.to_ascii_lowercase();
            // The Thrift handler's checks, which the reference applies to both
            // front ends: a read-only knob rejects any assignment, and
            // `log_level` takes a string only.
            if lower == "mem_index_capacity" {
                return err_response(
                    3076,
                    "Invalid command: Config mem_index_capacity is read-only",
                );
            }
            if lower == "log_level" && !matches!(doc.get(&name), Some(Json::Str(_))) {
                return err_response(3010, "data type mismatch for config 'log_level'");
            }
            let stmt = Statement::SetConfig {
                key: lower,
                value: literal,
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        // ---- variables (`ShowGlobalVariablesHandler`,
        //      `ShowGlobalVariableHandler`, `SetGlobalVariableHandler`, the
        //      session pair, http_server_impl.cpp:2540-2830) ----
        // The reference flattens the SHOW VARIABLES rows into the response
        // object (`json_response[config_name] = config_value`), so the body is
        // `{"error_code":0,"<name>":"<value>",…}` — not a list.
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

async fn route_variables(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["variables", scope]) if variables_scope(scope).is_some() => {
            let scope = variables_scope(scope).expect("checked above");
            let vars = engine.variables(scope);
            let body = vars
                .iter()
                .map(|(name, value)| {
                    format!("\"{}\":\"{}\"", json_escape(name), json_escape(value))
                })
                .collect::<Vec<_>>()
                .join(",");
            (200, format!("{{\"error_code\":0,{body}}}"))
        }
        ("GET", ["variables", scope, name]) if variables_scope(scope).is_some() => {
            let scope = variables_scope(scope).expect("checked above");
            match engine.show_variable(name, scope) {
                Ok(result) => {
                    let value = match result {
                        QueryResult::Rows { rows, .. } => rows
                            .row(0)
                            .and_then(|r| r.first().map(|v| v.to_slt_string()))
                            .unwrap_or_default(),
                        _ => String::new(),
                    };
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"{}\":\"{}\"}}",
                            json_escape(name),
                            json_escape(&value)
                        ),
                    )
                }
                Err(e) => {
                    // The engine reports an unknown variable as a plain
                    // invalid-argument error; the reference's code is
                    // `NO_SUCH_SYSTEM_VAR` (3027).
                    let msg = e.to_string();
                    if msg.contains("No system variable") {
                        err_response(3027, msg.trim_start_matches("invalid argument: "))
                    } else {
                        engine_err(&e)
                    }
                }
            }
        }
        // `SetVariableOrConfig` with a one-field body; the reference answers
        // 3076 "No variable will be set" for any other arity.
        ("SET", ["variables", scope]) if variables_scope(scope).is_some() => {
            let scope = variables_scope(scope).expect("checked above");
            let Some((name, value)) = single_variable(doc) else {
                return err_response(3076, "No variable will be set");
            };
            match engine.set_variables(scope, &[(name, value)]) {
                Ok(()) => (200, ok_json()),
                Err(e) => engine_err(&e),
            }
        }
        // ---- snapshots (`ListSnapshotsHandler`, `ShowSnapshotHandler`,
        //      `Create*SnapshotHandler`, http_server_impl.cpp:3491-3860) ----
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

async fn route_snapshots(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["snapshots"]) => match engine.snapshot_names() {
            Ok(names) => {
                let items = names
                    .iter()
                    .map(|n| format!("{{\"name\":\"{}\"}}", json_escape(n)))
                    .collect::<Vec<_>>()
                    .join(",");
                (
                    200,
                    format!("{{\"error_code\":0,\"error_msg\":\"\",\"snapshots\":[{items}]}}"),
                )
            }
            Err(e) => engine_err(&e),
        },
        ("GET", ["snapshots", name]) => match engine.snapshot_names() {
            Ok(names) if names.iter().any(|n| n == name) => (
                200,
                format!(
                    "{{\"error_code\":0,\"error_msg\":\"\",\"snapshot\":{{\"name\":\"{}\"}}}}",
                    json_escape(name)
                ),
            ),
            Ok(_) => err_response(3037, &format!("snapshot '{name}' does not exist")),
            Err(e) => engine_err(&e),
        },
        ("POST", ["snapshots"]) => {
            let db = doc
                .get("db_name")
                .and_then(Json::as_str)
                .unwrap_or("default_db");
            let table = doc
                .get("table_name")
                .and_then(Json::as_str)
                .unwrap_or_default();
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            let (Some(db), Some(table)) = (safe_ident(db), safe_ident(table)) else {
                return err_response(3037, "invalid table name");
            };
            let stmt = Statement::CreateSnapshot {
                name: snapshot.to_string(),
                table: format!("{db}.{table}"),
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("POST", ["snapshots", "restore"]) => {
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            match run_ast(
                engine,
                Statement::RestoreSnapshot {
                    name: snapshot.to_string(),
                },
                "",
            )
            .await
            {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("POST", ["snapshots", "system"]) => {
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            match run_ast(
                engine,
                Statement::CreateSystemSnapshot {
                    name: snapshot.to_string(),
                },
                "",
            )
            .await
            {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("POST", ["snapshots", "system", "restore"]) => {
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            match run_ast(
                engine,
                Statement::RestoreSystemSnapshot {
                    name: snapshot.to_string(),
                },
                "",
            )
            .await
            {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("POST", ["snapshots", "database"]) => {
            let db = doc
                .get("db_name")
                .and_then(Json::as_str)
                .unwrap_or("default_db");
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            let Some(db) = safe_ident(db) else {
                return err_response(3003, "invalid database name");
            };
            let stmt = Statement::CreateDatabaseSnapshot {
                name: snapshot.to_string(),
                database: db.to_string(),
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("POST", ["snapshots", "database", "restore"]) => {
            let Some(snapshot) = doc.get("snapshot_name").and_then(Json::as_str) else {
                return err_response(3037, "snapshot_name is required");
            };
            match run_ast(
                engine,
                Statement::RestoreDatabaseSnapshot {
                    name: snapshot.to_string(),
                },
                "",
            )
            .await
            {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        ("DELETE", ["snapshots", name]) => {
            let stmt = Statement::DropSnapshot {
                name: name.to_string(),
            };
            match run_ast(engine, stmt, "").await {
                Ok(_) => (200, ok_json()),
                Err(e) => e,
            }
        }
        // ---- instance (`*Handler` in http_server_impl.cpp:2917-3465) ----
        // Each row shape below is the `SHOW …` statement the C++ handler runs:
        // `SHOW BUFFER` (path, status, size, buffered_type, type), `SHOW
        // PROFILES`, `SHOW MEMINDEX`, `SHOW QUERIES`, `SHOW QUERY <id>`, `SHOW
        // TRANSACTIONS`, `SHOW TRANSACTION <id>`, `SHOW OBJECTS`, `SHOW FILES`,
        // `SHOW MEMORY` (`physical_show_impl.cpp:160-240`).
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

async fn route_instance(
    engine: &Arc<Engine>,
    _peer: &PeerManager,
    method: &str,
    parts: &[&str],
    _doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("POST", ["instance", "flush"]) => match engine.flush().await {
            Ok(()) => (200, ok_json()),
            Err(e) => engine_err(&e),
        },
        ("GET", ["instance", "buffer"]) => (
            200,
            format!("{{\"error_code\":0,\"buffer\":[{}]}}", buffer_rows(engine)),
        ),
        ("GET", ["instance", "profiles"]) => (
            200,
            format!(
                "{{\"error_code\":0,\"profiles\":[{}]}}",
                profile_rows(engine)
            ),
        ),
        ("GET", ["instance", "memindex"]) => (
            200,
            format!("{{\"error_code\":0,\"index\":[{}]}}", memory_index_rows(engine)),
        ),
        ("GET", ["instance", "queries"]) => (
            200,
            format!(
                "{{\"error_code\":0,\"queries\":[{}]}}",
                query_rows(engine)
            ),
        ),
        ("GET", ["instance", "queries", id]) => match id.parse::<u64>() {
            Ok(id) => match engine.query_profile(id) {
                Some(row) => (
                    200,
                    format!(
                        "{{\"error_code\":0,\"query\":{}}}",
                        query_row_json(&row)
                    ),
                ),
                None => err_response(3088, &format!("query {id} does not exist")),
            },
            Err(_) => err_response(3014, &format!("invalid query id '{id}'")),
        },
        ("GET", ["instance", "transactions"]) => (
            200,
            format!(
                "{{\"error_code\":0,\"transactions\":[{}]}}",
                transaction_rows(engine)
            ),
        ),
        ("GET", ["instance", "transactions", id]) => match id.parse::<u64>() {
            Ok(id) => match engine.transaction_detail(id) {
                Some(info) => (
                    200,
                    format!(
                        "{{\"error_code\":0,\"transaction\":{{\"transaction_id\":{},\"transaction_text\":\"{}\"}}}}",
                        info.txn_id,
                        json_escape(&info.txn_text)
                    ),
                ),
                None => err_response(3088, &format!("transaction {id} does not exist")),
            },
            Err(_) => err_response(3014, &format!("invalid transaction id '{id}'")),
        },
        // `ShowObjectsHandler` reads the persistence manager's object table in
        // the reference; this engine has no persistence manager, and the objects
        // it actually keeps resident are the buffered blocks, so the same rows as
        // `/instance/buffer` are served here.
        ("GET", ["instance", "objects"]) => (
            200,
            format!("{{\"error_code\":0,\"objects\":[{}]}}", buffer_rows(engine)),
        ),
        // The C++ route takes `{object_name}` as one path segment; a buffered
        // block's path has several, so the remaining segments are joined back
        // together and matched as a path suffix (`data/db_1/tbl_0/seg_0/blk_0`)
        // when they are not the absolute path.
        ("GET", ["instance", "objects", tail @ ..]) if !tail.is_empty() => {
            let name = tail.join("/");
            let found = engine.buffer_object(&name).or_else(|| {
                engine
                    .buffer_objects()
                    .into_iter()
                    .find(|row| row.object_path.to_string_lossy().ends_with(&name))
            });
            match found {
                Some(row) => (
                    200,
                    format!(
                        "{{\"error_code\":0,\"object\":{}}}",
                        buffer_row_json(
                            &row.object_path.to_string_lossy(),
                            row.buffered_status.as_str(),
                            row.object_size,
                            row.buffered_type.as_str(),
                            row.file_type.as_str(),
                        )
                    ),
                ),
                None => err_response(3088, &format!("object '{name}' does not exist")),
            }
        }
        ("GET", ["instance", "files"]) => (
            200,
            format!("{{\"error_code\":0,\"files\":[{}]}}", file_rows(engine)),
        ),
        // `SHOW LOGS` is the **WAL** dump in the reference (transaction_id,
        // commit_ts, command_type, command_text), not a log-file listing.
        ("GET", ["instance", "logs"]) => not_supported(
            "GET /instance/logs",
            "a textual rendering of `WalCmd` (the typed WAL stores the command \
             payload, but `wal_entry.rs` has no `ToString`, so the `text` column \
             of SHOW LOGS cannot be filled)",
        ),
        // `SHOW MEMORY`: `GlobalResourceUsage`'s two counters. The reference
        // prints "Not activate" when its `INFINITY_STATS` build flag is off; the
        // port always keeps the counters, so the real numbers are reported.
        ("GET", ["instance", "memory"]) => {
            let usage = executor::global_resource_usage::GlobalResourceUsage::instance();
            (
                200,
                format!(
                    "{{\"error_code\":0,\"memory_objects\":\"{}\",\"memory_allocation\":\"{}\"}}",
                    usage.get_object_count(),
                    usage.get_raw_memory_count()
                ),
            )
        }
        // `ShowMemoryObjectsHandler` / `ShowMemoryAllocationsHandler` enumerate
        // the per-object allocator (C++ `NewCatalog`'s memory tracker). This
        // port has no allocator hook: `GlobalResourceUsage` keeps two totals
        // and no per-object map, so there are no rows to serve.
        ("GET", ["instance", "memory", "objects"]) => not_supported(
            "GET /instance/memory/objects",
            "a per-object allocator tracker (the port only keeps \
             GlobalResourceUsage's two totals, with no per-object map)",
        ),
        ("GET", ["instance", "memory", "allocations"]) => not_supported(
            "GET /instance/memory/allocations",
            "a per-allocation tracker (the port only keeps \
             GlobalResourceUsage's two totals, with no allocation records)",
        ),
        // ---- admin (`Admin*Handler`, http_server_impl.cpp:3861-4240) ----
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

async fn route_admin(
    engine: &Arc<Engine>,
    peer: &PeerManager,
    method: &str,
    parts: &[&str],
    doc: &Json,
) -> (u16, String) {
    match (method, parts) {
        ("GET", ["admin", "nodes"]) => {
            let nodes = peer
                .list_nodes()
                .iter()
                .map(node_json)
                .collect::<Vec<_>>()
                .join(",");
            (200, format!("{{\"error_code\":0,\"nodes\":[{nodes}]}}"))
        }
        ("GET", ["admin", "node", "current"]) => match peer.this_node() {
            Some(node) => (
                200,
                format!("{{\"error_code\":0,\"node\":{}}}", node_json(&node)),
            ),
            None => err_response(3037, "node is not initialized"),
        },
        ("POST", ["admin", "node", "current"]) => {
            let Some(role) = doc.get("role").and_then(Json::as_str) else {
                return err_response(3037, "Field 'role' is required");
            };
            let Some(role) = parse_role(role) else {
                return err_response(3037, &format!("Invalid node role {role}"));
            };
            match peer.change_role(role) {
                Ok(_) => (200, ok_json()),
                Err(e) => err_response(e.code(), &e.to_string()),
            }
        }
        ("GET", ["admin", "node", name]) => {
            let found = peer
                .list_nodes()
                .into_iter()
                .find(|n| n.node_name() == *name);
            match found {
                Some(node) => (
                    200,
                    format!("{{\"error_code\":0,\"node\":{}}}", node_json(&node)),
                ),
                None => err_response(3037, &format!("node '{name}' does not exist")),
            }
        }
        ("DELETE", ["admin", "node", name]) => match peer.terminate_peer(name) {
            Ok(_) => (
                200,
                format!(
                    "{{\"error_code\":0,\"message\":\"Node {} removed successfully.\"}}",
                    json_escape(name)
                ),
            ),
            Err(e) => err_response(e.code(), &e.to_string()),
        },
        ("GET", ["admin", "configs"]) => (200, configs_json(engine)),
        // `AdminShowNodeVariablesHandler` / `AdminShowNodeVariableHandler` read
        // the same variable table as the `/variables/*` routes.
        ("GET", ["admin", "variables"]) => {
            let vars = engine.variables(executor::Scope::Global);
            let body = vars
                .iter()
                .map(|(name, value)| {
                    format!("\"{}\":\"{}\"", json_escape(name), json_escape(value))
                })
                .collect::<Vec<_>>()
                .join(",");
            (200, format!("{{\"error_code\":0,{body}}}"))
        }
        ("GET", ["admin", "variables", name]) => {
            match engine.show_variable(name, executor::Scope::Global) {
                Ok(QueryResult::Rows { rows, .. }) => {
                    let value = rows
                        .row(0)
                        .and_then(|r| r.first().map(|v| v.to_slt_string()))
                        .unwrap_or_default();
                    (
                        200,
                        format!(
                            "{{\"error_code\":0,\"{}\":\"{}\"}}",
                            json_escape(name),
                            json_escape(&value)
                        ),
                    )
                }
                Ok(_) => err_response(3088, &format!("variable '{name}' does not exist")),
                Err(e) => engine_err(&e),
            }
        }
        // `AdminShowLogsHandler` lists the node's log **files** (index,
        // filename, type) from the log directory. This engine logs to stderr
        // through `tracing` and keeps no log-file directory or index, so there
        // is no row to serve.
        ("GET", ["admin", "logs"]) => not_supported(
            "GET /admin/logs",
            "a log-file directory/index (the engine logs to stderr; C++ \
             AdminShowLogs lists the files under the node's log dir)",
        ),
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    }
}

/// The `SetScope` behind a `/variables/<scope>` path segment.
fn variables_scope(scope: &str) -> Option<executor::Scope> {
    match scope {
        "global" => Some(executor::Scope::Global),
        "session" => Some(executor::Scope::Session),
        _ => None,
    }
}

/// The one field of a `SET /variables/<scope>` body, with its value spelled the
/// way the reference reads it (`simdjson` string / number / bool).
fn single_variable(doc: &Json) -> Option<(String, String)> {
    let obj = doc.as_obj()?;
    if obj.len() != 1 {
        return None;
    }
    let (name, value) = &obj[0];
    let value = match value {
        Json::Str(s) => s.clone(),
        Json::Num(n) => n.clone(),
        Json::Bool(b) => b.to_string(),
        _ => return None,
    };
    Some((name.clone(), value))
}

/// One `SHOW BUFFER` row (`physical_show_buffer_impl.cpp`).
fn buffer_row_json(
    path: &str,
    status: &str,
    size: usize,
    buffered_type: &str,
    file_type: &str,
) -> String {
    format!(
        "{{\"path\":\"{}\",\"status\":\"{}\",\"size\":{},\"buffered_type\":\"{}\",\"type\":\"{}\"}}",
        json_escape(path),
        json_escape(status),
        size,
        json_escape(buffered_type),
        json_escape(file_type)
    )
}

fn buffer_rows(engine: &Engine) -> String {
    engine
        .buffer_objects()
        .iter()
        .map(|row| {
            buffer_row_json(
                &row.object_path.to_string_lossy(),
                row.buffered_status.as_str(),
                row.object_size,
                row.buffered_type.as_str(),
                row.file_type.as_str(),
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// One `SHOW QUERIES` row (`physical_show_queries_impl.cpp`).
fn query_row_json(row: &executor::diagnostics::QueryRow) -> String {
    format!(
        "{{\"session_id\":{},\"query_id\":{},\"query_kind\":\"{}\",\"start_time\":\"{}\",\"time_consumption\":\"{}\"}}",
        row.session_id,
        row.query_id,
        json_escape(&row.query_kind),
        json_escape(&row.start_time),
        json_escape(&row.time_consumption)
    )
}

fn query_rows(engine: &Engine) -> String {
    engine
        .running_queries()
        .iter()
        .map(query_row_json)
        .collect::<Vec<_>>()
        .join(",")
}

/// `SHOW PROFILES`. The reference emits one column per query phase; the port
/// records one wall-clock duration per finished statement, so a row carries the
/// statement and that duration.
fn profile_rows(engine: &Engine) -> String {
    engine
        .profiles()
        .iter()
        .enumerate()
        .map(|(i, row)| {
            format!(
                "{{\"record_no\":\"{i}\",\"query_id\":{},\"query_kind\":\"{}\",\"query_text\":\"{}\",\"time_consumption\":\"{}\"}}",
                row.query_id,
                json_escape(&row.query_kind),
                json_escape(&row.query_text),
                json_escape(&executor::diagnostics::elapsed_to_string(
                    std::time::Duration::from_nanos(row.duration_ns.max(0) as u64)
                ))
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `SHOW MEMINDEX` rows: `index_name`, `table_name`, `db_name`, `size`,
/// `row_count` (`physical_show_impl.cpp:172`).
fn memory_index_rows(engine: &Engine) -> String {
    engine
        .memory_indexes()
        .iter()
        .map(|row| {
            let (db, table) = match row.table.split_once('.') {
                Some((db, table)) => (db, table),
                None => ("", row.table.as_str()),
            };
            format!(
                "{{\"index_name\":\"{}\",\"table_name\":\"{}\",\"db_name\":\"{}\",\"size\":{},\"row_count\":{}}}",
                json_escape(&row.index),
                json_escape(table),
                json_escape(db),
                row.mem_used,
                row.row_count
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `SHOW TRANSACTIONS` rows: `transaction_id`, `transaction_text`.
fn transaction_rows(engine: &Engine) -> String {
    engine
        .active_transactions()
        .iter()
        .map(|info| {
            format!(
                "{{\"transaction_id\":{},\"transaction_text\":\"{}\"}}",
                info.txn_id,
                json_escape(&info.txn_text)
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `SHOW FILES` rows: `file_name`, `object_name`, `offset`, `size`. Without a
/// persistence manager a file is its own object at offset 0.
fn file_rows(engine: &Engine) -> String {
    engine
        .all_files()
        .iter()
        .map(|(path, size)| {
            let name = path.to_string_lossy();
            format!(
                "{{\"file_name\":\"{}\",\"object_name\":\"{}\",\"offset\":0,\"size\":{}}}",
                json_escape(&name),
                json_escape(&name),
                size
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn ok_json() -> String {
    "{\"error_code\":0,\"error_msg\":\"OK\"}".to_string()
}

/// The async connection loop: read the request on the reactor, run the route
/// on the engine's pool, write the reply on the reactor (plan §6.3/§6.5).
async fn handle_async(
    mut stream: tokio::net::TcpStream,
    engine: Arc<Engine>,
    peer: Arc<PeerManager>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    // Same bound as the synchronous reader (plan §6.2.1): a client that never
    // sends the terminator cannot grow this buffer without limit.
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let header_end = loop {
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| Error::io("<http>", e))?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    // A body is bounded like the header is: the reader below grows `buf` by
    // whatever the client claims, so one connection could otherwise ask the
    // server to allocate until it dies. A `Content-Length` that does not parse
    // is a malformed request, not a zero-length body.
    const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
    let content_length = match head.lines().find_map(|l| {
        let l = l.to_ascii_lowercase();
        l.strip_prefix("content-length:")
            .map(|v| v.trim().to_string())
    }) {
        None => 0,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n <= MAX_BODY_BYTES => n,
            Ok(_) => {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return Ok(());
            }
            Err(_) => {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return Ok(());
            }
        },
    };
    while buf.len() < header_end + content_length {
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| Error::io("<http>", e))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();

    // The per-request panic boundary: a panic in any route answers as a 500
    // envelope for this request, so the connection loop and the process keep
    // serving. Restarting after a panic is the deployment's decision.
    let (status, resp_body) = match executor::panic_guard::guard_async(route(
        &engine, &peer, &method, &path, &body,
    ))
    .await
    {
        Ok(out) => out,
        Err(payload) => {
            let e = executor::panic_guard::to_error(payload);
            err_response(e.status_code(), &e.to_string())
        }
    };
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|e| Error::io("<http>", e))?;
    stream.flush().await.map_err(|e| Error::io("<http>", e))?;
    Ok(())
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// A fusion entry arrives **inside** the search array, which is how the SDK
    /// sends it; the top-level `fusion` key is only a fallback.
    ///
    /// Reading only the top-level key ignored every SDK request, so a
    /// two-match query answered as a weighted sum with the default topn
    /// instead of the fusion the client asked for — and answered 200.
    #[test]
    fn a_search_array_fusion_entry_is_honoured() {
        let body = parse_json(
            r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4},
                 {"fusion_method":"rrf","topn":2}
               ]}"#,
        )
        .unwrap();
        let Statement::Select { search, .. } = docs_select(&body, "db", "t").unwrap() else {
            panic!("expected a SELECT");
        };
        let clause = search.expect("the search clause must survive");
        assert_eq!(clause.matches.len(), 2, "two matches, not three");
        assert_eq!(clause.fusion.as_deref(), Some("rrf"));
        assert_eq!(clause.fusion_params.as_deref(), Some("topn=2"));
        assert_eq!(clause.fusions, [("rrf".to_string(), "topn=2".to_string())]);
    }

    /// `output: ["_row_id"]` is answered as `ROW_ID`, like the reference.
    ///
    /// The reference rewrites the four REST pseudo-columns to their function
    /// spelling before planning (`https://.../http_search_impl.cpp:656`), and
    /// the result column carries the **function's** name. Treating `_row_id` as
    /// a plain column made REST answer `_row_id` where Thrift answers `ROW_ID`
    /// for the same query.
    #[test]
    fn the_rest_row_id_output_is_planned_as_the_row_id_function() {
        let body = parse_json(r#"{"output":["_row_id","c1"]}"#).unwrap();
        let Statement::Select { items, .. } = docs_select(&body, "db", "t").unwrap() else {
            panic!("expected a SELECT");
        };
        let first = format!("{:?}", items[0]);
        assert!(
            first.contains("row_id") && !first.contains("_row_id"),
            "the projection must be the function, got {first}"
        );
        // The other three keep their mapping.
        for (alias, func) in [
            ("_score", "score"),
            ("_distance", "distance"),
            ("_similarity", "similarity"),
        ] {
            let body = parse_json(&format!(r#"{{"output":["{alias}"]}}"#)).unwrap();
            let Statement::Select { items, .. } = docs_select(&body, "db", "t").unwrap() else {
                panic!("expected a SELECT");
            };
            let text = format!("{:?}", items[0]);
            assert!(text.contains(func), "{alias} -> {text}");
        }
    }

    /// A fusion `params` value that is not a key/value set is rejected.
    ///
    /// The executor reads only `key=value` tokens and silently skips anything
    /// else, so a scalar `params` (or an array) used to run the query with
    /// default fusion settings and answer rows. The REST layer has to refuse it,
    /// as it refuses every other malformed search field.
    #[test]
    fn a_non_object_fusion_params_is_rejected() {
        for bad in ["7", "[1,2]", "true"] {
            let body = parse_json(&format!(
                r#"{{"search":[
                     {{"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3}},
                     {{"match_method":"text","fields":"c2","matching_text":"x","topn":4}},
                     {{"fusion_method":"rrf","topn":2,"params":{bad}}}
                   ]}}"#
            ))
            .unwrap();
            assert!(
                docs_select(&body, "db", "t").is_err(),
                "params = {bad} must be rejected"
            );
        }
        // An object and an empty object are both fine.
        let body = parse_json(
            r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4},
                 {"fusion_method":"weighted_sum","topn":2,"params":{"weights":"0.6,0.4"}}
               ]}"#,
        )
        .unwrap();
        let Statement::Select { search, .. } = docs_select(&body, "db", "t").unwrap() else {
            panic!("expected a SELECT");
        };
        let clause = search.expect("search clause");
        assert!(
            clause
                .fusion_params
                .as_deref()
                .unwrap_or_default()
                .contains("weights=0.6,0.4"),
            "{:?}",
            clause.fusion_params
        );
    }

    /// Two matches without a fusion are ambiguous; the reference rejects the
    /// request instead of picking a default (`search_expr.cpp:70-77`).
    #[test]
    fn two_matches_without_fusion_are_rejected() {
        let body = parse_json(
            r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4}
               ]}"#,
        )
        .unwrap();
        let err = docs_select(&body, "db", "t").expect_err("must be rejected");
        // `err_response` answers HTTP 500 and puts the engine code in the body.
        assert!(
            err.1.contains("\"error_code\":3075"),
            "unexpected error body: {}",
            err.1
        );
    }

    /// A standalone node, the same registry `Server::bind` installs.
    fn leader() -> PeerManager {
        PeerManager::new("leader", "127.0.0.1", 23820)
    }

    /// The two legal JSON spellings of one string must decode to the same
    /// bytes. A character above the BMP arrives as a UTF-16 surrogate pair
    /// (`\ud83d\ude00`); decoding the halves one at a time gave two U+FFFD and
    /// stored `��` for `😀`, so a REST import silently corrupted every such
    /// row while still answering 200.
    #[test]
    fn json_escapes_decode_utf16_surrogate_pairs() {
        let direct = parse_json("{\"body\":\"A\u{1F600}B\"}").unwrap();
        let escaped = parse_json("{\"body\":\"A\\ud83d\\ude00B\"}").unwrap();
        let text = |j: &Json| j.get("body").and_then(Json::as_str).unwrap().to_string();
        assert_eq!(text(&escaped), "A\u{1F600}B");
        assert_eq!(text(&escaped), text(&direct));
        // A pair at the very start and the end of the string, and back to back.
        assert_eq!(
            text(&parse_json("{\"body\":\"\\ud83d\\ude00\\ud83d\\ude01\"}").unwrap()),
            "\u{1F600}\u{1F601}"
        );
        // A BMP escape still works, including one that is itself a two-byte char.
        assert_eq!(
            text(&parse_json("{\"body\":\"\\u00e9\\u4e2d\"}").unwrap()),
            "é中"
        );
    }

    /// `/query` has to decode the same escapes the REST routes do. Its own
    /// hand-rolled scanner copied the byte after a backslash verbatim, so
    /// `\u00fa` (what Python's `json.dumps` emits for `ú` by default) reached
    /// the parser as `u00fa` - every non-ASCII character in a bulk import lost
    /// its backslash and the row grew by up to 12 characters per code point.
    #[test]
    fn the_query_route_decodes_unicode_escapes() {
        // The exact byte sequence a default `json.dumps({"sql": ...})` sends.
        let body = "{\"sql\":\"SELECT 'Arkt\\u00far' AS x;\"}";
        assert_eq!(
            sql_of(parse_json(body).expect("json")).as_deref(),
            Some("SELECT 'Arktúr' AS x;")
        );
        // A non-BMP character arrives as a surrogate pair inside the SQL text.
        let body = "{\"sql\":\"SELECT '\\ud83d\\ude00';\"}";
        assert_eq!(
            sql_of(parse_json(body).expect("json")).as_deref(),
            Some("SELECT '😀';")
        );
        // Ordinary escapes still work, and a missing field is still None.
        let body = "{\"sql\":\"a\\nb\"}";
        assert_eq!(
            sql_of(parse_json(body).expect("json")).as_deref(),
            Some("a\nb")
        );
        assert!(sql_of(parse_json("{}").expect("json")).is_none());
        assert!(parse_json("not json").is_none());

        // The document must be the whole body: trailing content is malformed,
        // trailing whitespace is not.
        assert!(
            parse_json("{\"body\":\"x\"}junk").is_none(),
            "trailing content must be rejected"
        );
        assert!(
            parse_json("{\"body\":\"x\"}  \n\t").is_some(),
            "trailing whitespace is still a valid body"
        );
        // A raw control byte inside a string is not JSON: RFC 8259 requires
        // U+0000..=U+001F to be escaped. Accepting one let `/query` run SQL
        // from a body that no reader would have accepted.
        assert!(
            parse_json("{\"a\":\"x\u{1}y\"}").is_none(),
            "a raw control byte must be rejected"
        );
        // The escaped spelling is still fine.
        assert!(parse_json("{\"a\":\"x\\u0001y\"}").is_some());

        // Unknown escape letters are rejected: `\q` is not a JSON escape, and
        // copying the byte through turned it into a plain `q`.
        assert!(
            parse_json("{\"body\":\"a\\q\"}").is_none(),
            "an unknown escape must be rejected"
        );
        assert_eq!(
            sql_of(parse_json("{\"body\":\"a\\\\b\\/c\\\"d\"}").expect("json")).as_deref(),
            None,
            "a valid body with the three escaping characters still parses"
        );

        // Numbers follow the JSON grammar: `007` and `1.` are not JSON.
        assert!(parse_json("{\"n\":007}").is_none(), "leading zero");
        assert!(parse_json("{\"n\":1.}").is_none(), "trailing dot");
        assert!(parse_json("{\"n\":+1}").is_none(), "leading plus");
        assert!(parse_json("{\"n\":-1.5e-3}").is_some(), "a normal number");
        assert!(parse_json("{\"n\":0}").is_some(), "zero is fine");

        // Nesting is bounded: a body deep enough to overflow the parser's
        // stack is rejected instead of aborting the process.
        let deep = format!("{{\"unused\":{}{}}}", "[".repeat(200), "]".repeat(200));
        assert!(parse_json(&deep).is_none(), "deep nesting must be rejected");
        let shallow = format!(
            "{{\"unused\":{}{},\"sql\":\"SELECT 1;\"}}",
            "[".repeat(8),
            "]".repeat(8)
        );
        assert!(
            sql_of(parse_json(&shallow).expect("json")).is_some(),
            "ordinary nesting still parses"
        );

        // Only RFC 8259 whitespace counts: vertical tab and form feed are not
        // JSON whitespace, so they are trailing content and must be rejected.
        assert!(
            parse_json("{\"body\":\"x\"}\u{0b}").is_none(),
            "vertical tab is not JSON whitespace"
        );
        assert!(
            parse_json("{\"body\":\"x\"}\u{0c}").is_none(),
            "form feed is not JSON whitespace"
        );

        // The route tells the two faults apart: a body `parse_json` rejects is
        // "bad json", a well-formed one without a `sql` string is "missing sql".
        // An unpaired surrogate belongs to the first case even though a `sql`
        // field is present.
        assert!(
            parse_json("{\"sql\":\"SELECT '\\ud83d';\"}").is_none(),
            "an unpaired surrogate is malformed JSON, not a missing field"
        );
        assert!(sql_of(parse_json("{}").expect("json")).is_none());
    }

    /// A surrogate half with no partner is not a character. Rejecting the body
    /// keeps the bad escape out of the store instead of writing U+FFFD where
    /// the client meant something else.
    #[test]
    fn json_escapes_reject_unpaired_surrogates() {
        assert!(parse_json("{\"body\":\"\\ud83d\"}").is_none(), "lone high");
        assert!(parse_json("{\"body\":\"\\ude00\"}").is_none(), "lone low");
        assert!(
            parse_json("{\"body\":\"\\ud83dX\"}").is_none(),
            "high followed by a plain byte"
        );
        assert!(
            parse_json("{\"body\":\"\\ud83d\\ud83d\"}").is_none(),
            "two high halves"
        );
        assert!(
            parse_json("{\"body\":\"\\ud83d\\u0041\"}").is_none(),
            "high followed by a BMP escape"
        );
        // A truncated escape is not an escape either.
        assert!(parse_json("{\"body\":\"\\ud83\"}").is_none(), "short hex");
    }

    /// `rows_json` must emit valid JSON for any cell, including the control
    /// characters a `SELECT` can hand back. A raw U+0001 in a string makes the
    /// whole response unparseable.
    #[test]
    fn json_escape_covers_the_control_characters() {
        let cell = "a\u{1}b\u{1f}c\td".to_string();
        let body = rows_json(&["c".to_string()], &[vec![cell.clone()]]);
        assert!(
            !body.contains('\u{1}') && !body.contains('\u{1f}'),
            "a raw control character reached the body"
        );
        // The reader rejects a raw control character, so parsing the answer is
        // the check that the escaping is complete.
        let parsed = parse_json(&body).expect("the answer is valid JSON");
        let row = match &parsed {
            Json::Obj(fields) => fields
                .iter()
                .find(|(k, _)| k == "rows")
                .map(|(_, v)| v.clone())
                .expect("rows"),
            _ => panic!("object"),
        };
        assert_eq!(
            row,
            Json::Arr(vec![Json::Arr(vec![Json::Str(cell)])]),
            "the cell survives the round trip"
        );
    }

    #[tokio::test]
    async fn route_query_and_health() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine
            .execute("CREATE TABLE t (id INT, name VARCHAR);")
            .await
            .unwrap();
        engine
            .execute("INSERT INTO t VALUES (1, 'a');")
            .await
            .unwrap();

        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/query",
            "{\"sql\":\"SELECT * FROM t;\"}",
        ))
        .await;
        assert_eq!(s, 200);
        assert!(b.contains("\"columns\":[\"id\",\"name\"]"), "{b}");
        assert!(b.contains("[\"1\",\"a\"]"), "{b}");

        assert_eq!(
            (route(&engine, &peer, "GET", "/health", "")).await,
            (200, "ok".to_string())
        );
        assert_eq!((route(&engine, &peer, "POST", "/query", "{}")).await.0, 400);
        assert_eq!((route(&engine, &peer, "GET", "/nope", "")).await.0, 404);
    }

    /// `DELETE …/tables/t2/indexes/ft_a` drops `t2`'s index only: `t1`'s
    /// index of the same name keeps answering `MATCH TEXT`.
    #[tokio::test]
    async fn drop_index_drops_from_the_table_in_the_path() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        for sql in [
            "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
            "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
            "INSERT INTO t1 VALUES (1, 'red apple');",
            "CREATE INDEX ft_a ON t1 (doc) USING FULLTEXT;",
            "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
        ] {
            engine.execute(sql).await.unwrap();
        }
        let path = "/databases/default_db/tables/t2/indexes/ft_a";
        let (s, b) = route(&engine, &peer, "DELETE", path, "{}").await;
        assert_eq!(s, 200, "{b}");
        assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
        assert!(engine.show_index_info("default_db.t2", "ft_a").is_none());
        engine
            .execute("SELECT id FROM t1 SEARCH MATCH TEXT ('doc', 'apple', 'topn=10');")
            .await
            .expect("t1 keeps its fulltext index");
        // The same request again: `t2` has no `ft_a`, whatever `t1` has.
        let (s, b) = route(&engine, &peer, "DELETE", path, "{}").await;
        assert_ne!(s, 200, "{b}");
        assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
    }

    /// A panicking statement answers as an error envelope for that request, and
    /// the next request on the same engine still succeeds (`/query` is the only
    /// route that runs caller-supplied SQL text).
    #[tokio::test]
    async fn a_panicking_query_answers_and_the_front_end_keeps_serving() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
        let body = "{\"sql\":\"SELECT * FROM t;\"}";

        engine.arm_injected_panic();
        let (s, b) = (route(&engine, &peer, "POST", "/query", body)).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("injected panic"), "{b}");

        let (s, b) = (route(&engine, &peer, "POST", "/query", body)).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"rows\""), "{b}");
    }

    /// `/configs` (`ShowConfigsHandler`, `ShowConfigHandler`,
    /// `SetConfigHandler` in `src/network/http_server_impl.cpp`).
    #[tokio::test]
    async fn http_config_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();

        let (s, b) = (route(&engine, &peer, "GET", "/configs", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"cache_result_capacity\":"), "{b}");
        assert!(b.contains("\"log_level\":\"info\""), "{b}");
        assert!(b.contains("\"error_code\":0"), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/configs/log_level", "")).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b, "{\"log_level\":\"info\",\"error_code\":0}");

        for (value, status) in [("+1", 200), ("9223372036854775808", 500)] {
            let body = format!(r#"{{"compact_interval":"{value}"}}"#);
            let (s, b) = route(&engine, &peer, "POST", "/configs", &body).await;
            assert_eq!(s, status, "{b}");
            let (s, b) = route(&engine, &peer, "GET", "/configs/compact_interval", "").await;
            assert_eq!(s, 200, "{b}");
            assert_eq!(b, "{\"compact_interval\":1,\"error_code\":0}");
        }

        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/configs",
            "{\"log_level\":\"debug\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        let (_, b) = (route(&engine, &peer, "GET", "/configs/log_level", "")).await;
        assert!(b.contains("\"debug\""), "{b}");

        // Unknown knob: the reference's InvalidConfig (1008).
        let (s, b) = (route(&engine, &peer, "GET", "/configs/nope", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":1008"), "{b}");
        // Two fields is "No config will be set" (3076).
        let (s, b) = (route(&engine, &peer, "POST", "/configs", "{\"a\":1,\"b\":2}")).await;
        assert!(s != 200, "{b}");
        assert!(b.contains("\"error_code\":3076"), "{b}");
    }

    /// `/snapshots*` (`ListSnapshotsHandler`, `ShowSnapshotHandler`,
    /// `CreateTableSnapshotHandler`, `RestoreTableSnapshotHandler`,
    /// `DropSnapshotHandler`).
    #[tokio::test]
    async fn http_snapshot_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();

        let (s, b) = (route(&engine, &peer, "GET", "/snapshots", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"snapshots\":[]"), "{b}");

        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/snapshots",
            "{\"db_name\":\"default_db\",\"table_name\":\"t\",\"snapshot_name\":\"snap0\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":0"), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/snapshots", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("{\"name\":\"snap0\"}"), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/snapshots/snap0", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"snapshot\":{\"name\":\"snap0\"}"), "{b}");

        // Restoring into an existing table fails (DROP TABLE first), so the
        // restore path is exercised after dropping it.
        engine.execute("DROP TABLE t;").await.unwrap();
        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/snapshots/restore",
            "{\"snapshot_name\":\"snap0\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(
            engine.execute("SELECT * FROM t;").await.unwrap().len(),
            1,
            "the restored table serves its rows"
        );

        // Database and system snapshots share the engine's snapshot store.
        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/snapshots/database",
            "{\"db_name\":\"default_db\",\"snapshot_name\":\"dbsnap\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/snapshots/system",
            "{\"snapshot_name\":\"sysnap\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");

        let (s, b) = (route(&engine, &peer, "DELETE", "/snapshots/snap0", "")).await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/snapshots/snap0", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("does not exist"), "{b}");
    }

    /// `/instance/*`: every route the engine can answer serves real rows.
    #[tokio::test]
    async fn http_instance_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();

        let (s, b) = (route(&engine, &peer, "POST", "/instance/flush", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":0"), "{b}");

        // The checkpoint wrote the block mirror; reading it back maps the
        // block, so the buffer/objects routes must list the mapping the test
        // itself touched.
        (engine.read_blocks_pruned("t", &[], &[])).await.unwrap();
        let (s, b) = (route(&engine, &peer, "GET", "/instance/buffer", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":0"), "{b}");
        assert!(b.contains("\"buffer\":[{\"path\":\""), "{b}");
        assert!(b.contains("/seg_0/blk_0\""), "{b}");
        assert!(b.contains("\"status\":\"Loaded\""), "{b}");
        assert!(b.contains("\"buffered_type\":\"Mmap\""), "{b}");
        assert!(b.contains("\"type\":\"data\""), "{b}");
        assert!(!b.contains("\"size\":0,"), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/instance/objects", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"objects\":[{\"path\":\""), "{b}");
        assert!(b.contains("/seg_0/blk_0\""), "{b}");

        // The object is addressable by its path suffix (the C++ route takes one
        // path segment, a block path has several).
        let (s, b) = (route(
            &engine,
            &peer,
            "GET",
            "/instance/objects/data/db_1/tbl_0/seg_0/blk_0",
            "",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"object\":{\"path\":\""), "{b}");
        assert!(b.contains("\"status\":\"Loaded\""), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/instance/objects/data/nope", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":3088"), "{b}");

        // Files: the block mirror and the catalog are on disk, with sizes.
        let (s, b) = (route(&engine, &peer, "GET", "/instance/files", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"files\":["), "{b}");
        assert!(b.contains("/blk_0/"), "{b}");
        assert!(b.contains("\"object_name\":\""), "{b}");

        // No index / query / transaction exists yet: an empty list, not an error.
        for (path, key) in [
            ("/instance/memindex", "index"),
            ("/instance/queries", "queries"),
            ("/instance/transactions", "transactions"),
            ("/instance/profiles", "profiles"),
        ] {
            let (s, b) = (route(&engine, &peer, "GET", path, "")).await;
            assert_eq!(s, 200, "{path}: {b}");
            assert!(b.contains(&format!("\"{key}\":[")), "{path}: {b}");
        }

        // With profiling on, a finished statement is in the history and is
        // addressable through `SHOW QUERY <id>`.
        let (s, b) = (route(
            &engine,
            &peer,
            "SET",
            "/variables/global",
            "{\"profile\":true}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        engine.execute("SELECT 1;").await.unwrap();
        let (s, b) = (route(&engine, &peer, "GET", "/instance/profiles", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"query_kind\":\"SELECT\""), "{b}");
        assert!(b.contains("\"query_text\":\"SELECT 1;\""), "{b}");
        let select_id = engine
            .profiles()
            .iter()
            .find(|p| p.query_kind == "SELECT")
            .expect("the SELECT is in the profile history")
            .query_id;
        let (s, b) = (route(
            &engine,
            &peer,
            "GET",
            &format!("/instance/queries/{select_id}"),
            "",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains(&format!("\"query_id\":{select_id}")), "{b}");
        assert!(b.contains("\"query_kind\":\"SELECT\""), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/instance/queries/999", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":3088"), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/instance/transactions/1", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":3088"), "{b}");

        // Memory: the port's two real counters.
        let (s, b) = (route(&engine, &peer, "GET", "/instance/memory", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"memory_objects\":\""), "{b}");
        assert!(b.contains("\"memory_allocation\":\""), "{b}");

        // The three routes with no data source keep 501 / 3032, and say what is
        // missing.
        for path in [
            "/instance/logs",
            "/instance/memory/objects",
            "/instance/memory/allocations",
        ] {
            let (s, b) = (route(&engine, &peer, "GET", path, "")).await;
            assert_eq!(s, 501, "{path}: {b}");
            assert!(b.contains("\"error_code\":3032"), "{path}: {b}");
            assert!(b.contains("not supported in this build"), "{path}: {b}");
            assert!(b.contains("needs "), "{path}: {b}");
        }
    }

    /// `/variables/*`: the listing is the reference's flat object, one name is
    /// its own `{"<name>":"<value>"}` body, and SET follows the engine's rules.
    #[tokio::test]
    async fn http_variable_routes_serve_the_engine_table() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();

        let (s, b) = (route(&engine, &peer, "GET", "/variables/global", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(
            b.starts_with("{\"error_code\":0,\"active_txn_count\":\"0\""),
            "{b}"
        );
        assert!(b.contains("\"schedule_policy\":\"round robin\""), "{b}");
        // A live counter, not a constant: the engine has an RSS and open files.
        assert!(b.contains("\"system_memory_usage\":\""), "{b}");
        assert!(!b.contains("\"system_memory_usage\":\"0\""), "{b}");
        assert!(!b.contains("\"open_file_count\":\"0\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/variables/global/query_count", "")).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b.matches("query_count").count(), 1, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/variables/session", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"connected_timestamp\":\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/variables/session/query_count", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");

        // An unknown name is the reference's "No system variable" error.
        let (s, b) = (route(&engine, &peer, "GET", "/variables/global/nope", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("No system variable: nope"), "{b}");

        // SET profile works, SET a read-only variable is 3076.
        let (s, b) = (route(
            &engine,
            &peer,
            "SET",
            "/variables/global",
            "{\"profile\":true}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        let (_, b) = (route(&engine, &peer, "GET", "/variables/global/profile", "")).await;
        assert!(b.contains("\"profile\":\"true\""), "{b}");
        let (s, b) = (route(
            &engine,
            &peer,
            "SET",
            "/variables/global",
            "{\"query_count\":9}",
        ))
        .await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":3076"), "{b}");
        // Two fields is "No variable will be set".
        let (s, b) = (route(
            &engine,
            &peer,
            "SET",
            "/variables/global",
            "{\"a\":1,\"b\":2}",
        ))
        .await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("No variable will be set"), "{b}");
        // Session variables are read-only.
        let (s, b) = (route(
            &engine,
            &peer,
            "SET",
            "/variables/session",
            "{\"query_count\":1}",
        ))
        .await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("\"error_code\":3076"), "{b}");
    }

    /// `/admin/*` (`AdminShowCurrentNodeHandler`, `AdminListAllNodesHandler`,
    /// `AdminShowNodeByNameHandler`, `AdminSetNodeRoleHandler`,
    /// `AdminRemoveNodeHandler`, `AdminShowNodeConfigsHandler`).
    #[tokio::test]
    async fn http_admin_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();

        let (s, b) = (route(&engine, &peer, "GET", "/admin/nodes", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"nodes\":[{"), "{b}");
        assert!(b.contains("\"name\":\"leader\""), "{b}");
        assert!(b.contains("\"role\":\"leader\""), "{b}");
        assert!(b.contains("\"status\":\"alive\""), "{b}");
        assert!(b.contains("\"address\":\"127.0.0.1:23820\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/admin/node/current", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"node\":{"), "{b}");
        assert!(b.contains("\"role\":\"leader\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/admin/node/leader", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"name\":\"leader\""), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/admin/node/ghost", "")).await;
        assert_eq!(s, 500, "{b}");

        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/admin/node/current",
            "{\"role\":\"admin\"}",
        ))
        .await;
        assert_eq!(s, 200, "{b}");
        let (_, b) = (route(&engine, &peer, "GET", "/admin/node/current", "")).await;
        assert!(b.contains("\"role\":\"admin\""), "{b}");
        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/admin/node/current",
            "{\"role\":\"nope\"}",
        ))
        .await;
        assert_eq!(s, 500, "{b}");
        let (s, b) = (route(&engine, &peer, "POST", "/admin/node/current", "{}")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("Field 'role' is required"), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/admin/configs", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"log_level\""), "{b}");

        let (s, b) = (route(&engine, &peer, "DELETE", "/admin/node/leader", "")).await;
        assert!(s == 200 || s == 500, "{b}");
        assert!(b.contains("\"error_code\":"), "{b}");

        // The node's variables are the engine's global table.
        let (s, b) = (route(&engine, &peer, "GET", "/admin/variables", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(
            b.starts_with("{\"error_code\":0,\"active_txn_count\":\"0\""),
            "{b}"
        );
        assert!(b.contains("\"schedule_policy\":\"round robin\""), "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/admin/variables/query_count", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/admin/variables/nope", "")).await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("No system variable: nope"), "{b}");

        // No log-file directory exists, so the log listing keeps 3032.
        let (s, b) = (route(&engine, &peer, "GET", "/admin/logs", "")).await;
        assert_eq!(s, 501, "{b}");
        assert!(b.contains("\"error_code\":3032"), "{b}");
        assert!(b.contains("needs "), "{b}");
    }

    /// `GET /segments` / `GET /segments/{id}/blocks` reuse the real
    /// `SHOW SEGMENTS` / `SHOW BLOCKS` metadata (`ShowSegmentsListHandler`,
    /// `ShowBlocksListHandler`).
    /// A request field that reaches the engine as a **fragment** (a `filter`,
    /// a projection, a sort key) must not be able to carry a second statement.
    ///
    /// These routes used to render the request to SQL text and hand it to
    /// `Engine::execute`, which parses `;`-separated statements: `filter` was
    /// `c1 = 1; DROP TABLE victim;` and the drop ran.
    #[tokio::test]
    async fn a_request_fragment_cannot_run_a_second_statement() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        for t in ["host", "victim"] {
            engine
                .execute(&format!("CREATE TABLE {t} (c1 INT, c2 VARCHAR);"))
                .await
                .unwrap();
        }
        engine
            .execute("INSERT INTO host VALUES (1, 'a'), (2, 'b');")
            .await
            .unwrap();

        let victim_alive = |engine: &Engine| {
            engine
                .catalog()
                .get_table_by_name("default_db.victim")
                .unwrap()
                .is_some()
        };

        // Each of the three `filter` routes, plus the projection/group/sort
        // fragments of the query DSL.
        for (method, path, body) in [
            (
                "GET",
                "/databases/default_db/tables/host/docs",
                "{\"output\":[\"c1\"],\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
            ),
            (
                "DELETE",
                "/databases/default_db/tables/host/docs",
                "{\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
            ),
            (
                "PUT",
                "/databases/default_db/tables/host/docs",
                "{\"update\":{\"c1\":2},\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
            ),
            (
                "GET",
                "/databases/default_db/tables/host/docs",
                "{\"output\":[\"c1\"],\"group_by\":\"c1; DROP TABLE victim;\"}",
            ),
            (
                "GET",
                "/databases/default_db/tables/host/docs",
                "{\"output\":[\"c1\"],\"sort\":[[\"c1; DROP TABLE victim;\",\"asc\"]]}",
            ),
            (
                "GET",
                "/databases/default_db/tables/host/meta",
                "{\"output\":[\"c1\"],\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
            ),
        ] {
            let (status, body) = (route(&engine, &peer, method, path, body)).await;
            assert_ne!(
                status, 200,
                "{method} {path} accepted the injection: {body}"
            );
            assert!(
                victim_alive(&engine),
                "{method} {path} dropped the other table: {body}"
            );
        }

        // A plain filter still works.
        let (status, body) = (route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/tables/host/docs",
            "{\"output\":[\"c1\"],\"filter\":\"c1 = 2\"}",
        ))
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"c1\":2"), "{body}");

        // A table name carrying a `;` is a name, not statement text.
        let (status, _) = (route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/host%3B%20DROP%20TABLE%20victim/docs",
            "[{\"c1\":1}]",
        ))
        .await;
        assert_ne!(status, 200);
        assert!(victim_alive(&engine), "an insert dropped the other table");

        // Index names, import/export paths and delimiters are request fields
        // too; each used to be interpolated into statement text. A name that
        // carries `;` is a name now, so the request may legitimately succeed —
        // what must never happen is the second statement running.
        // An export writes a file: keep it inside the test's tempdir so the
        // probe does not leave a fixture in the source tree.
        let export_body = format!(
            "{{\"file_path\":\"{}\",\"file_type\":\"csv\"}}",
            dir.path().join("a.csv; DROP TABLE victim;").display()
        );
        for (method, path, body) in [
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx%3B%20DROP%20TABLE%20victim",
                "{\"fields\":[\"c1\"],\"index\":{\"type\":\"secondary\"}}",
            ),
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx",
                "{\"fields\":[\"c1; DROP TABLE victim;\"],\"index\":{\"type\":\"secondary\"}}",
            ),
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx",
                "{\"fields\":[\"c1\"],\"index\":{\"type\":\"secondary\",\"x\":\"1; DROP TABLE victim;\"}}",
            ),
            (
                "DELETE",
                "/databases/default_db/tables/host/indexes/idx%3B%20DROP%20TABLE%20victim",
                "",
            ),
            (
                "PUT",
                "/databases/default_db/tables/host",
                "{\"file_path\":\"a.csv; DROP TABLE victim;\",\"file_type\":\"csv\"}",
            ),
            (
                "PUT",
                "/databases/default_db/tables/host",
                "{\"file_path\":\"a.csv\",\"file_type\":\"csv; DROP TABLE victim;\"}",
            ),
            (
                "GET",
                "/databases/default_db/table/host",
                export_body.as_str(),
            ),
        ] {
            let (status, body) = (route(&engine, &peer, method, path, body)).await;
            assert!(
                victim_alive(&engine),
                "{method} {path} dropped the other table ({status}): {body}"
            );
        }
    }

    /// The REST mutation and query DSL must keep the semantics the statement
    /// text gave it: an empty filter is "all rows" but a blank one is an error,
    /// a literal that looks like a pseudo-column stays a literal, and an offset
    /// without a limit still returns the rows after it.
    #[tokio::test]
    async fn rest_dsl_keeps_the_text_path_semantics() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        let route_of = async |method: &str, path: &str, body: &str| {
            route(&engine, &peer, method, path, body).await
        };
        engine
            .execute(
                "CREATE TABLE dsl (c1 INT, label VARCHAR); \
                 INSERT INTO dsl VALUES (1, '_score'), (2, 'score()'), (3, 'plain');",
            )
            .await
            .unwrap();
        let rows = async |sql: &str| -> Vec<Vec<String>> {
            engine
                .execute(sql)
                .await
                .unwrap()
                .into_iter()
                .find_map(|r| match r {
                    QueryResult::Rows { .. } => Some(r.rows_text()),
                    _ => None,
                })
                .unwrap_or_default()
        };

        // A whitespace-only filter is not "match everything".
        let (s, b) = route_of(
            "DELETE",
            "/databases/default_db/tables/dsl/docs",
            "{\"filter\":\"   \"}",
        )
        .await;
        assert_ne!(s, 200, "a blank filter must not delete every row: {b}");
        assert_eq!(
            rows("SELECT c1 FROM dsl;").await.len(),
            3,
            "rows were deleted"
        );

        // A string literal that spells a pseudo-column keeps its value:
        // rewriting the text before parsing would turn `'_score'` into
        // `'score()'` and delete the wrong row.
        let (s, b) = route_of(
            "DELETE",
            "/databases/default_db/tables/dsl/docs",
            "{\"filter\":\"label = '_score'\"}",
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(
            rows("SELECT c1 FROM dsl;").await,
            vec![vec!["2".to_string()], vec!["3".to_string()]],
            "the wrong row was deleted"
        );

        // An offset without a limit returns every row after it. Two rows are
        // left at this point, so `offset: 1` yields exactly the second one.
        let (s, b) = route_of(
            "GET",
            "/databases/default_db/tables/dsl/docs",
            "{\"output\":[\"c1\"],\"offset\":1}",
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"c1\":3"), "the row after the offset: {b}");
        assert!(!b.contains("\"c1\":2"), "the skipped row came back: {b}");
    }

    /// The request path builds the insert literal itself, so it has to keep the
    /// checks the SQL lexer used to apply: column names are case-insensitive,
    /// a u64 above `i64::MAX` is not silently wrapped to `-1`, and a malformed
    /// column type is rejected instead of reaching a `parts[1]` index.
    #[tokio::test]
    async fn docs_group_failure_reports_request_progress_without_resume_offset() {
        let scratch = std::path::Path::new(".scratch/http-write-progress");
        std::fs::create_dir_all(scratch).unwrap();
        let dir = tempfile::tempdir_in(scratch).unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        let peer = leader();
        let (_, body) = route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/t/docs",
            r#"[{"id":1},{"id":2,"missing":3}]"#,
        )
        .await;
        assert!(
            body.contains("1 of 2 request rows completed successfully"),
            "{body}"
        );
        assert!(
            body.contains("reconcile the request before retrying"),
            "{body}"
        );
        assert!(!body.contains("resubmit from row"), "{body}");
        assert_eq!(engine.row_count("t").unwrap(), 1);
        assert!(body.contains("\"error_code\":3013"), "{body}");
    }

    #[tokio::test]
    async fn rest_insert_and_ddl_keep_the_parser_checks() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        let insert = async |table: &str, body: &str| {
            route(
                &engine,
                &peer,
                "POST",
                &format!("/databases/default_db/tables/{table}/docs"),
                body,
            )
            .await
        };

        // 1. An upper-cased column names the same column (the reference
        //    lower-cases every key before it builds the row).
        engine.execute("CREATE TABLE up (c1 INT);").await.unwrap();
        let (s, b) = insert("up", "[{\"C1\":1}]").await;
        assert_eq!(s, 200, "{b}");
        let rows = engine
            .execute("SELECT c1 FROM up;")
            .await
            .unwrap()
            .into_iter()
            .find_map(|r| match r {
                QueryResult::Rows { rows, .. } => Some(rows),
                _ => None,
            })
            .unwrap();
        assert_eq!(rows.len(), 1, "the row was stored under the canonical name");

        // A repeat that only appears after folding is a duplicate column.
        let (s, b) = insert("up", "[{\"c1\":1,\"C1\":2}]").await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("Duplicated column name"), "{b}");

        // 2. A u64 beyond `i64::MAX` keeps its value on a DOUBLE column and is
        //    refused on an integer one (the text path reported `bad int`).
        engine
            .execute("CREATE TABLE big (d DOUBLE, i BIGINT);")
            .await
            .unwrap();
        let (s, b) = insert("big", "[{\"d\":18446744073709551615}]").await;
        assert_eq!(s, 200, "{b}");
        engine
            .execute("CREATE TABLE bigi (i BIGINT);")
            .await
            .unwrap();
        let (s, b) = insert("bigi", "[{\"i\":18446744073709551615}]").await;
        assert_ne!(s, 200, "an out-of-range integer must not be stored: {b}");

        // 3. A malformed type is a request error, never a panic.
        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/sp",
            "{\"fields\":[{\"name\":\"c1\",\"type\":\"SPARSE(\"}]}",
        )
        .await;
        assert_eq!(s, 500, "{b}");
        assert!(b.contains("isn't supported"), "{b}");
    }

    #[tokio::test]
    async fn http_segment_and_block_routes_report_real_metadata() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
        // A `COPY` seals its segment, so the table ends up with two segments.
        let csv = dir.path().join("one_row.csv");
        std::fs::write(&csv, "2\n").unwrap();
        engine
            .execute(&format!(
                "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                csv.display()
            ))
            .await
            .unwrap();
        engine.flush().await.unwrap();

        let (s, b) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/tables/t/segments",
            "",
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(
            b.starts_with("{\"error_code\":0,\"table_name\":\"t\",\"segments\":[{"),
            "{b}"
        );
        // Two real segments, each holding its own row.
        assert_eq!(b.matches("\"row_count\":\"1\"").count(), 2, "{b}");
        assert!(!b.contains("\"segment_id\":0"), "no synthetic segment: {b}");

        // The mirror writes each segment into its own directory, so the two
        // one-row segments have one block each.
        let (s, b) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/tables/t/segments/1/blocks",
            "",
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert!(
            b.starts_with("{\"error_code\":0,\"segment_id\":1,\"blocks\":[{"),
            "{b}"
        );
        assert!(b.contains("\"row_count\":\"1\""), "{b}");
        assert!(b.contains("\"size\":\""), "{b}");
    }

    /// A REST export must honour the `columns` projection the SDK sends: the
    /// Thrift `Export` path forwards the same list as a `COLUMNS` option, but
    /// the REST route used to ignore the field and write every column.
    /// The GUI's Indexes page renders `index_type` and `index_column_names`
    /// from the list route; the route used to answer only `index_name`.
    #[tokio::test]
    async fn rest_index_list_reports_type_and_columns() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine
            .execute(
                "CREATE TABLE idx (c1 INT, c2 VARCHAR); \
                 CREATE INDEX idx_c1 ON idx (c1) USING SECONDARY;",
            )
            .await
            .unwrap();

        let (status, body) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/tables/idx/indexes",
            "",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"index_name\":\"idx_c1\""), "{body}");
        assert!(body.contains("\"index_type\":\"SECONDARY\""), "{body}");
        assert!(body.contains("\"index_column_names\":\"c1\""), "{body}");
    }

    #[tokio::test]
    async fn rest_export_honours_the_columns_projection() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        engine
            .execute(
                "CREATE TABLE proj (a INT, b INT, c INT); \
                 INSERT INTO proj VALUES (1, 2, 3), (4, 5, 6);",
            )
            .await
            .unwrap();

        let path = dir.path().join("subset.csv");
        let body = format!(
            "{{\"file_path\":\"{}\",\"file_type\":\"csv\",\"columns\":[\"a\",\"c\"]}}",
            path.display()
        );
        let (status, text) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/table/proj",
            &body,
        )
        .await;
        assert_eq!(status, 200, "{text}");
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            vec!["1,3", "4,6"],
            "the projection was ignored: {written}"
        );

        // Without the field every column is exported, as before.
        let all = dir.path().join("all.csv");
        let body = format!(
            "{{\"file_path\":\"{}\",\"file_type\":\"csv\"}}",
            all.display()
        );
        let (status, text) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/table/proj",
            &body,
        )
        .await;
        assert_eq!(status, 200, "{text}");
        let written = std::fs::read_to_string(&all).unwrap();
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            vec!["1,2,3", "4,5,6"],
            "{written}"
        );
    }

    #[tokio::test]
    async fn http_over_socket() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine.execute("CREATE TABLE t (id INT);").await.unwrap();
        engine.execute("INSERT INTO t VALUES (42);").await.unwrap();
        let server = HttpServer::bind("127.0.0.1:0", engine).unwrap();
        let addr = server.local_addr().unwrap();
        // A task on this test's runtime: it owns the listener, so it is
        // `Send + 'static`, and the test outlives it.
        tokio::spawn(server.serve());

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // An async client: the server's serve loop is a task on this same
        // runtime, so a blocking read here would leave it nothing to be polled
        // on. `read_to_string` finishes when the server closes after one
        // response.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = "{\"sql\":\"SELECT * FROM t;\"}";
        let req = format!(
            "POST /query HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("[\"42\"]"), "{resp}");
    }

    /// `/databases*` and `/databases/:db/tables*`
    /// (`CreateDatabaseHandler`, `ListDatabaseHandler`, `DropDatabaseHandler`,
    /// `CreateTableHandler`, `ListTableHandler`, `ShowTableHandler`,
    /// `DropTableHandler` in `src/network/http_server_impl.cpp`).
    ///
    /// These arms had no test: the suite covered `/query`, `/configs`,
    /// `/snapshots`, `/instance`, `/variables` and `/admin`, so a change to the
    /// catalog path or to an error code would only show up in the SDK suite.
    #[tokio::test]
    async fn http_database_and_table_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();

        let (s, b) = (route(&engine, &peer, "GET", "/databases", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"default_db\""), "{b}");

        let (s, b) = (route(&engine, &peer, "POST", "/databases/mydb", "{}")).await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/databases/mydb", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"mydb\""), "{b}");

        // A name that is not an identifier never reaches the engine: the route
        // answers 404 with an empty body, like every other unroutable path.
        let (s, b) = (route(&engine, &peer, "POST", "/databases/1bad", "{}")).await;
        assert_eq!(s, 404, "{b}");
        assert!(b.is_empty(), "{b}");

        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/t",
            r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#,
        )
        .await;
        assert_eq!(s, 200, "{b}");

        let (s, b) = (route(&engine, &peer, "GET", "/databases/default_db/tables", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"t\""), "{b}");
        let (s, b) = (route(&engine, &peer, "GET", "/databases/default_db/tables/t", "")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"table_name\":\"t\""), "{b}");
        assert!(b.contains("\"column_count\":2"), "{b}");

        // `explain_type` defaults to PHYSICAL.
        let (s, b) = route(
            &engine,
            &peer,
            "GET",
            "/databases/default_db/tables/t/meta",
            "{}",
        )
        .await;
        assert_eq!(s, 200, "{b}");

        let (s, b) = (route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/t",
            "{}",
        ))
        .await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3048"), "{b}");

        let (s, _) = route(
            &engine,
            &peer,
            "DELETE",
            "/databases/default_db/tables/t",
            "",
        )
        .await;
        assert_eq!(s, 200);
        let (s, b) = (route(&engine, &peer, "DELETE", "/databases/mydb", "")).await;
        assert_eq!(s, 200, "{b}");
    }

    /// `/databases/:db/tables/:t/docs` with GET / POST / PUT / DELETE: the REST
    /// shape of Select, Insert, Update and Delete.
    #[tokio::test]
    async fn http_document_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        let base = "/databases/default_db/tables/t/docs";
        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            "/databases/default_db/tables/t",
            r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#,
        )
        .await;
        assert_eq!(s, 200, "{b}");

        // A batch is an array of objects; one object is one row.
        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            base,
            r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#,
        )
        .await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = (route(&engine, &peer, "POST", base, r#"{"id":3,"name":"c"}"#)).await;
        assert_eq!(s, 200, "{b}");

        let (s, b) = (route(&engine, &peer, "GET", base, "{}")).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"a\"") && b.contains("\"c\""), "{b}");

        // The filter is SQL text and reaches the planner as one predicate.
        let (s, b) = route(
            &engine,
            &peer,
            "PUT",
            base,
            r#"{"filter":"id = 2","update":{"name":"z"}}"#,
        )
        .await;
        assert_eq!(s, 200, "{b}");
        let (_, b) = (route(&engine, &peer, "GET", base, r#"{"offset":0,"limit":10}"#)).await;
        assert!(b.contains("\"z\""), "{b}");

        let (s, b) = (route(&engine, &peer, "DELETE", base, r#"{"filter":"id = 1"}"#)).await;
        assert_eq!(s, 200, "{b}");
        let (_, b) = (route(&engine, &peer, "GET", base, "{}")).await;
        assert!(!b.contains("\"a\""), "{b}");

        // Errors keep their engine codes on this path too.
        let (s, b) = (route(&engine, &peer, "PUT", base, r#"{"filter":"id = 2"}"#)).await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3013"), "{b}");
        let (s, _) = (route(&engine, &peer, "POST", "/nope", "")).await;
        assert_eq!(s, 404);
    }

    /// `/databases/:db/tables/:t/columns` and `/…/:t/indexes*`
    /// (`AddColumnsHandler`, `DropColumnsHandler`, `ShowColumnsHandler`,
    /// `CreateIndexHandler`, `ShowIndexHandler`, `AlterIndexHandler`,
    /// `DropIndexHandler`).
    #[tokio::test]
    async fn http_column_and_index_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        let table = "/databases/default_db/tables/t";
        let create = r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#;
        assert_eq!(route(&engine, &peer, "POST", table, create).await.0, 200);
        let docs = format!("{table}/docs");
        assert_eq!(
            route(&engine, &peer, "POST", &docs, r#"[{"id":1,"name":"a"}]"#)
                .await
                .0,
            200
        );

        let columns = format!("{table}/columns");
        let (s, b) = route(&engine, &peer, "GET", &columns, "").await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"name\""), "{b}");

        let add = r#"{"fields":[{"name":"extra","type":"int"}]}"#;
        assert_eq!(
            route(&engine, &peer, "POST", &columns, add).await.0,
            200,
            "add a column"
        );
        let (_, b) = route(&engine, &peer, "GET", &columns, "").await;
        assert!(b.contains("\"extra\""), "{b}");

        // A definition without `fields` is the reference's syntax error (3013).
        let (s, b) = route(&engine, &peer, "POST", &columns, "{}").await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3013"), "{b}");

        let drop_ok = r#"{"column_names":["extra"]}"#;
        assert_eq!(
            route(&engine, &peer, "DELETE", &columns, drop_ok).await.0,
            200
        );
        let (s, b) = route(
            &engine,
            &peer,
            "DELETE",
            &columns,
            r#"{"column_names":["1bad"]}"#,
        )
        .await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3003"), "{b}");

        let index = format!("{table}/indexes/i");
        let create_index = r#"{"fields":["name"],"index":{"type":"secondary"}}"#;
        let (s, b) = route(&engine, &peer, "POST", &index, create_index).await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = route(&engine, &peer, "GET", &format!("{table}/indexes"), "").await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"i\""), "{b}");
        let (s, b) = route(&engine, &peer, "GET", &index, "").await;
        assert_eq!(s, 200, "{b}");

        // `ALTER INDEX … SET` only tunes a hint; it still requires the index.
        assert_eq!(route(&engine, &peer, "PUT", &index, "{}").await.0, 200);
        let (s, b) = route(
            &engine,
            &peer,
            "PUT",
            &format!("{table}/indexes/nope"),
            "{}",
        )
        .await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3023"), "{b}");

        assert_eq!(route(&engine, &peer, "DELETE", &index, "").await.0, 200);
        let (s, b) = route(&engine, &peer, "GET", &index, "").await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3023"), "{b}");
    }

    /// Search through `GET …/docs`, plus `RenameTableHandler`,
    /// `CompactTableHandler` and `OptimizeIndexesHandler`.
    #[tokio::test]
    async fn http_search_and_maintenance_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        let peer = leader();
        let table = "/databases/default_db/tables/s";
        let create = r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"},
                         {"name":"v","type":"vector,4,float"}]}"#;
        let (s, b) = route(&engine, &peer, "POST", table, create).await;
        assert_eq!(s, 200, "{b}");
        let docs = format!("{table}/docs");
        let rows = r#"[{"id":1,"name":"apple","v":[1.0,0.0,0.0,0.0]},
                       {"id":2,"name":"banana","v":[0.0,1.0,0.0,0.0]}]"#;
        let (s, b) = route(&engine, &peer, "POST", &docs, rows).await;
        assert_eq!(s, 200, "{b}");

        // `MATCH TEXT` needs the full-text index to exist first.
        let ft = r#"{"fields":["name"],"index":{"type":"fulltext"}}"#;
        let (s, b) = route(&engine, &peer, "POST", &format!("{table}/indexes/ft"), ft).await;
        assert_eq!(s, 200, "{b}");
        let text = r#"{"search":[{"match_method":"text","fields":"name",
                       "matching_text":"apple","topn":2}]}"#;
        let (s, b) = route(&engine, &peer, "GET", &docs, text).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"apple\""), "{b}");

        // Dense search answers through the scan when the column has no index.
        let dense = r#"{"search":[{"match_method":"dense","fields":"v",
                        "query_vector":[0.0,1.0,0.0,0.0],"topn":2}]}"#;
        let (s, b) = route(&engine, &peer, "GET", &docs, dense).await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"banana\""), "{b}");

        let (s, b) = route(&engine, &peer, "GET", &format!("{table}/meta"), dense).await;
        assert_eq!(s, 200, "{b}");
        let response = parse_json(&b).unwrap();
        let plan = response.get("output").and_then(Json::as_arr).unwrap();
        assert!(
            plan.iter().skip(1).any(|row| {
                row.get("Physical Plan")
                    .and_then(Json::as_str)
                    .is_some_and(|line| line.contains("KNN SCAN"))
            }),
            "{b}"
        );

        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            &format!("{table}/rename"),
            r#"{"new_table_name":"s2"}"#,
        )
        .await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = route(&engine, &peer, "GET", "/databases/default_db/tables", "").await;
        assert_eq!(s, 200, "{b}");
        assert!(b.contains("\"s2\"") && !b.contains("\"s\""), "{b}");

        let renamed = "/databases/default_db/tables/s2";
        assert_eq!(
            route(&engine, &peer, "PUT", &format!("{renamed}/compact"), "")
                .await
                .0,
            200
        );
        assert_eq!(
            route(&engine, &peer, "PUT", &format!("{renamed}/optimize"), "")
                .await
                .0,
            200
        );

        // The rename target gets the identifier check the SQL path applies.
        let (s, b) = route(
            &engine,
            &peer,
            "POST",
            &format!("{renamed}/rename"),
            r#"{"new_table_name":"123"}"#,
        )
        .await;
        assert_ne!(s, 200, "{b}");
        assert!(b.contains("\"error_code\":3013"), "{b}");
    }
}
