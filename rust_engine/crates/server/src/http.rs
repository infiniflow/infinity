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
    let mut parser = JsonParser {
        s: text.as_bytes(),
        i: 0,
    };
    let value = parser.value(0)?;
    // The whole body has to be the document. Without this, `{"sql":"SELECT 1;"}junk`
    // parsed as the object and the rest was silently ignored, so a malformed
    // body reached the engine instead of being answered with `bad json`.
    parser.skip();
    if parser.i != parser.s.len() {
        return None;
    }
    Some(value)
}

/// The deepest nesting `value` descends into before giving up.
///
/// `value` recurses per object member and array element; without a limit a
/// body of tens of thousands of nested arrays in a field `sql_of` later
/// ignores overflows the serving thread's stack, and a Rust stack overflow
/// aborts the process instead of failing the request. 128 is far past
/// anything the REST front-end uses and far below what a stack holds.
const JSON_MAX_DEPTH: u32 = 128;

struct JsonParser<'a> {
    s: &'a [u8],
    i: usize,
}

impl JsonParser<'_> {
    /// RFC 8259 whitespace: space, tab, line feed, carriage return.
    fn skip(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > JSON_MAX_DEPTH {
            return None;
        }
        self.skip();
        if self.i >= self.s.len() {
            return None;
        }
        match self.s[self.i] {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Some(Json::Str(self.string()?)),
            b't' if self.matches_literal(b"true") => {
                self.i += 4;
                Some(Json::Bool(true))
            }
            b'f' if self.matches_literal(b"false") => {
                self.i += 5;
                Some(Json::Bool(false))
            }
            b'n' if self.matches_literal(b"null") => {
                self.i += 4;
                Some(Json::Null)
            }
            _ => self.number(),
        }
    }

    fn matches_literal(&self, lit: &[u8]) -> bool {
        self.s
            .get(self.i..self.i + lit.len())
            .is_some_and(|got| got == lit)
    }

    fn object(&mut self, depth: u32) -> Option<Json> {
        self.i += 1;
        let mut out = Vec::new();
        self.skip();
        if self.skip_char_if(b'}') {
            return Some(Json::Obj(out));
        }
        loop {
            self.skip();
            let key = self.string()?;
            self.skip();
            if self.i >= self.s.len() || self.s[self.i] != b':' {
                return None;
            }
            self.i += 1;
            let value = self.value(depth + 1)?;
            out.push((key, value));
            self.skip();
            if self.skip_char_if(b',') {
                continue;
            }
            break;
        }
        self.skip();
        if !self.skip_char_if(b'}') {
            return None;
        }
        Some(Json::Obj(out))
    }

    fn array(&mut self, depth: u32) -> Option<Json> {
        self.i += 1;
        let mut out = Vec::new();
        self.skip();
        if self.skip_char_if(b']') {
            return Some(Json::Arr(out));
        }
        loop {
            let value = self.value(depth + 1)?;
            out.push(value);
            self.skip();
            if self.skip_char_if(b',') {
                continue;
            }
            break;
        }
        self.skip();
        if !self.skip_char_if(b']') {
            return None;
        }
        Some(Json::Arr(out))
    }

    fn skip_char_if(&mut self, expected: u8) -> bool {
        if self.i < self.s.len() && self.s[self.i] == expected {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.i;
        while self.i < self.s.len()
            && matches!(
                self.s[self.i],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
        {
            self.i += 1;
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        // `parse::<f64>` is not a grammar check: it accepts `007` and
        // `1.`, neither of which JSON allows, so a malformed body would
        // reach `engine.execute` through the `/query` validation.
        if !is_json_number(text) {
            return None;
        }
        Some(Json::Num(text.to_string()))
    }

    /// Reads the four hex digits of a `\uXXXX` escape and advances `i`.
    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.i..self.i + 4)?;
        let mut cp = 0u32;
        for &d in digits {
            cp = (cp << 4) | u32::from((d as char).to_digit(16)? as u8);
        }
        self.i += 4;
        Some(cp)
    }

    fn string(&mut self) -> Option<String> {
        if self.i >= self.s.len() || self.s[self.i] != b'"' {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.i < self.s.len() {
            let c = self.s[self.i];
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => self.string_escape(&mut out)?,
                // RFC 8259 requires U+0000..=U+001F inside a string to be an
                // escape.
                c if c < 0x20 => return None,
                _ => out.push(c),
            }
        }
        None
    }

    fn string_escape(&mut self, out: &mut Vec<u8>) -> Option<()> {
        if self.i >= self.s.len() {
            return None;
        }
        let e = self.s[self.i];
        self.i += 1;
        match e {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'u' => self.unicode_escape(out)?,
            // The escaping characters, which is all RFC 8259 allows.
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            _ => return None,
        }
        Some(())
    }

    fn unicode_escape(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let cp = self.hex4()?;
        // A character below the BMP is escaped as a UTF-16 surrogate pair
        // (`\ud83d\ude00` for U+1F600).
        let cp = match cp {
            0xD800..=0xDBFF => {
                if self.s.get(self.i..self.i + 2)? != b"\\u" {
                    return None;
                }
                self.i += 2;
                let lo = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&lo) {
                    return None;
                }
                0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00)
            }
            0xDC00..=0xDFFF => return None,
            cp => cp,
        };
        let ch = char::from_u32(cp)?;
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        Some(())
    }
}

fn is_json_number(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0usize;
    if i < b.len() && b[i] == b'-' {
        i += 1;
    }
    let Some(next) = consume_json_integer(b, i) else {
        return false;
    };
    let mut i = next;
    if i < b.len() && b[i] == b'.' {
        let Some(next) = consume_json_digits(b, i + 1) else {
            return false;
        };
        i = next;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        let Some(next) = consume_json_exponent(b, i + 1) else {
            return false;
        };
        i = next;
    }
    i == b.len()
}

fn consume_json_integer(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        // A leading zero stands alone; any other digit may open the integer.
        b'0' => Some(i + 1),
        b'1'..=b'9' => consume_json_digits(b, i).or(Some(i + 1)),
        _ => None,
    }
}

fn consume_json_digits(b: &[u8], mut i: usize) -> Option<usize> {
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    (i > start).then_some(i)
}

fn consume_json_exponent(b: &[u8], mut i: usize) -> Option<usize> {
    if i < b.len() && matches!(b[i], b'+' | b'-') {
        i += 1;
    }
    consume_json_digits(b, i)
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

fn type_to_sql(ty: &str) -> String {
    let parts: Vec<&str> = ty.split(',').map(|s| s.trim()).collect();
    let head = parts.first().copied().unwrap_or("").to_ascii_lowercase();
    if let Some(sql) = scalar_type_sql(&head) {
        return sql.to_string();
    }
    if let Some(sql) = vector_type_sql(&head, &parts) {
        return sql;
    }
    match head.as_str() {
        "sparse" => format!(
            "Sparse({},{},{})",
            parts.get(2).copied().unwrap_or("float"),
            parts.get(3).copied().unwrap_or("int8"),
            parts.get(1).copied().unwrap_or("0")
        ),
        "array" => format!("Array({})", type_to_sql(&parts[1..].join(","))),
        "json" => "JSON".into(),
        _ => ty.to_ascii_uppercase(),
    }
}

fn scalar_type_sql(head: &str) -> Option<&'static str> {
    Some(match head {
        "integer" | "int" => "INTEGER",
        "tinyint" => "TINYINT",
        "smallint" => "SMALLINT",
        "bigint" => "BIGINT",
        "float" => "FLOAT",
        "double" => "DOUBLE",
        "varchar" => "VARCHAR",
        "boolean" => "BOOLEAN",
        _ => return None,
    })
}

fn vector_type_sql(head: &str, parts: &[&str]) -> Option<String> {
    let name = match head {
        "vector" => "Embedding",
        "tensor" => "Tensor",
        "tensorarray" => "TensorArray",
        "multivector" => "MultiVector",
        _ => return None,
    };
    Some(format!(
        "{name}({},{})",
        parts.get(2).copied().unwrap_or("float"),
        parts.get(1).copied().unwrap_or("0")
    ))
}

/// A declared type whose cells are floating point.
fn is_float_type(upper_type: &str) -> bool {
    upper_type.starts_with("FLOAT") || upper_type.starts_with("DOUBLE")
}

fn insert_literal(v: &Json, ty: &str) -> std::result::Result<Literal, (u16, String)> {
    let up = ty.to_ascii_uppercase();
    match v {
        Json::Null | Json::Bool(_) | Json::Str(_) | Json::Num(_) => {
            insert_scalar_literal(v, &up, ty)
        }
        Json::Arr(_) => Ok(insert_array_literal(v, &up)),
        Json::Obj(_) => insert_object_literal(v, &up),
    }
}

