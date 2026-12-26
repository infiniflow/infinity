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

//! JSON path extraction over [`common::json`], used by the `json_extract*` and
//! `json_contains` scalar functions. The value model and parser are the ones in
//! `common`, so there is a single JSON implementation in the engine.

use crate::Value;

// The model and parser live in `common` so the engine has exactly one JSON
// parser. This module adds only the `json_extract*`/`json_contains` path
// helpers on top of it.
pub use common::json::{parse, Json};

/// Applies a `$.a.b[i]`-style path to a JSON value.
pub fn extract<'a>(root: &'a Json, path: &str) -> Option<&'a Json> {
    let mut cur = root;
    let bytes: Vec<char> = path.chars().collect();
    let mut i = 0;
    if bytes.first() == Some(&'$') {
        i = 1;
    }
    while i < bytes.len() {
        match bytes[i] {
            '.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != '.' && bytes[i] != '[' {
                    i += 1;
                }
                let key: String = bytes[start..i].iter().collect();
                cur = match cur {
                    Json::Obj(entries) => &entries.iter().find(|(k, _)| *k == key)?.1,
                    _ => return None,
                };
            }
            '[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != ']' {
                    i += 1;
                }
                let idx_text: String = bytes[start..i].iter().collect();
                if i < bytes.len() {
                    i += 1; // ]
                }
                let idx: usize = idx_text.trim().parse().ok()?;
                cur = match cur {
                    Json::Arr(items) => items.get(idx)?,
                    _ => return None,
                };
            }
            _ => return None,
        }
    }
    Some(cur)
}

/// `json_contains(doc, path, value)`: true if the path value equals `value`, or
/// (when the path value is an array) any element equals it.
pub fn contains(doc: &str, path: &str, target: &Value) -> Value {
    let Some(root) = parse(doc) else {
        return Value::Null;
    };
    let Some(found) = extract(&root, path) else {
        return Value::Bool(false);
    };
    let hit = match found {
        Json::Arr(items) => items.iter().any(|v| json_matches(v, target)),
        other => json_matches(other, target),
    };
    Value::Bool(hit)
}

/// `json_contains(doc, value)`: true when `doc` is an array whose top-level
/// elements include `value`. A non-array document (object/scalar) never
/// contains anything.
pub fn contains_value(doc: &str, target: &Value) -> Value {
    let Some(root) = parse(doc) else {
        return Value::Null;
    };
    match root {
        Json::Arr(items) => Value::Bool(items.iter().any(|v| json_matches(v, target))),
        _ => Value::Bool(false),
    }
}

fn json_matches(a: &Json, target: &Value) -> bool {
    match target {
        Value::Int(i) => {
            matches!(a, Json::Int(j) if j == i) || matches!(a, Json::Float(f) if *f == *i as f64)
        }
        Value::Float(f) => match a {
            Json::Float(j) => j == f,
            Json::Int(j) => *j as f64 == *f,
            _ => false,
        },
        Value::Bool(b) => matches!(a, Json::Bool(j) if j == b),
        Value::Str(s) => json_matches_str(a, s),
        Value::Null => matches!(a, Json::Null),
        // Embeddings compare as their rendered `[a,b,c]` text.
        Value::Embedding { .. } => json_matches_str(a, &target.to_slt_string()),
    }
}

fn json_matches_str(a: &Json, s: &str) -> bool {
    // The target is JSON when it parses as such (`"1"` is the string
    // "1", not the number), and a bare string otherwise (`b`).
    match parse(s) {
        Some(t) => a == &t,
        None => match a {
            Json::Str(v) => v == s,
            Json::Null => s == "null",
            other => other.compact() == *s,
        },
    }
}

pub fn extract_typed(text: &str, path: &str, kind: &str) -> Value {
    let Some(root) = parse(text) else {
        return Value::Null;
    };
    let found = extract(&root, path);
    extract_found_typed(found, kind)
}

fn extract_found_typed(found: Option<&Json>, kind: &str) -> Value {
    match kind {
        "json_extract" => json_extract_value(found),
        "json_extract_string" => json_extract_string_value(found),
        "json_extract_int" => match found {
            Some(Json::Int(i)) => Value::Int(*i),
            _ => Value::Null,
        },
        "json_extract_double" | "json_extract_float" => match found {
            Some(Json::Int(i)) => Value::Float(*i as f64),
            Some(Json::Float(f)) => Value::Float(*f),
            _ => Value::Null,
        },
        "json_extract_bool" => json_extract_bool_value(found),
        "json_extract_isnull" => json_extract_isnull_value(found),
        "json_exists_path" => Value::Bool(found.is_some()),
        _ => Value::Null,
    }
}

fn json_extract_value(found: Option<&Json>) -> Value {
    match found {
        None => Value::Null,
        Some(Json::Null) => Value::Null,
        Some(Json::Int(i)) => Value::Int(*i),
        Some(Json::Float(f)) => Value::Float(*f),
        Some(Json::Bool(b)) => Value::Bool(*b),
        Some(Json::Str(s)) => Value::Str(format!("\"{s}\"")),
        Some(other) => Value::Str(other.compact()),
    }
}

fn json_extract_string_value(found: Option<&Json>) -> Value {
    match found {
        Some(Json::Int(i)) => Value::Str(i.to_string()),
        Some(Json::Float(f)) => Value::Str(Json::Float(*f).compact()),
        Some(Json::Str(s)) => Value::Str(s.clone()),
        Some(Json::Bool(b)) => Value::Str(b.to_string()),
        Some(other @ (Json::Arr(_) | Json::Obj(_))) => Value::Str(other.compact()),
        _ => Value::Null,
    }
}

fn json_extract_bool_value(found: Option<&Json>) -> Value {
    match found {
        Some(Json::Bool(b)) => Value::Bool(*b),
        _ => Value::Null,
    }
}

fn json_extract_isnull_value(found: Option<&Json>) -> Value {
    match found {
        None => Value::Null,
        Some(Json::Null) => Value::Bool(true),
        _ => Value::Bool(false),
    }
}

#[cfg(test)]
#[path = "json_tests_ut.rs"]
mod tests;