fn insert_scalar_literal(
    v: &Json,
    up: &str,
    ty: &str,
) -> std::result::Result<Literal, (u16, String)> {
    let literal = match v {
        Json::Null => Literal::Null,
        // The reference records `kBoolean`; the literal form the insert path
        // and the reference's stored text agree on is `true`/`false`.
        Json::Bool(b) => Literal::Str(if *b { "true" } else { "false" }.into()),
        Json::Num(n) => return insert_number_literal(n, up, ty),
        Json::Str(s) => Literal::Str(s.clone()),
        _ => Literal::Null,
    };
    Ok(literal)
}

fn insert_number_literal(
    n: &str,
    up: &str,
    ty: &str,
) -> std::result::Result<Literal, (u16, String)> {
    match n.parse::<i64>() {
        Ok(i) => Ok(Literal::Int(i)),
        // Not an `i64`: a fraction/exponent (a float literal), or a u64 the
        // wire allowed. A u64 above `i64::MAX` must not be cast to `i64`.
        Err(_) => match n.parse::<u64>() {
            Ok(u) if is_float_type(up) => Ok(Literal::Float(u as f64)),
            Ok(_) => Err(err_response(
                3013,
                &format!("parse error: bad int {n} for a column of type '{ty}'"),
            )),
            Err(_) => Ok(Literal::Float(n.parse::<f64>().unwrap_or_default())),
        },
    }
}

fn insert_array_literal(v: &Json, up: &str) -> Literal {
    // A `JSON` column stores the document's own text; any other array
    // column keeps its elements as source text.
    if up.starts_with("JSON") {
        return Literal::Str(render_json(v));
    }
    let Json::Arr(items) = v else {
        return Literal::Null;
    };
    Literal::Array(items.iter().map(array_item_text).collect())
}

fn insert_object_literal(v: &Json, up: &str) -> std::result::Result<Literal, (u16, String)> {
    if up.starts_with("SPARSE") {
        let Json::Obj(map) = v else {
            return Ok(Literal::Null);
        };
        return Ok(Literal::Array(
            map.iter()
                .map(|(k, v)| match v {
                    Json::Num(n) => format!("{k}:{n}"),
                    Json::Str(s) => format!("{k}:{s}"),
                    _ => format!("{k}:0"),
                })
                .collect(),
        ));
    }
    // A JSON column stores the document's own text, whatever its shape.
    // This arm has to come before the FDE one.
    if up.starts_with("JSON") {
        return Ok(Literal::Str(render_json(v)));
    }
    if is_fde_object(v) {
        return insert_fde_literal(v);
    }
    Err(err_response(
        3013,
        "unsupported object value for this column",
    ))
}

fn is_fde_object(v: &Json) -> bool {
    v.get("function")
        .and_then(Json::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("fde"))
}

fn insert_fde_literal(v: &Json) -> std::result::Result<Literal, (u16, String)> {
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
    Ok(Literal::Vector(
        crate::encode_fde(&data, target).map_err(|e| engine_err(&e))?,
    ))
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
    let (items, out_aliases, aliases) = docs_projection(body)?;
    let highlight = docs_highlight(body);
    let search = docs_search(body)?;
    let where_pred = docs_where(body, &aliases)?;
    let group_by = docs_group_by(body)?;
    let having = docs_having(body, &aliases)?;
    let order_by = docs_order_by(body)?;
    let (mut limit, offset) = docs_limit_offset(body);
    // An offset without a limit means "every row after n".
    limit = limit.or_else(|| offset.map(|_| i64::MAX));
    // `SEARCH` cannot be combined with `ORDER BY` (`parser.y:1546`).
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

fn docs_parse_err(e: common::Error) -> (u16, String) {
    err_response(3013, &e.to_string())
}

fn docs_projection(
    body: &Json,
) -> std::result::Result<(Vec<SelectItem>, Vec<Option<String>>, Vec<(String, String)>), (u16, String)>
{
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
    // The Thrift path substitutes the projection aliases into WHERE/HAVING.
    let aliases: Vec<(String, String)> = named.iter().filter_map(|n| split_alias(n)).collect();
    let mut items = Vec::with_capacity(named.len());
    let mut out_aliases = Vec::with_capacity(named.len());
    for n in &named {
        // The REST DSL puts the alias in the projection text (`expr AS name`).
        let (expr, alias) = match split_alias(n) {
            Some((alias, expr)) => (expr, Some(alias)),
            None => (n.clone(), None),
        };
        let (item, parsed_alias) = parser::parse_select_item(&expr).map_err(docs_parse_err)?;
        items.push(item);
        out_aliases.push(alias.or(parsed_alias));
    }
    Ok((items, out_aliases, aliases))
}

fn docs_highlight(body: &Json) -> Vec<String> {
    body.get("highlight")
        .and_then(Json::as_arr)
        .map(|h| {
            h.iter()
                .filter_map(Json::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn docs_search(body: &Json) -> std::result::Result<Option<Box<SearchClause>>, (u16, String)> {
    let Some(list) = body.get("search").and_then(Json::as_arr) else {
        return Ok(None);
    };
    let mut clause = SearchClause::default();
    for e in list {
        docs_search_entry(e, &mut clause)?;
    }
    docs_search_fusions(body, &mut clause)?;
    if clause.matches.is_empty() {
        return Ok(None);
    }
    // More than one match with no fusion is ambiguous.
    if clause.matches.len() > 1 && clause.fusion.is_none() {
        return Err(err_response(
            3075,
            "more than one match expression requires a fusion method",
        ));
    }
    Ok(Some(Box::new(clause)))
}

fn docs_search_entry(
    e: &Json,
    clause: &mut SearchClause,
) -> std::result::Result<(), (u16, String)> {
    if let Some(m) = e.get("fusion_method").and_then(Json::as_str) {
        // A fusion entry travels inside the search array.
        let topn = docs_topn_value(e, 0);
        let mut parts: Vec<String> = Vec::new();
        if topn != 0 {
            parts.push(format!("topn={topn}"));
        }
        parts.extend(fusion_param_pairs(e.get("params"))?);
        let params = parts.join(";");
        clause.fusions.push((m.to_string(), params.clone()));
        clause.fusion = Some(m.to_string());
        clause.fusion_params = Some(params);
        return Ok(());
    }
    let method = e.get("match_method").and_then(Json::as_str).unwrap_or("");
    let topn = docs_topn_value(e, 10);
    let params = docs_match_params(e);
    let mut opts = format!("topn={topn}");
    if !params.is_empty() {
        opts = format!("{opts};{params}");
    }
    if let Some(m) = build_search_match(method, e, topn, &opts) {
        clause.matches.push(m);
    }
    Ok(())
}

fn docs_topn_value(e: &Json, default: i64) -> i64 {
    match e.get("topn") {
        None => default,
        Some(Json::Num(n)) => match n.parse::<f64>() {
            Ok(v) if v.fract() == 0.0 && v >= 1.0 => v as i64,
            _ => -1,
        },
        Some(_) => -1,
    }
}

fn docs_match_params(e: &Json) -> String {
    match e.get("params") {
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
    }
}

fn build_search_match(method: &str, e: &Json, topn: i64, opts: &str) -> Option<MatchClause> {
    match method {
        "dense" => Some(build_dense_match(e, topn, opts)),
        "text" => Some(build_text_match(e, topn, opts)),
        "sparse" => Some(build_sparse_match(e, topn, opts)),
        "tensor" => Some(build_tensor_match(e, topn, opts)),
        _ => None,
    }
}

fn text_lit(s: &str) -> ExprAst {
    ExprAst::Literal(Literal::Str(s.to_string()))
}

fn json_element_type(e: &Json) -> String {
    match e.get("element_type") {
        None => "float".to_string(),
        Some(Json::Str(s)) => s.clone(),
        Some(_) => "__invalid__".to_string(),
    }
}

fn build_dense_match(e: &Json, topn: i64, opts: &str) -> MatchClause {
    let field = e.get("fields").and_then(Json::as_str).unwrap_or("");
    let vec = e
        .get("query_vector")
        .map(|v| ExprAst::Literal(Literal::Array(json_array_items(v))))
        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
    let elem = json_element_type(e);
    let metric = e.get("metric_type").and_then(Json::as_str).unwrap_or("l2");
    MatchClause {
        kind: "VECTOR".into(),
        column: field.to_string(),
        args: vec![
            vec,
            text_lit(&elem),
            text_lit(metric),
            ExprAst::Literal(Literal::Int(topn)),
            text_lit(opts),
        ],
        filter: None,
    }
}

fn build_text_match(e: &Json, topn: i64, opts: &str) -> MatchClause {
    let field = match e.get("fields") {
        None => "",
        Some(Json::Str(s)) => s,
        Some(_) => "__invalid__",
    };
    let text = e.get("matching_text").and_then(Json::as_str).unwrap_or("");
    let _ = topn;
    MatchClause {
        kind: "TEXT".into(),
        column: field.to_string(),
        args: vec![text_lit(text), text_lit(opts)],
        filter: None,
    }
}

fn build_sparse_match(e: &Json, topn: i64, opts: &str) -> MatchClause {
    let field = e.get("fields").and_then(Json::as_str).unwrap_or("");
    let qv = e
        .get("query_vector")
        .map(|v| ExprAst::Literal(Literal::Array(sparse_query_items(v))))
        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
    let metric = e.get("metric_type").and_then(Json::as_str).unwrap_or("ip");
    MatchClause {
        kind: "SPARSE".into(),
        column: field.to_string(),
        args: vec![
            qv,
            text_lit(metric),
            ExprAst::Literal(Literal::Int(topn)),
            text_lit(opts),
        ],
        filter: None,
    }
}

fn build_tensor_match(e: &Json, topn: i64, opts: &str) -> MatchClause {
    let _ = topn;
    let field = e.get("field").and_then(Json::as_str).unwrap_or("");
    let vec = e
        .get("query_tensor")
        .map(|v| ExprAst::Literal(Literal::Array(json_array_items(v))))
        .unwrap_or_else(|| ExprAst::Literal(Literal::Array(Vec::new())));
    let elem = json_element_type(e);
    MatchClause {
        kind: "TENSOR".into(),
        column: field.to_string(),
        args: vec![vec, text_lit(&elem), text_lit("maxsim"), text_lit(opts)],
        filter: None,
    }
}

fn docs_search_fusions(
    body: &Json,
    clause: &mut SearchClause,
) -> std::result::Result<(), (u16, String)> {
    let Some(f) = body.get("fusion").and_then(Json::as_arr) else {
        return Ok(());
    };
    for e in f {
        let m = e
            .get("fusion_method")
            .and_then(Json::as_str)
            .unwrap_or("rrf");
        let mut parts: Vec<String> = Vec::new();
        if let Some(topn) = docs_fusion_topn(e) {
            parts.push(format!("topn={topn}"));
        }
        parts.extend(fusion_param_pairs(e.get("params"))?);
        let params = parts.join(";");
        clause.fusions.push((m.to_string(), params.clone()));
        clause.fusion_params = Some(params);
    }
    if let Some((m, _)) = clause.fusions.last() {
        clause.fusion = Some(m.clone());
    }
    Ok(())
}

fn docs_fusion_topn(e: &Json) -> Option<i64> {
    if let Some(Json::Num(n)) = e.get("topn") {
        if let Ok(v) = n.parse::<f64>() {
            if v.fract() == 0.0 && v >= 1.0 {
                return Some(v as i64);
            }
        }
    }
    None
}

fn docs_where(
    body: &Json,
    aliases: &[(String, String)],
) -> std::result::Result<Option<Predicate>, (u16, String)> {
    match body.get("filter").and_then(Json::as_str) {
        Some(f) if !f.is_empty() => {
            let f = crate::substitute_aliases(&rewrite_pseudo(f), aliases);
            Ok(Some(parser::parse_predicate(&f).map_err(docs_parse_err)?))
        }
        _ => Ok(None),
    }
}

fn docs_group_by(body: &Json) -> std::result::Result<Vec<ExprAst>, (u16, String)> {
    let mut group_by = Vec::new();
    if let Some(g) = body.get("group_by") {
        for c in str_list(g) {
            group_by.push(parser::parse_expr(&rewrite_pseudo(&c)).map_err(docs_parse_err)?);
        }
    }
    Ok(group_by)
}

fn docs_having(
    body: &Json,
    aliases: &[(String, String)],
) -> std::result::Result<Option<Box<Predicate>>, (u16, String)> {
    let Some(h) = body.get("having") else {
        return Ok(None);
    };
    let preds = str_list(h);
    if preds.is_empty() {
        return Ok(None);
    }
    let mut acc: Option<Predicate> = None;
    for p in preds {
        let p = crate::substitute_aliases(&rewrite_pseudo(&p), aliases);
        let pred = parser::parse_predicate(&p).map_err(docs_parse_err)?;
        acc = Some(match acc {
            Some(a) => Predicate::Bool(Box::new(a), BoolOp::And, Box::new(pred)),
            None => pred,
        });
    }
    Ok(acc.map(Box::new))
}

fn docs_order_by(body: &Json) -> std::result::Result<Vec<OrderKey>, (u16, String)> {
    let mut order_by = Vec::new();
    let Some(s) = body.get("sort").and_then(Json::as_arr) else {
        return Ok(order_by);
    };
    for x in s {
        let Some((col, dir)) = order_sort_pair(x) else {
            continue;
        };
        let col = rewrite_pseudo(col);
        let expr = parser::parse_expr(&col).map_err(docs_parse_err)?;
        order_by.push(OrderKey {
            column: col,
            asc: !dir.eq_ignore_ascii_case("desc"),
            expr: Some(expr),
        });
    }
    Ok(order_by)
}

fn order_sort_pair<'a>(x: &'a Json) -> Option<(&'a str, &'a str)> {
    if let Some(a) = x.as_arr() {
        let col = a.first().and_then(Json::as_str).unwrap_or("");
        let dir = a.get(1).and_then(Json::as_str).unwrap_or("asc");
        return Some((col, dir));
    }
    let (col, dir) = x.as_obj().and_then(|o| o.first())?;
    Some((col.as_str(), dir.as_str().unwrap_or("asc")))
}

fn docs_limit_offset(body: &Json) -> (Option<i64>, Option<i64>) {
    let limit = json_int_like(body.get("limit"));
    let offset = json_int_like(body.get("offset"));
    (limit, offset)
}

fn json_int_like(v: Option<&Json>) -> Option<i64> {
    v.and_then(|l| {
        l.as_f64()
            .map(|n| n as i64)
            .or_else(|| l.as_str().and_then(|s| s.parse().ok()))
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

macro_rules! route_table_doc {
    ($name:ident, $engine:ident, $db:ident, $table:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $db: &str, $table: &str, $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_table_async {
    ($name:ident, $engine:ident, $db:ident, $table:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $db: &str, $table: &str) -> (u16, String) $body
    };
}
macro_rules! route_table_sync {
    ($name:ident, $engine:ident, $db:ident, $table:ident, $body:block) => {
        fn $name($engine: &Arc<Engine>, $db: &str, $table: &str) -> (u16, String) $body
    };
}
macro_rules! route_collection {
    ($name:ident, $engine:ident, $peer:ident, $method:ident, $parts:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $peer: &PeerManager, $method: &str, $parts: &[&str], $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_snapshot_doc {
    ($name:ident, $engine:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_table_index_doc {
    ($name:ident, $engine:ident, $db:ident, $table:ident, $index:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $db: &str, $table: &str, $index: &str, $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_table_index_sync {
    ($name:ident, $engine:ident, $db:ident, $table:ident, $index:ident, $body:block) => {
        fn $name($engine: &Arc<Engine>, $db: &str, $table: &str, $index: &str) -> (u16, String) $body
    };
}
macro_rules! route_table_parts_doc {
    ($name:ident, $engine:ident, $parts:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $parts: &[&str], $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_database_doc {
    ($name:ident, $engine:ident, $db:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $db: &str, $doc: &Json) -> (u16, String) $body
    };
}
macro_rules! route_instance_route {
    ($name:ident, $engine:ident, $peer:ident, $method:ident, $parts:ident, $doc:ident, $body:block) => {
        async fn $name($engine: &Arc<Engine>, $peer: &PeerManager, $method: &str, $parts: &[&str], $doc: &Json) -> (u16, String) $body
    };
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
        return route_query(engine, body).await;
    }
    if std::env::var_os("INF_DEBUG_SQL").is_some() {
        eprintln!("[HTTP] {method} {path} {body}");
    }
    let doc = match decode_request_doc(body) {
        Some(j) => j,
        None => return bad_json_response(),
    };
    let parts = request_path_parts(path);
    route_resource(engine, peer, method, &parts, &doc).await
}

fn bad_json_response() -> (u16, String) {
    (400, "{\"error\":\"bad json\"}".to_string())
}

async fn route_query(engine: &Arc<Engine>, body: &str) -> (u16, String) {
    // Two different faults, two different messages: a body that is not JSON
    // at all and a well-formed document without a string `sql` field.
    let doc = match parse_json(body) {
        Some(doc) => doc,
        None => return bad_json_response(),
    };
    match sql_of(doc) {
        None => (400, "{\"error\":\"missing sql\"}".to_string()),
        Some(sql) => match engine.execute(&sql).await {
            Ok(results) => {
                let (cols, rows) = rows_of(results);
                (200, rows_json(&cols, &rows))
            }
            Err(e) => err_response(e.status_code(), &e.to_string()),
        },
    }
}

fn decode_request_doc(body: &str) -> Option<Json> {
    if body.trim().is_empty() {
        Some(Json::Obj(Vec::new()))
    } else {
        parse_json(body)
    }
}

fn request_path_parts(path: &str) -> Vec<&str> {
    let path_only = path.split('?').next().unwrap_or(path);
    path_only
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect()
}

route_collection!(route_resource, engine, peer, method, parts, doc, {
    match parts.first().copied() {
        Some("databases") => route_databases(engine, peer, method, parts, doc).await,
        Some("configs") => route_configs(engine, peer, method, parts, doc).await,
        Some("variables") => route_variables(engine, peer, method, parts, doc).await,
        Some("snapshots") => route_snapshots(engine, peer, method, parts, doc).await,
        Some("instance") => route_instance(engine, peer, method, parts, doc).await,
        Some("admin") => route_admin(engine, peer, method, parts, doc).await,
        _ => not_found(),
    }
});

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

// `/databases*`: the database-level routes, plus a dispatch into the
// router that owns the resource named by the segment after the table.
route_collection!(route_databases, engine, peer, method, parts, doc, {
    match (method, parts) {
        ("GET", ["databases"]) => database_list_json(engine),
        ("POST", ["databases", db]) => database_create_route(engine, db, doc).await,
        ("DELETE", ["databases", db]) => database_delete_route(engine, db, doc).await,
        ("GET", ["databases", db]) => database_get_route(engine, db),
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
        // The table and everything that hangs off it.
        (_, ["databases", _db, "tables", ..]) | (_, ["databases", _db, "table", ..]) => {
            route_tables(engine, peer, method, parts, doc).await
        }
        _ => not_found(),
    }
});

fn database_list_json(engine: &Arc<Engine>) -> (u16, String) {
    let names: Vec<String> = engine.catalog().list_databases().unwrap_or_default();
    let list = join_json_strings(&names);
    (
        200,
        format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"databases\":[{list}]}}"),
    )
}

route_database_doc!(database_create_route, engine, db, doc, {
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
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

route_database_doc!(database_delete_route, engine, db, doc, {
    let Some(db) = ident(db) else {
        return (404, String::new());
    };
    let if_exists = match drop_option_sql(doc) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let stmt = Statement::DropDatabase {
        name: db,
        if_exists,
    };
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

fn database_get_route(engine: &Arc<Engine>, db: &str) -> (u16, String) {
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

// O

route_collection!(route_tables, engine, _peer, method, parts, doc, {
    match method {
        "POST" => route_tables_post(engine, parts, doc).await,
        "DELETE" => route_tables_delete(engine, parts, doc).await,
        "GET" => route_tables_get(engine, parts, doc).await,
        "PUT" => route_tables_put(engine, parts, doc).await,
        _ => not_found(),
    }
});

fn not_found() -> (u16, String) {
    (404, "{\"error\":\"not found\"}".to_string())
}

route_table_parts_doc!(route_tables_post, engine, parts, doc, {
    match parts {
        ["databases", db, "tables", table] => route_tables_create(engine, db, table, doc).await,
        ["databases", db, "tables", table, "rename"] => {
            route_tables_rename(engine, db, table, doc).await
        }
        _ => not_found(),
    }
});

route_table_parts_doc!(route_tables_delete, engine, parts, doc, {
    if let ["databases", db, "tables", table] = parts {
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
        return run_ast(engine, stmt, "")
            .await
            .map_or_else(|e| e, |_| (200, ok_json()));
    }
    not_found()
});

route_table_parts_doc!(route_tables_get, engine, parts, doc, {
    match parts {
        ["databases", db, "tables"] => route_tables_list(engine, db),
        ["databases", db, "tables", table, "meta"] => {
            route_tables_meta(engine, db, table, doc).await
        }
        ["databases", db, "tables", table] => route_tables_show(engine, db, table),
        ["databases", db, "table", table] => route_tables_export(engine, db, table, doc).await,
        _ => not_found(),
    }
});

route_table_parts_doc!(route_tables_put, engine, parts, doc, {
    match parts {
        ["databases", db, "tables", table] => route_tables_import(engine, db, table, doc).await,
        ["databases", db, "tables", table, "compact"] => {
            route_tables_compact(engine, db, table).await
        }
        ["databases", db, "tables", table, "optimize"] => {
            let (Some(db), Some(table)) = (ident(db), ident(table)) else {
                return (404, String::new());
            };
            let _ = (db, table);
            match engine.optimize_indexes_async().await {
                Ok(()) => (200, ok_json()),
                Err(e) => engine_err(&e),
            }
        }
        _ => not_found(),
    }
});

route_table_doc!(route_tables_create, engine, db, table, doc, {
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
    let cols = match parse_create_table_columns(fields) {
        Ok(cols) => cols,
        Err(e) => return e,
    };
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
    let stmt = Statement::CreateTable {
        name: full,
        columns: cols,
        opts: Vec::new(),
        if_not_exists: ignore,
    };
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

fn parse_create_table_columns(
    fields: &[Json],
) -> std::result::Result<Vec<parser::ColumnDef>, (u16, String)> {
    let mut cols = Vec::new();
    for f in fields {
        cols.push(parse_create_table_column(f)?);
    }
    Ok(cols)
}

fn parse_create_table_column(f: &Json) -> std::result::Result<parser::ColumnDef, (u16, String)> {
    let name = f.get("name").and_then(Json::as_str).unwrap_or("");
    let ty = f.get("type").and_then(Json::as_str).unwrap_or("varchar");
    if name.is_empty() {
        return Err(err_response(3042, "empty column name"));
    }
    if safe_ident(name).is_none() {
        return Err(err_response(3005, &format!("invalid column name '{name}'")));
    }
    if let Some((code, msg)) = column_type_error(ty) {
        return Err(err_response(code, &msg));
    }
    let not_null = column_not_null_create(f);
    column_def(
        name,
        ty,
        f.get("comment").and_then(Json::as_str),
        f.get("default"),
        not_null,
    )
}

fn column_not_null_create(f: &Json) -> bool {
    let mut not_null = false;
    if let Some(cs) = f.get("constraints").and_then(Json::as_arr) {
        for c in cs.iter().filter_map(Json::as_str) {
            if c.eq_ignore_ascii_case("not null") {
                not_null = true;
            }
        }
    }
    not_null
}

fn route_tables_list(engine: &Arc<Engine>, db: &str) -> (u16, String) {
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
    let names = join_json_strings(&tables);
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

fn join_json_strings(items: &[String]) -> String {
    items
        .iter()
        .map(|n| format!("\"{}\"", json_escape(n)))
        .collect::<Vec<_>>()
        .join(",")
}

route_table_sync!(route_tables_show, engine, db, table, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let full = format!("{db}.{table}");
    match engine.catalog().get_table_by_name(&full) {
        Ok(Some(meta)) => {
            let rows = engine.row_count(&full).unwrap_or(0);
            // Only the count is reported, so the in-memory segment map answers
            // it: `show_segments_rows` would walk the mirror tree.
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
});

route_table_doc!(route_tables_meta, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let stmt = match explain_statement_from_doc(doc, &db, &table) {
        Ok(stmt) => stmt,
        Err(e) => return e,
    };
    match run_ast(engine, stmt, "").await {
        Ok(results) => render_explain_rows(results),
        Err(e) => e,
    }
});

fn explain_statement_from_doc(
    doc: &Json,
    db: &str,
    table: &str,
) -> std::result::Result<Statement, (u16, String)> {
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
    let mut inner_body = match doc {
        Json::Obj(entries) => entries.clone(),
        _ => Vec::new(),
    };
    inner_body.retain(|(k, _)| k != "output" && k != "explain_type");
    inner_body.push((
        "output".into(),
        Json::Arr(output.into_iter().map(Json::Str).collect()),
    ));
    let inner = docs_select(&Json::Obj(inner_body), db, table)?;
    let kind = match explain.as_str() {
        "LOGICAL" | "OPT" | "UNOPT" => parser::ExplainKind::Logical,
        _ => parser::ExplainKind::Physical,
    };
    Ok(Statement::Explain {
        kind,
        inner: Box::new(inner),
    })
}

fn render_explain_rows(results: Vec<QueryResult>) -> (u16, String) {
    let (cols, rows) = rows_of(results);
    let mut out: Vec<String> = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(explain_row_json(&cols, row));
    }
    (
        200,
        format!(
            "{{\"error_code\":0,\"error_msg\":\"OK\",\"output\":[{}]}}",
            out.join(",")
        ),
    )
}

fn explain_row_json(cols: &[String], row: &[String]) -> String {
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
    entry
}

route_table_doc!(route_tables_import, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let path_text = doc
        .get("file_path")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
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
    let header = json_header_option(doc);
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
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

fn json_header_option(doc: &Json) -> bool {
    doc.get("header")
        .and_then(|v| match v {
            Json::Bool(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false)
}

route_table_doc!(route_tables_export, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let opts = match parse_table_export_doc(doc) {
        Ok(opts) => opts,
        Err(e) => return e,
    };
    match run_table_export(engine, &format!("{db}.{table}"), &opts).await {
        Ok(()) => (200, ok_json()),
        Err(e) => e,
    }
});

struct TableExportDoc {
    file: String,
    format: String,
    delim: String,
    header: bool,
    offset: i64,
    columns: Vec<String>,
    total: Option<i64>,
    part: Option<i64>,
}

fn parse_table_export_doc(doc: &Json) -> std::result::Result<TableExportDoc, (u16, String)> {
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
    let delim = doc
        .get("delimiter")
        .and_then(Json::as_str)
        .unwrap_or(",")
        .to_string();
    let header = json_header_option(doc);
    let num = |key: &str| -> i64 { doc.get(key).and_then(Json::as_f64).unwrap_or(0.0) as i64 };
    let offset = num("offset");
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
    let total = (num("limit") > 0).then(|| num("limit"));
    let part = (num("row_limit") > 0).then(|| num("row_limit"));
    Ok(TableExportDoc {
        file,
        format,
        delim,
        header,
        offset,
        columns,
        total,
        part,
    })
}

async fn run_table_export(
    engine: &Arc<Engine>,
    table: &str,
    opts: &TableExportDoc,
) -> std::result::Result<(), (u16, String)> {
    let mut written = 0i64;
    let mut index = 0i64;
    loop {
        let remaining = opts.total.map(|t| t - written);
        if remaining.is_some_and(|r| r <= 0) {
            break;
        }
        let take = table_export_take(opts.part, remaining);
        let stmt = Statement::Copy {
            table: table.to_string(),
            from: false,
            path: table_export_path(&opts.file, index),
            opts: table_export_opts(opts, written, take),
        };
        let n = match run_ast(engine, stmt, "").await {
            Ok(results) => export_count(results),
            Err(e) => return Err(e),
        };
        written += n;
        if n == 0 || opts.part.is_none() {
            break;
        }
        index += 1;
    }
    Ok(())
}

fn table_export_take(part: Option<i64>, remaining: Option<i64>) -> i64 {
    match (part, remaining) {
        (Some(p), Some(r)) => p.min(r),
        (Some(p), None) => p,
        (None, Some(r)) => r,
        (None, None) => 0,
    }
}

fn table_export_path(file: &str, index: i64) -> String {
    if index == 0 {
        file.to_string()
    } else {
        format!("{file}.part{index}")
    }
}

fn table_export_opts(opts: &TableExportDoc, written: i64, take: i64) -> Vec<(String, String)> {
    let mut out = vec![
        ("DELIMITER".into(), opts.delim.clone()),
        ("FORMAT".into(), opts.format.clone()),
        ("HEADER".into(), opts.header.to_string()),
        ("OFFSET".into(), (opts.offset + written).to_string()),
    ];
    if take > 0 {
        out.push(("LIMIT".into(), take.to_string()));
    }
    if !opts.columns.is_empty() {
        out.push(("COLUMNS".into(), opts.columns.join(",")));
    }
    out
}

fn export_count(results: Vec<QueryResult>) -> i64 {
    results
        .into_iter()
        .map(|r| match r {
            QueryResult::Inserted { count } => count as i64,
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

route_table_doc!(route_tables_rename, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let new_name = doc
        .get("new_table_name")
        .and_then(Json::as_str)
        .unwrap_or("");
    let new_name = match crate::rename_target(new_name) {
        Ok(n) => n,
        Err(e) => return err_response(3013, &e),
    };
    let stmt = Statement::RenameTable {
        table: format!("{db}.{table}"),
        new_name,
    };
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

route_table_async!(route_tables_compact, engine, db, table, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    match engine.compact_table(&format!("{db}.{table}")).await {
        Ok(()) => (200, ok_json()),
        Err(e) => engine_err(&e),
    }
});

// A

route_collection!(route_columns, engine, _peer, method, parts, doc, {
    match (method, parts) {
        ("POST", ["databases", db, "tables", table, "columns"]) => {
            route_add_columns(engine, db, table, doc).await
        }
        ("DELETE", ["databases", db, "tables", table, "columns"]) => {
            route_drop_columns(engine, db, table, doc).await
        }
        ("GET", ["databases", db, "tables", table, "columns"]) => {
            route_list_columns(engine, db, table).await
        }
        _ => not_found(),
    }
});

route_table_doc!(route_add_columns, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let cols = match parse_alter_columns(doc) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let stmt = Statement::AlterTableAdd {
        table: format!("{db}.{table}"),
        columns: cols,
    };
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

fn parse_alter_columns(doc: &Json) -> std::result::Result<Vec<parser::ColumnDef>, (u16, String)> {
    let fields = match doc.get("fields").and_then(Json::as_arr) {
        Some(f) if !f.is_empty() => f,
        _ => return Err(err_response(3013, "syntax: no column definition")),
    };
    let mut cols = Vec::new();
    for f in fields {
        cols.push(parse_alter_column(f)?);
    }
    Ok(cols)
}

fn parse_alter_column(f: &Json) -> std::result::Result<parser::ColumnDef, (u16, String)> {
    let name = f.get("name").and_then(Json::as_str).unwrap_or("");
    let ty = f.get("type").and_then(Json::as_str).unwrap_or("varchar");
    if safe_ident(name).is_none() {
        return Err(err_response(3013, "syntax: invalid column name"));
    }
    if let Some((code, msg)) = column_type_error(ty) {
        return Err(err_response(code, &msg));
    }
    let not_null = column_not_null_alter(f);
    // A declared default must be applied to the rows already stored.
    column_def(name, ty, None, f.get("default"), not_null)
}

fn column_not_null_alter(f: &Json) -> bool {
    f.get("constraints")
        .and_then(Json::as_arr)
        .map(|cs| {
            cs.iter().any(|c| {
                c.as_str()
                    .map(|s| s.eq_ignore_ascii_case("not null") || s == "not_null")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

route_table_doc!(route_drop_columns, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let names: Vec<&str> = doc
        .get("column_names")
        .and_then(Json::as_arr)
        .map(|a| a.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default();
    for n in names {
        if safe_ident(n).is_none() {
            return err_response(3003, "invalid column name");
        }
        let stmt = Statement::AlterTableDropColumn {
            table: format!("{db}.{table}"),
            column: n.to_ascii_lowercase(),
        };
        if let Err(e) = run_ast(engine, stmt, "").await {
            return e;
        }
    }
    (200, ok_json())
});

route_table_async!(route_list_columns, engine, db, table, {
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
                .map(|r| column_row_json(r))
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"columns\":[{cols}]}}"),
            )
        }
        Err(e) => e,
    }
});

fn column_row_json(r: &[String]) -> String {
    let name = r.first().map(String::as_str).unwrap_or("");
    let ty = r.get(1).map(String::as_str).unwrap_or("");
    let default = match r.get(2).map(String::as_str).unwrap_or("") {
        "" | "null" | "(empty)" => "null".to_string(),
        d => format!("\"{}\"", json_escape(d)),
    };
    // SHOW renders an absent comment as "(empty)"; the SDK expects an empty string.
    let comment = match r.get(3).map(String::as_str).unwrap_or("") {
        "" | "(empty)" => "\"\"".to_string(),
        c => format!("\"{}\"", json_escape(c)),
    };
    format!(
        "{{\"name\":\"{}\",\"type\":\"{}\",\"column_name\":\"{}\",\"column_type\":\"{}\",\"default\":{},\"comment\":{},\"constraints\":[]}}",
        json_escape(name),
        json_escape(ty),
        json_escape(name),
        json_escape(ty),
        default,
        comment
    )
}

// A

route_collection!(route_indexes, engine, _peer, method, parts, doc, {
    match (method, parts) {
        ("POST", ["databases", db, "tables", table, "indexes", index]) => {
            route_create_index(engine, db, table, index, doc).await
        }
        ("PUT", ["databases", db, "tables", table, "indexes", index]) => {
            route_alter_index(engine, db, table, index)
        }
        ("DELETE", ["databases", db, "tables", table, "indexes", index]) => {
            route_drop_index(engine, db, table, index, doc).await
        }
        ("PUT", ["databases", db, "tables", table, "indexes", index, "dump"]) => {
            route_dump_index(engine, db, table, index).await
        }
        ("GET", ["databases", db, "tables", table, "indexes"]) => {
            route_list_indexes(engine, db, table)
        }
        ("GET", ["databases", db, "tables", table, "indexes", index]) => {
            route_show_index(engine, db, table, index)
        }
        _ => not_found(),
    }
});

route_table_index_doc!(route_create_index, engine, db, table, index, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    // Identifiers are case-insensitive; the catalog keeps lower case.
    let index = index.to_ascii_lowercase();
    let full = format!("{db}.{table}");
    let (ignore, _) = match create_option_sql(doc) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let comment = doc.get("comment").and_then(Json::as_str).unwrap_or("");
    let column = index_route_target(doc);
    let info = doc.get("index").cloned().unwrap_or(Json::Null);
    let kind = index_route_kind(&info);
    let raw = index_route_params(&info);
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
            engine.set_index_comment(&full, &index, comment);
            (200, ok_json())
        }
        Err(e) => e,
    }
});

fn index_route_target(doc: &Json) -> &str {
    doc.get("fields")
        .and_then(Json::as_arr)
        .and_then(|a| a.first())
        .and_then(Json::as_str)
        .or_else(|| doc.get("column_name").and_then(Json::as_str))
        .unwrap_or("")
}

fn index_route_kind(info: &Json) -> &str {
    let raw = info.get("type").and_then(Json::as_str).unwrap_or("");
    if raw.eq_ignore_ascii_case("SECONDARYFUNCTIONAL") {
        "SECONDARY"
    } else {
        raw
    }
}

fn index_route_params(info: &Json) -> Vec<(String, String)> {
    let mut raw = Vec::new();
    let Some(map) = info.as_obj() else {
        return raw;
    };
    for (k, v) in map {
        if k.eq_ignore_ascii_case("type") {
            continue;
        }
        // The reference lower-cases parameter names and values at the API boundary.
        let value = v
            .as_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| render_json(v))
            .to_lowercase();
        raw.push((k.to_ascii_uppercase(), value));
    }
    raw
}

route_table_index_sync!(route_alter_index, engine, db, table, index, {
    let (Some(_db), Some(table), Some(index)) = (ident(db), ident(table), ident(index)) else {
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
});

route_table_index_doc!(route_drop_index, engine, db, table, index, doc, {
    let (Some(db), Some(table), Some(index)) = (ident(db), ident(table), ident(index)) else {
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
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

async fn route_dump_index(
    engine: &Arc<Engine>,
    db: &str,
    table: &str,
    index: &str,
) -> (u16, String) {
    let (Some(db), Some(table), Some(index)) = (ident(db), ident(table), ident(index)) else {
        return (404, String::new());
    };
    let full = format!("{db}.{table}");
    match engine.dump_index_transaction(&full, &index).await {
        Ok(()) => (200, ok_json()),
        Err(e) => engine_err(&e),
    }
}

route_table_sync!(route_list_indexes, engine, db, table, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let full = format!("{db}.{table}");
    let metas = engine.catalog().indexes_of_table(&full).unwrap_or_default();
    let names: Vec<String> = metas.iter().map(|i| i.name.clone()).collect();
    let list = join_json_strings(&names);
    // The reference fills `index_name`, `index_type` and `index_column_names`.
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
});

route_table_index_sync!(route_show_index, engine, db, table, index, {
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
        Some(i) => (200, index_info_json(engine, &full, &db, &table, &i)),
        None => err_response(3023, &format!("index '{index}' does not exist")),
    }
});

fn index_info_json(
    engine: &Arc<Engine>,
    full: &str,
    db: &str,
    table: &str,
    i: &catalog::IndexMeta,
) -> String {
    let info = engine.show_index_info(full, &i.name);
    let (other, store_dir, seg_count) = match &info {
        Some(info) => (
            json_escape(&info.other_parameters),
            json_escape(&info.store_dir),
            info.segment_index_count.to_string(),
        ),
        None => (String::new(), String::new(), String::new()),
    };
    format!(
        "{{\"error_code\":0,\"error_msg\":\"OK\",\"database_name\":\"{}\",\"table_name\":\"{}\",\"index_name\":\"{}\",\"index_comment\":\"{}\",\"index_type\":\"{}\",\"index_column_names\":\"{}\",\"index_column_ids\":\"{}\",\"index_function_info\":\"\",\"other_parameters\":\"{}\",\"store_dir\":\"{}\",\"segment_index_count\":\"{}\"}}",
        json_escape(db),
        json_escape(table),
        json_escape(&i.name),
        json_escape(&engine.index_comment(full, &i.name).unwrap_or_default()),
        json_escape(&i.index_type),
        json_escape(&i.column),
        json_escape(&column_id_of(engine, full, &i.column)),
        other,
        store_dir,
        seg_count
    )
}

// A

route_collection!(route_docs, engine, _peer, method, parts, doc, {
    match (method, parts) {
        ("POST", ["databases", db, "tables", table, "docs"]) => {
            route_docs_insert(engine, db, table, doc).await
        }
        ("DELETE", ["databases", db, "tables", table, "docs"]) => {
            route_docs_delete(engine, db, table, doc).await
        }
        ("PUT", ["databases", db, "tables", table, "docs"]) => {
            route_docs_update(engine, db, table, doc).await
        }
        ("GET", ["databases", db, "tables", table, "docs"]) => {
            route_docs_search(engine, db, table, doc).await
        }
        _ => not_found(),
    }
});

route_table_doc!(route_docs_insert, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let full = format!("{db}.{table}");
    let rows = docs_insert_rows(doc);
    if rows.is_empty() {
        return err_response(3013, "insert without values");
    }
    // The reference rejects one INSERT batch above a block's worth of rows.
    if rows.len() > 8192 {
        return err_response(3014, "Insert batch row limit shouldn't more than 8193");
    }
    let meta = match engine.catalog().get_table_by_name(&full) {
        Ok(Some(meta)) => meta,
        Ok(None) => return err_response(3022, &format!("table '{full}' does not exist")),
        Err(e) => return engine_err(&e),
    };
    let prepared = match prepare_docs_insert(&meta, &rows) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match execute_docs_insert(engine, &full, prepared).await {
        Ok(n) => (
            200,
            format!("{{\"error_code\":0,\"error_msg\":\"OK\",\"inserted_rows\":{n}}}"),
        ),
        Err(e) => e,
    }
});

fn docs_insert_rows(doc: &Json) -> Vec<Json> {
    match doc {
        Json::Arr(rs) => rs.clone(),
        Json::Obj(_) => vec![doc.clone()],
        _ => Vec::new(),
    }
}

fn meta_column_type(meta: &catalog::TableMeta, name: &str) -> String {
    meta.columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
        .and_then(|i| meta.types.get(i))
        .cloned()
        .unwrap_or_default()
}

fn prepare_docs_insert(
    meta: &catalog::TableMeta,
    rows: &[Json],
) -> std::result::Result<Vec<(Vec<String>, Vec<Literal>)>, (u16, String)> {
    let mut prepared = Vec::with_capacity(rows.len());
    for row in rows {
        prepared.push(prepare_docs_insert_row(meta, row)?);
    }
    Ok(prepared)
}

fn prepare_docs_insert_row(
    meta: &catalog::TableMeta,
    row: &Json,
) -> std::result::Result<(Vec<String>, Vec<Literal>), (u16, String)> {
    let Some(fields) = row.as_obj() else {
        return Err(err_response(3013, "insert row must be an object"));
    };
    // An empty row object is a syntax error in the reference, not a no-op.
    if fields.is_empty() {
        return Err(err_response(3013, "insert row must not be empty"));
    }
    let mut seen = std::collections::HashSet::with_capacity(fields.len());
    let mut cols = Vec::with_capacity(fields.len());
    let mut vals = Vec::with_capacity(fields.len());
    for (k, v) in fields {
        let key = k.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            return Err(err_response(
                3068,
                &format!("Duplicated column name: {key}"),
            ));
        }
        vals.push(insert_literal(v, &meta_column_type(meta, &key))?);
        cols.push(key);
    }
    Ok((cols, vals))
}

async fn execute_docs_insert(
    engine: &Arc<Engine>,
    full: &str,
    mut prepared: Vec<(Vec<String>, Vec<Literal>)>,
) -> std::result::Result<i64, (u16, String)> {
    // One statement for the whole request (`InsertHandler` runs one
    // `QueryStatement`), so the batch spends one transaction id. The
    // scope has to wrap the awaited inserts.
    let engine_ref = engine.clone();
    let full_ref = full.to_string();
    let (n, failed) = executor::Engine::with_pending_txn(async move {
        engine_ref.begin_statement();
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
        return Err(e);
    }
    Ok(n)
}

route_table_doc!(route_docs_delete, engine, db, table, doc, {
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
});

route_table_doc!(route_docs_update, engine, db, table, doc, {
    let (Some(db), Some(table)) = (ident(db), ident(table)) else {
        return (404, String::new());
    };
    let filter = doc.get("filter").and_then(Json::as_str).unwrap_or("");
    let Some(update) = doc.get("update").and_then(Json::as_obj) else {
        return err_response(3013, "update needs values");
    };
    // An empty `SET` list was a syntax error in the text path.
    if update.is_empty() {
        return err_response(3013, "update needs values");
    }
    let full = format!("{db}.{table}");
    let types = column_types(engine, &full);
    let assignments = match docs_update_assignments(update, &types) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let where_pred = match parse_filter(filter) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let stmt = Statement::Update {
        table: full,
        assignments,
        where_pred,
    };
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
});

fn docs_update_assignments(
    update: &[(String, Json)],
    types: &[(String, String)],
) -> std::result::Result<Vec<(String, ExprAst)>, (u16, String)> {
    let mut assignments = Vec::with_capacity(update.len());
    for (k, v) in update {
        let ty = types
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(k))
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        let lit = insert_literal(v, &ty)?;
        assignments.push((k.to_ascii_lowercase(), ExprAst::Literal(lit)));
    }
    Ok(assignments)
}

route_table_doc!(route_docs_search, engine, db, table, doc, {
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
            let out_types = docs_output_types(&types, &cols);
            let extra = match docs_total_hits_extra(engine, doc, &selected).await {
                Some(total) => format!(",\"total_hits_count\":{total}"),
                None => String::new(),
            };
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
});

fn docs_output_types(types: &[(String, String)], cols: &[String]) -> Vec<String> {
    cols.iter()
        .map(|c| {
            types
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(c))
                .map(|(_, t)| t.clone())
                .unwrap_or_else(|| expr_result_type(c))
        })
        .collect()
}

fn total_hits_requested(doc: &Json) -> bool {
    doc.get("option")
        .and_then(|opt| opt.get("total_hits_count"))
        .and_then(|v| match v {
            Json::Bool(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false)
}

async fn docs_total_hits_extra(
    engine: &Arc<Engine>,
    doc: &Json,
    selected: &Statement,
) -> Option<i64> {
    if !total_hits_requested(doc) {
        return None;
    }
    // Count the rows the query would return without LIMIT/OFFSET/ORDER BY.
    let counting = counting_statement(selected);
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
    Some(total)
}

fn counting_statement(selected: &Statement) -> Statement {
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
        // `count(*)` parses to an aggregate with no arguments.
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
    counting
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

route_collection!(route_configs, engine, _peer, method, parts, doc, {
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
});

route_collection!(route_variables, engine, _peer, method, parts, doc, {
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
});

route_collection!(route_snapshots, engine, _peer, method, parts, doc, {
    match (method, parts) {
        ("GET", ["snapshots"]) => snapshot_list_json(engine),
        ("GET", ["snapshots", name]) => snapshot_show_json(engine, name),
        ("POST", ["snapshots"]) => snapshot_create_table_route(engine, doc).await,
        ("POST", ["snapshots", "restore"]) => snapshot_restore_route(engine, doc).await,
        ("POST", ["snapshots", "system"]) => snapshot_create_system_route(engine, doc).await,
        ("POST", ["snapshots", "system", "restore"]) => {
            snapshot_restore_system_route(engine, doc).await
        }
        ("POST", ["snapshots", "database"]) => snapshot_create_database_route(engine, doc).await,
        ("POST", ["snapshots", "database", "restore"]) => {
            snapshot_restore_database_route(engine, doc).await
        }
        ("DELETE", ["snapshots", name]) => {
            run_snapshot_stmt(
                engine,
                Statement::DropSnapshot {
                    name: name.to_string(),
                },
            )
            .await
        }
        _ => not_found(),
    }
});

fn snapshot_list_json(engine: &Arc<Engine>) -> (u16, String) {
    match engine.snapshot_names() {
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
    }
}

fn snapshot_show_json(engine: &Arc<Engine>, name: &str) -> (u16, String) {
    match engine.snapshot_names() {
        Ok(names) if names.iter().any(|n| n == name) => (
            200,
            format!(
                "{{\"error_code\":0,\"error_msg\":\"\",\"snapshot\":{{\"name\":\"{}\"}}}}",
                json_escape(name)
            ),
        ),
        Ok(_) => err_response(3037, &format!("snapshot '{name}' does not exist")),
        Err(e) => engine_err(&e),
    }
}

fn snapshot_required(doc: &Json) -> std::result::Result<String, (u16, String)> {
    doc.get("snapshot_name")
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| err_response(3037, "snapshot_name is required"))
}

async fn run_snapshot_stmt(engine: &Arc<Engine>, stmt: Statement) -> (u16, String) {
    run_ast(engine, stmt, "")
        .await
        .map_or_else(|e| e, |_| (200, ok_json()))
}

route_snapshot_doc!(snapshot_create_table_route, engine, doc, {
    let db = doc
        .get("db_name")
        .and_then(Json::as_str)
        .unwrap_or("default_db");
    let table = doc
        .get("table_name")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let (Some(db), Some(table)) = (safe_ident(db), safe_ident(table)) else {
        return err_response(3037, "invalid table name");
    };
    let stmt = Statement::CreateSnapshot {
        name: snapshot,
        table: format!("{db}.{table}"),
    };
    run_snapshot_stmt(engine, stmt).await
});

route_snapshot_doc!(snapshot_restore_route, engine, doc, {
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    run_snapshot_stmt(engine, Statement::RestoreSnapshot { name: snapshot }).await
});

route_snapshot_doc!(snapshot_create_system_route, engine, doc, {
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    run_snapshot_stmt(engine, Statement::CreateSystemSnapshot { name: snapshot }).await
});

route_snapshot_doc!(snapshot_restore_system_route, engine, doc, {
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    run_snapshot_stmt(engine, Statement::RestoreSystemSnapshot { name: snapshot }).await
});

route_snapshot_doc!(snapshot_create_database_route, engine, doc, {
    let db = doc
        .get("db_name")
        .and_then(Json::as_str)
        .unwrap_or("default_db");
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Some(db) = safe_ident(db) else {
        return err_response(3003, "invalid database name");
    };
    let stmt = Statement::CreateDatabaseSnapshot {
        name: snapshot,
        database: db.to_string(),
    };
    run_snapshot_stmt(engine, stmt).await
});

route_snapshot_doc!(snapshot_restore_database_route, engine, doc, {
    let snapshot = match snapshot_required(doc) {
        Ok(n) => n,
        Err(e) => return e,
    };
    run_snapshot_stmt(
        engine,
        Statement::RestoreDatabaseSnapshot { name: snapshot },
    )
    .await
});

route_instance_route!(route_instance, engine, _peer, method, parts, _doc, {
    match method {
        "POST" if parts == ["instance", "flush"] => match engine.flush().await {
            Ok(()) => (200, ok_json()),
            Err(e) => engine_err(&e),
        },
        "GET" => route_instance_get(engine, parts),
        _ => not_found(),
    }
});

fn route_instance_get(engine: &Arc<Engine>, parts: &[&str]) -> (u16, String) {
    if parts.first() != Some(&"instance") {
        return not_found();
    }
    let rest = &parts[1..];
    if let Some(result) = route_instance_get_item(engine, rest) {
        return result;
    }
    route_instance_get_simple(engine, rest)
}

fn route_instance_get_item(engine: &Arc<Engine>, rest: &[&str]) -> Option<(u16, String)> {
    match rest.first().copied()? {
        "queries" => Some(instance_queries_route(engine, &rest[1..])),
        "transactions" => Some(instance_transactions_route(engine, &rest[1..])),
        "objects" => Some(instance_objects_route(engine, &rest[1..])),
        "memory" => Some(instance_memory_route(&rest[1..])),
        "logs" if rest.len() == 1 => Some(not_supported(
            "GET /instance/logs",
            "a textual rendering of `WalCmd` (the typed WAL stores the command \
             payload, but `wal_entry.rs` has no `ToString`, so the `text` column \
             of SHOW LOGS cannot be filled)",
        )),
        _ => None,
    }
}

fn route_instance_get_simple(engine: &Arc<Engine>, rest: &[&str]) -> (u16, String) {
    match rest {
        ["buffer"] => instance_buffer_json(engine),
        ["profiles"] => instance_profiles_json(engine),
        ["memindex"] => instance_memindex_json(engine),
        ["files"] => (
            200,
            format!("{{\"error_code\":0,\"files\":[{}]}}", file_rows(engine)),
        ),
        _ => not_found(),
    }
}

fn instance_buffer_json(engine: &Engine) -> (u16, String) {
    (
        200,
        format!("{{\"error_code\":0,\"buffer\":[{}]}}", buffer_rows(engine)),
    )
}

fn instance_profiles_json(engine: &Engine) -> (u16, String) {
    (
        200,
        format!(
            "{{\"error_code\":0,\"profiles\":[{}]}}",
            profile_rows(engine)
        ),
    )
}

fn instance_memindex_json(engine: &Engine) -> (u16, String) {
    (
        200,
        format!(
            "{{\"error_code\":0,\"index\":[{}]}}",
            memory_index_rows(engine)
        ),
    )
}

fn instance_queries_route(engine: &Engine, tail: &[&str]) -> (u16, String) {
    match tail {
        [] => (
            200,
            format!("{{\"error_code\":0,\"queries\":[{}]}}", query_rows(engine)),
        ),
        [id] => match id.parse::<u64>() {
            Ok(id) => match engine.query_profile(id) {
                Some(row) => (
                    200,
                    format!("{{\"error_code\":0,\"query\":{}}}", query_row_json(&row)),
                ),
                None => err_response(3088, &format!("query {id} does not exist")),
            },
            Err(_) => err_response(3014, &format!("invalid query id '{id}'")),
        },
        _ => not_found(),
    }
}

fn instance_transactions_route(engine: &Engine, tail: &[&str]) -> (u16, String) {
    match tail {
        [] => (
            200,
            format!(
                "{{\"error_code\":0,\"transactions\":[{}]}}",
                transaction_rows(engine)
            ),
        ),
        [id] => match id.parse::<u64>() {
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
        _ => not_found(),
    }
}

fn instance_objects_route(engine: &Engine, tail: &[&str]) -> (u16, String) {
    if tail.is_empty() {
        // `ShowObjectsHandler` reads the persistence manager's object table;
        // this engine keeps the buffered blocks resident, so report those.
        return (
            200,
            format!("{{\"error_code\":0,\"objects\":[{}]}}", buffer_rows(engine)),
        );
    }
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

fn instance_memory_route(tail: &[&str]) -> (u16, String) {
    match tail {
        [] => {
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
        ["objects"] => not_supported(
            "GET /instance/memory/objects",
            "a per-object allocator tracker (the port only keeps \
             GlobalResourceUsage's two totals, with no per-object map)",
        ),
        ["allocations"] => not_supported(
            "GET /instance/memory/allocations",
            "a per-allocation tracker (the port only keeps \
             GlobalResourceUsage's two totals, with no allocation records)",
        ),
        _ => not_found(),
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
        ("GET", ["admin", "nodes"]) => admin_nodes_json(peer),
        ("GET", ["admin", "node", "current"]) => admin_current_node_json(peer),
        ("POST", ["admin", "node", "current"]) => admin_change_role_route(peer, doc),
        ("GET", ["admin", "node", name]) => admin_node_json(peer, name),
        ("DELETE", ["admin", "node", name]) => admin_delete_node_route(peer, name),
        ("GET", ["admin", "configs"]) => (200, configs_json(engine)),
        ("GET", ["admin", "variables"]) => {
            (200, globals_json(engine.variables(executor::Scope::Global)))
        }
        ("GET", ["admin", "variables", name]) => admin_variable_json(engine, name),
        // `AdminShowLogsHandler` lists log files; this engine logs to stderr.
        ("GET", ["admin", "logs"]) => not_supported(
            "GET /admin/logs",
            "a log-file directory/index (the engine logs to stderr; C++ \
             AdminShowLogs lists the files under the node's log dir)",
        ),
        _ => not_found(),
    }
}

fn admin_nodes_json(peer: &PeerManager) -> (u16, String) {
    let nodes = peer
        .list_nodes()
        .iter()
        .map(node_json)
        .collect::<Vec<_>>()
        .join(",");
    (200, format!("{{\"error_code\":0,\"nodes\":[{nodes}]}}"))
}

fn admin_current_node_json(peer: &PeerManager) -> (u16, String) {
    match peer.this_node() {
        Some(node) => (
            200,
            format!("{{\"error_code\":0,\"node\":{}}}", node_json(&node)),
        ),
        None => err_response(3037, "node is not initialized"),
    }
}

fn admin_change_role_route(peer: &PeerManager, doc: &Json) -> (u16, String) {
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

fn admin_node_json(peer: &PeerManager, name: &str) -> (u16, String) {
    let found = peer
        .list_nodes()
        .into_iter()
        .find(|n| n.node_name() == name);
    match found {
        Some(node) => (
            200,
            format!("{{\"error_code\":0,\"node\":{}}}", node_json(&node)),
        ),
        None => err_response(3037, &format!("node '{name}' does not exist")),
    }
}

fn admin_delete_node_route(peer: &PeerManager, name: &str) -> (u16, String) {
    match peer.terminate_peer(name) {
        Ok(_) => (
            200,
            format!(
                "{{\"error_code\":0,\"message\":\"Node {} removed successfully.\"}}",
                json_escape(name)
            ),
        ),
        Err(e) => err_response(e.code(), &e.to_string()),
    }
}

fn globals_json(vars: Vec<(String, String)>) -> String {
    let body = vars
        .iter()
        .map(|(name, value)| format!("\"{}\":\"{}\"", json_escape(name), json_escape(value)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"error_code\":0,{body}}}")
}

fn admin_variable_json(engine: &Arc<Engine>, name: &str) -> (u16, String) {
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
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let Some(header_end) = read_http_head(&mut stream, &mut buf, &mut tmp).await? else {
        return Ok(());
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let Some(content_length) = read_content_length(&mut stream, &head).await? else {
        return Ok(());
    };
    read_http_body(&mut stream, &mut buf, &mut tmp, header_end, content_length).await?;
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
    let (status, resp_body) = route_with_panic(&engine, &peer, &method, &path, &body).await;
    write_http_response(&mut stream, status, &resp_body).await
}

/// Same bound as the synchronous reader: a client that never sends the
/// terminator cannot grow this buffer without limit.
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

async fn read_http_head(
    stream: &mut tokio::net::TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8; 1024],
) -> Result<Option<usize>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let n = stream.read(tmp).await.map_err(|e| Error::io("<http>", e))?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(buf, b"\r\n\r\n") {
            return Ok(Some(pos + 4));
        }
        if buf.len() > MAX_HEADER_BYTES {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return Ok(None);
        }
    }
}

async fn read_content_length(
    stream: &mut tokio::net::TcpStream,
    head: &str,
) -> Result<Option<usize>> {
    use tokio::io::AsyncWriteExt;
    let raw = head.lines().find_map(|l| {
        let l = l.to_ascii_lowercase();
        l.strip_prefix("content-length:")
            .map(|v| v.trim().to_string())
    });
    let Some(v) = raw else {
        return Ok(Some(0));
    };
    match v.parse::<usize>() {
        Ok(n) if n <= MAX_BODY_BYTES => Ok(Some(n)),
        Ok(_) => {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            Ok(None)
        }
        Err(_) => {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            Ok(None)
        }
    }
}

async fn read_http_body(
    stream: &mut tokio::net::TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8; 1024],
    header_end: usize,
    content_length: usize,
) -> Result<()> {
    use tokio::io::AsyncReadExt;
    while buf.len() < header_end + content_length {
        let n = stream.read(tmp).await.map_err(|e| Error::io("<http>", e))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

async fn route_with_panic(
    engine: &Arc<Engine>,
    peer: &PeerManager,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    // The per-request panic boundary: a panic in any route answers as a 500
    // envelope for this request, so the connection loop keeps serving.
    match executor::panic_guard::guard_async(route(engine, peer, method, path, body)).await {
        Ok(out) => out,
        Err(payload) => {
            let e = executor::panic_guard::to_error(payload);
            err_response(e.status_code(), &e.to_string())
        }
    }
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    resp_body: &str,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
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
#[path = "http_tests_ut.rs"]
mod tests;
